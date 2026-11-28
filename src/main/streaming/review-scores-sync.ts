// IGDB review scores, shared between a host and its paired clients: an IGDB score one PC read fills the same game on
// the other PCs when they have none (none read yet, or IGDB found none for them), so the others need not ask IGDB,
// and a PC whose IGDB login does not work still shows the scores. A score that is there (Steam's, IGDB's, or the
// user's own from the game page's Edit sheet) is never replaced: each PC reads IGDB scores once, and again only on
// Refresh (review-scores.ts), so a filled score is as static as one read there.
//
// The library goes host to client only, so the client does the matching (remote-library.ts localMatches, the games the
// Library shows as one, and surelySameGame, like the other copies of the host's metadata): the host's offer carries
// its own IGDB scores (HostGame.igdbScore: the host's record, not `metadata.reviewScore`, which shows the metadata
// cloud's score when it has one, a value IGDB never gave; a client fills its copies from it), and the client sends the scores of the matched games the host's
// offer has none for (POST /v1/review-scores, by the host's offered ids), which the host fills the same way. A host-only
// game's card already shows the host's score; this PC reads no score for it, so nothing goes back for it.

import { z } from 'zod'
import type { Game } from '../../shared/types'
import { acceptsSyncedIgdbScore } from '../scrapers/review-scores'
import { MAX_FUTURE_MS } from './favorites-sync'
import { surelySameGame, type HostGame, type OfferedIgdbScore } from './remote-library'

/** One game's IGDB score as it travels: the host's offered id, and when it was read (ms, the holder's clock). */
export interface SyncedIgdbScore {
  id: string
  score: number
  count?: number
  igdbId?: number
  at: number
}

export { acceptsSyncedIgdbScore }

/** Most scores sent in one exchange. */
export const MAX_REVIEW_SCORE_ENTRIES = 10_000
/** Largest POST /v1/review-scores body (the host's request cap). */
export const MAX_REVIEW_SCORES_BODY_BYTES = 1024 * 1024
/** Clock differences below this are the request's own timing: ignored. */
const MIN_SKEW_MS = 1000

const entrySchema = z.object({
  id: z
    .string()
    .min(1)
    .max(512)
    // eslint-disable-next-line no-control-regex
    .regex(/^[^\u0000-\u001f\u007f]+$/),
  score: z.number().int().min(0).max(100),
  count: z.number().int().min(0).max(1e9).optional(),
  igdbId: z.number().int().positive().max(1e10).optional(),
  at: z.number().finite().min(0)
})

/**
 * Another PC's IGDB scores from its message, their times on this PC's clock (`skewMs`: their clock minus this PC's; a
 * time ahead of this PC's clock is now). Unreadable entries are left out; null when it is not a list.
 */
export function parseSyncedScores(
  raw: unknown,
  now: number,
  skewMs: number
): SyncedIgdbScore[] | null {
  if (!Array.isArray(raw)) return null
  const shift = Math.abs(skewMs) >= MIN_SKEW_MS ? skewMs : 0
  const out: SyncedIgdbScore[] = []
  for (const item of raw.slice(0, MAX_REVIEW_SCORE_ENTRIES)) {
    const parsed = entrySchema.safeParse(item)
    if (!parsed.success) continue
    const e = parsed.data
    const at = e.at - shift
    if (at > now + MAX_FUTURE_MS) continue
    out.push({
      id: e.id,
      score: e.score,
      ...(e.count !== undefined ? { count: e.count } : {}),
      ...(e.igdbId !== undefined ? { igdbId: e.igdbId } : {}),
      at: Math.max(0, Math.min(at, now))
    })
  }
  return out
}

/** A game's own IGDB score as this PC's offer carries it (HostGame.igdbScore), or undefined when it has none. */
export function offeredIgdbScore(
  game: Pick<Game, 'metadata' | 'user'>
): OfferedIgdbScore | undefined {
  const s = igdbScoreOf(game, '-')
  if (!s) return undefined
  return {
    score: s.score,
    ...(s.count !== undefined ? { count: s.count } : {}),
    ...(s.igdbId !== undefined ? { igdbId: s.igdbId } : {}),
    ...(s.at > 0 ? { updatedAt: new Date(s.at).toISOString() } : {})
  }
}

/** A game's IGDB score to send (by `id`), or null when its score is not IGDB's. */
export function igdbScoreOf(
  game: Pick<Game, 'metadata' | 'user'>,
  id: string
): SyncedIgdbScore | null {
  const r = game.metadata.reviewScore
  // A score the user typed over (the Edit sheet) is not IGDB's answer: the stored one still is.
  if (r?.source !== 'igdb' || typeof r.score !== 'number') return null
  if (!Number.isInteger(r.score) || r.score < 0 || r.score > 100) return null
  const at = Date.parse(r.updatedAt ?? '')
  return {
    id,
    score: r.score,
    ...(typeof r.count === 'number' && Number.isInteger(r.count) && r.count >= 0
      ? { count: r.count }
      : {}),
    ...(typeof r.igdbId === 'number' && Number.isInteger(r.igdbId) && r.igdbId > 0
      ? { igdbId: r.igdbId }
      : {}),
    at: Number.isFinite(at) && at > 0 ? at : 0
  }
}

/**
 * The client's side of the exchange with one host, from the host's offer (sanitized) and this PC's matches of it:
 * `fill`, this PC's games that take the host's IGDB score (times on this PC's clock: `skewMs` is the host's clock minus
 * this PC's); `send`, the IGDB scores of this PC's copies of the host games that have none in the offer (the newest
 * copy's when several have one), by the host's ids.
 */
export function igdbScoreExchange(
  offer: HostGame[],
  matches: Map<string, Game[]>,
  skewMs = 0
): { fill: { gameId: string; entry: SyncedIgdbScore }[]; send: SyncedIgdbScore[] } {
  const fill: { gameId: string; entry: SyncedIgdbScore }[] = []
  const send: SyncedIgdbScore[] = []
  const shift = Math.abs(skewMs) >= MIN_SKEW_MS ? skewMs : 0
  for (const host of offer) {
    const copies = (matches.get(host.id) ?? []).filter((g) => surelySameGame(g, host))
    if (!copies.length) continue
    // The host's own IGDB score (never the metadata cloud's, which `metadata.reviewScore` may show instead).
    const r = host.igdbScore
    if (r) {
      const at = Date.parse(r.updatedAt ?? '')
      const entry: SyncedIgdbScore = {
        id: host.id,
        score: r.score,
        ...(typeof r.count === 'number' ? { count: r.count } : {}),
        ...(typeof r.igdbId === 'number' && r.igdbId > 0 ? { igdbId: r.igdbId } : {}),
        at: Number.isFinite(at) && at > 0 ? Math.max(0, at - shift) : 0
      }
      for (const g of copies) if (acceptsSyncedIgdbScore(g)) fill.push({ gameId: g.id, entry })
      continue
    }
    // A host showing a score (its Steam score, or the metadata cloud's) gets none from here.
    if (typeof host.metadata.reviewScore?.score === 'number') continue
    let best: SyncedIgdbScore | null = null
    for (const g of copies) {
      const mine = igdbScoreOf(g, host.id)
      if (mine && (!best || mine.at > best.at)) best = mine
    }
    if (best && send.length < MAX_REVIEW_SCORE_ENTRIES) send.push(best)
  }
  return { fill, send }
}
