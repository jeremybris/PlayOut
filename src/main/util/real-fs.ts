// The real file system, for folders PlayOut does not own: game, recompilation, emulator and save folders.
//
// Electron patches Node's `fs` so that a path through a file named *.asar is read as an Electron archive: such a file
// stats as an empty folder (and Electron then keeps it open for the rest of the session, so renaming or deleting the
// folders around it fails with EPERM / EBUSY), it cannot be written ("Invalid package"), and fs.promises.rm of a
// folder holding one retries for hours. Electron and NW.js games and launchers ship app.asar files (King Kong
// Recompiled's launcher\easter-egg\resources\app.asar), so every extract, walk, size, copy, move and delete of such a
// folder goes through Electron's unpatched copy of `fs`, 'original-fs'. Only PlayOut's own app.asar (its bundled
// files) is read through the patched `fs`. One patched stat of a game's app.asar is enough to lock it, so a module
// that touches game folders uses this module for all of its file calls.
//
// Outside Electron (plain-Node unit tests) 'original-fs' is aliased to 'node:fs' (vitest.config.ts); in the Android
// build to the fs shim (vite.android.config.ts). The Electron main build keeps it external (electron.vite.config.ts).
import * as realFs from 'original-fs'
import { resolve, sep } from 'path'

export const promises: typeof realFs.promises = realFs.promises
export const createReadStream: typeof realFs.createReadStream = realFs.createReadStream
export const createWriteStream: typeof realFs.createWriteStream = realFs.createWriteStream
export const constants: typeof realFs.constants = realFs.constants
export const existsSync: typeof realFs.existsSync = realFs.existsSync
export const mkdirSync: typeof realFs.mkdirSync = realFs.mkdirSync
export const readFileSync: typeof realFs.readFileSync = realFs.readFileSync
export const writeFileSync: typeof realFs.writeFileSync = realFs.writeFileSync
export type { Dirent, Stats } from 'fs'

/**
 * `work`, failing with `onTimeout()` when it has not settled after `ms` (the work itself goes on: a file call cannot
 * be cancelled). For clean-ups that must never hold an install or an uninstall up forever.
 */
export function withTimeout<T>(work: Promise<T>, ms: number, onTimeout: () => Error): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(onTimeout()), ms)
    timer.unref?.()
  })
  return Promise.race([work, timeout]).finally(() => clearTimeout(timer))
}

/** Node's retrying recursive rm (the same options as util/fs RM_RETRY, which imports this module). */
const RM_TREE = { recursive: true, force: true, maxRetries: 5, retryDelay: 200 } as const

/** Removals still running, by folder: one that timed out goes on, and nothing may be put in its folder meanwhile. */
const pendingRemovals = new Map<string, Promise<void>>()
const removalKey = (path: string): string =>
  process.platform === 'win32' ? resolve(path).toLowerCase() : resolve(path)

/**
 * Removes a folder or file (missing is fine). One that is not gone after `timeoutMs` (a file in it held open: Node's
 * rm then retries for as long as the file stays open) fails with `onTimeout()` instead of holding its caller up. The
 * removal itself cannot be cancelled and goes on: a later removeTree or waitForRemoval of the same path waits for that
 * one (bounded the same way) rather than starting a second removal beside files being put back in its place.
 */
export function removeTree(path: string, timeoutMs: number, onTimeout: () => Error): Promise<void> {
  const key = removalKey(path)
  let removal = pendingRemovals.get(key)
  if (!removal) {
    const started: Promise<void> = promises.rm(path, RM_TREE).finally(() => {
      if (pendingRemovals.get(key) === started) pendingRemovals.delete(key)
    })
    pendingRemovals.set(key, started)
    removal = started
  }
  return withTimeout(removal, timeoutMs, onTimeout)
}

/** Waits for a removal of `path` (or of a folder holding it) that is still running; at once when there is none. */
export async function waitForRemoval(
  path: string,
  timeoutMs: number,
  onTimeout: () => Error
): Promise<void> {
  const key = removalKey(path)
  const running = [...pendingRemovals].filter(
    ([k]) => k === key || key.startsWith(k.endsWith(sep) ? k : k + sep)
  )
  for (const [, removal] of running)
    await withTimeout(
      removal.catch(() => undefined),
      timeoutMs,
      onTimeout
    )
}
