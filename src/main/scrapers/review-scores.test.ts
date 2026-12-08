import { mkdtempSync, readFileSync, rmSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { describe, expect, it, vi, type Mock } from 'vitest'
import type { Game, GameMetadata, RatingsProgress, Settings } from '../../shared/types'
import { defaultSettings } from '../../shared/defaults'
import { buildGmrIndex, type GmrIndex, type GmrSource } from './gmr'
import { HttpError } from './http'
import {
  bestOfLinked,
  createReviewScores,
  gmrDue,
  igdbScoreOfOtherGame,
  igdbScoreRecord,
  linksByApp,
  parseSteamItems,
  pickIgdbMatch,
  RATING_REFRESH_MS,
  ratingDue,
  ratingLookupKey,
  steamAppFor,
  steamItemsUrl,
  steamLinksQuery,
  steamScoreRecord,
  type IgdbRatedGame,
  type ReviewScoresDeps,
  type SteamReviewSummary
} from './review-scores'
import { gmrData } from './test-helpers'

const NOW = Date.parse('2026-11-01T00:00:00Z')
const iso = (ms: number): string => new Date(ms).toISOString()
const unix = (year: number): number => Date.UTC(year, 5, 1) / 1000

function makeGame(
  id: string,
  over: Partial<Game> = {},
  metadata: Partial<GameMetadata> = {}
): Game {
  return {
    id,
    title: id,
    source: 'steam',
    externalId: '100',
    platformId: 'steam',
    metadataStatus: 'done',
    installed: false,
    metadata,
    user: {},
    ...over
  } as unknown as Game
}

function setup(games: Game[]): {
  deps: Omit<ReviewScoresDeps, 'library'> & {
    library: ReviewScoresDeps['library'] & { applyMetadata: ReturnType<typeof vi.fn> }
  }
  value: Settings
} {
  const byId = new Map(games.map((g) => [g.id, g]))
  const value = defaultSettings()
  value.scrapers.igdb = { clientId: 'fake-client-id', clientSecret: 'fake-client-secret' }
  return {
    deps: {
      library: {
        games: () => [...byId.values()],
        getGame: (id: string) => byId.get(id),
        applyMetadata: vi.fn((id: string, update: { metadata?: Partial<GameMetadata> }) => {
          const g = byId.get(id)!
          g.metadata = { ...g.metadata, ...update.metadata }
        })
      },
      settings: { get: () => value },
      log: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() },
      isConfigured: (s) => !!s.scrapers.igdb.clientId && !!s.scrapers.igdb.clientSecret,
      now: () => NOW,
      sleep: vi.fn(async () => {})
    },
    value
  }
}

const steamSummary = (
  percent: number,
  count: number,
  label = 'Very Positive'
): SteamReviewSummary => ({
  percent,
  count,
  score: count >= 10 ? 8 : 0,
  label
})

/** A fake Steam GetItems: summaries by app id. */
function fakeSteam(
  summaries: Record<number, SteamReviewSummary>
): Mock<(appIds: readonly number[]) => Promise<Map<number, SteamReviewSummary>>> {
  return vi.fn(async (appIds: readonly number[]) => {
    const out = new Map<number, SteamReviewSummary>()
    for (const id of appIds) if (summaries[id]) out.set(id, summaries[id])
    return out
  })
}

/** A fake IGDB: Steam links, games by id, and title searches. */
function fakeIgdb(opts: {
  links?: { uid: string; game: number }[]
  games?: IgdbRatedGame[]
  search?: Record<string, IgdbRatedGame[]>
}): Mock<(s: Settings, endpoint: string, body: string) => Promise<unknown>> {
  return vi.fn(async (_s: Settings, endpoint: string, body: string): Promise<unknown> => {
    if (endpoint === 'external_games') {
      const uids = [...body.matchAll(/"(\d+)"/g)].map((m) => m[1])
      return (opts.links ?? []).filter((l) => uids.includes(l.uid))
    }
    const search = body.match(/search "([^"]*)"/)
    if (search) return opts.search?.[search[1]!] ?? []
    const ids = (body.match(/where id = \(([^)]*)\)/)?.[1] ?? '').split(',').map(Number)
    return (opts.games ?? []).filter((g) => ids.includes(g.id))
  })
}

function service(
  deps: ReturnType<typeof setup>['deps'],
  steam: ReturnType<typeof fakeSteam>,
  query: ReturnType<typeof fakeIgdb> = fakeIgdb({}),
  extra: Partial<ReviewScoresDeps> = {}
): ReturnType<typeof createReviewScores> {
  return createReviewScores({
    ...deps,
    steamReviews: steam,
    query: query as ReviewScoresDeps['query'],
    ...extra
  })
}

describe('Steam review summaries', () => {
  it('asks GetItems for the review summaries of up to 100 apps', () => {
    const url = new URL(steamItemsUrl([620, 1245620]))
    expect(url.origin + url.pathname).toBe(
      'https://api.steampowered.com/IStoreBrowseService/GetItems/v1/'
    )
    expect(JSON.parse(url.searchParams.get('input_json')!)).toEqual({
      ids: [{ appid: 620 }, { appid: 1245620 }],
      context: { language: 'english', country_code: 'US' },
      data_request: { include_reviews: true }
    })
  })

  it("reads the store page's All Reviews line, skipping apps without reviews or not on the store", () => {
    // Shape of a real answer (Portal 2, 2026-11-05), trimmed.
    const map = parseSteamItems({
      response: {
        store_items: [
          {
            id: 620,
            appid: 620,
            success: 1,
            reviews: {
              summary_filtered: {
                review_count: 392746,
                percent_positive: 98,
                review_score: 9,
                review_score_label: 'Overwhelmingly Positive'
              }
            }
          },
          { appid: 5, success: 1, reviews: { summary_filtered: { review_count: 0 } } },
          { appid: 6, success: 2 },
          { appid: 7, success: 1 }
        ]
      }
    })
    expect(map.get(620)).toEqual({
      percent: 98,
      count: 392746,
      score: 9,
      label: 'Overwhelmingly Positive'
    })
    expect(map.size).toBe(1)
  })

  it('takes the English summary the store page shows first, else all languages', () => {
    // Monster Hunter Wilds, 2026-11-05: all languages 53% Mixed, English 71% Mostly Positive (the store page's).
    const map = parseSteamItems({
      response: {
        store_items: [
          {
            appid: 2246340,
            success: 1,
            reviews: {
              summary_filtered: {
                review_count: 203985,
                percent_positive: 53,
                review_score: 5,
                review_score_label: 'Mixed'
              },
              summary_language_specific: {
                review_count: 86472,
                percent_positive: 71,
                review_score: 6,
                review_score_label: 'Mostly Positive'
              }
            }
          },
          {
            appid: 9,
            success: 1,
            reviews: {
              summary_filtered: {
                review_count: 40,
                percent_positive: 80,
                review_score: 6,
                review_score_label: 'Mostly Positive'
              },
              summary_language_specific: { review_count: 0 }
            }
          }
        ]
      }
    })
    expect(map.get(2246340)).toEqual({
      percent: 71,
      count: 86472,
      score: 6,
      label: 'Mostly Positive'
    })
    expect(map.get(9)?.percent).toBe(80)
  })

  it('records a Steam score with its count, label and app', () => {
    expect(steamScoreRecord(620, steamSummary(97.6, 1000), 'T', 'k')).toEqual({
      source: 'steam',
      score: 98,
      count: 1000,
      label: 'Very Positive',
      steamAppId: 620,
      via: 'k',
      updatedAt: 'T'
    })
  })
})

