import { createHash } from 'crypto'
import {
  existsSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync
} from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  digestHex,
  ensurePeerParty,
  hashFile,
  parseChecksum,
  readInstallRecord,
  APPIMAGE_NAME,
  peerPartyAsset,
  pickRelease,
  compareVersions,
  RELEASES_URL,
  UPDATE_CHECK_MS
} from './release'

const log = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }
const sha = (b: Buffer | string): string => createHash('sha256').update(b).digest('hex')

describe('parseChecksum', () => {
  const x = sha('exe')
  it('reads both checksum forms', () => {
    expect(parseChecksum(`${x}  peerparty.exe\n`, 'peerparty.exe')).toEqual({ sha256: x })
    expect(parseChecksum(`${x.toUpperCase()}  *dist/PeerParty.exe\r\n`, 'peerparty.exe')).toEqual({
      sha256: x
    })
    expect(parseChecksum(`${x}\n`, 'peerparty.exe')).toEqual({ sha256: x })
    expect(parseChecksum(`${sha('n')}  NOTES.md\n${x}  peerparty.exe\n`, 'peerparty.exe')).toEqual({
      sha256: x
    })
    expect(
      parseChecksum(
        `peerparty-release 1\nversion 0.2.0\nfile peerparty.exe\nsize 1234\nsha256 ${x}\n`,
        'peerparty.exe'
      )
    ).toEqual({ sha256: x, size: 1234 })
  })

  it('refuses checksums for other files or none', () => {
    expect(parseChecksum(`${x}  other.exe\n`, 'peerparty.exe')).toBeNull()
    expect(parseChecksum(`file other.exe\nsha256 ${x}\n`, 'peerparty.exe')).toBeNull()
    expect(parseChecksum('sha256 1234\n', 'peerparty.exe')).toBeNull()
    expect(parseChecksum('<html>Not Found</html>', 'peerparty.exe')).toBeNull()
    expect(parseChecksum('', 'peerparty.exe')).toBeNull()
  })

  it("reads GitHub's digest", () => {
    expect(digestHex(`sha256:${x.toUpperCase()}`)).toBe(x)
    expect(digestHex('md5:abc')).toBeNull()
    expect(digestHex(null)).toBeNull()
  })
})

