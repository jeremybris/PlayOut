// A recompilation whose release ships an Electron app (King Kong Recompiled: launcher\easter-egg\resources\app.asar).
// Run in Node (npm run test:unit) and, for what matters, under Electron's asar-patched fs (npm run test:electron):
// there the install used to fail to unpack the archive, and then hang for hours removing the staging folder.
import { createHash } from 'node:crypto'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { InstalledRecomp, RecompEntry, RecompProgress } from '../../shared/recomp'
import { notAnAsar, tinyAsar } from '../util/asar.fixture'
import { promises as real, withTimeout } from '../util/real-fs'
import { extractZip } from '../util/zip'
import {
  dirSize,
  findExe,
  installRecomp,
  listFiles,
  safeRecompFolder,
  uninstallRecomp,
  writeZip,
  type InstallDeps
} from './install'
import type { GhRelease } from './releases'

const log = { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} }
const ASAR = 'launcher/easter-egg/resources/app.asar'

let tmp: string
let root: string
let cacheDir: string
let served: Map<string, Buffer>
let progress: RecompProgress[]

beforeEach(async () => {
  tmp = await real.mkdtemp(join(tmpdir(), 'recomp-asar-'))
  root = join(tmp, 'Recompilations')
  cacheDir = join(tmp, 'cache')
  served = new Map()
  progress = []
})
afterEach(async () => {
  vi.restoreAllMocks()
  // Bounded: if the code under test left an archive open, the test fails instead of hanging here.
  await withTimeout(
    real.rm(tmp, { recursive: true, force: true }),
    20_000,
    () => new Error(`${tmp} could not be removed: something kept a file open`)
  )
})

const entry: RecompEntry = {
  id: 'github:tekrantgaming/king-kong-recompiled',
  name: 'King Kong Recompiled',
  game: "Peter Jackson's King Kong",
  systemId: 'xbox360',
  console: 'Xbox 360',
  host: 'github',
  repo: 'TekRantGaming/king-kong-recompiled',
  repoUrl: 'https://github.com/TekRantGaming/king-kong-recompiled',
  author: 'TekRantGaming',
  blurb: '',
  description: '',
  features: [],
  tags: [],
  latestTag: null,
  released: null,
  downloadBytes: null,
  stars: null,
  downloads: null,
  license: null,
  completeness: null,
  recommended: false,
  assetPattern: null,
  exe: null,
  installer: false,
  scannedSha256: null,
  needs: [],
  setupNotes: [],
  savePaths: [],
  iconUrl: null,
  coverUrl: null,
  heroUrl: null,
  archived: false,
  sources: ['decomp-buddy']
}

/** The release's layout: the game, an Electron easter egg with its app.asar, a nested zip, assets. */
async function kingKongFiles(asar: Buffer, version: string): Promise<Record<string, Buffer>> {
  const nested = join(tmp, `nested-${version}`)
  await real.mkdir(nested, { recursive: true })
  await real.writeFile(join(nested, 'extra.txt'), `extra ${version}`)
  const nestedZip = join(tmp, `update-extra-files-${version}.zip`)
  await writeZip(nestedZip, [{ name: 'extra.txt', path: join(nested, 'extra.txt') }])
  return {
    'KingKong/king_kong.exe': Buffer.from(`game ${version}`),
    'KingKong/launcher/easter-egg/LegallyDistinctGorilla.exe': Buffer.from('electron app'),
    'KingKong/launcher/easter-egg/ffmpeg.dll': Buffer.from('ffmpeg'),
    'KingKong/launcher/easter-egg/locales/en-US.pak': Buffer.from('pak'),
    [`KingKong/${ASAR}`]: asar,
    'KingKong/update-extra-files.zip': await real.readFile(nestedZip),
    'KingKong/glyphs/a.png': Buffer.from('png'),
    'KingKong/mods-builtin/cel-shading/mod.toml': Buffer.from('name = "cel"')
  }
}

const sha = (b: Buffer): string => createHash('sha256').update(b).digest('hex')