describe('igdbScoreRecord', () => {
  it('keeps the IGDB rating rounded with its count, and records the rest as misses', () => {
    expect(igdbScoreRecord({ id: 7, rating: 84.4, rating_count: 120 }, 'T', 'k')).toEqual({
      source: 'igdb',
      score: 84,
      count: 120,
      igdbId: 7,
      via: 'k',
      updatedAt: 'T'
    })
    expect(igdbScoreRecord({ id: 7 }, 'T', 'k', 9)).toEqual({
      igdbId: 7,
      steamAppId: 9,
      via: 'k',
      missedAt: 'T'
    })
    expect(igdbScoreRecord(null, 'T', 'k')).toEqual({ via: 'k', missedAt: 'T' })
  })
})

describe('steamAppFor and ratingDue', () => {
  it("uses another store's game's Steam app found by the Steam tags or the size lookup", () => {
    const gog = makeGame('g', { source: 'gog', externalId: 'x', platformId: 'gog' })
    expect(steamAppFor(gog)).toBeUndefined()
    gog.metadata = { steamTags: { tags: [], appId: 22380 } }
    expect(steamAppFor(gog)).toBe(22380)
    const epic = makeGame('e', { source: 'epic', externalId: 'y', platformId: 'epic' })
    epic.metadata = { storage: { how: 'steam-match', steamAppId: 400, checkedAt: 'T' } }
    expect(steamAppFor(epic)).toBe(400)
  })

  it('reads new games, refreshes after a month, and reads a game again once IGDB is set up', () => {
    const game = makeGame('a', { externalId: '620' })
    expect(ratingDue(game, NOW, true)).toBe(true)
    game.metadata = {
      reviewScore: {
        source: 'steam',
        score: 98,
        via: ratingLookupKey(game, true),
        updatedAt: iso(NOW)
      }
    }
    expect(ratingDue(game, NOW + 1000, true)).toBe(false)
    expect(ratingDue(game, NOW + RATING_REFRESH_MS, true)).toBe(true)
    const miss = makeGame('m', { source: 'gog', externalId: 'm', platformId: 'gog' })
    miss.metadata = { reviewScore: { via: ratingLookupKey(miss, false), missedAt: iso(NOW) } }
    expect(ratingDue(miss, NOW, false)).toBe(false)
    expect(ratingDue(miss, NOW, true)).toBe(true)
  })

  it('reads a miss again at once when the match changes; an IGDB score only when the match names another game', () => {
    const gog = makeGame('g', { source: 'gog', externalId: 'x', platformId: 'gog', title: 'Old' })
    gog.metadata = { sources: { igdb: '1' } }
    gog.metadata.reviewScore = {
      source: 'igdb',
      score: 80,
      via: ratingLookupKey(gog, true),
      updatedAt: iso(NOW)
    }
    expect(ratingDue(gog, NOW, true)).toBe(false)
    // Static: neither its age nor a Steam app found later reads an IGDB score again.
    expect(ratingDue(gog, NOW + 5 * RATING_REFRESH_MS, true)).toBe(false)
    expect(
      ratingDue(
        { ...gog, metadata: { ...gog.metadata, steamTags: { tags: [], appId: 9 } } },
        NOW,
        true
      )
    ).toBe(false)
    // Another IGDB match (the user's Fix match): the score is of the old game, so it is read again.
    gog.metadata = { ...gog.metadata, sources: { igdb: '2' } }
    expect(ratingDue(gog, NOW, true)).toBe(true)
    expect(ratingDue(gog, NOW, false)).toBe(false)
    gog.metadata.reviewScore = { via: ratingLookupKey(gog, true), missedAt: iso(NOW) }
    gog.metadata = { ...gog.metadata, sources: { igdb: '3' } }
    expect(ratingDue(gog, NOW, true)).toBe(true)
    gog.metadata = { ...gog.metadata, steamTags: { tags: [], appId: 5 } }
    gog.metadata.reviewScore = { via: ratingLookupKey(gog, true), missedAt: iso(NOW) }
    expect(ratingDue(gog, NOW, true)).toBe(false)
    gog.user = { titleOverride: 'New' }
    expect(ratingDue(gog, NOW, true)).toBe(false)
    expect(ratingDue(makeGame('p', { metadataStatus: 'pending' }), NOW, true)).toBe(true)
  })
})

describe('IGDB matching', () => {
  const game = (id: number, name: string, year: number, game_type = 0): IgdbRatedGame => ({
    id,
    name,
    first_release_date: unix(year),
    game_type
  })

  it('takes the game of that name and year, not a remake or a sequel', () => {
    const results = [
      game(2, 'Dead Space', 2023, 8),
      game(1, 'Dead Space', 2008),
      game(3, 'Dead Space 2', 2011)
    ]
    expect(pickIgdbMatch('Dead Space', 2008, results)?.id).toBe(1)
    expect(pickIgdbMatch('Dead Space', 2023, results)?.id).toBe(2)
    expect(pickIgdbMatch('Celeste', 2018, [game(9, 'Hollow Knight', 2017)])).toBeNull()
  })

  it('takes the name without its subtitle (a short ROM title) only for a main game within a year', () => {
    const mercs = [game(5, 'Mercenaries: Playground of Destruction', 2005)]
    expect(pickIgdbMatch('Mercenaries', 2005, mercs)?.id).toBe(5)
    // Regions release a year apart.
    expect(pickIgdbMatch('Mercenaries', 2006, mercs)?.id).toBe(5)
    // No year to go by, or one two years off: not convincing.
    expect(pickIgdbMatch('Mercenaries', undefined, mercs)).toBeNull()
    expect(pickIgdbMatch('Mercenaries', 2007, mercs)).toBeNull()
    // A DLC or a bundle named "<title>: <subtitle>" is never the game of that title.
    expect(
      pickIgdbMatch('Borderlands 2', 2012, [
        game(8, "Borderlands 2: Captain Scarlett and Her Pirate's Booty", 2012, 1)
      ])
    ).toBeNull()
    expect(pickIgdbMatch('Mercenaries', 2005, [game(9, 'Mercenaries: Pack', 2005, 3)])).toBeNull()
    expect(pickIgdbMatch('Doom', 1993, [game(6, 'Doom: The Dark Ages', 2025)])).toBeNull()
    expect(pickIgdbMatch('Halo', 2001, [game(7, 'Halo - Combat Evolved', 2001)])?.id).toBe(7)
  })

  it('asks external_games one row per Steam link, and picks the main game with a rating', () => {
    expect(steamLinksQuery([620, 440])).toBe(
      'fields uid,game; where uid = ("620","440") & external_game_source = 1; limit 500;'
    )
    expect(
      linksByApp([
        { uid: '620', game: 72 },
        { uid: '620', game: 99 },
        { uid: 'x', game: 1 }
      ]).get(620)
    ).toEqual([72, 99])
    const bundle: IgdbRatedGame = { id: 1, game_type: 3, rating: 90, rating_count: 900 }
    const edition: IgdbRatedGame = { id: 2, game_type: 0 }
    const main: IgdbRatedGame = { id: 3, game_type: 0, rating: 88, rating_count: 500 }
    expect(bestOfLinked([bundle, edition, main])?.id).toBe(3)
    expect(bestOfLinked([])).toBeNull()
  })
})

