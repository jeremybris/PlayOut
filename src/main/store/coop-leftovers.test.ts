import { mkdir, mkdtemp, readFile, rm, stat, writeFile } from 'fs/promises'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  COOP_INSTANCE_ROOT,
  COOP_LEFTOVERS_FLAG,
  isPlayOutCoopInstanceRoot,
  removeCoopLeftovers,
  windowsDriveRoots
} from './coop-leftovers'

describe('Nucleus Co-op leftovers', () => {
  let dir: string
  let userData: string
  let driveA: string
  let driveB: string
  const log = { info: vi.fn(), warn: vi.fn() }

  beforeEach(async () => {
    dir = await mkdtemp(join(tmpdir(), 'playout-coop-left-'))
    userData = join(dir, 'playout')
    driveA = join(dir, 'D')
    driveB = join(dir, 'E')
    await mkdir(userData, { recursive: true })
    await mkdir(driveA, { recursive: true })
    await mkdir(driveB, { recursive: true })
    log.info.mockClear()
    log.warn.mockClear()
  })
  afterEach(async () => {
    await rm(dir, { recursive: true, force: true })
  })

  it('moves the coop folder and a PlayOut-made instance root to the Recycle Bin once, then sets the flag', async () => {
    await mkdir(join(userData, 'coop', 'archive'), { recursive: true })
    await writeFile(join(userData, 'coop', 'handlers.json'), '{}')
    await mkdir(join(driveA, COOP_INSTANCE_ROOT, 'Borderlands2', 'Instance0'), { recursive: true })
    const trashItem = vi.fn(async (p: string) => {
      await rm(p, { recursive: true, force: true })
    })
    const deps = { userData, trashItem, driveRoots: [driveA, driveB], log }
    const first = await removeCoopLeftovers(deps)
    expect(first.trashed).toEqual([join(userData, 'coop'), join(driveA, COOP_INSTANCE_ROOT)])
    expect(first.failed).toEqual([])
    const flag = JSON.parse(await readFile(join(userData, COOP_LEFTOVERS_FLAG), 'utf8'))
    expect(flag.trashed).toHaveLength(2)

    // A coop folder made again later (it never is) is left alone: the cleanup ran once.
    await mkdir(join(userData, 'coop'), { recursive: true })
    const second = await removeCoopLeftovers(deps)
    expect(second.alreadyDone).toBe(true)
    expect(trashItem).toHaveBeenCalledTimes(2)
    expect((await stat(join(userData, 'coop'))).isDirectory()).toBe(true)
  })

  it('leaves a PlayOut Co-Op folder that holds anything else', async () => {
    await mkdir(join(driveA, COOP_INSTANCE_ROOT, 'Game', 'Instance1'), { recursive: true })
    await writeFile(join(driveA, COOP_INSTANCE_ROOT, 'notes.txt'), 'mine')
    await mkdir(join(driveB, COOP_INSTANCE_ROOT, 'Game', 'Saves'), { recursive: true })
    const trashItem = vi.fn(async () => {})
    const result = await removeCoopLeftovers({
      userData,
      trashItem,
      driveRoots: [driveA, driveB],
      log
    })
    expect(trashItem).not.toHaveBeenCalled()
    expect(result.kept).toEqual([
      join(driveA, COOP_INSTANCE_ROOT),
      join(driveB, COOP_INSTANCE_ROOT)
    ])
    // Nothing failed: done.
    expect((await stat(join(userData, COOP_LEFTOVERS_FLAG))).isFile()).toBe(true)
  })

  it('tries again on the next start when the move fails, without setting the flag', async () => {
    await mkdir(join(userData, 'coop'), { recursive: true })
    const trashItem = vi.fn(async () => {
      throw new Error('in use')
    })
    const result = await removeCoopLeftovers({ userData, trashItem, driveRoots: [], log })
    expect(result.failed).toEqual([join(userData, 'coop')])
    await expect(stat(join(userData, COOP_LEFTOVERS_FLAG))).rejects.toThrow()
    expect(log.warn).toHaveBeenCalled()
  })

  it('sets the flag when there is nothing to move', async () => {
    const trashItem = vi.fn(async () => {})
    const result = await removeCoopLeftovers({ userData, trashItem, driveRoots: [driveA], log })
    expect(result.trashed).toEqual([])
    expect(trashItem).not.toHaveBeenCalled()
    expect((await stat(join(userData, COOP_LEFTOVERS_FLAG))).isFile()).toBe(true)
  })

  it('recognises an emptied instance root and rejects a file in place of a game folder', async () => {
    const root = join(driveA, COOP_INSTANCE_ROOT)
    await mkdir(root, { recursive: true })
    expect(await isPlayOutCoopInstanceRoot(root)).toBe(true)
    await writeFile(join(root, 'x.dll'), '')
    expect(await isPlayOutCoopInstanceRoot(root)).toBe(false)
    expect(await isPlayOutCoopInstanceRoot(join(driveB, 'missing'))).toBe(false)
  })

  it('lists no drives outside Windows', async () => {
    expect(await windowsDriveRoots('linux')).toEqual([])
  })
})
