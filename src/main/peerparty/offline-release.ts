import { randomBytes } from 'crypto'
import { promises as fs } from 'fs'
import { join } from 'path'
import type { PeerPartyProgress } from '../../shared/peerparty'
import type { Logger } from '../logger'
import { tMain } from '../i18n'
import { readTarGzEntries } from '../util/tar'
import {
  digestHex,
  downloadTo,
  fetchChecksum,
  hashFile,
  isFile,
  parseChecksum,
  renameIntoPlace,
  UPDATE_CHECK_MS,
  USER_AGENT,
  type ReleaseAsset
} from './release'

/**
 * Offline Mode's own PeerParty (Settings > Library): code-reviewer-x/PeerParty, a fork of MaximumFreak/PeerParty (MIT),
 * used for nothing else. LAN play and split-screen keep the MaximumFreak copy (release.ts). The fork publishes one
 * release, the rolling `nightly` tag its own GitHub Actions rebuild; it is downloaded into `<userData>/PeerPartyOffline`
 * when Offline Mode is first needed, and checked against the release's .sha256 file and GitHub's own SHA-256 of the
 * asset (each one the release gives must match; at least one is needed). Windows gets `peerparty.exe`; Linux `peerparty-linux-x86_64.tar.gz`, whose `peerparty` (the Linux launcher)
 * and `peerparty.exe` (the Windows build it runs inside Proton, looked for beside it) are unpacked side by side and
 * made executable. Since the tag never changes, a newer build is told by the asset's digest; it is looked for at most
 * once a day (and whenever Offline Mode is turned on), never at Play (the player may really be offline) and never while
 * a PeerParty of ours runs (checked again once a download is done, as a Play may have started the copy meanwhile). A
 * failed check keeps the copy there and, once it got as far as the download, waits a day like a good one. Only a
 * generic User-Agent is sent.
 */

export const OFFLINE_RELEASE_URL =
  'https://api.github.com/repos/code-reviewer-x/PeerParty/releases/tags/nightly'
export const OFFLINE_RECORD_NAME = 'playout-peerparty-offline.json'
/** The folder the Linux tarball keeps its files in. */
export const OFFLINE_TAR_DIR = 'peerparty-linux-x86_64'
export const OFFLINE_NOTICES = 'THIRD-PARTY-NOTICES.md'
/** A Play waiting for a first download asks GitHub this long at most. */
const PLAY_LOOKUP_TIMEOUT_MS = 15_000
const REFRESH_LOOKUP_TIMEOUT_MS = 60_000

const MZ = Buffer.from('MZ')
const ELF = Buffer.from([0x7f, 0x45, 0x4c, 0x46])

/** The release asset Offline Mode uses on a system, and the program PlayOut starts from it. */
export interface OfflineAsset {
  name: string
  checksum: string
  /** 'exe': the asset is the program; 'tar': a .tar.gz holding it. */
  kind: 'exe' | 'tar'
  /** The program's file name in the install folder. */
  program: string
}

export function offlineAsset(platform: NodeJS.Platform = process.platform): OfflineAsset {
  return platform === 'linux'
    ? {
        name: 'peerparty-linux-x86_64.tar.gz',
        checksum: 'peerparty-linux-x86_64.tar.gz.sha256',
        kind: 'tar',
        program: 'peerparty'
      }
    : {
        name: 'peerparty.exe',
        checksum: 'peerparty.exe.sha256',
        kind: 'exe',
        program: 'peerparty.exe'
      }
}

/** Every program file of an install (Linux: the launcher and the Windows build beside it). */
export function offlinePrograms(platform: NodeJS.Platform = process.platform): string[] {
  return platform === 'linux' ? ['peerparty', 'peerparty.exe'] : ['peerparty.exe']
}

/** What PlayOut knows about the build it installed (`playout-peerparty-offline.json`). */
export interface OfflineInstallRecord {
  tag: string
  /** The release's name ("PeerParty Nightly (111f72c)"). */
  name: string
  /** The commit in the release's name, else null. */
  commit: string | null
  /** The SHA-256 of the downloaded asset (the tarball on Linux): a new nightly build has another. */
  assetSha256: string
  /** The SHA-256 of the program PlayOut starts. */
  sha256: string
  size: number
  /** When GitHub was last asked about the build (ISO time). */
  checkedAt: string
  installedAt: string
}

/** The commit a release name carries ("PeerParty Nightly (111f72c)" -> 111f72c), else null. */
export function releaseCommit(name: string | null | undefined): string | null {
  const m = /\(([0-9a-f]{7,40})\)/i.exec(name ?? '')
  return m ? m[1]!.toLowerCase() : null
}