describe('createReviewScores', () => {
  it('scores games from Steam first, and from IGDB the ones Steam has no score for', async () => {
    const portal = makeGame('portal', { externalId: '620' })
    const tiny = makeGame('tiny', { externalId: '700' })
    const epicOnSteam = makeGame(
      'epic-hades',
      { source: 'epic', externalId: 'e1', platformId: 'epic', title: 'Hades' },
      { steamTags: { tags: [], appId: 1145360 } }
    )
    const gogOnly = makeGame(
      'gog-only',
      { source: 'gog', externalId: 'g1', platformId: 'gog', title: 'Exclusive' },
      { releaseDate: '2020-01-01' }
    )
    const { deps } = setup([portal, tiny, epicOnSteam, gogOnly])
    const steam = fakeSteam({
      620: steamSummary(98, 392746, 'Overwhelmingly Positive'),
      700: steamSummary(100, 3, '3 user reviews'),
      1145360: steamSummary(98, 280000, 'Overwhelmingly Positive')
    })
    const query = fakeIgdb({
      links: [{ uid: '700', game: 70 }],
      games: [{ id: 70, rating: 72, rating_count: 40, game_type: 0 }],
      search: {
        Exclusive: [
          {
            id: 5,
            name: 'Exclusive',
            rating: 81.2,
            rating_count: 15,
            first_release_date: unix(2020),
            game_type: 0
          }
        ]
      }
    })
    const s = service(deps, steam, query)
    s.kick()
    await s.idle()
    expect(steam).toHaveBeenCalledTimes(1)
    expect(portal.metadata.reviewScore).toMatchObject({ source: 'steam', score: 98, count: 392746 })
    expect(epicOnSteam.metadata.reviewScore).toMatchObject({
      source: 'steam',
      score: 98,
      steamAppId: 1145360
    })
    // Three Steam reviews make no Steam score: IGDB's rating instead.
    expect(tiny.metadata.reviewScore).toMatchObject({
      source: 'igdb',
      score: 72,
      igdbId: 70,
      steamAppId: 700
    })
    expect(gogOnly.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 81, igdbId: 5 })
    const calls = steam.mock.calls.length + query.mock.calls.length
    s.kick()
    await s.idle()
    expect(steam.mock.calls.length + query.mock.calls.length).toBe(calls)
  })

  it('asks Steam 100 apps at a time', async () => {
    const games = Array.from({ length: 250 }, (_, i) =>
      makeGame(`s${i}`, { externalId: String(1000 + i) })
    )
    const { deps } = setup(games)
    const steam = fakeSteam(
      Object.fromEntries(games.map((_, i) => [1000 + i, steamSummary(90, 50)]))
    )
    const s = service(deps, steam)
    s.kick()
    await s.idle()
    expect(steam.mock.calls.map(([ids]) => ids.length)).toEqual([100, 100, 50])
    expect(games.every((g) => g.metadata.reviewScore?.score === 90)).toBe(true)
  })

  it('still scores from Steam without IGDB, and reads the rest once IGDB is set up', async () => {
    const portal = makeGame('portal', { externalId: '620' })
    const gog = makeGame('gog', {
      source: 'gog',
      externalId: 'g',
      platformId: 'gog',
      title: 'Exclusive'
    })
    const { deps, value } = setup([portal, gog])
    value.scrapers.igdb = { clientId: 'fake-client-id', clientSecret: '' }
    const steam = fakeSteam({ 620: steamSummary(98, 1000) })
    const query = fakeIgdb({
      search: { Exclusive: [{ id: 5, name: 'Exclusive', rating: 80, rating_count: 9 }] }
    })
    const s = service(deps, steam, query)
    s.kick()
    await s.idle()
    expect(portal.metadata.reviewScore?.score).toBe(98)
    expect(gog.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW) })
    expect(query).not.toHaveBeenCalled()
    const off = (deps.log.info as Mock).mock.calls.filter(([m]) => /are off/.test(String(m)))
    expect(off).toHaveLength(1)
    value.scrapers.igdb = { clientId: 'fake-client-id', clientSecret: 'fake-client-secret' }
    s.kick()
    await s.idle()
    expect(gog.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 80 })
    // A Steam score does not depend on IGDB: Portal is not read again.
    expect(steam).toHaveBeenCalledTimes(1)
  })

  it('reads installed games first in the IGDB searches, and reports its progress', async () => {
    const a = makeGame('a', { source: 'gog', externalId: 'a', platformId: 'gog', title: 'Alpha' })
    const b = makeGame('b', {
      source: 'gog',
      externalId: 'b',
      platformId: 'gog',
      title: 'Beta',
      installed: true
    })
    const { deps } = setup([a, b])
    const query = fakeIgdb({
      search: {
        Alpha: [{ id: 1, name: 'Alpha', rating: 70, rating_count: 5 }],
        Beta: [{ id: 2, name: 'Beta', rating: 75, rating_count: 5 }]
      }
    })
    const reports: RatingsProgress[] = []
    const s = service(deps, fakeSteam({}), query, { onProgress: (p) => reports.push(p) })
    s.kick()
    await s.idle()
    const searches = query.mock.calls.map(([, , body]) => body.match(/search "([^"]*)"/)?.[1])
    expect(searches).toEqual(['Beta', 'Alpha'])
    expect(reports[0]).toEqual({ done: 0, total: 2, stage: 'steam' })
    expect(reports).toContainEqual({ done: 0, total: 2, stage: 'igdb' })
    expect(reports.at(-1)).toEqual({ done: 0, total: 0, stage: 'steam' })
    const lines = (deps.log.info as Mock).mock.calls.map(([m]) => String(m))
    expect(lines.at(-1)).toBe(
      'review scores: 2 of 2 game(s) have one now (0 from Steam, 2 from IGDB)'
    )
  })

  it('drops an answer when the game is matched to IGDB while its title search is in flight', async () => {
    const epic = makeGame('prey', {
      source: 'epic',
      externalId: 'e1',
      platformId: 'epic',
      title: 'Prey'
    })
    const { deps } = setup([epic])
    const inner = fakeIgdb({
      games: [{ id: 2017, rating: 84, rating_count: 300, game_type: 0 }],
      search: { Prey: [{ id: 2006, name: 'Prey', rating: 70, rating_count: 50, game_type: 0 }] }
    })
    const query = vi.fn(async (s: Settings, endpoint: string, body: string) => {
      const out = await inner(s, endpoint, body)
      if (/search "/.test(body)) epic.metadata = { ...epic.metadata, sources: { igdb: '2017' } }
      return out
    })
    const s = service(deps, fakeSteam({}), query as ReturnType<typeof fakeIgdb>)
    s.kick()
    await s.idle()
    expect(epic.metadata.reviewScore).toBeUndefined()
    s.kick()
    await s.idle()
    expect(epic.metadata.reviewScore).toMatchObject({ score: 84, igdbId: 2017 })
  })

  it('stops IGDB for refused credentials, keeping the Steam scores', async () => {
    const portal = makeGame('portal', { externalId: '620' })
    const gog = makeGame('gog', { source: 'gog', externalId: 'g', platformId: 'gog', title: 'X' })
    const { deps } = setup([portal, gog])
    const query = vi.fn(async () => {
      throw new HttpError('IGDB: invalid client id or secret', {
        status: 400,
        url: 'https://id.twitch.tv/oauth2/token'
      })
    })
    const s = service(
      deps,
      fakeSteam({ 620: steamSummary(90, 100) }),
      query as ReturnType<typeof fakeIgdb>
    )
    s.kick()
    await s.idle()
    expect(portal.metadata.reviewScore?.score).toBe(90)
    expect(gog.metadata.reviewScore).toBeUndefined()
    s.kick()
    await s.idle()
    expect(query).toHaveBeenCalledTimes(1)
    // Refused: the game is recorded as having no score until the credentials change.
    expect(gog.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW) })
  })

  it('asks IGDB nothing while the login is rejected, and fills only the games without a score once it works', async () => {
    const scored = makeGame(
      'scored',
      { source: 'gog', externalId: 's', platformId: 'gog', title: 'Scored' },
      {
        reviewScore: {
          source: 'igdb',
          score: 70,
          igdbId: 7,
          via: 'title:Scored',
          updatedAt: iso(NOW - 1000)
        }
      }
    )
    const edited = makeGame('edited', {
      source: 'gog',
      externalId: 'e',
      platformId: 'gog',
      title: 'Edited',
      user: { metadataEdits: { reviewScore: { score: 55 } } }
    } as Partial<Game>)
    const missing = makeGame('missing', {
      source: 'rom',
      externalId: 'Mercenaries.iso',
      platformId: 'xbox',
      title: 'Mercenaries: Playground of Destruction'
    })
    const { deps, value } = setup([scored, edited, missing])
    let rejected = true
    const query = fakeIgdb({
      search: {
        'Mercenaries: Playground of Destruction': [
          { id: 9, name: 'Mercenaries: Playground of Destruction', rating: 78, rating_count: 40 }
        ],
        Edited: [{ id: 10, name: 'Edited', rating: 90, rating_count: 5 }]
      }
    })
    const s = service(deps, fakeSteam({}), query, { loginRejected: () => rejected })
    s.kick()
    await s.idle()
    expect(query).not.toHaveBeenCalled()
    expect(missing.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW) })
    // Working credentials saved (the app lifts the refusal and kicks the service): only the game without a score.
    rejected = false
    value.scrapers.igdb = { clientId: 'fake-client-id', clientSecret: 'new-secret' }
    s.kick()
    await s.idle()
    expect(missing.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 78, igdbId: 9 })
    expect(scored.metadata.reviewScore?.score).toBe(70)
    // The user's own score is what the game shows: never looked up, never written under it.
    expect(edited.metadata.reviewScore).toBeUndefined()
    const searched = query.mock.calls.map(([, , body]) => body)
    expect(searched).toHaveLength(1)
    expect(searched[0]).toMatch(/search "Mercenaries: Playground of Destruction"/)
    // Xbox's IGDB platform (11) narrows the search.
    expect(searched[0]).toMatch(/where platforms = \(11\);/)
  })

  it('leaves a kept IGDB score alone on every pass while the login is refused, and reads it again once IGDB works', async () => {
    const portal = makeGame('portal', { externalId: '620' })
    const { deps } = setup([portal])
    portal.metadata.reviewScore = {
      source: 'igdb',
      score: 70,
      steamAppId: 620,
      via: ratingLookupKey(portal, true),
      updatedAt: iso(NOW - RATING_REFRESH_MS * 2)
    }
    const steam = fakeSteam({ 620: steamSummary(90, 3) })
    const query = fakeIgdb({ search: {} })
    const s = service(deps, steam, query, { loginRejected: () => true })
    for (let i = 0; i < 3; i++) {
      s.kick()
      await s.idle()
    }
    // Not due while refused (not even by its age): Steam is not asked again and again, and the score stays.
    expect(steam).not.toHaveBeenCalled()
    expect(query).not.toHaveBeenCalled()
    expect(portal.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 70 })
    expect(ratingDue(portal, NOW, false)).toBe(false)
    // An IGDB score is static: once IGDB can be asked, the old score is still not read again by its age.
    expect(ratingDue(portal, NOW, true)).toBe(false)
    // A Refresh asked meanwhile waits for IGDB, then reads it.
    s.refreshIgdb(['portal'])
    await s.idle()
    expect(steam).not.toHaveBeenCalled()
    expect(ratingDue(portal, NOW, false)).toBe(false)
    expect(ratingDue(portal, NOW, true)).toBe(true)
  })

  it('"Refresh missing" looks up again the games without a score, and only those', async () => {
    const gog = (id: string, title: string): Partial<Game> => ({
      source: 'gog',
      externalId: id,
      platformId: 'gog',
      title
    })
    const missed = makeGame('m', gog('m', 'Mercenaries'))
    missed.metadata.reviewScore = {
      via: ratingLookupKey(missed, true),
      missedAt: iso(NOW - 24 * 60 * 60 * 1000)
    }
    const edited = makeGame('e', gog('e', 'Edited'))
    edited.metadata.reviewScore = { via: ratingLookupKey(edited, true), missedAt: iso(NOW - 1000) }
    edited.user = { metadataEdits: { reviewScore: { source: 'igdb', score: 50 } } } as Game['user']
    const scored = makeGame('s', gog('s', 'Scored'), {
      reviewScore: {
        source: 'igdb',
        score: 77,
        igdbId: 3,
        via: 'title:Scored',
        updatedAt: iso(NOW - 1000)
      }
    })
    const { deps } = setup([missed, edited, scored])
    const query = fakeIgdb({
      search: {
        Mercenaries: [{ id: 9, name: 'Mercenaries', rating: 74, rating_count: 20 }],
        Edited: [{ id: 10, name: 'Edited', rating: 60, rating_count: 20 }],
        Scored: [{ id: 3, name: 'Scored', rating: 90, rating_count: 20 }]
      }
    })
    const s = service(deps, fakeSteam({}), query)
    // A miss a day old waits a month on its own.
    s.kick()
    await s.idle()
    expect(query).not.toHaveBeenCalled()

    s.refreshMissing()
    await s.idle()
    const searches = query.mock.calls.map(([, , body]) => body.match(/search "([^"]*)"/)?.[1])
    expect(searches).toEqual(['Mercenaries'])
    expect(missed.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 74 })
    expect(missed.metadata.reviewScore?.refreshAt).toBeUndefined()
    expect(scored.metadata.reviewScore?.score).toBe(77)
    expect(edited.metadata.reviewScore?.score).toBeUndefined()

    // Done: a second pass reads nothing.
    query.mockClear()
    s.kick()
    await s.idle()
    expect(query).not.toHaveBeenCalled()
  })

  it('"Refresh missing" while IGDB is not set up: the miss is written again, not looked up in a loop', async () => {
    const missed = makeGame('m', {
      source: 'gog',
      externalId: 'm',
      platformId: 'gog',
      title: 'Gone'
    })
    const { deps, value } = setup([missed])
    value.scrapers.igdb = { clientId: '', clientSecret: '' }
    missed.metadata.reviewScore = {
      via: ratingLookupKey(missed, false),
      missedAt: iso(NOW - 1000)
    }
    const s = service(deps, fakeSteam({}))
    s.refreshMissing()
    await s.idle()
    expect(missed.metadata.reviewScore?.refreshAt).toBeUndefined()
    expect(missed.metadata.reviewScore?.score).toBeUndefined()
    deps.library.applyMetadata.mockClear()
    s.kick()
    await s.idle()
    expect(deps.library.applyMetadata).not.toHaveBeenCalled()
  })

  it('reads an IGDB score again only on Refresh: the one game, or every game for Refresh all', async () => {
    const scored = (id: string, title: string, score: number): Game =>
      makeGame(
        id,
        { source: 'gog', externalId: id, platformId: 'gog', title },
        {
          reviewScore: {
            source: 'igdb',
            score,
            igdbId: score,
            via: `title:${title}`,
            updatedAt: iso(NOW - 3 * RATING_REFRESH_MS)
          }
        }
      )
    const a = scored('a', 'Alpha', 60)
    const b = scored('b', 'Beta', 61)
    const steamGame = makeGame(
      'portal',
      { externalId: '620' },
      {
        reviewScore: {
          source: 'steam',
          score: 90,
          via: 'steam:620|igdb:',
          updatedAt: iso(NOW - RATING_REFRESH_MS)
        }
      }
    )
    const { deps } = setup([a, b, steamGame])
    steamGame.metadata.reviewScore!.via = ratingLookupKey(steamGame, true)
    const query = vi.fn(async (_s: Settings, _endpoint: string, body: string) => {
      const ids = [...body.matchAll(/\d+/g)].map((m) => Number(m[0]))
      return [60, 61]
        .filter((id) => ids.includes(id))
        .map((id) => ({ id, rating: id + 20, rating_count: 9 }))
    })
    const steam = fakeSteam({ 620: steamSummary(95, 300) })
    const s = service(deps, steam, query as unknown as ReturnType<typeof fakeIgdb>)
    s.kick()
    await s.idle()
    // Months old, not read again: only the month-old Steam score is.
    expect(query).not.toHaveBeenCalled()
    expect(steam).toHaveBeenCalledTimes(1)
    expect(steamGame.metadata.reviewScore?.score).toBe(95)
    expect(a.metadata.reviewScore?.score).toBe(60)

    // The game's own Refresh: that game only, once its refresh's scrape is over.
    a.metadataStatus = 'pending'
    s.refreshIgdb(['a'])
    await s.idle()
    expect(query).not.toHaveBeenCalled()
    a.metadataStatus = 'done'
    s.kick()
    await s.idle()
    expect(a.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 80 })
    expect(a.metadata.reviewScore?.refreshAt).toBeUndefined()
    expect(b.metadata.reviewScore?.score).toBe(61)
    query.mockClear()
    s.kick()
    await s.idle()
    expect(query).not.toHaveBeenCalled()

    // Refresh all metadata: every IGDB score.
    const later = NOW + 60_000
    deps.now = () => later
    const s2 = service(deps, steam, query as unknown as ReturnType<typeof fakeIgdb>)
    s2.refreshIgdb()
    await s2.idle()
    expect(b.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 81 })
    expect(a.metadata.reviewScore?.updatedAt).toBe(iso(later))
    query.mockClear()
    s2.kick()
    await s2.idle()
    expect(query).not.toHaveBeenCalled()
  })

  it('keeps an IGDB score when its refresh finds none, and keeps the refresh while IGDB cannot be reached', async () => {
    const game = makeGame(
      'g',
      { source: 'gog', externalId: 'g', platformId: 'gog', title: 'Gone' },
      {
        reviewScore: {
          source: 'igdb',
          score: 77,
          count: 12,
          via: 'title:Gone',
          updatedAt: iso(NOW - 1000)
        }
      }
    )
    const { deps } = setup([game])
    let down = true
    const query = vi.fn(async (): Promise<unknown[]> => {
      if (down) throw new HttpError('HTTP 503', { status: 503, url: 'https://api.igdb.com/v4' })
      return []
    })
    const s = service(deps, fakeSteam({}), query as unknown as ReturnType<typeof fakeIgdb>)
    s.refreshIgdb(['g'])
    await s.idle()
    // IGDB not answering: nothing written, the refresh still asked.
    expect(game.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 77 })
    expect(game.metadata.reviewScore?.refreshAt).toBe(iso(NOW))
    expect(ratingDue(game, NOW, true)).toBe(true)
    down = false
    s.kick()
    await s.idle()
    // IGDB answers without the game: the old score stays and the refresh is done.
    expect(game.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 77, count: 12 })
    expect(game.metadata.reviewScore?.refreshAt).toBeUndefined()
    expect(game.metadata.reviewScore?.missedAt).toBeUndefined()
    expect(ratingDue(game, NOW, true)).toBe(false)
  })

  it('reads an IGDB score again when the game is matched to another IGDB game, and drops it when that one has none', async () => {
    const game = makeGame(
      'g',
      { source: 'gog', externalId: 'g', platformId: 'gog', title: 'Wrong' },
      { sources: { igdb: '1' } }
    )
    game.metadata.reviewScore = {
      source: 'igdb',
      score: 90,
      igdbId: 1,
      via: ratingLookupKey(game, true),
      updatedAt: iso(NOW - 1000)
    }
    const { deps } = setup([game])
    const query = fakeIgdb({ games: [{ id: 2, game_type: 0 }] })
    const s = service(deps, fakeSteam({}), query)
    s.kick()
    await s.idle()
    // Static while the match stays.
    expect(query).not.toHaveBeenCalled()
    // The user picks the right game (Fix match): IGDB has no rating for it, so the wrong game's 90 goes.
    game.metadata = { ...game.metadata, sources: { igdb: '2' } }
    expect(igdbScoreOfOtherGame(game, game.metadata.reviewScore!)).toBe(true)
    s.kick()
    await s.idle()
    expect(game.metadata.reviewScore?.score).toBeUndefined()
    expect(game.metadata.reviewScore).toMatchObject({ igdbId: 2, missedAt: iso(NOW) })
    // A score read with the new match is the game's own again.
    const rated = makeGame(
      'r',
      { source: 'gog', externalId: 'r', platformId: 'gog', title: 'Right' },
      { sources: { igdb: '3' } }
    )
    rated.metadata.reviewScore = {
      source: 'igdb',
      score: 70,
      igdbId: 1,
      via: ratingLookupKey(rated, true)
    }
    expect(igdbScoreOfOtherGame(rated, rated.metadata.reviewScore)).toBe(false)
    // Found by its title (no match then), later matched to that same IGDB game: still its own.
    const titled = makeGame(
      't',
      { source: 'gog', externalId: 't', platformId: 'gog', title: 'T' },
      { sources: { igdb: '8' } }
    )
    titled.metadata.reviewScore = { source: 'igdb', score: 60, igdbId: 8, via: 'title:T' }
    expect(igdbScoreOfOtherGame(titled, titled.metadata.reviewScore)).toBe(false)
    titled.metadata.reviewScore = { ...titled.metadata.reviewScore, igdbId: 9 }
    expect(igdbScoreOfOtherGame(titled, titled.metadata.reviewScore)).toBe(true)
  })

  it('keeps "Refresh all" in its state file across runs', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'playout-review-scores-'))
    try {
      const file = join(dir, 'review-scores.json')
      const game = makeGame(
        'g',
        { source: 'gog', externalId: 'g', platformId: 'gog', title: 'Kept' },
        {
          reviewScore: {
            source: 'igdb',
            score: 50,
            via: 'title:Kept',
            updatedAt: iso(NOW - 1000)
          }
        }
      )
      const { deps } = setup([game])
      // IGDB off: the refresh waits for it.
      const first = service({ ...deps, stateFile: file }, fakeSteam({}), fakeIgdb({}), {
        loginRejected: () => true
      })
      first.refreshIgdb()
      await first.idle()
      expect(JSON.parse(readFileSync(file, 'utf8'))).toEqual({ igdbRefreshAllAt: iso(NOW) })
      expect(game.metadata.reviewScore?.score).toBe(50)
      const query = fakeIgdb({ search: { Kept: [{ id: 4, name: 'Kept', rating: 52 }] } })
      const next = service({ ...deps, stateFile: file }, fakeSteam({}), query)
      next.kick()
      await next.idle()
      expect(game.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 52 })
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  it('lifts its own refusal when told the same credentials work again (igdbAccepted)', async () => {
    const gog = makeGame('gog', { source: 'gog', externalId: 'g', platformId: 'gog', title: 'X' })
    const { deps } = setup([gog])
    let refuse = true
    const query = vi.fn(async (): Promise<unknown> => {
      if (refuse)
        throw new HttpError('IGDB: invalid client id or secret', {
          status: 403,
          url: 'https://id.twitch.tv/oauth2/token'
        })
      return [{ id: 3, name: 'X', rating: 66, rating_count: 3 }]
    })
    const s = service(deps, fakeSteam({}), query as ReturnType<typeof fakeIgdb>)
    s.kick()
    await s.idle()
    s.kick()
    await s.idle()
    expect(query).toHaveBeenCalledTimes(1)
    expect(gog.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW) })
    refuse = false
    s.igdbAccepted()
    await s.idle()
    expect(gog.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 66 })
  })

  it('goes on with IGDB when Steam refuses the request, leaving the Steam games for next time', async () => {
    const portal = makeGame('portal', { externalId: '620' })
    const gog = makeGame('gog', {
      source: 'gog',
      externalId: 'g',
      platformId: 'gog',
      title: 'Exclusive'
    })
    const { deps } = setup([portal, gog])
    const steam = vi.fn(async (): Promise<Map<number, SteamReviewSummary>> => {
      throw new HttpError('HTTP 400', { status: 400, url: 'https://api.steampowered.com/' })
    })
    const query = fakeIgdb({
      search: { Exclusive: [{ id: 5, name: 'Exclusive', rating: 80, rating_count: 9 }] }
    })
    const s = service(deps, steam as ReturnType<typeof fakeSteam>, query)
    s.kick()
    await s.idle()
    expect(steam).toHaveBeenCalledTimes(1)
    expect(deps.sleep).not.toHaveBeenCalled()
    expect(gog.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 80 })
    expect(portal.metadata.reviewScore).toBeUndefined()
    expect(ratingDue(portal, NOW, true)).toBe(true)
  })

  it('counts its progress forward only, from Steam into IGDB', async () => {
    const games = [
      makeGame('a', { externalId: '1' }),
      makeGame('b', { externalId: '2' }),
      makeGame('c', { externalId: '3' }),
      makeGame('d', { source: 'gog', externalId: 'd', platformId: 'gog', title: 'Delta' })
    ]
    const { deps } = setup(games)
    const reports: RatingsProgress[] = []
    const s = service(
      deps,
      fakeSteam({ 1: steamSummary(90, 100), 2: steamSummary(100, 2) }),
      fakeIgdb({ search: { Delta: [{ id: 4, name: 'Delta', rating: 70, rating_count: 3 }] } }),
      { onProgress: (p) => reports.push(p) }
    )
    s.kick()
    await s.idle()
    const dones = reports.filter((r) => r.total > 0).map((r) => r.done)
    expect(dones).toEqual([...dones].sort((x, y) => x - y))
  })

  it('pauses while Steam does not answer and gives up after two pauses, writing nothing', async () => {
    const { deps } = setup([makeGame('a', { externalId: '620' })])
    const steam = vi.fn(async (): Promise<Map<number, SteamReviewSummary>> => {
      throw new HttpError('HTTP 503', { status: 503, url: 'https://api.steampowered.com/' })
    })
    const reports: RatingsProgress[] = []
    const s = service(deps, steam as ReturnType<typeof fakeSteam>, fakeIgdb({}), {
      onProgress: (p) => reports.push(p)
    })
    s.kick()
    await s.idle()
    expect(steam).toHaveBeenCalledTimes(9)
    expect(deps.sleep).toHaveBeenCalledTimes(2)
    expect(deps.library.applyMetadata).not.toHaveBeenCalled()
    expect(reports.some((r) => r.paused)).toBe(true)
    expect(reports.at(-1)?.total).toBe(0)
  })

  it('records a title IGDB cannot search for as not found and carries on', async () => {
    const odd = makeGame('odd', { source: 'gog', externalId: 'g', platformId: 'gog', title: 'Odd' })
    const fine = makeGame('fine', {
      source: 'gog',
      externalId: 'h',
      platformId: 'gog',
      title: 'Hades'
    })
    const { deps } = setup([odd, fine])
    const query = vi.fn(async (_s: Settings, _e: string, body: string): Promise<unknown> => {
      if (body.includes('search "Odd"'))
        throw new HttpError('IGDB: unexpected response (HTTP 400)', {
          status: 400,
          url: 'https://api.igdb.com/v4/games'
        })
      return [{ id: 1, name: 'Hades', rating: 90, rating_count: 5, game_type: 0 }]
    })
    const s = service(deps, fakeSteam({}), query as ReturnType<typeof fakeIgdb>)
    s.kick()
    await s.idle()
    expect(odd.metadata.reviewScore).toEqual({ via: 'title:Odd', missedAt: iso(NOW) })
    expect(fine.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 90, igdbId: 1 })
  })
})