describe('ensurePeerParty', () => {
  const dirs: string[] = []
  afterEach(() => {
    for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
  })
  const scratch = (): string => {
    const d = mkdtempSync(join(tmpdir(), 'playout-pp-release-'))
    dirs.push(d)
    return join(d, 'PeerParty')
  }
  const exeBytes = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(5000, 7)])
  /** Download files left in the folder. */
  const leftovers = (dir: string): string[] =>
    existsSync(dir) ? readdirSync(dir).filter((f) => f.endsWith('.download')) : []

  it('hashes the file on disk', async () => {
    const dir = scratch()
    rmSync(dir, { recursive: true, force: true })
    const file = `${dir}.bin`
    writeFileSync(file, exeBytes)
    expect(await hashFile(file)).toEqual({
      sha: sha(exeBytes),
      size: exeBytes.length,
      head: Buffer.from('MZ')
    })
  })

  it('gives each download its own file, so two at once both install checked bytes', async () => {
    const dir = scratch()
    const deps = { dir, platform: 'win32' as const, log, busy: () => false, fetch: github({}) }
    const [a, b] = await Promise.all([ensurePeerParty(deps), ensurePeerParty(deps)])
    expect(a.tag).toBe('v0.5.1')
    expect(b.tag).toBe('v0.5.1')
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect(leftovers(dir)).toEqual([])
  })

  function github(options: {
    tag?: string
    exe?: Buffer
    checksum?: string | null
    digest?: string | null
    size?: number
  }): typeof fetch & { calls: string[] } {
    const exe = options.exe ?? exeBytes
    const calls: string[] = []
    const assets = [
      {
        name: 'peerparty.exe',
        browser_download_url: 'https://dl/peerparty.exe',
        size: options.size ?? exe.length,
        digest: options.digest === undefined ? `sha256:${sha(exe)}` : options.digest
      },
      ...(options.checksum === null
        ? []
        : [
            {
              name: 'peerparty.exe.sha256',
              browser_download_url: 'https://dl/peerparty.exe.sha256',
              size: 80
            }
          ])
    ]
    const http = (async (url: string) => {
      calls.push(url)
      if (url === RELEASES_URL)
        return new Response(
          JSON.stringify([
            // The rolling nightly is listed first and never taken.
            { tag_name: 'nightly', prerelease: true, published_at: '2026-12-19T00:00:00Z', assets },
            { tag_name: options.tag ?? 'v0.5.1', published_at: '2026-12-01T00:00:00Z', assets }
          ])
        )
      if (url.endsWith('.sha256'))
        return new Response(options.checksum ?? `${sha(exe)}  peerparty.exe\n`)
      if (url.endsWith('peerparty.exe')) return new Response(new Uint8Array(exe))
      return new Response('', { status: 404 })
    }) as unknown as typeof fetch & { calls: string[] }
    http.calls = calls
    return http
  }

  it('downloads, checks and installs the latest release, then trusts it for a day', async () => {
    const dir = scratch()
    const progress: string[] = []
    let now = Date.parse('2026-11-24T10:00:00Z')
    const http = github({})
    const deps = {
      dir,
      platform: 'win32' as const,
      log,
      busy: () => false,
      fetch: http,
      now: () => now,
      onProgress: (p: { phase: string }) => progress.push(p.phase)
    }
    expect(await ensurePeerParty(deps, { gameId: 'g' })).toEqual({
      exe: join(dir, 'peerparty.exe'),
      tag: 'v0.5.1'
    })
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect(leftovers(dir)).toEqual([])
    expect(progress).toEqual(['checking', 'downloading', 'verifying', 'installing'])
    expect((await readInstallRecord(dir))?.sha256).toBe(sha(exeBytes))
    http.calls.length = 0
    now += UPDATE_CHECK_MS - 1
    await ensurePeerParty(deps)
    expect(http.calls).toEqual([])
    now += 2
    await ensurePeerParty(deps)
    expect(http.calls).toEqual([RELEASES_URL])
  })

  it('refuses a download whose hash or size does not match, or that is not a program', async () => {
    const dir = scratch()
    const bad = (o: Parameters<typeof github>[0]): ReturnType<typeof ensurePeerParty> =>
      ensurePeerParty({ dir, platform: 'win32' as const, log, busy: () => false, fetch: github(o) })
    await expect(bad({ checksum: `${sha('other')}  peerparty.exe` })).rejects.toThrow(
      /failed its check/
    )
    await expect(bad({ digest: `sha256:${sha('other')}` })).rejects.toThrow(/GitHub/)
    await expect(bad({ size: 10 })).rejects.toThrow(/bytes/)
    const notExe = Buffer.from('not a program')
    await expect(bad({ exe: notExe })).rejects.toThrow(/Windows program/)
    expect(existsSync(join(dir, 'peerparty.exe'))).toBe(false)
    expect(leftovers(dir)).toEqual([])
  })

  it('accepts the digest alone, and refuses when nothing can check the download', async () => {
    const dir = scratch()
    await expect(
      ensurePeerParty({
        dir,
        platform: 'win32',
        log,
        busy: () => false,
        fetch: github({ checksum: null, digest: null })
      })
    ).rejects.toThrow('Could not check the PeerParty download')
    expect(
      (
        await ensurePeerParty({
          dir,
          platform: 'win32' as const,
          log,
          busy: () => false,
          fetch: github({ checksum: null })
        })
      ).tag
    ).toBe('v0.5.1')
  })

  it('updates only while no PeerParty runs, and keeps the old copy offline or on a bad update', async () => {
    const dir = scratch()
    await ensurePeerParty({
      dir,
      platform: 'win32' as const,
      log,
      busy: () => false,
      fetch: github({})
    })
    const newer = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(100, 9)])
    const busyRun = await ensurePeerParty(
      {
        dir,
        platform: 'win32' as const,
        log,
        busy: () => true,
        fetch: github({ tag: 'v0.6.0', exe: newer })
      },
      { force: true }
    )
    expect(busyRun.tag).toBe('v0.5.1')
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    const offline = (async () => {
      throw new Error('offline')
    }) as unknown as typeof fetch
    expect(
      (
        await ensurePeerParty(
          { dir, platform: 'win32' as const, log, busy: () => false, fetch: offline },
          { force: true }
        )
      ).tag
    ).toBe('v0.5.1')
    const badUpdate = await ensurePeerParty(
      {
        dir,
        platform: 'win32',
        log,
        busy: () => false,
        fetch: github({ tag: 'v0.6.0', exe: newer, checksum: `${sha('x')}  peerparty.exe` })
      },
      { force: true }
    )
    expect(badUpdate.tag).toBe('v0.5.1')
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    const good = await ensurePeerParty(
      {
        dir,
        platform: 'win32' as const,
        log,
        busy: () => false,
        fetch: github({ tag: 'v0.6.0', exe: newer })
      },
      { force: true }
    )
    expect(good.tag).toBe('v0.6.0')
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(newer)
    expect(existsSync(join(dir, 'peerparty.exe.old'))).toBe(false)
  })

  it('never replaces an installed 2.0 beta with an older 1.x release', async () => {
    const dir = scratch()
    const deps = { dir, platform: 'win32' as const, log, busy: () => false }
    await ensurePeerParty({ ...deps, fetch: github({ tag: 'v2.0.0-beta.1' }) })
    const later = github({
      tag: 'v1.5.5',
      exe: Buffer.concat([Buffer.from('MZ'), Buffer.alloc(99, 1)])
    })
    expect(await ensurePeerParty({ ...deps, fetch: later }, { force: true })).toEqual({
      exe: join(dir, 'peerparty.exe'),
      tag: 'v2.0.0-beta.1'
    })
    expect(later.calls).toEqual([RELEASES_URL])
    expect(readFileSync(join(dir, 'peerparty.exe'))).toEqual(exeBytes)
    expect((await readInstallRecord(dir))?.tag).toBe('v2.0.0-beta.1')
  })

  it('fails without a copy when GitHub cannot be reached', async () => {
    const dir = scratch()
    const offline = (async () =>
      new Response('{"message":"API rate limit exceeded"}', {
        status: 403
      })) as unknown as typeof fetch
    await expect(
      ensurePeerParty({ dir, platform: 'win32' as const, log, busy: () => false, fetch: offline })
    ).rejects.toThrow(/limiting requests/)
  })
})

