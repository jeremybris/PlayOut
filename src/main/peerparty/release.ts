import { createHash, randomBytes } from 'crypto'
import { createReadStream, createWriteStream, promises as fs } from 'fs'
import { join } from 'path'
import { Readable } from 'stream'
import { pipeline } from 'stream/promises'
import type { ReadableStream as WebReadableStream } from 'stream/web'
import type { PeerPartyProgress } from '../../shared/peerparty'
import type { Logger } from '../logger'
import { tMain } from '../i18n'

/**
 * PlayOut's own copy of PeerParty (MaximumFreak/PeerParty, MIT): never bundled, but downloaded from the project's
 * newest GitHub release the first time a game is started through it, and checked against the release's checksum file
 * and GitHub's own SHA-256 of the asset before it is used. The newest release is the newest one published that is not
 * a draft and not the rolling `nightly` build; 2.0's betas count (they bring Linux and up to 16 split-screen players).
 * Windows gets `peerparty.exe`, Linux `PeerParty-Linux-SteamOS.AppImage` (made executable once checked). Updates come
 * the same way, at most once a day, and only while no PeerParty runs. Only a generic User-Agent is sent; no user data
 * leaves the PC.
 */

/** The project's releases, newest first (a page is plenty: only the newest usable one is wanted). */
export const RELEASES_URL =
  'https://api.github.com/repos/MaximumFreak/PeerParty/releases?per_page=30'
export const USER_AGENT = 'PlayOut'
/** How long a release check is trusted before the next start looks again. */
export const UPDATE_CHECK_MS = 24 * 60 * 60_000
export const DOWNLOAD_TIMEOUT_MS = 30 * 60_000
/** The checksum file is a line or a few: anything larger is not one. */
const CHECKSUM_MAX_BYTES = 4096
export const EXE_NAME = 'peerparty.exe'
export const CHECKSUM_NAME = 'peerparty.exe.sha256'
/** PeerParty's Linux / SteamOS build (2.0 and later). */
export const APPIMAGE_NAME = 'PeerParty-Linux-SteamOS.AppImage'
export const RECORD_NAME = 'playout-peerparty.json'
/** Progress is sent at most this often while downloading. */
const PROGRESS_EVERY_MS = 250

/** The release asset PeerParty publishes for a system: its file, its checksum file and the header it starts with. */
export interface PeerPartyAsset {
  name: string
  checksum: string
  /** The program's first bytes: MZ for a Windows program, \x7fELF for a Linux one. */
  magic: Buffer
  /** Linux: the file must be made executable. */
  executable: boolean
}

export function peerPartyAsset(platform: NodeJS.Platform = process.platform): PeerPartyAsset {
  return platform === 'linux'
    ? {
        name: APPIMAGE_NAME,
        checksum: `${APPIMAGE_NAME}.sha256`,
        magic: Buffer.from([0x7f, 0x45, 0x4c, 0x46]),
        executable: true
      }
    : { name: EXE_NAME, checksum: CHECKSUM_NAME, magic: Buffer.from('MZ'), executable: false }
}

/** What PlayOut knows about the copy it installed (`playout-peerparty.json`). */
export interface PeerPartyInstallRecord {
  tag: string
  sha256: string
  size: number
  /** When GitHub was last asked for the latest release (ISO time). */
  checkedAt: string
  installedAt: string
}

export interface ReleaseAsset {
  name: string
  browser_download_url: string
  size: number
  /** GitHub's own hash of the asset ("sha256:<hex>"), on releases since mid-2025. */
  digest?: string | null
}

interface Release {
  tag_name?: string
  assets?: ReleaseAsset[]
  draft?: boolean
  prerelease?: boolean
  published_at?: string | null
  created_at?: string | null
}

/** A tag's version (`v2.0.0-beta.1` -> [2, 0, 0] + ['beta', '1']), or null when the tag carries none. */
function parseVersion(tag: string): { core: number[]; pre: string[] } | null {
  const m = /^v?(\d+)(?:\.(\d+))?(?:\.(\d+))?(?:-([0-9A-Za-z.-]+))?(?:\+.*)?$/.exec(tag.trim())
  if (!m) return null
  return { core: [m[1], m[2], m[3]].map((n) => Number(n ?? 0)), pre: m[4] ? m[4].split('.') : [] }
}

