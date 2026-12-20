import { promises as fs } from 'fs'
import { join } from 'path'

/**
 * Nucleus Co-op support was removed (PeerParty replaces it). What it left on disk goes to the Recycle Bin once, on the
 * first start after the update:
 * - `<userData>\coop`: the downloaded handler pack (handler-*.nc archives, handlers-index.json, handlers.json) and
 *   the engine folder (helper copy, Nucleus tools, instance folders, logs), often more than a gigabyte.
 * - `<drive>:\PlayOut Co-Op` on other drives: the instance folders of games installed off the user-data drive. Only a
 *   folder that still has the layout PlayOut's Co-Op helper made there (`<handler GUID>\Instance<N>` folders and
 *   nothing else) is moved; anything else in it means it is not (only) PlayOut's, and it stays.
 * The done flag `<userData>\coop-removed.json` is written once nothing is left to move; a move that fails (a file in
 * use) is tried again on the next start.
 */
export const COOP_LEFTOVERS_FLAG = 'coop-removed.json'
export const COOP_INSTANCE_ROOT = 'PlayOut Co-Op'

const INSTANCE_FOLDER = /^Instance\d+$/i

export interface CoopLeftoversDeps {
  userData: string
  /** Electron's shell.trashItem: moves a file or folder to the Recycle Bin (rejects when it cannot). */
  trashItem(path: string): Promise<void>
  /** Drive roots to look for `PlayOut Co-Op` on (`D:\`); none outside Windows. */
  driveRoots: string[]
  log: { info(...args: unknown[]): void; warn(...args: unknown[]): void }
}

export interface CoopLeftoversResult {
  /** The folders moved to the Recycle Bin. */
  trashed: string[]
  /** Folders that could not be moved (tried again on the next start). */
  failed: string[]
  /** `PlayOut Co-Op` folders left alone because they hold something PlayOut did not put there. */
  kept: string[]
  /** The flag already said the cleanup was done: nothing was looked at. */
  alreadyDone: boolean
}

async function isRealDir(path: string): Promise<boolean> {
  const st = await fs.lstat(path).catch(() => null)
  return !!st && st.isDirectory() && !st.isSymbolicLink()
}

/** A `PlayOut Co-Op` folder holds only `<GUID>\Instance<N>` folders (none counts: an emptied one). */
export async function isPlayOutCoopInstanceRoot(root: string): Promise<boolean> {
  if (!(await isRealDir(root))) return false
  const games = await fs.readdir(root, { withFileTypes: true }).catch(() => null)
  if (!games) return false
  for (const game of games) {
    if (!game.isDirectory() || game.isSymbolicLink()) return false
    const instances = await fs
      .readdir(join(root, game.name), { withFileTypes: true })
      .catch(() => null)
    if (!instances) return false
    for (const inst of instances)
      if (!inst.isDirectory() || inst.isSymbolicLink() || !INSTANCE_FOLDER.test(inst.name))
        return false
  }
  return true
}

/** The drive roots C:\ to Z:\ that exist (Windows only; [] elsewhere). */
export async function windowsDriveRoots(
  platform: NodeJS.Platform = process.platform
): Promise<string[]> {
  if (platform !== 'win32') return []
  const letters = 'CDEFGHIJKLMNOPQRSTUVWXYZ'.split('')
  const found = await Promise.all(
    letters.map(async (l) => ((await fs.stat(`${l}:\\`).catch(() => null)) ? `${l}:\\` : null))
  )
  return found.filter((r): r is string => r !== null)
}

export async function removeCoopLeftovers(deps: CoopLeftoversDeps): Promise<CoopLeftoversResult> {
  const result: CoopLeftoversResult = { trashed: [], failed: [], kept: [], alreadyDone: false }
  const flag = join(deps.userData, COOP_LEFTOVERS_FLAG)
  if (await fs.stat(flag).catch(() => null)) return { ...result, alreadyDone: true }

  const move = async (path: string): Promise<void> => {
    try {
      await deps.trashItem(path)
      result.trashed.push(path)
      deps.log.info(`Nucleus Co-op removed: moved ${path} to the Recycle Bin`)
    } catch (err) {
      result.failed.push(path)
      deps.log.warn(`Nucleus Co-op removed: could not move ${path} to the Recycle Bin`, err)
    }
  }

  const coopDir = join(deps.userData, 'coop')
  if (await isRealDir(coopDir)) await move(coopDir)

  for (const drive of deps.driveRoots) {
    const root = join(drive, COOP_INSTANCE_ROOT)
    if (!(await fs.lstat(root).catch(() => null))) continue
    if (await isPlayOutCoopInstanceRoot(root)) await move(root)
    else {
      result.kept.push(root)
      deps.log.info(
        `Nucleus Co-op removed: left ${root} alone (it holds files PlayOut did not put there)`
      )
    }
  }

  if (!result.failed.length) {
    await fs
      .writeFile(
        flag,
        JSON.stringify({
          doneAt: new Date().toISOString(),
          trashed: result.trashed,
          kept: result.kept
        })
      )
      .catch((err) => deps.log.warn('Nucleus Co-op removed: could not write the done flag', err))
  }
  return result
}