export async function readOfflineRecord(dir: string): Promise<OfflineInstallRecord | null> {
  try {
    const value = JSON.parse(await fs.readFile(join(dir, OFFLINE_RECORD_NAME), 'utf8')) as unknown
    if (!value || typeof value !== 'object') return null
    const r = value as Partial<OfflineInstallRecord>
    if (typeof r.assetSha256 !== 'string' || typeof r.sha256 !== 'string') return null
    return {
      tag: typeof r.tag === 'string' ? r.tag : 'nightly',
      name: typeof r.name === 'string' ? r.name : 'PeerParty Nightly',
      commit: typeof r.commit === 'string' ? r.commit : null,
      assetSha256: r.assetSha256,
      sha256: r.sha256,
      size: typeof r.size === 'number' ? r.size : 0,
      checkedAt: typeof r.checkedAt === 'string' ? r.checkedAt : '',
      installedAt: typeof r.installedAt === 'string' ? r.installedAt : ''
    }
  } catch {
    return null
  }
}

async function writeRecord(dir: string, record: OfflineInstallRecord): Promise<void> {
  const file = join(dir, OFFLINE_RECORD_NAME)
  const tmp = `${file}.${process.pid}-${randomBytes(4).toString('hex')}.tmp`
  await fs.writeFile(tmp, JSON.stringify(record, null, 2))
  try {
    await fs.rename(tmp, file)
  } catch (err) {
    await fs.rm(tmp, { force: true }).catch(() => {})
    throw err
  }
}

/** Whether every program file of the build is there. */
export async function offlineInstalled(
  dir: string,
  platform: NodeJS.Platform = process.platform
): Promise<boolean> {
  for (const file of offlinePrograms(platform)) if (!(await isFile(join(dir, file)))) return false
  return true
}

export interface OfflineReleaseDeps {
  /** `<userData>/PeerPartyOffline`. */
  dir: string
  platform?: NodeJS.Platform
  log: Logger
  /** Whether an Offline Mode PeerParty runs now: no update then. */
  busy(): boolean | Promise<boolean>
  onProgress?(progress: PeerPartyProgress): void
  fetch?: typeof fetch
  now?(): number
}

export interface OfflineEnsureOptions {
  /** 'play': a game is being started (a copy there is used as it is); 'refresh': a background check. */
  reason: 'play' | 'refresh'
  /** Ask GitHub even when the last check is younger than a day. */
  force?: boolean
  gameId?: string | null
}

interface NightlyRelease {
  tag_name?: string
  name?: string | null
  draft?: boolean
  assets?: ReleaseAsset[]
}

async function fetchNightly(http: typeof fetch, timeoutMs: number): Promise<NightlyRelease> {
  const res = await http(OFFLINE_RELEASE_URL, {
    headers: { 'User-Agent': USER_AGENT, Accept: 'application/vnd.github+json' },
    signal: AbortSignal.timeout(timeoutMs)
  })
  if (!res.ok) {
    const said = await res
      .json()
      .then((body) => String((body as { message?: unknown } | null)?.message ?? ''))
      .catch(() => '')
    const limited = res.status === 429 || (res.status === 403 && /rate limit/i.test(said))
    throw new Error(
      limited
        ? tMain('mainPeerParty.release.rateLimited', { status: res.status })
        : tMain('mainPeerParty.release.lookupFailed', { status: res.status })
    )
  }
  const body: unknown = await res.json().catch(() => null)
  if (!body || typeof body !== 'object' || !Array.isArray((body as NightlyRelease).assets))
    throw new Error(tMain('mainPeerParty.release.unreadable'))
  const release = body as NightlyRelease
  if (release.draft === true) throw new Error(tMain('mainPeerParty.offline.release.draft'))
  return release
}

/** One download or check at a time for each install folder; a later call shares the running one. */
const inFlight = new Map<string, Promise<{ exe: string; name: string | null }>>()

/**
 * Offline Mode's PeerParty program, downloaded or updated first when needed (see the module comment). Throws when there
 * is no copy and none could be downloaded and checked; a failure with a copy there keeps the copy.
 */
