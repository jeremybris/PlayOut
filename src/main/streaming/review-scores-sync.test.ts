import { describe, expect, it, vi } from 'vitest'
import type { Game, GameMetadata } from '../../shared/types'
import {
  fillSyncedIgdbScores,
  ratingDue,
  ratingLookupKey,
  RATING_REFRESH_MS
} from '../scrapers/review-scores'
import { hostOffer, localMatches, sanitizeHostGame, type HostGame } from './remote-library'
import {
  acceptsSyncedIgdbScore,
  igdbScoreExchange,
  igdbScoreOf,
  MAX_REVIEW_SCORE_ENTRIES,
  offeredIgdbScore,
  parseSyncedScores
} from './review-scores-sync'
import { offeredMetadata } from './streaming-service'

function game(partial: Partial<Game> & Pick<Game, 'id' | 'source' | 'title'>): Game {
  return {
    externalId: partial.id.split(':').slice(1).join(':'),
    platformId: partial.source === 'rom' ? 'snes' : partial.source,
    sortTitle: partial.title.toLowerCase(),
    installed: true,
    launch: { kind: 'uri', uri: '' },
    tracking: { mode: 'none' },
    hidden: false,
    favorite: false,
    playtimeMinutes: 0,
    playCount: 0,
    addedAt: '2026-01-01T00:00:00.000Z',
    metadata: {},
    media: {},
    metadataStatus: 'done',
    user: {},
    ...partial
  }
}

/** What crosses the wire, checked as the client checks it (`shown`: the games as offered, cloud fields laid on). */
function offerOf(games: Game[], shown: Game[] = games): HostGame[] {
  const own = new Map(games.map((g) => [g.id, g]))
  const offer = hostOffer(shown, {
    igdbScore: (g) => {
      const raw = own.get(g.id)
      return raw ? offeredIgdbScore(raw) : undefined
    }
  })
  return (JSON.parse(JSON.stringify(offer)) as unknown[])
    .map((g) => sanitizeHostGame(g))
    .filter((g): g is HostGame => g !== null)
}

const NOW = Date.parse('2026-11-28T12:00:00.000Z')
const T1 = Date.parse('2026-10-01T10:00:00.000Z')
const iso = (ms: number): string => new Date(ms).toISOString()
const igdb = (score: number, at = T1, igdbId = 77): GameMetadata['reviewScore'] => ({
  source: 'igdb',
  score,
  count: 40,
  igdbId,
  via: 'title:x',
  updatedAt: iso(at)
})

describe('acceptsSyncedIgdbScore', () => {
  it('only a game without a score of its own, and without the user’s', () => {
    expect(acceptsSyncedIgdbScore(game({ id: 'a', source: 'gog', title: 'A' }))).toBe(true)
    const miss = game({ id: 'b', source: 'gog', title: 'B' })
    miss.metadata.reviewScore = { via: 'title:B', missedAt: iso(T1) }
    expect(acceptsSyncedIgdbScore(miss)).toBe(true)
    const steam = game({ id: 'c', source: 'steam', title: 'C' })
    steam.metadata.reviewScore = { source: 'steam', score: 90, updatedAt: iso(T1) }
    expect(acceptsSyncedIgdbScore(steam)).toBe(false)
    const scored = game({ id: 'd', source: 'gog', title: 'D', metadata: { reviewScore: igdb(70) } })
    expect(acceptsSyncedIgdbScore(scored)).toBe(false)
    const edited = game({ id: 'e', source: 'gog', title: 'E' })
    edited.user = { metadataEdits: { reviewScore: { score: 55 } } } as Game['user']
    expect(acceptsSyncedIgdbScore(edited)).toBe(false)
  })
})

describe('parseSyncedScores', () => {
  it('reads the entries, their times on this PC clock, and drops the unreadable ones', () => {
    const raw = [
      { id: 'steam:1', score: 80, count: 3, igdbId: 5, at: T1 + 60_000 },
      { id: 'steam:2', score: 101, at: T1 },
      { id: '', score: 50, at: T1 },
      { id: 'steam:3', score: 50.5, at: T1 },
      { id: 'steam:4', score: 60, at: NOW + 10 * 24 * 3600_000 },
      'junk'
    ]
    expect(parseSyncedScores(raw, NOW, 60_000)).toEqual([
      { id: 'steam:1', score: 80, count: 3, igdbId: 5, at: T1 }
    ])
    expect(parseSyncedScores({}, NOW, 0)).toBeNull()
    const many = Array.from({ length: MAX_REVIEW_SCORE_ENTRIES + 5 }, (_, i) => ({
      id: `g:${i}`,
      score: 1,
      at: 1
    }))
    expect(parseSyncedScores(many, NOW, 0)).toHaveLength(MAX_REVIEW_SCORE_ENTRIES)
  })
})

