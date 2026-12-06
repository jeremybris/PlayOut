import { promises as fs, type Dirent } from 'fs'
import { join } from 'path'

/**
 * Leftover temp files of PlayOut's atomic writes: `<file>.<pid>.tmp` (JsonStore and most other writers),
 * `<file>.<pid>.<n>.tmp` (a counter or random hex after the pid: achievements, emulation sync scan, recomp HTTP
 * cache) and `<file>.playout-<pid>.tmp` (PeerParty prefs). Anchored at both ends, so the live file, its `.bak`
 * copies and anything else never match.
 */
const ORPHAN_TMP = /^.+?\.(?:playout-)?(\d+)(?:\.[0-9a-f]+)?\.tmp$/i

/** Folders never walked: Chromium's own (they hold their own temp files) and the big media / tool trees. */
const SKIPPED_DIRS = new Set(
  [
    'Cache',
    'Code Cache',
    'GPUCache',
    'DawnCache',
    'DawnGraphiteCache',
    'DawnWebGPUCache',
    'GrShaderCache',
    'ShaderCache',
    'blob_storage',
    'IndexedDB',
    'Local Storage',
    'Session Storage',
    'Service Worker',
    'Shared Dictionary',
    'WebStorage',
    'Crashpad',
    'Network',
    'media',
    'Emulators',
    'tools',
    'logs'
  ].map((name) => name.toLowerCase())
)

export interface TmpSweepOptions {
  /** The running process's pid: its temp files may be a write in progress and are never touched. */
  ownPid?: number
  /** Only files last written longer ago than this (a second guard next to the pid). Default 5 minutes. */
  minAgeMs?: number
  /** How deep below `root` to look: 0 = `root` only. Default 2 (userData, its folders, and one more level). */
  maxDepth?: number
  now?: () => number
}

export interface TmpSweepResult {
  removed: number
  bytes: number
}

/** The pid in an orphan temp file's name, or null when the name is not one of ours. */
export function orphanTmpPid(name: string): number | null {
  const m = ORPHAN_TMP.exec(name)
  return m ? Number(m[1]) : null
}

/**
 * Delete the temp files earlier runs left behind under `root`. They pile up when PlayOut is ended mid-write (one per
 * store per run, the library's up to 55 MB each); nothing ever reads them, since the rename that would have made one
 * the live file never ran. Files of the running pid and recent files are kept. Never rejects.
 *
 * On Android the shimmed pid is always 1, so every run reuses one temp name per file (overwritten, never piling up)
 * and this sweep, which never removes the running pid's files, has nothing to do there.
 */
export async function sweepOrphanTmpFiles(
  root: string,
  options: TmpSweepOptions = {}
): Promise<TmpSweepResult> {
  const ownPid = options.ownPid ?? process.pid
  const minAgeMs = options.minAgeMs ?? 5 * 60_000
  const maxDepth = options.maxDepth ?? 2
  const now = (options.now ?? Date.now)()
  const result: TmpSweepResult = { removed: 0, bytes: 0 }

  const walk = async (dir: string, depth: number): Promise<void> => {
    let entries: Dirent[]
    try {
      entries = await fs.readdir(dir, { withFileTypes: true })
    } catch {
      return
    }
    for (const entry of entries) {
      const path = join(dir, entry.name)
      if (entry.isDirectory()) {
        if (depth < maxDepth && !SKIPPED_DIRS.has(entry.name.toLowerCase()))
          await walk(path, depth + 1)
        continue
      }
      if (!entry.isFile()) continue
      const pid = orphanTmpPid(entry.name)
      if (pid === null || pid === ownPid) continue
      try {
        const stat = await fs.stat(path)
        // The newest of its times: a copy that keeps its source's old modified time (recomp's copyFileAtomic) is
        // still new by its creation / change time, and a copy in progress is never taken for a leftover.
        if (now - Math.max(stat.mtimeMs, stat.ctimeMs, stat.birthtimeMs) < minAgeMs) continue
        await fs.rm(path, { force: true })
        result.removed++
        result.bytes += stat.size
      } catch {
        /* locked or gone: the next start tries again */
      }
    }
  }

  await walk(root, 0)
  return result
}
