import { readFileSync } from 'fs'
import { join } from 'path'
import { describe, expect, it } from 'vitest'

/**
 * The cover download bar's paused look (components.css): the paused rules have the same specificity as the base and
 * indeterminate bar rules, so they only win when they come later in the file. A paused bar is muted and still.
 */

const css = readFileSync(join(__dirname, 'components.css'), 'utf8')

/** The start of the top-level rule whose selector list is exactly `selector` (-1 when absent). */
function ruleAt(selector: string): number {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const match = new RegExp(`^${escaped}\\s*\\{`, 'm').exec(css)
  return match ? match.index : -1
}

function ruleBody(selector: string): string {
  const at = ruleAt(selector)
  expect(at).toBeGreaterThanOrEqual(0)
  return css.slice(css.indexOf('{', at) + 1, css.indexOf('}', at))
}

describe('the paused cover bar', () => {
  it('comes after the base, indeterminate and reduced-motion bar rules, so it wins', () => {
    const paused = ruleAt('.card__progress--paused::after')
    expect(paused).toBeGreaterThan(ruleAt('.card__progress::after'))
    expect(paused).toBeGreaterThan(ruleAt('.card__progress--indeterminate::after'))
    expect(paused).toBeGreaterThan(css.indexOf('@media (prefers-reduced-motion: reduce)'))
  })

  it('is muted and still: no accent, no width transition, no sliding', () => {
    const body = ruleBody('.card__progress--paused::after')
    expect(body).toMatch(/background:\s*var\(--color-text-tertiary\)/)
    expect(body).toMatch(/transition:\s*none/)
    expect(body).toMatch(/animation:\s*none/)
  })

  it('keeps a cover-less card title above the percent label while it downloads', () => {
    const body = ruleBody('.card--downloading .card__placeholder')
    expect(body).toMatch(/padding-bottom:/)
    expect(body).toContain('var(--card-progress-h)')
    expect(body).toContain('var(--fs-caption)')
  })
})
