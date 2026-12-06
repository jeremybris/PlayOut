// Once-a-run prompts and toasts (the first-start host offer, the Emulation folder offer, the IGDB refusal) and the
// questions closed with Not now for the run (state/recompImage.ts) survive the
// main window's page loading again: after a return from parking (main/window-park.ts, the page loads with
// ?resume=1), a reload by hand or after a crash. The flags live in sessionStorage, which the window keeps across
// its page loads, and in memory where it is not available.

const PREFIX = 'playout.once.'
const memory = new Set<string>()

/** This page was loaded by a return from parking (main loads it with ?resume=1). */
export function isResumedLoad(): boolean {
  try {
    return (
      typeof location !== 'undefined' && new URLSearchParams(location.search).get('resume') === '1'
    )
  } catch {
    return false
  }
}

function storage(): Storage | null {
  try {
    return typeof sessionStorage !== 'undefined' ? sessionStorage : null
  } catch {
    return null
  }
}

/** Whether `key` was shown (or asked) already in this run of PlayOut. */
export function shownThisRun(key: string): boolean {
  if (memory.has(key)) return true
  const store = storage()
  if (!store) return isResumedLoad()
  try {
    return store.getItem(PREFIX + key) === '1'
  } catch {
    return isResumedLoad()
  }
}

/** Remember that `key` was shown in this run. */
export function markShownThisRun(key: string): void {
  memory.add(key)
  try {
    storage()?.setItem(PREFIX + key, '1')
  } catch {
    /* memory only */
  }
}

const lists = new Map<string, string[]>()

/**
 * A list kept for this run of PlayOut, like the flags (for example the questions closed with Not now): what
 * setRunList last stored under `key`, also after the page loaded again; empty when nothing was stored.
 */
export function runList(key: string): string[] {
  const kept = lists.get(key)
  if (kept) return [...kept]
  try {
    const raw = storage()?.getItem(PREFIX + key)
    const parsed: unknown = raw ? JSON.parse(raw) : null
    return Array.isArray(parsed) ? parsed.filter((v): v is string => typeof v === 'string') : []
  } catch {
    return []
  }
}

/** Keep `values` under `key` for the rest of this run (see runList). */
export function setRunList(key: string, values: readonly string[]): void {
  lists.set(key, [...values])
  try {
    storage()?.setItem(PREFIX + key, JSON.stringify(values))
  } catch {
    /* memory only */
  }
}

/** Tests: forget every flag and list. */
export function resetRunFlags(): void {
  const store = storage()
  for (const key of [...memory, ...lists.keys()]) {
    try {
      store?.removeItem(PREFIX + key)
    } catch {
      /* nothing kept */
    }
  }
  memory.clear()
  lists.clear()
}