export async function ensureOfflinePeerParty(
  deps: OfflineReleaseDeps,
  options: OfflineEnsureOptions
): Promise<{ exe: string; name: string | null }> {
  const platform = deps.platform ?? process.platform
  const kind = offlineAsset(platform)
  const exe = join(deps.dir, kind.program)
  // Play never asks GitHub when a copy is there.
  if (options.reason === 'play' && (await offlineInstalled(deps.dir, platform)))
    return { exe, name: (await readOfflineRecord(deps.dir))?.name ?? null }
  const running = inFlight.get(deps.dir)
  if (running) return running
  const work = ensureNow(deps, options, platform)
  inFlight.set(deps.dir, work)
  try {
    return await work
  } finally {
    if (inFlight.get(deps.dir) === work) inFlight.delete(deps.dir)
  }
}

async function ensureNow(
  deps: OfflineReleaseDeps,
  options: OfflineEnsureOptions,
  platform: NodeJS.Platform
): Promise<{ exe: string; name: string | null }> {
  const { dir, log } = deps
  const http = deps.fetch ?? fetch
  const now = deps.now ?? Date.now
  const gameId = options.gameId ?? null
  const kind = offlineAsset(platform)
  const exe = join(dir, kind.program)
  await fs.mkdir(dir, { recursive: true })
  // Only one download or check runs for the folder (inFlight), so every part file there is a leftover.
  await sweepLeftovers(dir, log)
  const have = await offlineInstalled(dir, platform)
  // Programs there but no record (it could not be written): rebuilt from the files, so the build is not fetched anew.
  const stored = await readOfflineRecord(dir)
  const record = stored ?? (have ? await rebuildRecord(dir, kind, log) : null)
  const kept = (): { exe: string; name: string | null } => ({ exe, name: record?.name ?? null })
  /** A check that got as far as a download (or knew it would fail) waits a day like a good one (no refetch loop). */
  const checkedFailed = async (): Promise<void> => {
    if (!have || !record) return
    await writeRecord(dir, { ...record, checkedAt: new Date(now()).toISOString() }).catch((err) =>
      log.warn(`PeerParty Offline: check time not saved: ${(err as Error).message}`)
    )
  }
  if (have && options.reason === 'play') return kept()
  const checkedAt = record ? Date.parse(record.checkedAt) : NaN
  if (have && record && !options.force && now() - checkedAt < UPDATE_CHECK_MS && now() >= checkedAt)
    return kept()

  deps.onProgress?.({ gameId, phase: 'checking', message: 'Checking PeerParty…' })
  let release: NightlyRelease
  try {
    release = await fetchNightly(
      http,
      options.reason === 'play' ? PLAY_LOOKUP_TIMEOUT_MS : REFRESH_LOOKUP_TIMEOUT_MS
    )
  } catch (err) {
    if (have) {
      log.warn(`PeerParty Offline: check failed, using the copy there: ${(err as Error).message}`)
      return kept()
    }
    throw new Error(
      tMain('mainPeerParty.offline.release.downloadFailed', { error: (err as Error).message }),
      { cause: err }
    )
  }
  const tag = String(release.tag_name ?? 'nightly')
  const name = typeof release.name === 'string' && release.name.trim() ? release.name.trim() : tag
  const stamp = new Date(now()).toISOString()
  const named = (file: string) => (a: ReleaseAsset) =>
    typeof a?.name === 'string' && a.name.toLowerCase() === file.toLowerCase()
  const asset = release.assets?.find(named(kind.name))
  if (!asset || typeof asset.browser_download_url !== 'string') {
    if (have) {
      log.warn(`PeerParty Offline: ${name} has no ${kind.name}; keeping the copy there`)
      return kept()
    }
    throw new Error(
      tMain('mainPeerParty.offline.release.downloadFailed', {
        error: tMain('mainPeerParty.release.noExe', { tag, file: kind.name })
      })
    )
  }
  const checksumText = await fetchChecksum(http, release.assets?.find(named(kind.checksum)), log)
  const checksum = checksumText !== null ? parseChecksum(checksumText, kind.name) : null
  if (checksumText !== null && !checksum)
    log.warn(`PeerParty Offline: ${kind.checksum} names no hash for ${kind.name}`)
  const digest = digestHex(asset.digest)
  // The .sha256 file and GitHub's digest disagree (a release half re-uploaded): known before any download.
  if (checksum && digest && checksum.sha256 !== digest) {
    const problem = tMain('mainPeerParty.release.checkFailed', {
      problems: tMain('mainPeerParty.release.checksumNotGithub', { file: kind.checksum })
    })
    if (have) {
      log.warn(`PeerParty Offline: ${name}: ${problem}; keeping the copy there`)
      await checkedFailed()
      return kept()
    }
    throw new Error(tMain('mainPeerParty.offline.release.downloadFailed', { error: problem }))
  }
  const newSha = digest ?? checksum?.sha256 ?? null
  if (!newSha) {
    if (have) {
      log.warn(`PeerParty Offline: ${name} cannot be checked (no checksum); keeping the copy there`)
      return kept()
    }
    throw new Error(tMain('mainPeerParty.release.cannotCheck'))
  }
  // The same build (the nightly tag never changes; its asset's hash does): only the check time is written. The name
  // and commit stay the installed build's: the fork renames the release before it replaces its files.
  if (have && record && record.assetSha256 === newSha) {
    // A rebuilt record had no name: the release's names the build whose hash it has.
    const same = stored ? record : { ...record, name, commit: releaseCommit(name) }
    await writeRecord(dir, { ...same, checkedAt: stamp }).catch((err) =>
      log.warn(`PeerParty Offline: check time not saved: ${(err as Error).message}`)
    )
    return { exe, name: same.name }
  }
  if (have && (await deps.busy())) {
    log.info(`PeerParty Offline: a newer ${name} is out, but it runs now; the update waits`)
    return kept()
  }

  const unique = (): string => `${process.pid}-${randomBytes(6).toString('hex')}`
  const part = join(dir, `${kind.name}.${unique()}.download`)
  /** Unpacked files waiting to be moved into place: [part, final path]. */
  const staged: Array<{ part: string; dest: string; sha: string }> = []
  /** The asset's hash and the program's, once the build is in place. */
  let installed: { sha: string; program: { sha: string; size: number } }
  try {
    log.info(`PeerParty Offline: downloading ${name} (${asset.size} bytes)`)
    await downloadTo(http, asset, part, {
      gameId,
      now,
      ...(deps.onProgress ? { onProgress: deps.onProgress } : {})
    })
    deps.onProgress?.({ gameId, phase: 'verifying', message: 'Checking PeerParty…' })
    const { sha, size, head } = await hashFile(part, 2)
    const problems: string[] = []
    if (checksum && sha !== checksum.sha256)
      problems.push(tMain('mainPeerParty.release.hashNotChecksum', { file: kind.checksum }))
    if (digest && sha !== digest) problems.push(tMain('mainPeerParty.release.hashNotGithub'))
    if (asset.size && size !== asset.size)
      problems.push(tMain('mainPeerParty.release.sizeMismatch', { size, expected: asset.size }))
    if (checksum?.size !== undefined && size !== checksum.size)
      problems.push(
        tMain('mainPeerParty.release.sizeMismatchChecksum', { size, expected: checksum.size })
      )
    if (kind.kind === 'exe' && !head.equals(MZ))
      problems.push(tMain('mainPeerParty.release.notWindows'))
    if (problems.length)
      throw new Error(tMain('mainPeerParty.release.checkFailed', { problems: problems.join('; ') }))

    deps.onProgress?.({ gameId, phase: 'installing', message: 'Installing PeerParty…' })
    let program = { sha, size }
    if (kind.kind === 'exe') {
      staged.push({ part, dest: exe, sha })
    } else {
      const files = [
        { entry: `${OFFLINE_TAR_DIR}/peerparty`, file: 'peerparty', magic: ELF },
        { entry: `${OFFLINE_TAR_DIR}/peerparty.exe`, file: 'peerparty.exe', magic: MZ },
        { entry: `${OFFLINE_TAR_DIR}/${OFFLINE_NOTICES}`, file: OFFLINE_NOTICES, magic: null }
      ]
      const parts = files.map((f) => ({ ...f, part: join(dir, `${f.file}.${unique()}.part`) }))
      // Every staged part is removed below on failure, written or not.
      for (const p of parts) staged.push({ part: p.part, dest: join(dir, p.file), sha: '' })
      const written = await readTarGzEntries(part, new Map(parts.map((p) => [p.entry, p.part])), {
        optional: new Set([`${OFFLINE_TAR_DIR}/${OFFLINE_NOTICES}`])
      })
      for (const [i, p] of parts.entries()) {
        if (!written.has(p.entry)) {
          staged[i] = { ...staged[i]!, dest: '' }
          continue
        }
        const h = await hashFile(p.part, 4)
        if (p.magic && !h.head.subarray(0, p.magic.length).equals(p.magic))
          throw new Error(
            tMain('mainPeerParty.release.checkFailed', {
              problems: tMain(
                p.magic === ELF
                  ? 'mainPeerParty.release.notLinux'
                  : 'mainPeerParty.release.notWindows'
              )
            })
          )
        if (p.magic) await fs.chmod(p.part, 0o755)
        staged[i] = { ...staged[i]!, sha: h.sha }
        if (p.file === kind.program) program = { sha: h.sha, size: h.size }
      }
      await fs.rm(part, { force: true })
    }
    // A game may have started from the copy there while this downloaded: it is never replaced under it.
    if (have && (await deps.busy())) {
      log.info(`PeerParty Offline: ${name} downloaded, but PeerParty runs now; the update waits`)
      for (const s of staged) await fs.rm(s.part, { force: true }).catch(() => {})
      staged.length = 0
      await fs.rm(part, { force: true }).catch(() => {})
      return kept()
    }
    await installAll(staged.filter((s) => s.dest))
    staged.length = 0
    installed = { sha, program }
  } catch (err) {
    await fs.rm(part, { force: true }).catch(() => {})
    for (const s of staged) await fs.rm(s.part, { force: true }).catch(() => {})
    if (have) {
      log.warn(
        `PeerParty Offline: update to ${name} failed, keeping the copy there: ${(err as Error).message}`
      )
      await checkedFailed()
      return kept()
    }
    throw new Error(
      tMain('mainPeerParty.offline.release.downloadFailed', { error: (err as Error).message }),
      { cause: err }
    )
  }
  // The build is in place: a record that cannot be written is only a warning (the next check rebuilds it).
  try {
    await writeRecord(dir, {
      tag,
      name,
      commit: releaseCommit(name),
      assetSha256: installed.sha,
      sha256: installed.program.sha,
      size: installed.program.size,
      checkedAt: stamp,
      installedAt: stamp
    })
  } catch (err) {
    log.warn(
      `PeerParty Offline: ${name} installed, but its record was not saved: ${(err as Error).message}`
    )
  }
  log.info(`PeerParty Offline: ${name} installed (sha256 ${installed.sha})`)
  return { exe, name }
}