describe('igdbScoreExchange', () => {
  it("fills this PC's copies without a score from the host's IGDB scores, and sends its own the host lacks", () => {
    const hostGames = [
      // IGDB score on the host; none here (a miss): filled.
      game({ id: 'gog:1', source: 'gog', title: 'Gris', metadata: { reviewScore: igdb(81) } }),
      // IGDB score on the host; this PC has a Steam score: kept.
      game({
        id: 'steam:2',
        source: 'steam',
        title: 'Celeste',
        metadata: { reviewScore: igdb(60) }
      }),
      // IGDB score on the host; the user set this PC's: kept.
      game({ id: 'gog:3', source: 'gog', title: 'Inside', metadata: { reviewScore: igdb(70) } }),
      // A Steam score on the host: not this sync's.
      game({
        id: 'gog:4',
        source: 'gog',
        title: 'Limbo',
        metadata: { reviewScore: { source: 'steam', score: 90, updatedAt: iso(T1) } }
      }),
      // No score on the host (a miss): this PC's IGDB score goes there.
      game({
        id: 'gog:5',
        source: 'gog',
        title: 'Tunic',
        metadata: { reviewScore: { via: 'title:Tunic', missedAt: iso(T1) } }
      }),
      // Only on the host.
      game({ id: 'gog:6', source: 'gog', title: 'Hades', metadata: { reviewScore: igdb(93) } })
    ]
    const local = [
      game({
        id: 'gog:1',
        source: 'gog',
        title: 'Gris',
        metadata: { reviewScore: { via: 'title:Gris', missedAt: iso(T1) } }
      }),
      game({
        id: 'steam:2',
        source: 'steam',
        title: 'Celeste',
        metadata: { reviewScore: { source: 'steam', score: 94, updatedAt: iso(T1) } }
      }),
      game({
        id: 'gog:3',
        source: 'gog',
        title: 'Inside',
        user: { metadataEdits: { reviewScore: { score: 10 } } } as Game['user']
      }),
      game({ id: 'gog:4', source: 'gog', title: 'Limbo' }),
      game({
        id: 'gog:5',
        source: 'gog',
        title: 'Tunic',
        metadata: { reviewScore: igdb(85, T1 + 1000, 12) }
      })
    ]
    const offer = offerOf(hostGames)
    const { fill, send } = igdbScoreExchange(offer, localMatches(local, offer), 0)
    expect(fill).toEqual([
      { gameId: 'gog:1', entry: { id: 'gog:1', score: 81, count: 40, igdbId: 77, at: T1 } }
    ])
    expect(send).toEqual([{ id: 'gog:5', score: 85, count: 40, igdbId: 12, at: T1 + 1000 }])
  })

  it('takes nothing from a host game that is not surely the same (only the title agrees)', () => {
    const offer = offerOf([
      game({
        id: 'gog:1',
        source: 'gog',
        title: 'Doom',
        metadata: { releaseDate: '1993', reviewScore: igdb(80) }
      })
    ])
    const local = [
      game({ id: 'epic:1', source: 'epic', title: 'Doom', metadata: { releaseDate: '2016' } })
    ]
    expect(igdbScoreExchange(offer, localMatches(local, offer))).toEqual({ fill: [], send: [] })
  })

  it("a user's edit is not sent as IGDB's score; the stored IGDB answer still is", () => {
    const g = game({ id: 'gog:1', source: 'gog', title: 'X', metadata: { reviewScore: igdb(66) } })
    expect(igdbScoreOf(g, 'gog:1')?.score).toBe(66)
    g.metadata.reviewScore = { source: 'steam', score: 50 }
    expect(igdbScoreOf(g, 'gog:1')).toBeNull()
  })
})

