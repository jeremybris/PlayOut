/**
 * Library cover size (settings.ui.libraryCoverScale): the cover-size slider in Settings > Library picks one of these
 * steps (the same for every Library tab). Each step stands for a number of covers per row, about 6 / step at a 16:9
 * screen (10, 9, 8, 7, 6, 5 and 4 columns); the covers then stretch or shrink so the row fills the width between the
 * grid's side insets exactly (libraryLayout). 1 is six covers per row and the default.
 */
export const COVER_SCALE_STEPS = [0.6, 0.67, 0.75, 0.86, 1, 1.2, 1.5] as const

export const DEFAULT_COVER_SCALE = 1
export const MIN_COVER_SCALE = COVER_SCALE_STEPS[0]
export const MAX_COVER_SCALE = COVER_SCALE_STEPS[COVER_SCALE_STEPS.length - 1]!

/** A cover's original size, in units of --u (one 1080p canvas pixel). */
export const COVER_WIDTH_U = 240
export const COVER_HEIGHT_U = 360

/** No cover is drawn narrower than this many --u, however many columns a step asks for. */
const MIN_CARD_WIDTH_U = 96
/** Nor wider than this many --u (675u tall, well inside the screen's height), however few columns. */
const MAX_CARD_WIDTH_U = 450

/** The index of the step nearest `scale` (a non-number or NaN = the default's). */
export function coverScaleIndex(scale: unknown): number {
  if (typeof scale !== 'number' || !Number.isFinite(scale)) {
    return COVER_SCALE_STEPS.indexOf(DEFAULT_COVER_SCALE)
  }
  let best = 0
  for (let i = 1; i < COVER_SCALE_STEPS.length; i++) {
    if (Math.abs(COVER_SCALE_STEPS[i]! - scale) < Math.abs(COVER_SCALE_STEPS[best]! - scale))
      best = i
  }
  return best
}

/** The step nearest `scale` (clamped to the ends; a non-number = the default). */
export function nearestCoverScale(scale: unknown): number {
  return COVER_SCALE_STEPS[coverScaleIndex(scale)]!
}

/** One step bigger (`delta` 1) or smaller (-1), staying at the ends. */
export function stepCoverScale(scale: number, delta: number): number {
  const index = Math.max(
    0,
    Math.min(COVER_SCALE_STEPS.length - 1, coverScaleIndex(scale) + Math.sign(delta))
  )
  return COVER_SCALE_STEPS[index]!
}

export interface LibraryLayoutInput {
  /** The width the columns fill, in px: the grid viewport minus its side insets. 0 or less = not measured yet. */
  width: number
  /** One --u in px. */
  unit: number
  /** The gap between columns, in px. */
  gap: number
  /** The cover-size step (settings.ui.libraryCoverScale); other values count as their nearest step. */
  scale: number
}

export interface LibraryLayout {
  columns: number
  /** One cover's width and height, in px; the row of `columns` covers and their gaps is exactly `width` wide. */
  cardWidth: number
  cardHeight: number
  /** cardWidth as a multiple of the original 240u width: what --library-cover-scale is set to. */
  effectiveScale: number
}

/**
 * The covers per row of every step at `width` px. Today's size (step 1) fits as many 240u covers as the width holds,
 * rounded to the nearest; another step takes that count divided by the step. Counting outward from step 1, each
 * smaller step gets at least one cover more than the next bigger one and each bigger step at least one fewer than
 * the next smaller one, so the default stays at the plain fit on any window (narrow and portrait ones included).
 * Covers stay between 96u and 450u wide: the narrowest stays readable, the widest (675u tall) fits the screen's height.
 */
export function stepColumns(width: number, unit: number, gap: number): number[] {
  const base = Math.max(1, Math.round((width + gap) / (COVER_WIDTH_U * unit + gap)))
  const most = Math.max(base, Math.floor((width + gap) / (MIN_CARD_WIDTH_U * unit + gap)))
  const least = Math.min(
    base,
    Math.max(1, Math.ceil((width + gap) / (MAX_CARD_WIDTH_U * unit + gap)))
  )
  const middle = COVER_SCALE_STEPS.indexOf(DEFAULT_COVER_SCALE)
  const columns = COVER_SCALE_STEPS.map((step) => Math.max(1, Math.round(base / step)))
  columns[middle] = base
  for (let i = middle - 1; i >= 0; i--) {
    columns[i] = Math.max(columns[i]!, columns[i + 1]! + 1)
  }
  for (let i = middle + 1; i < columns.length; i++) {
    columns[i] = Math.min(columns[i]!, columns[i - 1]! - 1)
  }
  return columns.map((c) => Math.max(least, Math.min(most, c)))
}

/**
 * The Library grid at a cover-size step: how many covers a row holds and how big they are drawn so the row fills
 * `width` exactly. Before the width is known (0), the step's covers per row at a 16:9 screen at the step's own size.
 */
export function libraryLayout({ width, unit, gap, scale }: LibraryLayoutInput): LibraryLayout {
  const index = coverScaleIndex(scale)
  const step = COVER_SCALE_STEPS[index]!
  const u = unit > 0 ? unit : 1
  const g = Math.max(0, gap)
  if (!(width > 0)) {
    const columns = Math.max(1, Math.round(6 / step))
    const cardWidth = COVER_WIDTH_U * u * step
    return { columns, cardWidth, cardHeight: cardWidth * 1.5, effectiveScale: step }
  }
  const columns = stepColumns(width, u, g)[index]!
  const cardWidth = Math.max(1, (width - (columns - 1) * g) / columns)
  return {
    columns,
    cardWidth,
    cardHeight: (cardWidth * COVER_HEIGHT_U) / COVER_WIDTH_U,
    effectiveScale: cardWidth / (COVER_WIDTH_U * u)
  }
}