describe('Game Mag Ratings for ROM games', () => {
  // Super Mario World: 8 magazine reviews, avg 95.125, median 97.5 -> Final Score 96.3125 -> 96.
  const INDEX = buildGmrIndex(
    gmrData([
      {
        name: 'Super Mario World',
        plat: 'SNES',
        d: 7629,
        y: 1990,
        reviews: [99, 99, 98, 98, 97, 83, 91, 96]
      },
      { name: 'Chrono Trigger', plat: 'SNES', d: 9200, y: 1995, reviews: [90, 92, 94] }
    ])
  )
  const gmrOk = (): GmrSource & { get: Mock<() => Promise<GmrIndex | null>> } => ({
    get: vi.fn(async () => INDEX),
    trim: vi.fn(),
    dispose: vi.fn()
  })
  const gmrDown = (): GmrSource & { get: Mock<() => Promise<GmrIndex | null>> } => ({
    get: vi.fn(async () => null),
    trim: vi.fn(),
    dispose: vi.fn()
  })
  const romGame = (
    id: string,
    title: string,
    over: Partial<Game> = {},
    metadata: Partial<GameMetadata> = {}
  ): Game =>
    makeGame(
      id,
      { source: 'rom', platformId: 'snes', externalId: `snes/${title}.sfc`, title, ...over },
      metadata
    )
  const igdbRecord = (
    title: string,
    score: number,
    at = NOW - 3 * RATING_REFRESH_MS
  ): NonNullable<GameMetadata['reviewScore']> => ({
    source: 'igdb' as const,
    score,
    igdbId: score,
    via: `title:${title}`,
    updatedAt: iso(at)
  })

  it('scores a new ROM game from Game Mag Ratings, without asking IGDB', async () => {
    const smw = romGame('smw', 'Super Mario World')
    const { deps } = setup([smw])
    const query = fakeIgdb({})
    const gmr = gmrOk()
    const s = service(deps, fakeSteam({}), query, { gmr })
    s.kick()
    await s.idle()
    expect(smw.metadata.reviewScore).toEqual({
      source: 'gmr',
      score: 96,
      count: 8,
      gmrUvlId: 1000,
      via: 'title:Super Mario World',
      gmrAt: iso(NOW),
      updatedAt: iso(NOW)
    })
    expect(query).not.toHaveBeenCalled()
    expect(gmr.get).toHaveBeenCalledTimes(1)
  })

  it('takes IGDB for a ROM game Game Mag Ratings does not have, marked as asked; nothing on the next pass', async () => {
    const hit = romGame('hit', 'Obscure Hit')
    const miss = romGame('miss', 'Obscure Miss')
    const { deps } = setup([hit, miss])
    const query = fakeIgdb({
      search: { 'Obscure Hit': [{ id: 5, name: 'Obscure Hit', rating: 70, rating_count: 4 }] }
    })
    const s = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    s.kick()
    await s.idle()
    expect(hit.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 70, gmrAt: iso(NOW) })
    expect(miss.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW), gmrAt: iso(NOW) })
    expect(miss.metadata.reviewScore?.score).toBeUndefined()
    query.mockClear()
    deps.library.applyMetadata.mockClear()
    s.kick()
    await s.idle()
    expect(query).not.toHaveBeenCalled()
    expect(deps.library.applyMetadata).not.toHaveBeenCalled()
  })

  it('looks a ROM game scored by IGDB before up once: Game Mag Ratings replaces the score, else it stays', async () => {
    const found = romGame(
      'found',
      'Super Mario World',
      {},
      { reviewScore: igdbRecord('Super Mario World', 80) }
    )
    const kept = romGame('kept', 'Obscure Hit', {}, { reviewScore: igdbRecord('Obscure Hit', 70) })
    const { deps } = setup([found, kept])
    const query = fakeIgdb({})
    const s = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    s.kick()
    await s.idle()
    expect(found.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 96, gmrAt: iso(NOW) })
    expect(kept.metadata.reviewScore).toMatchObject({
      source: 'igdb',
      score: 70,
      updatedAt: iso(NOW - 3 * RATING_REFRESH_MS),
      gmrAt: iso(NOW),
      gmrOnce: true
    })
    expect(query).not.toHaveBeenCalled()
    deps.library.applyMetadata.mockClear()
    s.kick()
    await s.idle()
    expect(deps.library.applyMetadata).not.toHaveBeenCalled()
  })

  it('keeps a Game Mag Ratings score static; Refresh and "Refresh all" read it again', async () => {
    const old = iso(NOW - 2 * RATING_REFRESH_MS)
    const smw = romGame(
      'smw',
      'Super Mario World',
      {},
      {
        reviewScore: {
          source: 'gmr',
          score: 50,
          count: 1,
          via: 'title:Super Mario World',
          gmrAt: old,
          updatedAt: old
        }
      }
    )
    const { deps } = setup([smw])
    let clock = NOW
    const gmr = gmrOk()
    const s = service(deps, fakeSteam({}), fakeIgdb({}), { gmr, now: () => clock })
    s.kick()
    await s.idle()
    expect(smw.metadata.reviewScore?.score).toBe(50)
    expect(gmr.get).not.toHaveBeenCalled()
    s.refreshIgdb(['smw'])
    await s.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 96, gmrAt: iso(NOW) })
    expect(smw.metadata.reviewScore?.refreshAt).toBeUndefined()
    smw.metadata.reviewScore!.score = 40
    clock = NOW + 60_000
    s.refreshIgdb()
    await s.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 96, gmrAt: iso(clock) })
  })

  it('drops a Game Mag Ratings score its refresh no longer finds (a new title): IGDB, else a miss', async () => {
    const old = iso(NOW - 2 * RATING_REFRESH_MS)
    const record = (title: string): NonNullable<GameMetadata['reviewScore']> => ({
      source: 'gmr',
      score: 80,
      count: 3,
      via: `title:${title}`,
      gmrAt: old,
      updatedAt: old
    })
    const lost = romGame('lost', 'Lost Game', {}, { reviewScore: record('Lost Game') })
    const moved = romGame('moved', 'Moved Game', {}, { reviewScore: record('Moved Game') })
    const { deps } = setup([lost, moved])
    const query = fakeIgdb({
      search: { 'Moved Game': [{ id: 8, name: 'Moved Game', rating: 75, rating_count: 3 }] }
    })
    const s = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    s.refreshIgdb(['lost', 'moved'])
    await s.idle()
    // Another game's score is worse than none.
    expect(lost.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW), gmrAt: iso(NOW) })
    expect(lost.metadata.reviewScore?.score).toBeUndefined()
    expect(lost.metadata.reviewScore?.source).toBeUndefined()
    expect(lost.metadata.reviewScore?.refreshAt).toBeUndefined()
    expect(moved.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 75, gmrAt: iso(NOW) })
  })

  it("drops a Game Mag Ratings score after the user's new title no longer matches, also with IGDB off", async () => {
    const old = iso(NOW - 2 * RATING_REFRESH_MS)
    // Matched by its old title; the user then set the real one, which GMR does not have.
    const fixed = romGame(
      'fixed',
      'Super Mario World',
      { user: { titleOverride: 'Contra Force' } } as Partial<Game>,
      {
        reviewScore: {
          source: 'gmr',
          score: 96,
          count: 8,
          via: 'title:Super Mario World|no-igdb',
          gmrAt: old,
          updatedAt: old
        }
      }
    )
    const { deps, value } = setup([fixed])
    value.scrapers.igdb = { clientId: '', clientSecret: '' }
    const query = fakeIgdb({})
    const s = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    s.refreshIgdb(['fixed'])
    await s.idle()
    expect(fixed.metadata.reviewScore?.score).toBeUndefined()
    expect(fixed.metadata.reviewScore?.source).toBeUndefined()
    expect(fixed.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW), gmrAt: iso(NOW) })
    expect(query).not.toHaveBeenCalled()
  })

  it('never lets IGDB replace a Game Mag Ratings score on a Refresh while the data cannot be read', async () => {
    const old = iso(NOW - 2 * RATING_REFRESH_MS)
    const smw = romGame(
      'smw',
      'Super Mario World',
      {},
      {
        reviewScore: {
          source: 'gmr',
          score: 95,
          count: 8,
          via: 'title:Super Mario World',
          gmrAt: old,
          updatedAt: old
        }
      }
    )
    const { deps } = setup([smw])
    const query = fakeIgdb({
      search: {
        'Super Mario World': [{ id: 3, name: 'Super Mario World', rating: 88, rating_count: 9 }]
      }
    })
    const down = service(deps, fakeSteam({}), query, { gmr: gmrDown() })
    down.refreshIgdb(['smw'])
    await down.idle()
    expect(query).not.toHaveBeenCalled()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 95, gmrAt: old })
    // The Refresh still waits for Game Mag Ratings.
    expect(smw.metadata.reviewScore?.refreshAt).toBe(iso(NOW))
    const up = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    up.kick()
    await up.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 96, gmrAt: iso(NOW) })
    expect(query).not.toHaveBeenCalled()
  })

  it('asks Game Mag Ratings again after a Refresh IGDB answered while its data could not be read', async () => {
    const old = iso(NOW - 2 * RATING_REFRESH_MS)
    // An IGDB score whose GMR lookup missed back then (GMR has the game now).
    const smw = romGame(
      'smw',
      'Super Mario World',
      {},
      { reviewScore: { ...igdbRecord('Super Mario World', 80), gmrAt: old } }
    )
    const { deps } = setup([smw])
    const query = fakeIgdb({
      search: {
        'Super Mario World': [{ id: 3, name: 'Super Mario World', rating: 88, rating_count: 9 }]
      }
    })
    const down = service(deps, fakeSteam({}), query, { gmr: gmrDown() })
    down.refreshIgdb(['smw'])
    await down.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 88 })
    // Not marked as asked: GMR comes next time.
    expect(smw.metadata.reviewScore?.gmrAt).toBeUndefined()
    const up = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    up.kick()
    await up.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 96, gmrAt: iso(NOW) })
  })

  it("asks Game Mag Ratings again after a month about a new game IGDB scored, not about the old one's one lookup", async () => {
    const at = iso(NOW - 10 * 24 * 60 * 60 * 1000)
    // A new ROM game: GMR missed, IGDB scored it. Its row is in GMR's data now.
    const fresh = romGame(
      'fresh',
      'Super Mario World',
      {},
      { reviewScore: { ...igdbRecord('Super Mario World', 80), gmrAt: at } }
    )
    // An IGDB score from before GMR was used, whose one lookup missed.
    const once = romGame(
      'once',
      'Chrono Trigger',
      {},
      { reviewScore: { ...igdbRecord('Chrono Trigger', 85), gmrAt: at, gmrOnce: true } }
    )
    const { deps } = setup([fresh, once])
    let clock = NOW
    const gmr = gmrOk()
    const query = fakeIgdb({})
    const s = service(deps, fakeSteam({}), query, { gmr, now: () => clock })
    s.kick()
    await s.idle()
    expect(gmr.get).not.toHaveBeenCalled()
    clock = NOW + 21 * 24 * 60 * 60 * 1000
    s.kick()
    await s.idle()
    expect(gmr.get).toHaveBeenCalledTimes(1)
    expect(fresh.metadata.reviewScore).toMatchObject({
      source: 'gmr',
      score: 96,
      gmrAt: iso(clock)
    })
    expect(once.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 85, gmrAt: at })
    expect(query).not.toHaveBeenCalled()
  })

  it('asks Game Mag Ratings again about a miss after a month, not before', async () => {
    const at = iso(NOW - 10 * 24 * 60 * 60 * 1000)
    const miss = romGame(
      'miss',
      'Obscure Miss',
      {},
      { reviewScore: { via: 'title:Obscure Miss', missedAt: at, gmrAt: at } }
    )
    const { deps } = setup([miss])
    let clock = NOW
    const gmr = gmrOk()
    const s = service(deps, fakeSteam({}), fakeIgdb({}), { gmr, now: () => clock })
    s.kick()
    await s.idle()
    expect(gmr.get).not.toHaveBeenCalled()
    clock = NOW + 21 * 24 * 60 * 60 * 1000
    s.kick()
    await s.idle()
    expect(gmr.get).toHaveBeenCalledTimes(1)
    expect(miss.metadata.reviewScore).toMatchObject({ missedAt: iso(clock), gmrAt: iso(clock) })
  })

  it("leaves nothing marked when the data cannot be read; Game Mag Ratings' one lookup comes later", async () => {
    const smw = romGame('smw', 'Super Mario World')
    const waiting = romGame(
      'waiting',
      'Chrono Trigger',
      {},
      { reviewScore: igdbRecord('Chrono Trigger', 85) }
    )
    const { deps } = setup([smw, waiting])
    const query = fakeIgdb({
      search: {
        'Super Mario World': [{ id: 3, name: 'Super Mario World', rating: 88, rating_count: 9 }]
      }
    })
    const progress: RatingsProgress[] = []
    const down = service(deps, fakeSteam({}), query, {
      gmr: gmrDown(),
      onProgress: (p) => progress.push(p)
    })
    down.kick()
    await down.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'igdb', score: 88 })
    expect(smw.metadata.reviewScore?.gmrAt).toBeUndefined()
    // Due only for Game Mag Ratings: neither written nor sent to IGDB.
    expect(waiting.metadata.reviewScore).toEqual(igdbRecord('Chrono Trigger', 85))
    expect(query).toHaveBeenCalledTimes(1)
    expect(progress[0]).toMatchObject({ stage: 'gmr', total: 2 })
    expect(progress.some((p) => p.total === 1)).toBe(true)

    const up = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    up.kick()
    await up.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 96, gmrAt: iso(NOW) })
    expect(waiting.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 92 })
    expect(query).toHaveBeenCalledTimes(1)
  })

  it("never looks up a user's own score, nor a new ROM game before its release year is known", async () => {
    const edited = romGame('edited', 'Super Mario World', {
      user: { metadataEdits: { reviewScore: { score: 55 } } }
    } as Partial<Game>)
    const pending = romGame('pending', 'Chrono Trigger', { metadataStatus: 'pending' })
    const { deps } = setup([edited, pending])
    const query = fakeIgdb({})
    const gmr = gmrOk()
    const s = service(deps, fakeSteam({}), query, { gmr })
    s.kick()
    await s.idle()
    expect(gmr.get).not.toHaveBeenCalled()
    expect(query).not.toHaveBeenCalled()
    expect(edited.metadata.reviewScore).toBeUndefined()
    expect(pending.metadata.reviewScore).toBeUndefined()
    pending.metadata = { ...pending.metadata, releaseDate: '1995-03-11' }
    s.kick()
    await s.idle()
    expect(pending.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 92 })
    expect(edited.metadata.reviewScore).toBeUndefined()
  })

  it('works while IGDB is not set up', async () => {
    const smw = romGame('smw', 'Super Mario World')
    const miss = romGame('miss', 'Obscure Miss')
    const old = iso(NOW - 2 * RATING_REFRESH_MS)
    const asked = romGame(
      'asked',
      'Lost Game',
      {},
      {
        reviewScore: {
          source: 'gmr',
          score: 70,
          via: 'title:Lost Game|no-igdb',
          gmrAt: old,
          updatedAt: old,
          refreshAt: iso(NOW - 1000)
        }
      }
    )
    const { deps, value } = setup([smw, miss, asked])
    value.scrapers.igdb = { clientId: '', clientSecret: '' }
    const query = fakeIgdb({})
    const s = service(deps, fakeSteam({}), query, { gmr: gmrOk() })
    s.kick()
    await s.idle()
    expect(smw.metadata.reviewScore).toMatchObject({ source: 'gmr', score: 96 })
    expect(miss.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW), gmrAt: iso(NOW) })
    // Lost Game is not in GMR's data: its old score is no longer the game's (a miss, IGDB not asked).
    expect(asked.metadata.reviewScore).toMatchObject({ missedAt: iso(NOW), gmrAt: iso(NOW) })
    expect(asked.metadata.reviewScore?.score).toBeUndefined()
    expect(query).not.toHaveBeenCalled()
    deps.library.applyMetadata.mockClear()
    s.kick()
    await s.idle()
    expect(deps.library.applyMetadata).not.toHaveBeenCalled()
  })

  it('leaves Steam games to Steam, without reading the data', async () => {
    const portal = makeGame('portal', { externalId: '620' })
    const { deps } = setup([portal])
    const gmr = gmrOk()
    const s = service(deps, fakeSteam({ 620: steamSummary(95, 300) }), fakeIgdb({}), { gmr })
    s.kick()
    await s.idle()
    expect(portal.metadata.reviewScore).toMatchObject({ source: 'steam', score: 95 })
    expect(portal.metadata.reviewScore?.gmrAt).toBeUndefined()
    expect(gmr.get).not.toHaveBeenCalled()
  })

  it('reads the due state: gmrDue', () => {
    const smw = romGame(
      'smw',
      'Super Mario World',
      {},
      { reviewScore: igdbRecord('Super Mario World', 80) }
    )
    expect(gmrDue(smw, NOW)).toBe(true)
    smw.metadata.reviewScore = { ...smw.metadata.reviewScore!, gmrAt: iso(NOW - 1000) }
    expect(gmrDue(smw, NOW)).toBe(false)
    expect(gmrDue(smw, NOW, NOW)).toBe(true)
    expect(gmrDue(romGame('pc', 'Portal', { platformId: 'windows' }), NOW)).toBe(false)
  })
})