async function zipOf(name: string, files: Record<string, Buffer>): Promise<string> {
  const src = join(tmp, `src-${name}`)
  const entries: { name: string; path: string }[] = []
  for (const [rel, data] of Object.entries(files)) {
    const path = join(src, ...rel.split('/'))
    await real.mkdir(dirname(path), { recursive: true })
    await real.writeFile(path, data)
    entries.push({ name: rel, path })
  }
  const zip = join(tmp, name)
  await writeZip(zip, entries)
  return zip
}

async function releaseOf(tag: string, files: Record<string, Buffer>): Promise<GhRelease> {
  const name = `KingKong-${tag}-windows-x64.zip`
  const data = await real.readFile(await zipOf(`${tag}.zip`, files))
  const url = `https://github.com/TekRantGaming/king-kong-recompiled/releases/download/${tag}/${name}`
  served.set(url, data)
  return {
    tag_name: tag,
    name: tag,
    published_at: null,
    prerelease: false,
    draft: false,
    body: null,
    html_url: '',
    assets: [{ name, size: data.length, browser_download_url: url, digest: `sha256:${sha(data)}` }]
  }
}

function deps(over: Partial<InstallDeps> = {}): InstallDeps {
  return {
    root,
    cacheDir,
    http: {
      log,
      retryDelayMs: 0,
      fetch: (async (url: string) => {
        const data = served.get(url)
        if (!data) return new Response('missing', { status: 404 })
        return new Response(new Uint8Array(data), {
          status: 200,
          headers: { 'content-length': String(data.length) }
        })
      }) as unknown as typeof fetch
    },
    sevenZip: () => Promise.reject(new Error('7-Zip is not available in tests')),
    run: () => Promise.reject(new Error('nothing is run in tests')),
    log,
    onProgress: (p) => progress.push(p),
    freeSpace: async () => 1e12,
    ...over
  }
}

const exists = (path: string): Promise<boolean> =>
  real.lstat(path).then(
    () => true,
    () => false
  )

/** A failed attempt's leftover (what the user's PC had): a staging folder holding only the app.asar. */
async function leftoverStaging(dir: string): Promise<void> {
  const file = join(`${dir}.staging`, ...ASAR.split('/'))
  await real.mkdir(dirname(file), { recursive: true })
  await real.writeFile(file, tinyAsar())
}

