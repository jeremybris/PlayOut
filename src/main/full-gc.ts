// A full V8 garbage collection of the main process, on demand (the main window parked: window-park.ts). V8 runs one
// by itself only under memory pressure; after the caches are let go this returns their pages promptly.
import { setFlagsFromString } from 'v8'
import { runInNewContext } from 'vm'

let gc: (() => void) | null | undefined

/** Run a full collection; false when the runtime does not offer one. Never throws. */
export function fullGc(): boolean {
  if (gc === undefined) {
    try {
      setFlagsFromString('--expose-gc')
      gc = runInNewContext('gc') as () => void
    } catch {
      gc = null
    }
  }
  if (!gc) return false
  try {
    gc()
    return true
  } catch {
    return false
  }
}