describe('pickRelease', () => {
  const rel = (
    tag: string,
    published: string,
    extra: Record<string, unknown> = {}
  ): Record<string, unknown> => ({
    tag_name: tag,
    published_at: published,
    assets: [],
    ...extra
  })

  it('takes the newest release that is neither a draft nor the nightly, betas included', () => {
    const list = [
      rel('nightly', '2026-12-19T00:00:00Z', { prerelease: true }),
      rel('v2.1.0-beta.1', '2026-12-18T00:00:00Z', { draft: true }),
      rel('v2.0.0-beta.1', '2026-12-15T00:00:00Z'),
      rel('v1.5.4', '2026-12-03T00:00:00Z')
    ]
    expect(pickRelease(list)?.tag_name).toBe('v2.0.0-beta.1')
    expect(
      pickRelease([rel('v2.0.0-beta.2', '2026-12-20T00:00:00Z', { prerelease: true }), ...list])
        ?.tag_name
    ).toBe('v2.0.0-beta.2')
  })

  it('goes by publication, skips a release named nightly, and gives null for nothing usable', () => {
    expect(
      pickRelease([
        rel('v1.5.4', '2026-12-03T00:00:00Z'),
        rel('v2.0.0-beta.1', '2026-12-15T00:00:00Z'),
        rel('build-77', '2026-12-19T00:00:00Z', { name: 'Nightly build' })
      ])?.tag_name
    ).toBe('v2.0.0-beta.1')
    expect(pickRelease([rel('nightly', '2026-12-19T00:00:00Z')])).toBeNull()
    expect(pickRelease({ tag_name: 'v1.0.0', assets: [] })).toBeNull()
    expect(pickRelease(null)).toBeNull()
  })

  it('goes by version, so a 1.x patch published after the 2.0 beta does not replace it', () => {
    const list = [
      rel('v1.5.5', '2026-12-20T00:00:00Z', { assets: [{ name: 'peerparty.exe' }] }),
      rel('v2.0.0-beta.1', '2026-12-15T00:00:00Z', {
        prerelease: true,
        assets: [{ name: 'peerparty.exe' }, { name: 'PeerParty-Linux-SteamOS.AppImage' }]
      }),
      rel('v1.5.4', '2026-12-03T00:00:00Z', { assets: [{ name: 'peerparty.exe' }] })
    ]
    expect(pickRelease(list)?.tag_name).toBe('v2.0.0-beta.1')
    expect(pickRelease(list, 'peerparty.exe')?.tag_name).toBe('v2.0.0-beta.1')
    expect(pickRelease(list, 'PeerParty-Linux-SteamOS.AppImage')?.tag_name).toBe('v2.0.0-beta.1')
    // The 2.0 release itself outranks its betas.
    expect(pickRelease([rel('v2.0.0', '2026-12-01T00:00:00Z'), ...list])?.tag_name).toBe('v2.0.0')
  })

  it("skips releases without this system's file", () => {
    const list = [
      rel('v2.1.0', '2026-12-20T00:00:00Z', { assets: [{ name: 'peerparty.exe' }] }),
      rel('v2.0.0-beta.1', '2026-12-15T00:00:00Z', {
        assets: [{ name: 'PeerParty-Linux-SteamOS.AppImage' }]
      })
    ]
    expect(pickRelease(list, 'PeerParty-Linux-SteamOS.AppImage')?.tag_name).toBe('v2.0.0-beta.1')
    expect(pickRelease(list, 'peerparty.exe')?.tag_name).toBe('v2.1.0')
    expect(pickRelease(list, 'other.bin')).toBeNull()
  })
})

