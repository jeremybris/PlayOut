import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  isResumedLoad,
  markShownThisRun,
  resetRunFlags,
  runList,
  setRunList,
  shownThisRun
} from './runFlags'

afterEach(() => {
  resetRunFlags()
  vi.unstubAllGlobals()
})

describe('run flags', () => {
  it('remembers a once-a-run prompt in memory without sessionStorage', () => {
    expect(shownThisRun('first-start-hosts')).toBe(false)
    markShownThisRun('first-start-hosts')
    expect(shownThisRun('first-start-hosts')).toBe(true)
    expect(shownThisRun('emulation-folder-offer')).toBe(false)
  })

  it('reads the flag from sessionStorage, which survives the page loading again', () => {
    const kept = new Map<string, string>()
    vi.stubGlobal('sessionStorage', {
      getItem: (k: string) => kept.get(k) ?? null,
      setItem: (k: string, v: string) => void kept.set(k, v),
      removeItem: (k: string) => void kept.delete(k)
    })
    markShownThisRun('igdb-rejected')
    expect([...kept.keys()]).toEqual(['playout.once.igdb-rejected'])
    expect(shownThisRun('igdb-rejected')).toBe(true)
  })

  it('a page loaded by a return from parking counts as resumed', () => {
    vi.stubGlobal('location', { search: '?resume=1' })
    expect(isResumedLoad()).toBe(true)
    vi.stubGlobal('location', { search: '?mock=1' })
    expect(isResumedLoad()).toBe(false)
  })

  it('keeps a list for the run in memory and in sessionStorage', () => {
    expect(runList('recomp-image-dismissed')).toEqual([])
    setRunList('recomp-image-dismissed', ['a'])
    expect(runList('recomp-image-dismissed')).toEqual(['a'])
    resetRunFlags()
    const kept = new Map<string, string>([['playout.once.recomp-held-dismissed', '["x@1",3]']])
    vi.stubGlobal('sessionStorage', {
      getItem: (k: string) => kept.get(k) ?? null,
      setItem: (k: string, v: string) => void kept.set(k, v),
      removeItem: (k: string) => void kept.delete(k)
    })
    // Read back after a page load (only strings count); a broken value is an empty list.
    expect(runList('recomp-held-dismissed')).toEqual(['x@1'])
    kept.set('playout.once.broken', '{')
    expect(runList('broken')).toEqual([])
    setRunList('recomp-held-dismissed', ['y'])
    expect(kept.get('playout.once.recomp-held-dismissed')).toBe('["y"]')
  })
})
