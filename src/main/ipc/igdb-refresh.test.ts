import { describe, expect, it, vi } from 'vitest'

vi.mock('electron', () => ({
  app: {},
  BrowserWindow: class {},
  dialog: {},
  shell: {}
}))

import type { SettingsPatch } from '../../shared/types'
import { defaultSettings } from '../../shared/defaults'
import { createHandlers, stampIgdbChange, type AppServices } from './handlers'

const NOW = Date.parse('2026-11-28T12:00:00.000Z')

describe('stampIgdbChange', () => {
  const current = (): ReturnType<typeof defaultSettings> => {
    const s = defaultSettings()
    s.scrapers.igdb = { clientId: 'app-id', clientSecret: 'old-secret' }
    return s
  }

  it('stamps a patch that changes the client ID or secret with the time', () => {
    const patch = { scrapers: { igdb: { clientSecret: 'new-secret' } } } as SettingsPatch
    stampIgdbChange(patch, current(), NOW)
    expect(patch.scrapers?.igdb).toEqual({
      clientSecret: 'new-secret',
      changedAt: new Date(NOW).toISOString()
    })
  })

  it('does not stamp an unchanged pair, and never takes a stamp the renderer sent', () => {
    const same = { scrapers: { igdb: { clientId: ' app-id ' } } } as SettingsPatch
    stampIgdbChange(same, current(), NOW)
    expect(same.scrapers?.igdb).toEqual({ clientId: ' app-id ' })
    const forged = {
      scrapers: { igdb: { changedAt: '2099-01-01T00:00:00.000Z' } }
    } as unknown as SettingsPatch
    stampIgdbChange(forged, current(), NOW)
    expect(forged.scrapers?.igdb).toEqual({})
    const other: SettingsPatch = { scrapers: { autoScrape: false } }
    stampIgdbChange(other, current(), NOW)
    expect(other).toEqual({ scrapers: { autoScrape: false } })
  })
})

describe('refreshMetadata and the IGDB review scores', () => {
  function services(): {
    ratings: { refreshIgdb: ReturnType<typeof vi.fn>; refreshMissing: ReturnType<typeof vi.fn> }
    handlers: ReturnType<typeof createHandlers>
  } {
    const ratings = { refreshIgdb: vi.fn(), refreshMissing: vi.fn() }
    const games = [{ id: 'g1' }, { id: 'g2' }]
    return {
      ratings,
      handlers: createHandlers({
        ratings,
        metadata: { enqueue: vi.fn(() => 1) },
        library: { games: () => games },
        log: { error: vi.fn(), warn: vi.fn(), info: vi.fn() },
        window: { get: () => null }
      } as unknown as AppServices)
    }
  }

  it("the game's Refresh reads that game's IGDB score again", async () => {
    const { ratings, handlers } = services()
    await handlers.refreshMetadata(['g1'], { force: true })
    expect(ratings.refreshIgdb).toHaveBeenCalledWith(['g1'])
  })

  it('"Refresh all metadata" reads every IGDB score again', async () => {
    const { ratings, handlers } = services()
    await handlers.refreshMetadata(undefined, { force: true })
    expect(ratings.refreshIgdb).toHaveBeenCalledTimes(1)
    expect(ratings.refreshIgdb).toHaveBeenCalledWith()
  })

  it('"Refresh missing" looks up again the games without a review score', async () => {
    const { ratings, handlers } = services()
    await handlers.refreshMetadata(undefined)
    expect(ratings.refreshMissing).toHaveBeenCalledTimes(1)
    expect(ratings.refreshIgdb).not.toHaveBeenCalled()
  })

  it('a scrape of a never-scraped game is no refresh of its score', async () => {
    const { ratings, handlers } = services()
    await handlers.refreshMetadata(['g1'])
    expect(ratings.refreshIgdb).not.toHaveBeenCalled()
  })

  it("picking a match (Search metadata) reads that game's IGDB score again", async () => {
    const ratings = { refreshIgdb: vi.fn() }
    const game = { id: 'g1' }
    const handlers = createHandlers({
      ratings,
      metadata: { apply: vi.fn(async () => game) },
      library: { view: (g: unknown) => g },
      log: { error: vi.fn(), warn: vi.fn(), info: vi.fn() },
      window: { get: () => null }
    } as unknown as AppServices)
    await handlers.applyMetadata('g1', { scraper: 'igdb', externalId: '42', title: 'Right' })
    expect(ratings.refreshIgdb).toHaveBeenCalledWith(['g1'])
  })
})
