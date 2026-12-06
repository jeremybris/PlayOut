// Whether this page is the home overlay's (`?overlay=1`, docs/home-overlay.md): its window or the in-game overlay's
// offscreen page. Shared code that would otherwise do the main window's work at import time (state/library.ts loads the
// whole library) asks this first: the overlay keeps only the running game (overlay/runningGame.ts).

/** Whether a page's query string asks for the overlay (`overlay=1`, with or without `ingame=1`). */
export function isOverlayQuery(search: string): boolean {
  try {
    return new URLSearchParams(search).get('overlay') === '1'
  } catch {
    return false
  }
}

let cached: boolean | null = null

/** Whether this page is the overlay (read once from the page's URL; false outside a browser, e.g. in tests). */
export function isOverlayPage(): boolean {
  if (cached === null) {
    cached =
      typeof window !== 'undefined' && !!window.location && isOverlayQuery(window.location.search)
  }
  return cached
}