/**
 * Semver order of two tags: negative when `a` is older than `b`, 0 when equal, null when either has no version.
 * A beta comes before its release (2.0.0-beta.1 < 2.0.0) and after every lower version (1.5.9 < 2.0.0-beta.1).
 */
export function compareVersions(a: string, b: string): number | null {
  const va = parseVersion(a)
  const vb = parseVersion(b)
  if (!va || !vb) return null
  for (let i = 0; i < 3; i++) if (va.core[i] !== vb.core[i]) return va.core[i] - vb.core[i]
  if (!va.pre.length || !vb.pre.length) return (vb.pre.length ? 1 : 0) - (va.pre.length ? 1 : 0)
  for (let i = 0; i < Math.max(va.pre.length, vb.pre.length); i++) {
    const x = va.pre[i]
    const y = vb.pre[i]
    if (x === undefined) return -1
    if (y === undefined) return 1
    if (x === y) continue
    const nx = /^\d+$/.test(x)
    const ny = /^\d+$/.test(y)
    if (nx && ny) return Number(x) - Number(y)
    if (nx !== ny) return nx ? -1 : 1
    return x < y ? -1 : 1
  }
  return 0
}

/**
 * The release to install from GitHub's list: the highest version that is neither a draft nor the rolling nightly (a
 * tag or name with "nightly") and, when `asset` is given, that carries that file (a Windows-only 1.x patch is no
 * release for Linux). Prereleases count, so the 2.0 betas are taken, and a 1.x patch published after a 2.0 beta does
 * not win over it: the version decides, the publication date only between tags with no version or the same one.
 * Null when none qualifies.
 */
export function pickRelease(list: unknown, asset?: string): Release | null {
  if (!Array.isArray(list)) return null
  const when = (r: Release): number => {
    const t = Date.parse(r.published_at ?? r.created_at ?? '')
    return Number.isFinite(t) ? t : 0
  }
  const usable = (list as unknown[]).filter(
    (r): r is Release =>
      !!r &&
      typeof r === 'object' &&
      typeof (r as Release).tag_name === 'string' &&
      Array.isArray((r as Release).assets) &&
      (r as Release).draft !== true &&
      !/nightly/i.test((r as Release).tag_name ?? '') &&
      !/nightly/i.test(String((r as { name?: unknown }).name ?? '')) &&
      (asset === undefined ||
        ((r as Release).assets ?? []).some(
          (a) => typeof a?.name === 'string' && a.name.toLowerCase() === asset.toLowerCase()
        ))
  )
  const order = (a: Release, b: Release): number => {
    const ta = a.tag_name ?? ''
    const tb = b.tag_name ?? ''
    const va = parseVersion(ta)
    const vb = parseVersion(tb)
    // A versioned tag ranks above one with none; GitHub lists by creation, so a draft made public later is newer.
    if (va && !vb) return -1
    if (!va && vb) return 1
    const byVersion = va && vb ? (compareVersions(tb, ta) ?? 0) : 0
    return byVersion || when(b) - when(a)
  }
  return usable.sort(order)[0] ?? null
}

/**
 * The SHA-256 (lowercase hex) for `file` in a checksum file, and its size when the file gives one; null when it has
 * none for `file` or names another file. Both forms PeerParty publishes are read: sha256sum's `<hex>  peerparty.exe`
 * (or `*peerparty.exe`, or the hash alone), and `file …` / `size N` / `sha256 <hex>` lines.
 */
export function parseChecksum(
  text: string,
  file: string
): { sha256: string; size?: number } | null {
  const sameFile = (listed: string): boolean => {
    const name = listed.trim().replace(/^\*/, '')
    const base = name.split(/[\\/]/).pop() ?? name
    return base.toLowerCase() === file.toLowerCase()
  }
  const hex = (value: string): string | null => {
    const h = value.replace(/^sha256:/i, '')
    return /^[0-9a-f]{64}$/i.test(h) ? h.toLowerCase() : null
  }
  let sha: string | null = null
  let size: number | undefined
  let other = false
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim()
    if (!line || line.startsWith('#')) continue
    const at = line.search(/\s/)
    const first = at < 0 ? line : line.slice(0, at)
    const rest = at < 0 ? '' : line.slice(at).trim()
    switch (first.toLowerCase()) {
      case 'sha256':
      case 'sha256:':
        sha = hex(rest) ?? sha
        break
      case 'size': {
        const n = Number(rest)
        if (/^\d+$/.test(rest) && Number.isSafeInteger(n)) size = n
        break
      }
      case 'file':
      case 'name':
        if (!sameFile(rest)) other = true
        break
      case 'version':
      case 'peerparty-release':
        break
      default: {
        const h = hex(first)
        if (h && (rest === '' || sameFile(rest))) sha = h
      }
    }
  }
  if (other || !sha) return null
  return size !== undefined ? { sha256: sha, size } : { sha256: sha }
}

