import { describe, expect, it } from 'vitest'
import {
  COVER_SCALE_STEPS,
  coverScaleIndex,
  libraryLayout,
  nearestCoverScale,
  stepColumns,
  stepCoverScale
} from './cover-scale'

describe('cover scale steps', () => {
  it('runs from 60% to 150% with today’s size as a step', () => {
    expect([...COVER_SCALE_STEPS]).toEqual([0.6, 0.67, 0.75, 0.86, 1, 1.2, 1.5])
    expect(COVER_SCALE_STEPS).toContain(1)
    for (let i = 1; i < COVER_SCALE_STEPS.length; i++) {
      expect(COVER_SCALE_STEPS[i]!).toBeGreaterThan(COVER_SCALE_STEPS[i - 1]!)
    }
  })

  it('finds the nearest step and clamps to the ends (older saved sizes included)', () => {
    expect(nearestCoverScale(1)).toBe(1)
    expect(nearestCoverScale(0.94)).toBe(1)
    expect(nearestCoverScale(0.9)).toBe(0.86)
    expect(nearestCoverScale(0.7)).toBe(0.67)
    expect(nearestCoverScale(0.8)).toBe(0.75)
    expect(nearestCoverScale(1.15)).toBe(1.2)
    expect(nearestCoverScale(1.3)).toBe(1.2)
    expect(nearestCoverScale(1.45)).toBe(1.5)
    expect(nearestCoverScale(1.6)).toBe(1.5)
    expect(nearestCoverScale(0.1)).toBe(0.6)
    expect(nearestCoverScale(9)).toBe(1.5)
    expect(nearestCoverScale(Number.NaN)).toBe(1)
    expect(nearestCoverScale(undefined)).toBe(1)
    expect(coverScaleIndex(1)).toBe(4)
  })

  it('steps one bigger or smaller and stays at the ends', () => {
    expect(stepCoverScale(1, 1)).toBe(1.2)
    expect(stepCoverScale(1, -1)).toBe(0.86)
    expect(stepCoverScale(0.6, -1)).toBe(0.6)
    expect(stepCoverScale(1.5, 1)).toBe(1.5)
    expect(stepCoverScale(0.97, 1)).toBe(1.2)
  })
})

/** The grid's width at a window size: the window minus the 88u insets on both sides. */
function gridWidth(windowWidth: number, unit: number): number {
  return windowWidth - 2 * 88 * unit
}

