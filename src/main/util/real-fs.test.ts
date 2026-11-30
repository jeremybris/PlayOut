// Run in Node (npm run test:unit) and under Electron (npm run test:electron), where the second block checks that
// Electron's patched fs really mishandles an app.asar and that real-fs.ts is the unpatched one.
import * as patchedFs from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { asarOf, notAnAsar, tinyAsar } from './asar.fixture'
import {
  createWriteStream,
  promises as real,
  removeTree,
  waitForRemoval,
  withTimeout
} from './real-fs'
import { loadMameAssets } from '../emulation/rom-scanner'
import { realInside } from '../streaming/emulation-sync/files'

const inElectron = !!process.versions.electron

function writeStream(
  create: (path: string) => NodeJS.WritableStream,
  path: string,
  data: Buffer
): Promise<void> {
  return new Promise((resolve, reject) => {
    const s = create(path)
    s.on('error', reject)
    s.on('finish', () => resolve())
    s.end(data)
  })
}

describe('withTimeout', () => {
  it('passes on the result or the error of work that settles in time', async () => {
    await expect(withTimeout(Promise.resolve(7), 1000, () => new Error('late'))).resolves.toBe(7)
    await expect(
      withTimeout(Promise.reject(new Error('boom')), 1000, () => new Error('late'))
    ).rejects.toThrow('boom')
  })

  it('fails with the timeout error when the work never settles', async () => {
    await expect(
      withTimeout(new Promise<never>(() => undefined), 20, () => new Error('stuck'))
    ).rejects.toThrow('stuck')
  })
})

describe('real-fs and app.asar files', () => {
  it('writes, stats and removes an app.asar like any file', async () => {
    const dir = await real.mkdtemp(join(tmpdir(), 'playout-realfs-'))
    try {
      for (const [name, data] of [
        ['valid', tinyAsar()],
        ['invalid', notAnAsar()]
      ] as const) {
        const file = join(dir, name, 'resources', 'app.asar')
        await real.mkdir(join(dir, name, 'resources'), { recursive: true })
        await writeStream(createWriteStream, file, data)
        const st = await real.lstat(file)
        expect(st.isFile()).toBe(true)
        expect(st.size).toBe(data.length)
        expect(await real.readFile(file)).toEqual(data)
        await real.rename(join(dir, name), join(dir, `${name}-moved`))
        await real.rm(join(dir, `${name}-moved`), { recursive: true, force: true })
      }
      expect(await real.readdir(dir)).toEqual([])
    } finally {
      await real.rm(dir, { recursive: true, force: true })
    }
  })
})

describe.skipIf(!inElectron)('under Electron', () => {
  it('real-fs is not the asar-patched fs', () => {
    expect(real).not.toBe(patchedFs.promises)
  })

  it("Electron's patched fs cannot write an app.asar and reads a valid one as an empty folder", async () => {
    // The patched stat below keeps the archive open for the rest of this process: this folder may not be removable.
    const dir = await real.mkdtemp(join(tmpdir(), 'playout-asar-probe-'))
    const valid = join(dir, 'valid.asar')
    await expect(writeStream(patchedFs.createWriteStream, valid, tinyAsar())).rejects.toThrow(
      /Invalid package/
    )
    await real.writeFile(valid, tinyAsar())
    const patched = await patchedFs.promises.lstat(valid)
    expect(patched.isDirectory()).toBe(true)
    expect(patched.size).toBe(0)
    const invalid = join(dir, 'invalid.asar')
    await real.writeFile(invalid, notAnAsar())
    await expect(patchedFs.promises.stat(invalid)).rejects.toThrow(/Invalid package/)
    // The unpatched view of the same files.
    expect((await real.lstat(valid)).size).toBe(tinyAsar().length)
    expect((await real.stat(invalid)).isFile()).toBe(true)
    await real.rm(dir, { recursive: true, force: true }).catch(() => undefined)
  })
})

