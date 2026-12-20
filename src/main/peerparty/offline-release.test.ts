import { createHash } from 'crypto'
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync
} from 'fs'
import { promises as fsp } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { gzipSync } from 'zlib'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { tar, type TarEntry } from '../util/tar.fixture'
import {
  ensureOfflinePeerParty,
  offlineAsset,
  OFFLINE_RECORD_NAME,
  OFFLINE_RELEASE_URL,
  type OfflineReleaseDeps,
  readOfflineRecord,
  releaseCommit
} from './offline-release'
import { UPDATE_CHECK_MS } from './release'

const log = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }
const sha = (b: Buffer | string): string => createHash('sha256').update(b).digest('hex')

const exeBytes = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(4000, 7)])
const elfBytes = Buffer.concat([Buffer.from([0x7f, 0x45, 0x4c, 0x46]), Buffer.alloc(3000, 3)])

function tarball(entries?: TarEntry[]): Buffer {
  return gzipSync(
    tar(
      entries ?? [
        { name: 'peerparty-linux-x86_64/', type: '5' },
        { name: 'peerparty-linux-x86_64/peerparty', data: elfBytes },
        { name: 'peerparty-linux-x86_64/peerparty.exe', data: exeBytes },
        { name: 'peerparty-linux-x86_64/THIRD-PARTY-NOTICES.md', data: '# notices' }
      ]
    )
  )
}

/** A fake GitHub with the fork's nightly release (one asset for the system, its .sha256 and the notices). */
function github(options: {
  platform?: 'win32' | 'linux'
  asset?: Buffer
  name?: string
  checksum?: string | null
  digest?: string | null
  size?: number
  draft?: boolean
  status?: number
}): typeof fetch & { calls: string[] } {
  const kind = offlineAsset(options.platform ?? 'win32')
  const bytes = options.asset ?? (kind.kind === 'tar' ? tarball() : exeBytes)
  const calls: string[] = []
  const http = (async (url: string) => {
    calls.push(url)
    if (url === OFFLINE_RELEASE_URL) {
      if (options.status) return new Response('{}', { status: options.status })
      return new Response(
        JSON.stringify({
          tag_name: 'nightly',
          name: options.name ?? 'PeerParty Nightly (111f72c)',
          prerelease: true,
          draft: options.draft ?? false,
          assets: [
            {
              name: kind.name,
              browser_download_url: `https://dl/${kind.name}`,
              size: options.size ?? bytes.length,
              digest: options.digest === undefined ? `sha256:${sha(bytes)}` : options.digest
            },
            ...(options.checksum === null
              ? []
              : [
                  {
                    name: kind.checksum,
                    browser_download_url: `https://dl/${kind.checksum}`,
                    size: 96
                  }
                ]),
            { name: 'THIRD-PARTY-NOTICES.md', browser_download_url: 'https://dl/n', size: 9 }
          ]
        })
      )
    }
    if (url.endsWith('.sha256'))
      return new Response(options.checksum ?? `${sha(bytes)}  ${kind.name}\n`)
    if (url === `https://dl/${kind.name}`) return new Response(new Uint8Array(bytes))
    return new Response('', { status: 404 })
  }) as unknown as typeof fetch & { calls: string[] }
  http.calls = calls
  return http
}

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
  vi.restoreAllMocks()
})
const scratch = (): string => {
  const d = mkdtempSync(join(tmpdir(), 'playout-pp-offline-'))
  dirs.push(d)
  return join(d, 'PeerPartyOffline')
}
/** Download or unpacked part files left in the folder. */
const leftovers = (dir: string): string[] =>
  existsSync(dir) ? readdirSync(dir).filter((f) => /\.(download|part|old)$/.test(f)) : []

describe('releaseCommit', () => {
  it('reads the commit from the release name', () => {
    expect(releaseCommit('PeerParty Nightly (111f72c)')).toBe('111f72c')
    expect(releaseCommit('PeerParty Nightly')).toBeNull()
    expect(releaseCommit(null)).toBeNull()
  })
})

