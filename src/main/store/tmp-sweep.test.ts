import { promises as fs } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { orphanTmpPid, sweepOrphanTmpFiles } from './tmp-sweep'

let dir: string
beforeEach(async () => {
  dir = await fs.mkdtemp(join(tmpdir(), 'playout-tmp-sweep-'))
})
afterEach(async () => {
  await fs.rm(dir, { recursive: true, force: true })
})

const OLD = new Date(Date.now() - 60 * 60_000)
// The sweep's clock, 10 minutes ahead: a file written now (its creation and change times are now too) is old by it,
// and one last written at LATER is recent.
const SWEEP_NOW = Date.now() + 10 * 60_000
const LATER = new Date(SWEEP_NOW - 60_000)

async function file(path: string, text = 'x', old = true): Promise<void> {
  await fs.mkdir(join(path, '..'), { recursive: true })
  await fs.writeFile(path, text)
  if (old) await fs.utimes(path, OLD, OLD)
  else await fs.utimes(path, LATER, LATER)
}

describe('orphanTmpPid', () => {
  it('reads the pid of every temp name PlayOut writes and nothing else', () => {
    expect(orphanTmpPid('library.json.1234.tmp')).toBe(1234)
    expect(orphanTmpPid('ra-scans.json.32176.5.tmp')).toBe(32176)
    expect(orphanTmpPid('index.json.88.a1b2c3d4.tmp')).toBe(88)
    expect(orphanTmpPid('prefs.json.playout-77.tmp')).toBe(77)
    for (const name of [
      'library.json',
      'library.json.bak',
      'library.json.bak.1',
      'library.json.tmp',
      'updates.json.tmp',
      'library.json.1234.tmp.bak',
      'notes.tmp'
    ])
      expect(orphanTmpPid(name)).toBeNull()
  })
})

describe('sweepOrphanTmpFiles', () => {
  it('removes old temp files of other pids in the folder and its store folders, keeping everything else', async () => {
    await file(join(dir, 'library.json'), '{}')
    await file(join(dir, 'library.json.bak'))
    await file(join(dir, 'library.json.111.tmp'), '12345')
    await file(join(dir, 'accounts.json.222.tmp'), '123')
    await file(join(dir, 'game-database', 'sent.json.333.tmp'), '1')
    await file(join(dir, 'retroachievements', 'ra-scans.json.444.2.tmp'), '1')
    // The running process's own, a recent one, a folder too deep and Chromium's folders are left alone.
    await file(join(dir, 'settings.json.999.tmp'))
    await file(join(dir, 'sessions.json.555.tmp'), 'x', false)
    await file(join(dir, 'a', 'b', 'c', 'deep.json.666.tmp'))
    await file(join(dir, 'Cache', 'x.json.777.tmp'))

    const result = await sweepOrphanTmpFiles(dir, { ownPid: 999, now: () => SWEEP_NOW })
    expect(result).toEqual({ removed: 4, bytes: 10 })
    const left = async (path: string): Promise<boolean> =>
      fs.stat(join(dir, path)).then(
        () => true,
        () => false
      )
    expect(await left('library.json')).toBe(true)
    expect(await left('library.json.bak')).toBe(true)
    expect(await left('library.json.111.tmp')).toBe(false)
    expect(await left('accounts.json.222.tmp')).toBe(false)
    expect(await left('game-database/sent.json.333.tmp')).toBe(false)
    expect(await left('retroachievements/ra-scans.json.444.2.tmp')).toBe(false)
    expect(await left('settings.json.999.tmp')).toBe(true)
    expect(await left('sessions.json.555.tmp')).toBe(true)
    expect(await left('a/b/c/deep.json.666.tmp')).toBe(true)
    expect(await left('Cache/x.json.777.tmp')).toBe(true)
  })

  it('keeps a temp file created just now even when it carries an old modified time (a copy keeping its source time)', async () => {
    await file(join(dir, 'save.bin.playout-12.tmp'))
    expect(await sweepOrphanTmpFiles(dir, { ownPid: 999 })).toEqual({ removed: 0, bytes: 0 })
  })

  it('never rejects for a missing folder', async () => {
    expect(await sweepOrphanTmpFiles(join(dir, 'missing'))).toEqual({ removed: 0, bytes: 0 })
  })
})