describe('fillSyncedIgdbScores', () => {
  it("writes the other PC's score keyed for this PC's copy, static, and never over a score or an edit", () => {
    const empty = game({ id: 'gog:1', source: 'gog', title: 'Gris' })
    const scored = game({
      id: 'gog:2',
      source: 'gog',
      title: 'Tunic',
      metadata: { reviewScore: igdb(50) }
    })
    const edited = game({ id: 'gog:3', source: 'gog', title: 'Inside' })
    edited.user = { metadataEdits: { reviewScore: { score: 10 } } } as Game['user']
    const byId = new Map([empty, scored, edited].map((g) => [g.id, g]))
    const library = {
      getGame: (id: string) => byId.get(id),
      applyMetadata: vi.fn((id: string, update: { metadata?: Partial<GameMetadata> }) => {
        const g = byId.get(id)!
        g.metadata = { ...g.metadata, ...update.metadata }
      })
    }
    const entry = { score: 81, count: 4, igdbId: 9, at: T1 }
    const done = fillSyncedIgdbScores(
      library,
      [
        { gameId: 'gog:1', entry },
        { gameId: 'gog:2', entry },
        { gameId: 'gog:3', entry },
        { gameId: 'missing', entry }
      ],
      NOW
    )
    expect(done).toEqual(['gog:1'])
    expect(library.applyMetadata).toHaveBeenCalledWith(
      'gog:1',
      expect.anything(),
      expect.objectContaining({ quiet: true })
    )
    expect(empty.metadata.reviewScore).toEqual({
      source: 'igdb',
      score: 81,
      count: 4,
      igdbId: 9,
      via: ratingLookupKey(empty, true),
      // When this PC took it, not when the other PC read it.
      updatedAt: iso(NOW)
    })
    expect(scored.metadata.reviewScore?.score).toBe(50)
    expect(edited.metadata.reviewScore).toBeUndefined()
    // As static as one read here: not due by its age, nor while IGDB is off.
    expect(ratingDue(empty, NOW + 3 * RATING_REFRESH_MS, true)).toBe(false)
    expect(ratingDue(empty, NOW, false)).toBe(false)
    // A "Refresh all metadata" pressed here before (long served) does not read a score taken since, however old.
    expect(ratingDue(empty, NOW + 1000, true, NOW - 30 * 24 * 3600_000)).toBe(false)
  })
})

describe("the host offer carries its own IGDB scores, never the metadata cloud's", () => {
  it('fills from the host record, not from a cloud review score laid over it', () => {
    // The host's own record is a miss; the metadata cloud shows 90 "IGDB" for the game.
    const rawMiss = game({
      id: 'gog:1',
      source: 'gog',
      title: 'Gris',
      metadata: { reviewScore: { via: 'title:Gris', missedAt: iso(T1) } }
    })
    // The host's own record is IGDB's 70; the cloud shows 95 over it.
    const rawScored = game({
      id: 'gog:2',
      source: 'gog',
      title: 'Tunic',
      metadata: { reviewScore: igdb(70) }
    })
    const cloud = { reviewScore: { source: 'igdb' as const, score: 90 } }
    const shown = [
      offeredMetadata(rawMiss, cloud),
      offeredMetadata(rawScored, { reviewScore: { source: 'igdb' as const, score: 95 } })
    ]
    expect(shown[0].metadata.reviewScore?.score).toBe(90)
    const offer = offerOf([rawMiss, rawScored], shown)
    // The client's cards still show what the host shows.
    expect(offer[0].metadata.reviewScore?.score).toBe(90)
    expect(offer[0].igdbScore).toBeUndefined()
    expect(offer[1].igdbScore).toEqual({ score: 70, count: 40, igdbId: 77, updatedAt: iso(T1) })
    const local = [
      game({ id: 'gog:1', source: 'gog', title: 'Gris' }),
      game({ id: 'gog:2', source: 'gog', title: 'Tunic' })
    ]
    const { fill, send } = igdbScoreExchange(offer, localMatches(local, offer), 0)
    expect(fill).toEqual([
      { gameId: 'gog:2', entry: { id: 'gog:2', score: 70, count: 40, igdbId: 77, at: T1 } }
    ])
    expect(send).toEqual([])
  })

  it('reads a sent score field by field', () => {
    const offer = (
      JSON.parse(
        JSON.stringify([
          {
            ...hostOffer([game({ id: 'gog:1', source: 'gog', title: 'A' })])[0],
            igdbScore: { score: 101 }
          },
          {
            ...hostOffer([game({ id: 'gog:2', source: 'gog', title: 'B' })])[0],
            igdbScore: { score: 50, count: -1, igdbId: 'x', updatedAt: 'no' }
          }
        ])
      ) as unknown[]
    ).map((g) => sanitizeHostGame(g))
    expect(offer[0]?.igdbScore).toBeUndefined()
    expect(offer[1]?.igdbScore).toEqual({ score: 50 })
  })
})
