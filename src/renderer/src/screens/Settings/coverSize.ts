import { useEffect, useState } from 'react'
import type { Game } from '@shared/types'
import { coverUrl } from '../../lib/media'

/** The cover preview (CoverSizeRow.tsx) stays this long after the last change once the player has left the slider. */
export const PREVIEW_LINGER_MS = 1500
/** Covers in the preview: more than fit even at the smallest size on a 32:9 window (22 per row); the strip clips the rest. */
export const PREVIEW_COUNT = 24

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

/** What the Library grid's layout depends on, in px: the width its columns fill, one --u and the gap between covers. */
export interface LibraryGridSize {
  width: number
  unit: number
  gap: number
}

/**
 * The Library grid's size at the current window: the grid spans the window minus --library-grid-inset-x on each side
 * (tokens.css), read with a hidden probe so this follows the same tokens as the Library. Where the tokens cannot be
 * read (tests), their 1080p values: 88u insets and a 36u gap.
 */
export function measureLibraryGrid(): LibraryGridSize {
  const windowWidth = window.innerWidth
  let unit = Number.NaN
  let inset = Number.NaN
  let gap = Number.NaN
  if (typeof document !== 'undefined' && document.body) {
    const probe = document.createElement('div')
    probe.setAttribute('aria-hidden', 'true')
    probe.style.position = 'absolute'
    probe.style.visibility = 'hidden'
    probe.style.pointerEvents = 'none'
    probe.style.top = '0'
    probe.style.left = '0'
    probe.style.setProperty('width', 'var(--library-grid-inset-x)')
    probe.style.setProperty('height', 'calc(100 * var(--u))')
    probe.style.setProperty('margin-left', 'var(--library-grid-gap)')
    document.body.appendChild(probe)
    const style = getComputedStyle(probe)
    inset = parseFloat(style.width)
    unit = parseFloat(style.height) / 100
    gap = parseFloat(style.marginLeft)
    probe.remove()
  }
  // The probe's height is the tell: when --u did not resolve, neither did the other tokens.
  if (!(unit > 0)) {
    unit = Math.min(2.5, Math.max(0.62, (window.innerHeight || 1080) / 1080))
    inset = 88 * unit
    gap = 36 * unit
  }
  if (!(inset >= 0)) inset = 88 * unit
  if (!(gap >= 0)) gap = 36 * unit
  return { width: Math.max(0, windowWidth - 2 * inset), unit, gap }
}

/** measureLibraryGrid, measured again when the window is resized. */
export function useLibraryGridSize(): LibraryGridSize {
  const [size, setSize] = useState(measureLibraryGrid)
  useEffect(() => {
    const update = (): void => {
      const next = measureLibraryGrid()
      setSize((prev) =>
        prev.width === next.width && prev.unit === next.unit && prev.gap === next.gap ? prev : next
      )
    }
    update()
    window.addEventListener('resize', update)
    return () => window.removeEventListener('resize', update)
  }, [])
  return size
}