describe.each([
  ['a valid Electron archive', tinyAsar],
  ['a file named app.asar that is not an archive', notAnAsar]
] as const)('a release holding %s', (_label, makeAsar) => {
  const asar = makeAsar()

  it('extracts the app.asar as a file', async () => {
    const zip = await zipOf('x.zip', { [`Game/${ASAR}`]: asar, 'Game/game.exe': Buffer.from('x') })
    const dest = join(tmp, 'out')
    await extractZip(zip, dest)
    const st = await real.lstat(join(dest, 'Game', ...ASAR.split('/')))
    expect(st.isFile()).toBe(true)
    expect(st.size).toBe(asar.length)
  })

  it('walks, sizes and finds the game program in a tree holding it', async () => {
    const files = await kingKongFiles(asar, 'v1')
    const dir = join(tmp, 'tree')
    for (const [rel, data] of Object.entries(files)) {
      const path = join(dir, ...rel.replace(/^KingKong\//, '').split('/'))
      await real.mkdir(dirname(path), { recursive: true })
      await real.writeFile(path, data)
    }
    const listed = await listFiles(dir)
    const asarInfo = listed.find((f) => f.key === ASAR)
    expect(asarInfo?.size).toBe(asar.length)
    expect(await dirSize(dir)).toBe(Object.values(files).reduce((n, b) => n + b.length, 0))
    expect(await findExe(dir, null, entry)).toBe('king_kong.exe')
  })

  it('installs, cleaning a failed attempt’s staging leftover; updates; uninstalls', async () => {
    const dir = join(root, safeRecompFolder(entry))
    await leftoverStaging(dir)
    const v1 = await kingKongFiles(asar, 'v2.1.3')
    const rec: InstalledRecomp = await installRecomp(
      entry,
      await releaseOf('v2.1.3', v1),
      null,
      deps()
    )
    expect(rec.dir).toBe(dir)
    expect(rec.exe).toBe('king_kong.exe')
    expect(rec.releaseFiles).toContain(ASAR)
    expect(rec.releaseFiles).toContain('update-extra-files.zip')
    const st = await real.lstat(join(dir, ...ASAR.split('/')))
    expect(st.isFile()).toBe(true)
    expect(st.size).toBe(asar.length)
    expect(rec.diskBytes).toBe(Object.values(v1).reduce((n, b) => n + b.length, 0))
    expect(await exists(`${dir}.staging`)).toBe(false)
    expect(progress.at(-1)?.phase).toBe('done')
    // Nothing kept the archive open: its folders can still be renamed.
    await real.rename(join(dir, 'launcher'), join(dir, 'launcher-moved'))
    await real.rename(join(dir, 'launcher-moved'), join(dir, 'launcher'))

    // An update lays the new release over it (the app.asar replaced, in place).
    const bigger = Buffer.concat([asar, Buffer.from('v2')])
    const v2 = await kingKongFiles(bigger, 'v2.2.0')
    const rec2 = await installRecomp(entry, await releaseOf('v2.2.0', v2), rec, deps())
    expect((await real.lstat(join(dir, ...ASAR.split('/')))).size).toBe(bigger.length)
    expect(rec2.exe).toBe('king_kong.exe')
    expect(await exists(`${dir}.staging`)).toBe(false)

    await uninstallRecomp(rec2, deps())
    expect(await exists(dir)).toBe(false)
  })
})

describe('an install that cannot clean up', () => {
  it('fails with the folder named instead of hanging, and reports the failure', async () => {
    const dir = join(root, safeRecompFolder(entry))
    await leftoverStaging(dir)
    const rel = await releaseOf('v2.1.3', await kingKongFiles(tinyAsar(), 'v2.1.3'))
    // A removal that never ends (what Node's rm did on a folder whose app.asar Electron held open).
    const rm = real.rm.bind(real)
    vi.spyOn(real, 'rm').mockImplementation((path, options) =>
      String(path).endsWith('.staging') ? new Promise<never>(() => undefined) : rm(path, options)
    )
    const started = Date.now()
    await expect(installRecomp(entry, rel, null, deps({ cleanupTimeoutMs: 50 }))).rejects.toThrow(
      `${dir}.staging`
    )
    expect(Date.now() - started).toBeLessThan(10_000)
    const last = progress.at(-1)
    expect(last?.phase).toBe('failed')
    expect(last?.message).toContain(`${dir}.staging`)
    vi.restoreAllMocks()
  })
})

describe('a retry while an earlier removal still runs', () => {
  it('waits for that removal instead of downloading or unpacking beside it', async () => {
    const dir = join(root, safeRecompFolder(entry))
    await leftoverStaging(dir)
    const rel = await releaseOf('v2.1.3', await kingKongFiles(tinyAsar(), 'v2.1.3'))
    const rm = real.rm.bind(real)
    const stagingRemovals: string[] = []
    vi.spyOn(real, 'rm').mockImplementation((path, options) => {
      if (!String(path).endsWith('.staging')) return rm(path, options)
      stagingRemovals.push(String(path))
      return new Promise<never>(() => undefined)
    })
    await expect(installRecomp(entry, rel, null, deps({ cleanupTimeoutMs: 50 }))).rejects.toThrow(
      `${dir}.staging`
    )
    progress = []
    const started = Date.now()
    await expect(installRecomp(entry, rel, null, deps({ cleanupTimeoutMs: 50 }))).rejects.toThrow(
      `${dir}.staging`
    )
    expect(Date.now() - started).toBeLessThan(10_000)
    // One removal of the staging folder in all: neither the failed install's clean-up nor the retry started another.
    expect(stagingRemovals).toHaveLength(1)
    expect(progress.map((p) => p.phase)).not.toContain('downloading')
    expect(progress.at(-1)?.phase).toBe('failed')
    vi.restoreAllMocks()
  })
})