describe('compareVersions', () => {
  it('orders tags by semver, betas before their release', () => {
    expect(compareVersions('v1.5.5', 'v2.0.0-beta.1')).toBeLessThan(0)
    expect(compareVersions('v2.0.0-beta.1', 'v2.0.0-beta.2')).toBeLessThan(0)
    expect(compareVersions('v2.0.0-beta.10', 'v2.0.0-beta.2')).toBeGreaterThan(0)
    expect(compareVersions('v2.0.0-beta.1', 'v2.0.0')).toBeLessThan(0)
    expect(compareVersions('v2.0.0-alpha', 'v2.0.0-beta')).toBeLessThan(0)
    expect(compareVersions('2.0.0', 'v2.0.0')).toBe(0)
    expect(compareVersions('nightly', 'v2.0.0')).toBeNull()
  })
})

describe('ensurePeerParty on Linux', () => {
  const dirs: string[] = []
  afterEach(() => {
    for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
  })
  const elf = Buffer.concat([Buffer.from([0x7f, 0x45, 0x4c, 0x46]), Buffer.alloc(3000, 3)])
  const appImageRelease = (
    body: Buffer,
    checksum = `${sha(body)}  ${APPIMAGE_NAME}\n`,
    newer: Record<string, unknown>[] = []
  ): typeof fetch =>
    (async (url: string) => {
      if (url === RELEASES_URL)
        return new Response(
          JSON.stringify([
            ...newer,
            {
              tag_name: 'v2.0.0-beta.1',
              assets: [
                {
                  name: 'peerparty.exe',
                  browser_download_url: 'https://dl/peerparty.exe',
                  size: 9
                },
                {
                  name: APPIMAGE_NAME,
                  browser_download_url: `https://dl/${APPIMAGE_NAME}`,
                  size: body.length,
                  digest: `sha256:${sha(body)}`
                },
                {
                  name: `${APPIMAGE_NAME}.sha256`,
                  browser_download_url: `https://dl/${APPIMAGE_NAME}.sha256`,
                  size: 120
                }
              ]
            }
          ])
        )
      if (url.endsWith('.sha256')) return new Response(checksum)
      if (url.endsWith(APPIMAGE_NAME)) return new Response(new Uint8Array(body))
      return new Response('', { status: 404 })
    }) as unknown as typeof fetch

  it('installs the checked AppImage and makes it executable', async () => {
    const d = mkdtempSync(join(tmpdir(), 'playout-pp-linux-'))
    dirs.push(d)
    const dir = join(d, 'PeerParty')
    const got = await ensurePeerParty({
      dir,
      platform: 'linux',
      log,
      busy: () => false,
      fetch: appImageRelease(elf)
    })
    expect(got).toEqual({ exe: join(dir, APPIMAGE_NAME), tag: 'v2.0.0-beta.1' })
    expect(readFileSync(join(dir, APPIMAGE_NAME))).toEqual(elf)
    expect(existsSync(join(dir, 'peerparty.exe'))).toBe(false)
    if (process.platform !== 'win32')
      expect(statSync(join(dir, APPIMAGE_NAME)).mode & 0o111).not.toBe(0)
  })

  it('installs the 2.0 beta AppImage when a Windows-only 1.x patch was published after it', async () => {
    const d = mkdtempSync(join(tmpdir(), 'playout-pp-linux-'))
    dirs.push(d)
    const dir = join(d, 'PeerParty')
    const patch = {
      tag_name: 'v1.5.5',
      published_at: '2026-12-20T00:00:00Z',
      assets: [{ name: 'peerparty.exe', browser_download_url: 'https://dl/peerparty.exe', size: 9 }]
    }
    const got = await ensurePeerParty({
      dir,
      platform: 'linux',
      log,
      busy: () => false,
      fetch: appImageRelease(elf, undefined, [patch])
    })
    expect(got.tag).toBe('v2.0.0-beta.1')
    expect(readFileSync(join(dir, APPIMAGE_NAME))).toEqual(elf)
  })

  it('refuses an AppImage that is not a Linux program or fails its checksum', async () => {
    const d = mkdtempSync(join(tmpdir(), 'playout-pp-linux-'))
    dirs.push(d)
    const dir = join(d, 'PeerParty')
    const exe = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(3000, 3)])
    const deps = { dir, platform: 'linux' as const, log, busy: () => false }
    await expect(ensurePeerParty({ ...deps, fetch: appImageRelease(exe) })).rejects.toThrow(
      /Linux program/
    )
    await expect(
      ensurePeerParty({
        ...deps,
        fetch: appImageRelease(elf, `${sha('other')}  ${APPIMAGE_NAME}`)
      })
    ).rejects.toThrow(/failed its check/)
    expect(peerPartyAsset('linux').name).toBe(APPIMAGE_NAME)
    expect(peerPartyAsset('win32').name).toBe('peerparty.exe')
  })
})