describe('libraryLayout', () => {
  const columnsAt = (width: number, unit: number): number[] =>
    COVER_SCALE_STEPS.map((scale) => libraryLayout({ width, unit, gap: 36 * unit, scale }).columns)

  it('gives 10 down to 4 covers per row at 1920x1080, each row filling the width exactly', () => {
    const width = gridWidth(1920, 1)
    expect(width).toBe(1744)
    expect(columnsAt(width, 1)).toEqual([10, 9, 8, 7, 6, 5, 4])
    for (const scale of COVER_SCALE_STEPS) {
      const layout = libraryLayout({ width, unit: 1, gap: 36, scale })
      expect(layout.columns * layout.cardWidth + (layout.columns - 1) * 36).toBeCloseTo(width, 6)
      expect(layout.cardHeight).toBeCloseTo(layout.cardWidth * 1.5, 6)
      expect(layout.effectiveScale).toBeCloseTo(layout.cardWidth / 240, 6)
    }
    // today's size: six 263.3px covers (a little bigger than 240px, the blank sides gone)
    const today = libraryLayout({ width, unit: 1, gap: 36, scale: 1 })
    expect(today.cardWidth).toBeCloseTo((1744 - 5 * 36) / 6, 6)
  })

  it('keeps the same counts at a 16:10 window and gives more at 21:9', () => {
    const u = 800 / 1080
    expect(columnsAt(gridWidth(1280, u), u)).toEqual([10, 9, 8, 7, 6, 5, 4])
    const wide = columnsAt(gridWidth(2560, 1), 1)
    expect(wide[4]).toBe(9)
    expect(wide).toEqual([15, 13, 12, 10, 9, 8, 6])
    for (const scale of COVER_SCALE_STEPS) {
      const layout = libraryLayout({ width: gridWidth(2560, 1), unit: 1, gap: 36, scale })
      expect(layout.columns * layout.cardWidth + (layout.columns - 1) * 36).toBeCloseTo(2384, 6)
    }
  })

  it('gives every step its own count while the covers stay between 96u and 450u wide', () => {
    for (const width of [500, 800, 1100, 1744, 2384, 3400]) {
      const counts = stepColumns(width, 1, 36)
      const most = Math.floor((width + 36) / (96 + 36))
      const least = Math.ceil((width + 36) / (450 + 36))
      for (let i = 1; i < counts.length; i++) {
        expect(counts[i]!).toBeLessThanOrEqual(counts[i - 1]!)
        // strictly fewer unless the floor (96u) or the ceiling (450u) stops it
        if (counts[i - 1]! < most && counts[i]! > least) {
          expect(counts[i]!).toBeLessThan(counts[i - 1]!)
        }
      }
      for (const scale of COVER_SCALE_STEPS) {
        const layout = libraryLayout({ width, unit: 1, gap: 36, scale })
        expect(layout.cardWidth).toBeGreaterThanOrEqual(96 - 1e-9)
        expect(layout.cardWidth).toBeLessThanOrEqual(450 + 1e-9)
      }
    }
    expect(stepColumns(1744, 1, 36)).toEqual([10, 9, 8, 7, 6, 5, 4])
    expect(stepColumns(1100, 1, 36)).toEqual([8, 7, 6, 5, 4, 3, 3])
    expect(stepColumns(3400, 1, 36)).toEqual([20, 18, 16, 14, 12, 10, 8])
    // 800px: 3 at today's size, the smaller steps stopped by the 96u floor at 6, the bigger by the 450u ceiling at 2
    expect(stepColumns(800, 1, 36)).toEqual([6, 6, 5, 4, 3, 2, 2])
  })

  it('keeps today’s size at the plain fit on narrow and portrait windows', () => {
    const middle = COVER_SCALE_STEPS.indexOf(1)
    for (const [w, h] of [
      [960, 1080],
      [800, 1280],
      [1080, 1920],
      [412, 915],
      [1280, 800],
      [1920, 1080],
      [2560, 1080]
    ] as const) {
      const u = h / 1080
      const width = gridWidth(w, u)
      const base = Math.max(1, Math.round((width + 36 * u) / (276 * u)))
      expect(stepColumns(width, u, 36 * u)[middle]).toBe(base)
    }
    // 960x1080: three covers at today's size (237u, about 240u as before), not four
    expect(stepColumns(gridWidth(960, 1), 1, 36)).toEqual([6, 6, 5, 4, 3, 2, 2])
    // a portrait phone: one cover at today's size, as one 240u cover fits
    const phone = 915 / 1080
    expect(stepColumns(gridWidth(412, phone), phone, 36 * phone)).toEqual([2, 2, 2, 2, 1, 1, 1])
  })

  it('keeps one cover per row at tiny widths and uses the step’s own size before the width is known', () => {
    expect(columnsAt(100, 1)).toEqual([1, 1, 1, 1, 1, 1, 1])
    expect(libraryLayout({ width: 100, unit: 1, gap: 36, scale: 1.5 }).cardWidth).toBe(100)
    const unmeasured = libraryLayout({ width: 0, unit: 1, gap: 36, scale: 0.6 })
    expect(unmeasured).toEqual({
      columns: 10,
      cardWidth: 144,
      cardHeight: 216,
      effectiveScale: 0.6
    })
    expect(libraryLayout({ width: 0, unit: 0, gap: 0, scale: 1 }).columns).toBe(6)
  })
})