/** GitHub's "sha256:<hex>" asset digest as lowercase hex, else null. */
export function digestHex(digest: string | null | undefined): string | null {
  const m = /^sha256:([0-9a-f]{64})$/i.exec(digest ?? '')
  return m ? m[1]!.toLowerCase() : null
}

export interface ReleaseDeps {
  /** `<userData>\PeerParty`. */
  dir: string
  /** The system whose build is installed (default: this one). */
  platform?: NodeJS.Platform
  log: Logger
  /** Whether a PeerParty of ours runs now (a session, or a process with our exe's path): no update then. */
  busy(): boolean | Promise<boolean>
  onProgress?(progress: PeerPartyProgress): void
  fetch?: typeof fetch
  now?(): number
}

/**
 * Moves the checked download onto peerparty.exe. Windows refuses a rename onto a file another rename is replacing at
 * the same moment (EPERM / EBUSY / EACCES): tried again a few times, and when peerparty.exe meanwhile is a file with
 * this very hash (another download of the same release won), that one is kept and this download dropped.
 */
export async function renameIntoPlace(part: string, exe: string, sha: string): Promise<void> {
  for (let attempt = 0; ; attempt++) {
    try {
      await fs.rename(part, exe)
      return
    } catch (err) {
      const code = (err as NodeJS.ErrnoException).code
      if (code !== 'EPERM' && code !== 'EBUSY' && code !== 'EACCES') throw err
      const there = await hashFile(exe).catch(() => null)
      if (there?.sha === sha) {
        await fs.rm(part, { force: true }).catch(() => {})
        return
      }
      if (attempt >= 5) throw err
      await new Promise((r) => setTimeout(r, 100 * (attempt + 1)))
    }
  }
}

export async function readInstallRecord(dir: string): Promise<PeerPartyInstallRecord | null> {
  try {
    const value = JSON.parse(await fs.readFile(join(dir, RECORD_NAME), 'utf8')) as unknown
    if (!value || typeof value !== 'object') return null
    const r = value as Partial<PeerPartyInstallRecord>
    return typeof r.tag === 'string' && typeof r.sha256 === 'string'
      ? {
          tag: r.tag,
          sha256: r.sha256,
          size: typeof r.size === 'number' ? r.size : 0,
          checkedAt: typeof r.checkedAt === 'string' ? r.checkedAt : '',
          installedAt: typeof r.installedAt === 'string' ? r.installedAt : ''
        }
      : null
  } catch {
    return null
  }
}

async function writeRecord(dir: string, record: PeerPartyInstallRecord): Promise<void> {
  await fs.writeFile(join(dir, RECORD_NAME), JSON.stringify(record, null, 2))
}

export async function isFile(path: string): Promise<boolean> {
  return fs.stat(path).then(
    (s) => s.isFile() && s.size > 0,
    () => false
  )
}

/** The SHA-256 (lowercase hex), size and first `headBytes` bytes (default 2) of a file on disk. */
export async function hashFile(
  path: string,
  headBytes = 2
): Promise<{ sha: string; size: number; head: Buffer }> {
  const hash = createHash('sha256')
  let size = 0
  let head = Buffer.alloc(0)
  for await (const chunk of createReadStream(path) as AsyncIterable<Buffer>) {
    hash.update(chunk)
    if (head.length < headBytes)
      head = Buffer.concat([head, chunk.subarray(0, headBytes - head.length)])
    size += chunk.length
  }
  return { sha: hash.digest('hex'), size, head }
}

