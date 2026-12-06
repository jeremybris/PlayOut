import { readdirSync, readFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { isOverlayPage, isOverlayQuery } from './overlayPage'

describe('isOverlayQuery', () => {
  it('is the overlay window and the in-game page, nothing else', () => {
    expect(isOverlayQuery('?overlay=1')).toBe(true)
    expect(isOverlayQuery('?overlay=1&ingame=1')).toBe(true)
    expect(isOverlayQuery('?mock=1&overlay=1')).toBe(true)
    expect(isOverlayQuery('')).toBe(false)
    expect(isOverlayQuery('?overlay=0')).toBe(false)
    expect(isOverlayQuery('?mock=1')).toBe(false)
  })

  it('is false outside a browser page', () => {
    expect(isOverlayPage()).toBe(false)
  })
})

describe('the overlay page', () => {
  // The overlay keeps only the running game (overlay/runningGame.ts): none of its components reads the library store.
  it('never reads the library store', () => {
    const dir = resolve('src/renderer/src/overlay')
    const sources = readdirSync(dir).filter((f) => /\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f))
    const readers = sources.filter((f) =>
      /useLibraryStore|state\/library'/.test(readFileSync(join(dir, f), 'utf8'))
    )
    expect(readers).toEqual([])
  })
})