describe('ensureOfflinePeerParty on Windows', () => {
  it('downloads, checks (checksum file and digest) and installs the nightly build', async () => {
    const dir = scratch()
    const progress: string[] = []
    const http = github({})
    const got = await ensureOfflinePeerParty(
      {
        dir,
        platform: 'win32',
        log,
        busy: () => false,
        fetch: http,
        onProgress: (p) => progress.push(p.phase)
      },
      { reason: 'play', gameId: 'g' }
    )
    expect(got).toEqual({ exe: join(dir, 'peerparty.exe'), name: 'PeerParty Nightly (111f72c)' })
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect(progress).toEqual(['checking', 'downloading', 'verifying', 'installing'])
    const record = await readOfflineRecord(dir)
    expect(record).toMatchObject({
      tag: 'nightly',
      commit: '111f72c',
      assetSha256: sha(exeBytes),
      sha256: sha(exeBytes),
      size: exeBytes.length
    })
    expect(leftovers(dir)).toEqual([])
    // Play with a copy there never asks GitHub.
    http.calls.length = 0
    await ensureOfflinePeerParty(
      { dir, platform: 'win32', log, busy: () => false, fetch: http },
      { reason: 'play' }
    )
    expect(http.calls).toEqual([])
  })

  it.each([
    ['a GitHub digest that does not match', { digest: `sha256:${sha('other')}` }, /GitHub/],
    [
      'a checksum file that does not match',
      { checksum: `${sha('other')}  peerparty.exe\n` },
      /sha256/
    ],
    ['a size that does not match', { size: exeBytes.length + 1 }, /bytes/],
    ['no checksum at all', { checksum: null, digest: null }, /Could not check/],
    ['a file that is not a Windows program', { asset: Buffer.from('ELF?not-a-program') }, /Windows/]
  ])('refuses %s (nothing installed)', async (_what, options, message) => {
    const dir = scratch()
    await expect(
      ensureOfflinePeerParty(
        { dir, platform: 'win32', log, busy: () => false, fetch: github(options) },
        { reason: 'refresh' }
      )
    ).rejects.toThrow(message)
    expect(existsSync(join(dir, 'peerparty.exe'))).toBe(false)
    expect(leftovers(dir)).toEqual([])
  })

  it('refuses a draft and a failed lookup when nothing is there', async () => {
    await expect(
      ensureOfflinePeerParty(
        {
          dir: scratch(),
          platform: 'win32',
          log,
          busy: () => false,
          fetch: github({ draft: true })
        },
        { reason: 'refresh' }
      )
    ).rejects.toThrow(/not published/)
    await expect(
      ensureOfflinePeerParty(
        {
          dir: scratch(),
          platform: 'win32',
          log,
          busy: () => false,
          fetch: github({ status: 500 })
        },
        { reason: 'play' }
      )
    ).rejects.toThrow(/HTTP 500/)
  })

  it('checks at most daily; the same build only writes the check time, a new one replaces it', async () => {
    const dir = scratch()
    let now = Date.parse('2026-12-20T10:00:00Z')
    const deps = { dir, platform: 'win32' as const, log, busy: () => false, now: () => now }
    await ensureOfflinePeerParty({ ...deps, fetch: github({}) }, { reason: 'refresh' })
    const first = await readOfflineRecord(dir)

    // Within a day: no call at all, unless forced.
    const same = github({})
    now += UPDATE_CHECK_MS - 1
    await ensureOfflinePeerParty({ ...deps, fetch: same }, { reason: 'refresh' })
    expect(same.calls).toEqual([])
    await ensureOfflinePeerParty({ ...deps, fetch: same }, { reason: 'refresh', force: true })
    expect(same.calls).not.toContain('https://dl/peerparty.exe')
    const checked = await readOfflineRecord(dir)
    expect(checked?.checkedAt).toBe(new Date(now).toISOString())
    expect(checked?.installedAt).toBe(first?.installedAt)

    // A day later the nightly was rebuilt: another digest, so it is downloaded.
    now += UPDATE_CHECK_MS
    const newer = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(4100, 9)])
    const rebuilt = github({ asset: newer, name: 'PeerParty Nightly (2222222)' })
    const got = await ensureOfflinePeerParty({ ...deps, fetch: rebuilt }, { reason: 'refresh' })
    expect(got.name).toBe('PeerParty Nightly (2222222)')
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(newer)
    expect((await readOfflineRecord(dir))?.commit).toBe('2222222')
    expect(leftovers(dir)).toEqual([])
  })

  it('keeps the copy there while busy, when a check fails, and when a new build fails its check', async () => {
    const dir = scratch()
    let now = Date.parse('2026-12-20T10:00:00Z')
    const deps = { dir, platform: 'win32' as const, log, now: () => now }
    await ensureOfflinePeerParty(
      { ...deps, busy: () => false, fetch: github({}) },
      { reason: 'refresh' }
    )
    const newer = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(4100, 9)])
    now += UPDATE_CHECK_MS * 2
    const busyHttp = github({ asset: newer })
    await ensureOfflinePeerParty(
      { ...deps, busy: () => true, fetch: busyHttp },
      { reason: 'refresh' }
    )
    expect(busyHttp.calls).not.toContain('https://dl/peerparty.exe')
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)

    await expect(
      ensureOfflinePeerParty(
        { ...deps, busy: () => false, fetch: github({ status: 503 }) },
        { reason: 'refresh', force: true }
      )
    ).resolves.toMatchObject({ exe: join(dir, 'peerparty.exe') })
    await expect(
      ensureOfflinePeerParty(
        {
          ...deps,
          busy: () => false,
          fetch: github({ asset: newer, digest: `sha256:${sha('x')}` })
        },
        { reason: 'refresh', force: true }
      )
    ).resolves.toMatchObject({ exe: join(dir, 'peerparty.exe') })
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect(leftovers(dir)).toEqual([])
  })

  it('never replaces the build a game started from while the update downloaded', async () => {
    const dir = scratch()
    let now = Date.parse('2026-12-20T10:00:00Z')
    const deps = { dir, platform: 'win32' as const, log, now: () => now }
    await ensureOfflinePeerParty(
      { ...deps, busy: () => false, fetch: github({}) },
      { reason: 'refresh' }
    )
    const before = await readOfflineRecord(dir)
    const newer = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(4100, 9)])
    now += UPDATE_CHECK_MS * 2
    // Not busy when the check starts; a Play starts the copy there during the download.
    let busy = false
    const base = github({ asset: newer, name: 'PeerParty Nightly (2222222)' })
    const http = (async (url: string, init?: RequestInit) => {
      if (url === 'https://dl/peerparty.exe') busy = true
      return base(url, init)
    }) as unknown as typeof fetch
    const got = await ensureOfflinePeerParty(
      { ...deps, busy: () => busy, fetch: http },
      { reason: 'refresh' }
    )
    expect(got.name).toBe('PeerParty Nightly (111f72c)')
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect(await readOfflineRecord(dir)).toEqual(before)
    expect(leftovers(dir)).toEqual([])
    expect(readdirSync(dir).filter((f) => f.endsWith('.download'))).toEqual([])
    // Once the game ended, the next check installs it.
    busy = false
    await ensureOfflinePeerParty({ ...deps, busy: () => busy, fetch: base }, { reason: 'refresh' })
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(newer)
  })

  it('a build that fails its check waits a day; a checksum and digest that disagree are not downloaded', async () => {
    const dir = scratch()
    let now = Date.parse('2026-12-20T10:00:00Z')
    const deps = { dir, platform: 'win32' as const, log, busy: () => false, now: () => now }
    await ensureOfflinePeerParty({ ...deps, fetch: github({}) }, { reason: 'refresh' })
    now += UPDATE_CHECK_MS * 2
    const newer = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(4100, 9)])
    // The asset is not the size GitHub gives: downloaded once, refused, and the check time written.
    const broken = github({ asset: newer, size: newer.length + 5 })
    await ensureOfflinePeerParty({ ...deps, fetch: broken }, { reason: 'refresh' })
    expect(broken.calls.filter((u) => u === 'https://dl/peerparty.exe')).toHaveLength(1)
    expect((await readOfflineRecord(dir))?.checkedAt).toBe(new Date(now).toISOString())
    // An Offline Mode session ends an hour later: no new download.
    now += 60 * 60_000
    await ensureOfflinePeerParty({ ...deps, fetch: broken }, { reason: 'refresh' })
    expect(broken.calls.filter((u) => u === 'https://dl/peerparty.exe')).toHaveLength(1)

    // A day later the .sha256 file and GitHub's digest disagree: known without downloading.
    now += UPDATE_CHECK_MS * 2
    const halfUploaded = github({ asset: newer, checksum: `${sha('old')}  peerparty.exe\n` })
    await ensureOfflinePeerParty({ ...deps, fetch: halfUploaded }, { reason: 'refresh' })
    expect(halfUploaded.calls).not.toContain('https://dl/peerparty.exe')
    expect((await readOfflineRecord(dir))?.checkedAt).toBe(new Date(now).toISOString())
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
  })

  it("keeps the installed build's name when the release was renamed before its files were replaced", async () => {
    const dir = scratch()
    let now = Date.parse('2026-12-20T10:00:00Z')
    const deps = { dir, platform: 'win32' as const, log, busy: () => false, now: () => now }
    await ensureOfflinePeerParty({ ...deps, fetch: github({}) }, { reason: 'refresh' })
    now += UPDATE_CHECK_MS * 2
    // The new name is up, the old asset (same digest) still there.
    const renamed = github({ name: 'PeerParty Nightly (3333333)' })
    const got = await ensureOfflinePeerParty({ ...deps, fetch: renamed }, { reason: 'refresh' })
    expect(got.name).toBe('PeerParty Nightly (111f72c)')
    const record = await readOfflineRecord(dir)
    expect(record).toMatchObject({ name: 'PeerParty Nightly (111f72c)', commit: '111f72c' })
    expect(record?.checkedAt).toBe(new Date(now).toISOString())
  })

  it('an install whose record cannot be written is still used, and the record is rebuilt next time', async () => {
    const dir = scratch()
    // The record's place is taken by a folder: writing it fails.
    mkdirSync(join(dir, OFFLINE_RECORD_NAME), { recursive: true })
    const deps = { dir, platform: 'win32' as const, log, busy: () => false }
    const got = await ensureOfflinePeerParty(
      { ...deps, fetch: github({}) },
      { reason: 'play', gameId: 'g' }
    )
    expect(got.exe).toBe(join(dir, 'peerparty.exe'))
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    // The same build: not downloaded again (the record is rebuilt from the program's hash).
    rmSync(join(dir, OFFLINE_RECORD_NAME), { recursive: true, force: true })
    const again = github({})
    const second = await ensureOfflinePeerParty({ ...deps, fetch: again }, { reason: 'refresh' })
    expect(again.calls).not.toContain('https://dl/peerparty.exe')
    expect(second.name).toBe('PeerParty Nightly (111f72c)')
    expect(await readOfflineRecord(dir)).toMatchObject({
      assetSha256: sha(exeBytes),
      commit: '111f72c'
    })
  })

  it('removes part files left by a download that never finished', async () => {
    const dir = scratch()
    mkdirSync(dir, { recursive: true })
    const stale = [
      'peerparty.exe.4242-0a1b2c3d4e5f.download',
      'peerparty.1234-abcdef012345.part',
      `${OFFLINE_RECORD_NAME}.99-0011aabb.tmp`,
      'peerparty.exe.old'
    ]
    for (const f of stale) writeFileSync(join(dir, f), 'x')
    writeFileSync(join(dir, 'keep.txt'), 'mine')
    await ensureOfflinePeerParty(
      { dir, platform: 'win32', log, busy: () => false, fetch: github({}) },
      { reason: 'refresh' }
    )
    for (const f of stale) expect(existsSync(join(dir, f))).toBe(false)
    expect(existsSync(join(dir, 'keep.txt'))).toBe(true)
  })

  it('runs one download at a time: a second call shares it', async () => {
    const dir = scratch()
    const http = github({})
    const deps = { dir, platform: 'win32' as const, log, busy: () => false, fetch: http }
    const [a, b] = await Promise.all([
      ensureOfflinePeerParty(deps, { reason: 'refresh' }),
      ensureOfflinePeerParty(deps, { reason: 'play', gameId: 'g' })
    ])
    expect(a).toEqual(b)
    expect(http.calls.filter((u) => u === OFFLINE_RELEASE_URL)).toHaveLength(1)
    expect(http.calls.filter((u) => u === 'https://dl/peerparty.exe')).toHaveLength(1)
  })
})