async function fetchLatest(http: typeof fetch, asset: string): Promise<Release> {
  const res = await http(RELEASES_URL, {
    headers: { 'User-Agent': USER_AGENT, Accept: 'application/vnd.github+json' },
    signal: AbortSignal.timeout(60_000)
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
  const list: unknown = await res.json().catch(() => null)
  const release = pickRelease(list, asset)
  if (!release) {
    // A readable list with no release carrying this system's file says so, not that GitHub's answer was unreadable.
    const any = pickRelease(list)
    if (any)
      throw new Error(
        tMain('mainPeerParty.release.noExe', { tag: String(any.tag_name ?? ''), file: asset })
      )
    throw new Error(tMain('mainPeerParty.release.unreadable'))
  }
  return release
}

/** The checksum asset's text, or null when it is missing, too large or could not be downloaded. */
export async function fetchChecksum(
  http: typeof fetch,
  asset: ReleaseAsset | undefined,
  log: Logger
): Promise<string | null> {
  if (!asset) return null
  if (asset.size > CHECKSUM_MAX_BYTES) {
    log.warn(`PeerParty: ${asset.name} is ${asset.size} bytes, not a checksum file`)
    return null
  }
  try {
    const res = await http(asset.browser_download_url, {
      headers: { 'User-Agent': USER_AGENT },
      signal: AbortSignal.timeout(60_000)
    })
    if (!res.ok) throw new Error(`HTTP ${res.status}`)
    const buf = Buffer.from(await res.arrayBuffer())
    if (buf.length > CHECKSUM_MAX_BYTES) throw new Error(`${buf.length} bytes`)
    return buf.toString('utf8')
  } catch (err) {
    log.warn(`PeerParty: ${asset.name} could not be downloaded: ${(err as Error).message}`)
    return null
  }
}

/**
 * Downloads a release asset to `part`, with 'downloading' progress at most every PROGRESS_EVERY_MS (and at the end).
 * Throws on an HTTP error or a timeout (DOWNLOAD_TIMEOUT_MS by default).
 */
export async function downloadTo(
  http: typeof fetch,
  asset: Pick<ReleaseAsset, 'browser_download_url' | 'size'>,
  part: string,
  options: {
    gameId: string | null
    onProgress?(progress: PeerPartyProgress): void
    now?(): number
    timeoutMs?: number
  }
): Promise<void> {
  const now = options.now ?? Date.now
  const res = await http(asset.browser_download_url, {
    headers: { 'User-Agent': USER_AGENT },
    signal: AbortSignal.timeout(options.timeoutMs ?? DOWNLOAD_TIMEOUT_MS)
  })
  if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`)
  const total = asset.size || Number(res.headers.get('content-length')) || 0
  let got = 0
  let sentAt = 0
  const body = Readable.fromWeb(res.body as unknown as WebReadableStream<Uint8Array>)
  body.on('data', (chunk: Buffer) => {
    got += chunk.length
    const t = now()
    if (t - sentAt >= PROGRESS_EVERY_MS || got === total) {
      sentAt = t
      options.onProgress?.({
        gameId: options.gameId,
        phase: 'downloading',
        bytesDone: got,
        bytesTotal: total,
        ...(total > 0 ? { percent: Math.min(100, Math.round((got / total) * 100)) } : {})
      })
    }
  })
  await pipeline(body, createWriteStream(part))
}

/**
 * PlayOut's peerparty.exe, downloaded or updated first when needed. With an exe already there it is used as it is
 * when the last release check is younger than UPDATE_CHECK_MS (`force` checks anyway), when GitHub cannot be reached,
 * or while a PeerParty of ours runs (an update waits for the next start). Throws when there is no exe and none could
 * be downloaded and checked.
 */
export async function ensurePeerParty(
  deps: ReleaseDeps,
  options: { force?: boolean; gameId?: string | null } = {}
): Promise<{ exe: string; tag: string }> {
  const { dir, log } = deps
  const http = deps.fetch ?? fetch
  const now = deps.now ?? Date.now
  const gameId = options.gameId ?? null
  const kind = peerPartyAsset(deps.platform)
  const exe = join(dir, kind.name)
  await fs.mkdir(dir, { recursive: true })
  const record = await readInstallRecord(dir)
  const have = await isFile(exe)
  const checkedAt = record ? Date.parse(record.checkedAt) : NaN
  if (have && record && !options.force && now() - checkedAt < UPDATE_CHECK_MS && now() >= checkedAt)
    return { exe, tag: record.tag }

  deps.onProgress?.({ gameId, phase: 'checking', message: 'Checking PeerParty…' })
  let release: Release
  try {
    release = await fetchLatest(http, kind.name)
  } catch (err) {
    if (have) {
      log.warn(`PeerParty: release check failed, using the copy there: ${(err as Error).message}`)
      return { exe, tag: record?.tag ?? 'unknown' }
    }
    throw new Error(
      tMain('mainPeerParty.release.downloadFailed', { error: (err as Error).message }),
      {
        cause: err
      }
    )
  }
  const tag = String(release.tag_name ?? '')
  const stamp = new Date(now()).toISOString()
  // The same release, or one older than the copy there (a newer one was pulled): keep the copy, never go down.
  if (have && record && (record.tag === tag || (compareVersions(tag, record.tag) ?? 0) < 0)) {
    if (record.tag !== tag)
      log.info(
        `PeerParty: the newest release is ${tag}, older than ${record.tag}; keeping ${record.tag}`
      )
    await writeRecord(dir, { ...record, checkedAt: stamp })
    return { exe, tag: record.tag }
  }
  if (have && (await deps.busy())) {
    log.info(
      `PeerParty: ${tag} is out, but PeerParty runs now; the update waits for the next start`
    )
    return { exe, tag: record?.tag ?? 'unknown' }
  }

  const named = (file: string) => (a: ReleaseAsset) => a.name.toLowerCase() === file.toLowerCase()
  const asset = release.assets?.find(named(kind.name))
  if (!asset) {
    if (have) return { exe, tag: record?.tag ?? 'unknown' }
    throw new Error(tMain('mainPeerParty.release.noExe', { tag, file: kind.name }))
  }
  const checksumText = await fetchChecksum(http, release.assets?.find(named(kind.checksum)), log)
  const checksum = checksumText !== null ? parseChecksum(checksumText, kind.name) : null
  if (checksumText !== null && !checksum)
    log.warn(`PeerParty: ${kind.checksum} names no hash for ${kind.name}`)
  const digest = digestHex(asset.digest)
  if (!checksum && !digest) {
    if (have) {
      log.warn(`PeerParty: ${tag} cannot be checked (no checksum); keeping the copy there`)
      return { exe, tag: record?.tag ?? 'unknown' }
    }
    throw new Error(tMain('mainPeerParty.release.cannotCheck'))
  }
  if (!checksum) log.info(`PeerParty: ${tag} has no checksum file; checking GitHub's digest alone`)

  // A name of its own for each download, so no other download can write into the file being checked.
  const part = join(dir, `${kind.name}.${process.pid}-${randomBytes(6).toString('hex')}.download`)
  const old = join(dir, `${kind.name}.old`)
  try {
    log.info(`PeerParty: downloading ${tag} (${asset.size} bytes)`)
    await downloadTo(http, asset, part, {
      gameId,
      now,
      ...(deps.onProgress ? { onProgress: deps.onProgress } : {})
    })

    deps.onProgress?.({ gameId, phase: 'verifying', message: 'Checking PeerParty…' })
    // The finished file itself is checked, not the bytes as they arrived, so the file installed is the file checked.
    const { sha, size, head } = await hashFile(part, kind.magic.length)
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
    if (!head.equals(kind.magic))
      problems.push(
        tMain(
          kind.executable ? 'mainPeerParty.release.notLinux' : 'mainPeerParty.release.notWindows'
        )
      )
    if (problems.length)
      throw new Error(tMain('mainPeerParty.release.checkFailed', { problems: problems.join('; ') }))

    deps.onProgress?.({ gameId, phase: 'installing', message: 'Installing PeerParty…' })
    // The AppImage runs itself (it carries its own Proton / Wine handling): it only needs to be executable.
    if (kind.executable) await fs.chmod(part, 0o755)
    await fs.rm(old, { force: true })
    if (have) await fs.rename(exe, old)
    try {
      await renameIntoPlace(part, exe, sha)
    } catch (err) {
      if (have) await fs.rename(old, exe).catch(() => {})
      throw err
    }
    await fs.rm(old, { force: true }).catch(() => {})
    await writeRecord(dir, { tag, sha256: sha, size, checkedAt: stamp, installedAt: stamp })
    log.info(`PeerParty: ${tag} installed (sha256 ${sha})`)
    return { exe, tag }
  } catch (err) {
    await fs.rm(part, { force: true }).catch(() => {})
    if (have) {
      log.warn(
        `PeerParty: update to ${tag} failed, keeping the copy there: ${(err as Error).message}`
      )
      return { exe, tag: record?.tag ?? 'unknown' }
    }
    throw err
  }
}
