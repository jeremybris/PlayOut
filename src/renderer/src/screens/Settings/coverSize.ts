import type { Game } from '@shared/types'
import { coverUrl } from '../../lib/media'

/** The cover preview (CoverSizeRow.tsx) stays this long after the last change once the player has left the slider. */
export const PREVIEW_LINGER_MS = 1500
/** Covers in the preview: more than fit even at the smallest size; the strip clips the rest. */
export const PREVIEW_COUNT = 8

/** The focus keys of the − and + buttons beside the cover-size track whose focus key is `trackKey`. */
export function coverSizeButtonKeys(trackKey: string): { smaller: string; larger: string } {
  return { smaller: `${trackKey}:smaller`, larger: `${trackKey}:larger` }
}

/**
 * The covers the preview shows: the most recently played games with cover art first, then the library's other games
 * with art in their order; hidden games are left out. Empty when no game has art (the preview draws card shapes).
 */
export function previewGames(games: readonly Game[], count = PREVIEW_COUNT): Game[] {
  const withArt = games.filter((g) => !g.hidden && coverUrl(g) !== undefined)
  const played = withArt
    .filter((g) => g.lastPlayed)
    .sort((a, b) => (b.lastPlayed! < a.lastPlayed! ? -1 : b.lastPlayed! > a.lastPlayed! ? 1 : 0))
  const rest = withArt.filter((g) => !g.lastPlayed)
  return [...played, ...rest].slice(0, count)
}