describe('removeTree', () => {
  afterEach(() => vi.restoreAllMocks())

  /** An rm of paths ending in `.stuck` that only ends when `release` is called. */
  function holdRemovals(): { calls: string[]; release: () => void } {
    const calls: string[] = []
    let release = (): void => undefined
    const released = new Promise<void>((resolve) => (release = resolve))
    const rm = real.rm.bind(real)
    vi.spyOn(real, 'rm').mockImplementation((path, options) => {
      calls.push(String(path))
      return String(path).endsWith('.stuck')
        ? released.then(() => rm(path, options))
        : rm(path, options)
    })
    return { calls, release: () => release() }
  }

  it('removes a folder, and fails naming it when the removal does not end in time', async () => {
    const dir = await real.mkdtemp(join(tmpdir(), 'playout-rmtree-'))
    try {
      await real.mkdir(join(dir, 'a', 'b'), { recursive: true })
      await removeTree(join(dir, 'a'), 5000, () => new Error('late'))
      expect(await real.readdir(dir)).toEqual([])
      const held = holdRemovals()
      const stuck = join(dir, 'x.stuck')
      await real.mkdir(stuck)
      await expect(removeTree(stuck, 20, () => new Error(`stuck: ${stuck}`))).rejects.toThrow(
        `stuck: ${stuck}`
      )
      held.release()
      await removeTree(stuck, 5000, () => new Error('late'))
    } finally {
      await real.rm(dir, { recursive: true, force: true })
    }
  })

  it('never starts a second removal beside one still running, and waitForRemoval waits for it', async () => {
    const dir = await real.mkdtemp(join(tmpdir(), 'playout-rmtree-'))
    try {
      const held = holdRemovals()
      const stuck = join(dir, 'staging.stuck')
      await real.mkdir(join(stuck, 'old'), { recursive: true })
      await expect(removeTree(stuck, 20, () => new Error('first'))).rejects.toThrow('first')
      // A retry while the first removal still runs: it waits for that one (and times out again), no new rm.
      await expect(removeTree(stuck, 20, () => new Error('second'))).rejects.toThrow('second')
      expect(held.calls.filter((p) => p === stuck)).toHaveLength(1)
      // Nothing may be put in it, or in a folder inside it, before that removal ends.
      await expect(waitForRemoval(stuck, 20, () => new Error('busy'))).rejects.toThrow('busy')
      await expect(
        waitForRemoval(join(stuck, 'old', 'f'), 20, () => new Error('busy'))
      ).rejects.toThrow('busy')
      // A sibling whose name merely starts the same is not waited for.
      await waitForRemoval(`${stuck}2`, 20, () => new Error('sibling'))
      held.release()
      await waitForRemoval(stuck, 5000, () => new Error('late'))
      await expect(real.stat(stuck)).rejects.toMatchObject({ code: 'ENOENT' })
      // Once it has ended, a new removal starts afresh.
      await real.mkdir(stuck)
      await removeTree(stuck, 5000, () => new Error('late'))
      expect(held.calls.filter((p) => p === stuck)).toHaveLength(2)
    } finally {
      await real.rm(dir, { recursive: true, force: true })
    }
  })
})

describe.skipIf(!inElectron)('under Electron: PlayOut files and synced files', () => {
  it("reads the MAME list from inside PlayOut's own app.asar (the patched fs)", async () => {
    const dir = await real.mkdtemp(join(tmpdir(), 'playout-own-asar-'))
    const own = join(dir, 'app.asar')
    await real.writeFile(
      own,
      asarOf({
        'mame-assets.json': Buffer.from(JSON.stringify({ bioses: ['neogeo'], devices: [] }))
      })
    )
    // What the packaged app passes: <resources>\app.asar\...\mame-assets.json.
    expect([...loadMameAssets(join(own, 'mame-assets.json'))]).toEqual(['neogeo'])
    await real.rm(dir, { recursive: true, force: true }).catch(() => undefined)
  })

  it('checks a synced app.asar without keeping it open (its folder can still be renamed)', async () => {
    const dir = await real.mkdtemp(join(tmpdir(), 'playout-sync-asar-'))
    try {
      await real.mkdir(join(dir, 'g'))
      await real.writeFile(join(dir, 'g', 'app.asar'), tinyAsar())
      expect(await realInside(dir, 'g/app.asar')).toBe(true)
      await real.rename(join(dir, 'g'), join(dir, 'h'))
    } finally {
      await real.rm(dir, { recursive: true, force: true })
    }
  })
})