describe('ensureOfflinePeerParty on Linux', () => {
  const deps = (dir: string, fetch: typeof globalThis.fetch): OfflineReleaseDeps => ({
    dir,
    platform: 'linux' as const,
    log,
    busy: () => false,
    fetch
  })

  it('unpacks peerparty and peerparty.exe side by side, executable, with the notices', async () => {
    const dir = scratch()
    const got = await ensureOfflinePeerParty(deps(dir, github({ platform: 'linux' })), {
      reason: 'refresh'
    })
    expect(got.exe).toBe(join(dir, 'peerparty'))
    expect(readFileSync(join(dir, 'peerparty'))).toEqual(elfBytes)
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect(readFileSync(join(dir, 'THIRD-PARTY-NOTICES.md'), 'utf8')).toBe('# notices')
    if (process.platform !== 'win32') {
      expect(statSync(join(dir, 'peerparty')).mode & 0o777).toBe(0o755)
      expect(statSync(join(dir, 'peerparty.exe')).mode & 0o777).toBe(0o755)
    }
    const record = await readOfflineRecord(dir)
    expect(record?.assetSha256).toBe(sha(tarball()))
    expect(record?.sha256).toBe(sha(elfBytes))
    expect(leftovers(dir)).toEqual([])
    expect(existsSync(join(dir, 'peerparty-linux-x86_64'))).toBe(false)
  })

  it('refuses a tarball whose program is not a Linux program, or is a link, or is missing', async () => {
    const cases: TarEntry[][] = [
      [
        { name: 'peerparty-linux-x86_64/peerparty', data: exeBytes },
        { name: 'peerparty-linux-x86_64/peerparty.exe', data: exeBytes }
      ],
      [
        { name: 'peerparty-linux-x86_64/peerparty', data: elfBytes },
        { name: 'peerparty-linux-x86_64/peerparty.exe', data: elfBytes }
      ],
      [
        { name: 'peerparty-linux-x86_64/peerparty', type: '2', linkname: '/bin/sh' },
        { name: 'peerparty-linux-x86_64/peerparty.exe', data: exeBytes }
      ],
      [{ name: 'peerparty-linux-x86_64/peerparty', data: elfBytes }]
    ]
    for (const entries of cases) {
      const dir = scratch()
      await expect(
        ensureOfflinePeerParty(deps(dir, github({ platform: 'linux', asset: tarball(entries) })), {
          reason: 'refresh'
        })
      ).rejects.toThrow()
      expect(existsSync(join(dir, 'peerparty'))).toBe(false)
      expect(leftovers(dir)).toEqual([])
    }
  })

  it('updates in place and keeps peerparty-data; a failed rename puts the old build back', async () => {
    const dir = scratch()
    let now = Date.parse('2026-12-20T10:00:00Z')
    const d = { ...deps(dir, github({ platform: 'linux' })), now: () => now }
    await ensureOfflinePeerParty(d, { reason: 'refresh' })
    mkdirSync(join(dir, 'peerparty-data'), { recursive: true })
    writeFileSync(join(dir, 'peerparty-data', 'ui.json'), '{"mine":true}')

    const newElf = Buffer.concat([elfBytes, Buffer.from('v2')])
    const newExe = Buffer.concat([exeBytes, Buffer.from('v2')])
    const v2 = tarball([
      { name: 'peerparty-linux-x86_64/peerparty', data: newElf },
      { name: 'peerparty-linux-x86_64/peerparty.exe', data: newExe }
    ])
    // The second file's rename fails: both files stay the old build.
    now += UPDATE_CHECK_MS * 2
    const realRename = fsp.rename
    const spy = vi.spyOn(fsp, 'rename').mockImplementation(async (from, to) => {
      if (String(from).includes('peerparty.exe.') && String(from).endsWith('.part'))
        throw Object.assign(new Error('disk full'), { code: 'ENOSPC' })
      return realRename(from, to)
    })
    await ensureOfflinePeerParty(
      { ...d, fetch: github({ platform: 'linux', asset: v2 }) },
      { reason: 'refresh' }
    )
    expect(readFileSync(join(dir, 'peerparty'))).toEqual(elfBytes)
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect(leftovers(dir)).toEqual([])
    spy.mockRestore()

    await ensureOfflinePeerParty(
      { ...d, fetch: github({ platform: 'linux', asset: v2 }) },
      { reason: 'refresh', force: true }
    )
    expect(readFileSync(join(dir, 'peerparty'))).toEqual(newElf)
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(newExe)
    expect(readFileSync(join(dir, 'peerparty-data', 'ui.json'), 'utf8')).toBe('{"mine":true}')
    // The notices are optional: a build without them still installs.
    expect(existsSync(join(dir, OFFLINE_RECORD_NAME))).toBe(true)
  })
})