/** Part files of a download or record write that never finished (PlayOut quit or crashed meanwhile), and old copies. */
const LEFTOVER = /\.\d+-[0-9a-f]+\.(?:download|part|tmp)$|\.old$/i

async function sweepLeftovers(dir: string, log: Logger): Promise<void> {
  const names = await fs.readdir(dir).catch(() => [] as string[])
  for (const n of names) {
    if (!LEFTOVER.test(n)) continue
    // A running program's .old (Windows) cannot go yet: it is tried again next time.
    await fs
      .rm(join(dir, n), { force: true })
      .then(() => log.info(`PeerParty Offline: removed the leftover ${n}`))
      .catch(() => {})
  }
}

/**
 * A record for programs there without one (their record could not be written): the program's hash, and on Windows
 * also the asset's (the asset is the program), so the same nightly build is not downloaded again. The Linux tarball's
 * hash is not known from its unpacked files: the next check installs the build again once.
 */
async function rebuildRecord(
  dir: string,
  kind: OfflineAsset,
  log: Logger
): Promise<OfflineInstallRecord | null> {
  try {
    const { sha, size } = await hashFile(join(dir, kind.program), 2)
    log.info('PeerParty Offline: no install record; rebuilt from the program there')
    return {
      tag: 'nightly',
      name: 'PeerParty Nightly',
      commit: null,
      assetSha256: kind.kind === 'exe' ? sha : '',
      sha256: sha,
      size,
      checkedAt: '',
      installedAt: ''
    }
  } catch {
    return null
  }
}

/**
 * Moves every checked file onto its place: each old file goes to `.old` first, and when any step fails every file
 * already moved is put back, so the install is the old build or the new one, never half of each.
 */
async function installAll(
  files: Array<{ part: string; dest: string; sha: string }>
): Promise<void> {
  const done: Array<{ dest: string; old: string | null }> = []
  try {
    for (const f of files) {
      const old = `${f.dest}.old`
      await fs.rm(old, { force: true })
      const had = await fs.stat(f.dest).then(
        () => true,
        () => false
      )
      if (had) await fs.rename(f.dest, old)
      done.push({ dest: f.dest, old: had ? old : null })
      await renameIntoPlace(f.part, f.dest, f.sha)
    }
  } catch (err) {
    for (const d of done.reverse()) {
      if (d.old) {
        await fs.rm(d.dest, { force: true }).catch(() => {})
        await fs.rename(d.old, d.dest).catch(() => {})
      } else await fs.rm(d.dest, { force: true }).catch(() => {})
    }
    throw err
  }
  for (const d of done) if (d.old) await fs.rm(d.old, { force: true }).catch(() => {})
}
