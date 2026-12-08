// Review scores for the library, in the background: Steam's user reviews first, IGDB's user rating as the backup; for
// ROM games Game Mag Ratings' Final Score (period magazine reviews, gmr.ts) first, then Steam (rare) and IGDB.
//
// Game Mag Ratings (ROM games of the platforms it covers): one public data file, downloaded and indexed only when a
// pass has ROM games to look up (gmr.ts). A GMR score is static like an IGDB one (read again only on Refresh or "Refresh
// all metadata"); a miss is asked again after a month, and IGDB scores the game meanwhile. ROM games read before GMR
// was used (an IGDB score or a miss, no `gmrAt`) get one GMR lookup: a GMR score replaces the IGDB one, else it stays.
//
// Steam: the store's IStoreBrowseService/GetItems Web API (no key) answers the review summary of up to 100 apps per
// request, as the store page shows it to an English reader: the English reviews' summary (percent positive, how many
// reviews, Steam's label), else all languages' when Steam has no English one. A whole
// library's Steam games take a few seconds. Games of other stores use the Steam app found for them by the Steam tags
// or the install-size match. A Steam score is taken when Steam shows one (it needs about ten reviews).
//
// IGDB, for the rest (needs the IGDB credentials of Settings > Metadata): its `rating` (users' score, 0-100). A game
// is found by its Steam app (IGDB's external_games links), the IGDB id the metadata scrape recorded (both 400 per
// query), else a title search (one request each; only a close title match from the right year is taken). Every
// IGDB request shares the IGDB scraper's token and its 4 requests / second limiter.
//
// Stored in `metadata.reviewScore`. A Steam score is read again after a month (people keep reviewing). An IGDB score is
// static: once a game has one it is never read again in the background (not by its age, nor when its Steam app or
// IGDB match changes), only when the user asks: "Refresh all metadata" (every game's) or the game's own Refresh. A
// refresh that finds no score, or cannot reach IGDB, keeps the old one; so does IGDB being off or refusing the login.
// The IGDB scores are also shared with the paired PCs (streaming/review-scores-sync.ts): a game without a score here
// takes another PC's, as static as one read here. A game without a score is looked up again after a month.
import { mkdirSync, readFileSync, renameSync, writeFileSync } from 'fs'
import { dirname } from 'path'
import type { Game, GameMetadata, RatingsProgress, Settings } from '../../shared/types'
import type { Logger } from '../logger'
import { artIdsOf } from './art-ids'
import { gmrEligible, gmrScoreRecord, matchGmr, type GmrSource } from './gmr'
import { normalizeTitle, stripEdition, titleSimilarity } from './hltb'
import { HttpError, httpJson, RateLimiter } from './http'
import { apicalypseString, igdbScraper, isIgdbLoginRejected } from './igdb'
import { platformIdFor, platformKeyForGame } from './platform-ids'
import { describeError } from './steam-store'

export const STEAM_ITEMS_URL = 'https://api.steampowered.com/IStoreBrowseService/GetItems/v1/'
/** Apps per Steam GetItems request. */
export const STEAM_REVIEWS_BATCH = 100
/** Games per IGDB id / Steam-id query (IGDB returns at most 500 rows; one Steam id can map to two games). */
export const IGDB_RATINGS_BATCH = 400
/**
 * A Steam score is read again after this long (people keep reviewing); a game without a score is asked again after this
 * long. Never an IGDB score: that one is read again only on Refresh (ratingDue).
 */
export const RATING_REFRESH_MS = 30 * 24 * 60 * 60 * 1000
const PAUSE_AFTER_FAILURES_MS = 15 * 60 * 1000
const FAILURES_BEFORE_PAUSE = 3
/** 'ratings:progress' at most this often (plus the first and last report of a pass). */
const PROGRESS_INTERVAL_MS = 500
/** A progress line in the log every this many IGDB title searches (about every half minute). */
const PROGRESS_LOG_EVERY = 100
/** IGDB's external_game_source (formerly `category`) for Steam. */
const STEAM_SOURCE = 1
const SEARCH_LIMIT = 10
const MIN_SIMILARITY = 0.6
const MIN_SCORE = 0.8
/** The title is the IGDB name without its subtitle: enough only for a main game with the year bonus (0.1) on top. */
const SUBTITLE_SIMILARITY = 0.75
/** Main game, remake, remaster, expanded game, port: preferred over DLC, bundles and mods. */
const PRIMARY_GAME_TYPES = new Set([0, 8, 9, 10, 11])

const IGDB_FIELDS = 'id,rating,rating_count,game_type'

/** Steam's store API: a couple of requests a second is plenty (a library is a few dozen). */
export const steamReviewsLimiter = new RateLimiter(2, 2)

export type ReviewScoreRecord = NonNullable<GameMetadata['reviewScore']>

/** Steam's review summary of one app. `score` 0: Steam shows no score yet (too few reviews). */
export interface SteamReviewSummary {
  percent: number
  count: number
  score: number
  label?: string
}

/** An IGDB game as far as its rating goes. */
export interface IgdbRatedGame {
  id: number
  name?: string
  rating?: number
  rating_count?: number
  first_release_date?: number
  game_type?: number
  alternative_names?: { name?: string }[]
}

/** A row of IGDB's external_games endpoint: one store link of one game. */
export interface IgdbExternalLink {
  uid?: string
  game?: number
}

/** IGDB (or Twitch, for the token) refused the credentials: wrong or revoked client id / secret. */
function isAuthError(err: unknown): boolean {
  if (!(err instanceof HttpError)) return false
  return (
    err.status === 401 || err.status === 403 || /invalid client id or secret/i.test(err.message)
  )
}

/** IGDB could not read a query (HTTP 400 that is not about the credentials): asking again will not help. */
class BadQuery extends Error {}

function titleOf(game: Game): string {
  return game.user.titleOverride?.trim() || game.title
}

function yearOf(releaseDate: string | undefined): number | undefined {
  const m = releaseDate?.match(/^(\d{4})/)
  return m ? Number.parseInt(m[1], 10) : undefined
}

function yearOfUnix(seconds: number | undefined): number | undefined {
  return typeof seconds === 'number' && seconds > 0
    ? new Date(seconds * 1000).getUTCFullYear()
    : undefined
}

/** The IGDB id the metadata scrape matched, if any. */
function scrapedIgdbId(game: Game): number | undefined {
  const raw = game.metadata.sources?.igdb
  return raw && /^\d+$/.test(raw) ? Number.parseInt(raw, 10) : undefined
}

/**
 * The Steam app of a game: its own (Steam games, store links), else the one the Steam tags or the install-size
 * lookup matched for another store's game.
 */
export function steamAppFor(game: Game): number | undefined {
  const own = artIdsOf(game).steamAppId
  if (own) return own
  const tags = game.metadata.steamTags?.appId
  if (typeof tags === 'number' && tags > 0) return tags
  const storage = game.metadata.storage
  if (
    storage?.how === 'steam-match' &&
    typeof storage.steamAppId === 'number' &&
    storage.steamAppId > 0
  )
    return storage.steamAppId
  return undefined
}

/**
 * What a game's score is looked up by: its Steam app and the IGDB game its metadata was matched to, else its title;
 * and whether IGDB could be asked. Stored with the score (`via`), so a game matched to another Steam app or IGDB
 * game, retitled, or missed while IGDB was not set up, is read again.
 */
export function ratingLookupKey(game: Game, igdbOn: boolean): string {
  const steam = steamAppFor(game)
  const scraped = scrapedIgdbId(game)
  const key =
    steam || scraped ? `steam:${steam ?? ''}|igdb:${scraped ?? ''}` : `title:${titleOf(game)}`
  return igdbOn ? key : `${key}|no-igdb`
}

/** The IGDB game a lookup key was made with (the metadata scrape's match), if any. */
function viaIgdbId(via: string | undefined): number | undefined {
  const m = via?.match(/^steam:\d*\|igdb:(\d+)(?:\||$)/)
  return m ? Number.parseInt(m[1], 10) : undefined
}

/**
 * Whether a game's IGDB score is of another IGDB game than the one the game is matched to now: the user picked
 * another match (the game page's Fix match), or a wrong match was dropped. Such a score is wrong, not merely old: it is
 * read again (and not kept when the new game has none). A score found without a match (by title or Steam app) is the
 * game's own until a match names another IGDB game.
 */
export function igdbScoreOfOtherGame(game: Game, record: ReviewScoreRecord): boolean {
  if (record.source !== 'igdb' || typeof record.score !== 'number') return false
  const current = scrapedIgdbId(game)
  const keyed = viaIgdbId(record.via)
  // Read with today's match: its own.
  if (keyed !== undefined && keyed === current) return false
  if (current !== undefined)
    return record.igdbId !== undefined ? record.igdbId !== current : keyed !== undefined
  // The match it was read with is gone.
  return keyed !== undefined && (record.igdbId === undefined || record.igdbId === keyed)
}

/** When a record was last read (its score's or its miss's time), in milliseconds; 0 when unknown. */
function readAt(record: ReviewScoreRecord): number {
  const at = Date.parse(record.updatedAt ?? record.missedAt ?? '')
  return Number.isFinite(at) ? at : 0
}

/**
 * Whether a Refresh asked for a record to be read again and it was not read since: the game's own Refresh
 * (`refreshAt`, an IGDB score or a miss), or "Refresh all metadata" (`refreshAllAt`, every IGDB score).
 */
export function refreshAsked(record: ReviewScoreRecord, refreshAllAt = 0): boolean {
  const at = readAt(record)
  const asked = Date.parse(record.refreshAt ?? '')
  if (Number.isFinite(asked) && asked > at) return true
  return (
    (record.source === 'igdb' || record.source === 'gmr') &&
    typeof record.score === 'number' &&
    refreshAllAt > at
  )
}

/**
 * Whether a ROM game may be looked up yet: its metadata scrape is over, or it gave a release year already (which of
 * several same-titled GMR rows is the game). Until then neither GMR nor IGDB is asked (IGDB's score would only be
 * replaced by GMR's a minute later).
 */
export function gmrReady(game: Game): boolean {
  return game.metadataStatus !== 'pending' || yearOf(game.metadata.releaseDate) !== undefined
}

/**
 * Whether Game Mag Ratings should be asked for a game now: a ROM game of a GMR platform never asked (also one scored by
 * IGDB before: one lookup), a Refresh or "Refresh all metadata" since it was asked (once its scrape is over), or a GMR
 * miss a month old (no score, or IGDB's score meanwhile). A GMR score is static, and so is an IGDB score whose one
 * lookup (it was scored before GMR was used) missed (`gmrOnce`). The user's own score is never looked up.
 */
export function gmrDue(game: Game, now: number, refreshAllAt = 0): boolean {
  if (!gmrEligible(game)) return false
  if (game.user.metadataEdits?.reviewScore !== undefined) return false
  const record = game.metadata.reviewScore
  if (!record) return gmrReady(game)
  const at = Date.parse(record.gmrAt ?? '')
  if (!Number.isFinite(at)) return gmrReady(game)
  const settled = game.metadataStatus !== 'pending'
  const asked = Date.parse(record.refreshAt ?? '')
  if (Number.isFinite(asked) && asked > at) return settled
  if (
    typeof record.score === 'number' &&
    (record.source === 'gmr' || record.source === 'igdb') &&
    refreshAllAt > at
  )
    return settled
  // A miss, or an IGDB score GMR had none for (a game GMR may add later), is asked again after a month; not the one
  // lookup of an IGDB score from before GMR was used (gmrOnce), nor a GMR score.
  if (typeof record.score !== 'number' || (record.source === 'igdb' && !record.gmrOnce))
    return now - at >= RATING_REFRESH_MS
  return false
}

/**
 * Whether a game's score should be read now: never read; a Steam score or a miss read a month ago, or looked up by
 * another key since; any score a Refresh asked for again. An IGDB score is static: only a Refresh makes it due, and
 * only once the refresh's own scrape is over (so its new match is the one asked) and while IGDB can be asked (a refresh
 * asked meanwhile waits for it). Games still waiting in the metadata queue are read too (a refresh can keep most of a
 * library waiting for hours); a scrape that matches a game without an IGDB score to IGDB changes its key, so it is read
 * again by that match. `refreshAllAt`: when "Refresh all metadata" was last pressed (ms, 0 never).
 */
export function ratingDue(game: Game, now: number, igdbOn: boolean, refreshAllAt = 0): boolean {
  if (!titleOf(game)) return false
  // The user's own score (the game page's Edit sheet) is what the game shows: nothing to read for it.
  if (game.user.metadataEdits?.reviewScore !== undefined) return false
  const record = game.metadata.reviewScore
  // A fresh ROM game waits for its release year (GMR first, gmrDue), so IGDB is not searched for nothing meanwhile.
  if (!record?.gmrAt && gmrEligible(game) && !gmrReady(game)) return false
  if (!record) return true
  const settled = game.metadataStatus !== 'pending'
  // A GMR score is as static as an IGDB one (gmrDue reads it again on Refresh); a Refresh asks IGDB too (when GMR no
  // longer has it), keeping the GMR score when IGDB has none.
  if (record.source === 'gmr' && typeof record.score === 'number')
    return igdbOn && settled && refreshAsked(record, refreshAllAt)
  // An IGDB score stays as it is: neither its age nor a new Steam app or IGDB match reads it again, only a Refresh, and
  // never while IGDB cannot be asked (not set up, or the login refused): it is kept meanwhile.
  if (record.source === 'igdb' && typeof record.score === 'number')
    return (
      igdbOn &&
      settled &&
      (refreshAsked(record, refreshAllAt) || igdbScoreOfOtherGame(game, record))
    )
  if (settled && refreshAsked(record, refreshAllAt)) return true
  // A Steam score does not depend on IGDB: only a miss is read again when IGDB is set up.
  if (record.via !== ratingLookupKey(game, record.source === 'steam' || igdbOn)) return true
  const at = Date.parse(record.missedAt ?? record.updatedAt ?? '')
  return !Number.isFinite(at) || now - at >= RATING_REFRESH_MS
}

/** The record of a Steam score. */
export function steamScoreRecord(
  appId: number,
  summary: SteamReviewSummary,
  nowIso: string,
  via: string
): ReviewScoreRecord {
  return {
    source: 'steam',
    score: Math.max(0, Math.min(100, Math.round(summary.percent))),
    count: summary.count,
    ...(summary.label ? { label: summary.label } : {}),
    steamAppId: appId,
    via,
    updatedAt: nowIso
  }
}

/** The record of an IGDB rating, or a miss (no Steam score, and no IGDB game or rating either). */
export function igdbScoreRecord(
  game: IgdbRatedGame | null,
  nowIso: string,
  via: string,
  steamAppId?: number
): ReviewScoreRecord {
  const where = { ...(steamAppId ? { steamAppId } : {}), via }
  if (!game) return { ...where, missedAt: nowIso }
  const score =
    typeof game.rating === 'number' && Number.isFinite(game.rating) && game.rating > 0
      ? Math.min(100, Math.round(game.rating))
      : undefined
  const count = typeof game.rating_count === 'number' ? game.rating_count : undefined
  return score !== undefined && (count === undefined || count > 0)
    ? {
        source: 'igdb',
        score,
        ...(count !== undefined ? { count } : {}),
        igdbId: game.id,
        ...where,
        updatedAt: nowIso
      }
    : { igdbId: game.id, ...where, missedAt: nowIso }
}

/** Whether a game may take another PC's IGDB score: no score of its own (none read, or a miss) and none the user set. */
export function acceptsSyncedIgdbScore(game: Pick<Game, 'metadata' | 'user'>): boolean {
  if (game.user.metadataEdits?.reviewScore !== undefined) return false
  return typeof game.metadata.reviewScore?.score !== 'number'
}

/**
 * The record of an IGDB score another PC read (streaming/review-scores-sync.ts), for this PC's copy of the game: keyed
 * by this PC's own lookup key and dated when this PC took it (`now`), not when the other PC read it: a "Refresh all
 * metadata" pressed here before covers the scores this PC had then, so an old score taken afterwards is not read
 * again for it. It is as static as one read here.
 */
export function syncedIgdbRecord(
  game: Game,
  entry: { score: number; count?: number; igdbId?: number; at: number },
  now: number
): ReviewScoreRecord {
  const steamAppId = steamAppFor(game)
  return {
    source: 'igdb',
    score: Math.max(0, Math.min(100, Math.round(entry.score))),
    ...(entry.count !== undefined ? { count: entry.count } : {}),
    ...(entry.igdbId !== undefined ? { igdbId: entry.igdbId } : {}),
    ...(steamAppId ? { steamAppId } : {}),
    via: ratingLookupKey(game, true),
    updatedAt: new Date(now).toISOString()
  }
}

/**
 * Fill this PC's games with other PCs' IGDB scores (each only when it still takes one: acceptsSyncedIgdbScore, as it
 * is now). Written without `library:changed`; returns the games filled (the caller says it once).
 */
export function fillSyncedIgdbScores(
  library: Pick<ReviewScoresDeps['library'], 'getGame' | 'applyMetadata'>,
  fills: readonly {
    gameId: string
    entry: { score: number; count?: number; igdbId?: number; at: number }
  }[],
  now: number
): string[] {
  const done: string[] = []
  for (const { gameId, entry } of fills) {
    const game = library.getGame(gameId)
    if (!game || !acceptsSyncedIgdbScore(game) || done.includes(gameId)) continue
    library.applyMetadata(
      gameId,
      { metadata: { reviewScore: syncedIgdbRecord(game, entry, now) } },
      { overwrite: true, quiet: true }
    )
    done.push(gameId)
  }
  return done
}

/** The GetItems request for Steam apps' review summaries. */
export function steamItemsUrl(appIds: readonly number[]): string {
  const input = {
    ids: appIds.map((appid) => ({ appid })),
    context: { language: 'english', country_code: 'US' },
    data_request: { include_reviews: true }
  }
  return `${STEAM_ITEMS_URL}?input_json=${encodeURIComponent(JSON.stringify(input))}`
}

interface SteamSummaryField {
  review_count?: number
  percent_positive?: number
  review_score?: number
  review_score_label?: string
}

interface SteamItemsAnswer {
  response?: {
    store_items?: {
      appid?: number
      id?: number
      success?: number
      reviews?: {
        summary_filtered?: SteamSummaryField
        summary_language_specific?: SteamSummaryField
      }
    }[]
  }
}

/**
 * App id -> review summary, from a GetItems answer: the English reviews' (`summary_language_specific`, the request
 * asks in English), which is what the store page shows first to an English reader; all languages'
 * (`summary_filtered`) when Steam has no English summary. The two can differ a lot (a game review-bombed in one
 * language), and the store page is what players compare with.
 */
export function parseSteamItems(answer: SteamItemsAnswer): Map<number, SteamReviewSummary> {
  const out = new Map<number, SteamReviewSummary>()
  for (const item of answer?.response?.store_items ?? []) {
    const appId = item?.appid ?? item?.id
    const english = item?.reviews?.summary_language_specific
    const s = english && (english.review_count ?? 0) > 0 ? english : item?.reviews?.summary_filtered
    if (typeof appId !== 'number' || item.success !== 1 || !s) continue
    const count = s.review_count ?? 0
    const percent = s.percent_positive
    if (count <= 0 || typeof percent !== 'number' || !Number.isFinite(percent)) continue
    out.set(appId, {
      percent,
      count,
      score: s.review_score ?? 0,
      ...(s.review_score_label ? { label: s.review_score_label } : {})
    })
  }
  return out
}

/** Steam's review summaries of up to STEAM_REVIEWS_BATCH apps. */
async function fetchSteamReviews(
  appIds: readonly number[]
): Promise<Map<number, SteamReviewSummary>> {
  return parseSteamItems(
    await httpJson<SteamItemsAnswer>(steamItemsUrl(appIds), {}, { limiter: steamReviewsLimiter })
  )
}

/**
 * The game a Steam app stands for when IGDB links it to several (the main game and an edition or bundle): a main
 * game first, then one with a rating, then the most ratings.
 */
export function bestOfLinked(games: IgdbRatedGame[]): IgdbRatedGame | null {
  const rank = (g: IgdbRatedGame): number[] => [
    g.game_type === undefined || PRIMARY_GAME_TYPES.has(g.game_type) ? 0 : 1,
    typeof g.rating === 'number' && g.rating > 0 ? 0 : 1,
    -(g.rating_count ?? 0),
    g.id
  ]
  let best: IgdbRatedGame | null = null
  for (const game of games) {
    if (!game || typeof game.id !== 'number') continue
    if (!best) {
      best = game
      continue
    }
    const a = rank(game)
    const b = rank(best)
    const i = a.findIndex((v, k) => v !== b[k])
    if (i >= 0 && a[i]! < b[i]!) best = game
  }
  return best
}

/**
 * The search result that is the game: its name or an alternative name close to the title (editions ignored), the
 * release year within one (a store copy years later is likely a port, a small doubt; IGDB's game years later is
 * likely a remake, a large one), main games before DLC and bundles. Null when nothing is convincing.
 *
 * A title that is the IGDB name without its subtitle ("Mercenaries" for "Mercenaries: Playground of Destruction",
 * the ROM's or the box's short name) counts as close only for a main game (never a DLC or a bundle) and only together
 * with a release year within one of IGDB's (regions release a year apart): SUBTITLE_SIMILARITY alone is below
 * MIN_SCORE, so "Doom" never becomes "Doom: The Dark Ages".
 */
export function pickIgdbMatch(
  title: string,
  year: number | undefined,
  games: IgdbRatedGame[]
): IgdbRatedGame | null {
  const wanted = normalizeTitle(title)
  if (!wanted) return null
  const wantedBase = stripEdition(wanted)
  let best: { game: IgdbRatedGame; score: number } | null = null
  for (const game of games) {
    if (!game || typeof game.id !== 'number' || typeof game.name !== 'string') continue
    const raw = [game.name, ...(game.alternative_names ?? []).map((a) => a?.name ?? '')]
    const names = raw.map(normalizeTitle).filter(Boolean)
    let similarity = 0
    // Only for a main game: a DLC or a bundle named "<title>: <subtitle>" is never the game of that title.
    const primary = game.game_type === undefined || PRIMARY_GAME_TYPES.has(game.game_type)
    for (const name of primary ? raw : []) {
      const main = name.split(/:| - | – /)[0]
      if (main && main !== name && normalizeTitle(main) === wanted)
        similarity = Math.max(similarity, SUBTITLE_SIMILARITY)
    }
    for (const name of names) {
      similarity = Math.max(
        similarity,
        titleSimilarity(wanted, name),
        titleSimilarity(wantedBase, stripEdition(name)) - 0.01
      )
    }
    if (similarity < MIN_SIMILARITY) continue
    let score = similarity
    const igdbYear = yearOfUnix(game.first_release_date)
    if (year && igdbYear) {
      const gap = year - igdbYear
      score += Math.abs(gap) <= 1 ? 0.1 : gap > 1 ? -0.05 : -0.15
    }
    if (game.game_type !== undefined && !PRIMARY_GAME_TYPES.has(game.game_type)) score -= 0.05
    if (score >= MIN_SCORE - 1e-9 && (!best || score > best.score)) best = { game, score }
  }
  return best?.game ?? null
}

/** The Apicalypse query for IGDB games by id. */
export function byIdQuery(ids: readonly number[]): string {
  return `fields ${IGDB_FIELDS}; where id = (${ids.join(',')}); limit 500;`
}

/**
 * The Apicalypse query for the Steam links of Steam app ids (IGDB's external_games endpoint: one row per link, so
 * the uid and the store are checked on the same link).
 */
export function steamLinksQuery(appIds: readonly number[]): string {
  const uids = appIds.map((id) => `"${id}"`).join(',')
  return `fields uid,game; where uid = (${uids}) & external_game_source = ${STEAM_SOURCE}; limit 500;`
}

/** Steam app id -> the IGDB games linked to it, from a steamLinksQuery answer. */
export function linksByApp(rows: IgdbExternalLink[]): Map<number, number[]> {
  const out = new Map<number, number[]>()
  for (const row of rows) {
    const appId = Number.parseInt(row?.uid ?? '', 10)
    const game = row?.game
    if (!Number.isInteger(appId) || appId <= 0 || typeof game !== 'number') continue
    const list = out.get(appId) ?? []
    if (!list.includes(game)) list.push(game)
    out.set(appId, list)
  }
  return out
}

export interface ReviewScoresDeps {
  library: {
    games(): Game[]
    getGame(id: string): Game | undefined
    applyMetadata(
      id: string,
      update: { metadata?: Partial<GameMetadata> },
      options?: { overwrite?: boolean; quiet?: boolean }
    ): unknown
  }
  settings: { get(): Settings }
  log: Logger
  /** The pass's progress, for the bottom bar ('ratings:progress'); total 0 when no pass runs. */
  onProgress?: (progress: RatingsProgress) => void
  /** Tests. */
  steamReviews?: (appIds: readonly number[]) => Promise<Map<number, SteamReviewSummary>>
  query?: <T>(settings: Settings, endpoint: string, body: string) => Promise<T>
  isConfigured?: (settings: Settings) => boolean
  /** Whether Twitch refused these credentials (igdb-login.ts): IGDB is then off without a request. */
  loginRejected?: (settings: Settings) => boolean
  now?: () => number
  sleep?: (ms: number) => Promise<void>
  /**
   * Where "Refresh all metadata"'s time is kept (userData/review-scores.json), so every IGDB score it asked for is still
   * read after a restart. Absent: in memory only (tests).
   */
  stateFile?: string
  /**
   * Game Mag Ratings' data (gmr.ts), for ROM games' Final Score. Absent: never read (as a failed download: ROM games
   * go to IGDB unmarked, and those only due for GMR wait).
   */
  gmr?: GmrSource
}

export interface ReviewScoresService {
  /** Read the score of every game that is due; a call while a pass runs makes it look again when it ends. */
  kick(): void
  /**
   * The IGDB credentials work again (a token, or Settings' check): a refusal noted by this service is lifted and the
   * games without a score are read (one pass; the same as after a credentials change).
   */
  igdbAccepted(): void
  /**
   * The user's Refresh: the IGDB and Game Mag Ratings review scores (and the misses) of these games are read again, or
   * every game's for "Refresh all metadata" (no ids), each once its refresh's scrape is over (IGDB: while it can be
   * asked). Steam scores keep their monthly re-read.
   */
  refreshIgdb(gameIds?: readonly string[]): void
  /**
   * "Refresh missing": every game without a review score (its last lookup a miss) is looked up again now, not a month
   * later; games never read are read anyway. Games with a score, and the user's own scores, are left as they are.
   */
  refreshMissing(): void
  /** Resolves once no pass is running (tests). */
  idle(): Promise<void>
  /** Let the Game Mag Ratings index go now (the window is parked). */
  trim(): void
  dispose(): void
}

/** The IGDB credentials as one string: a change means a new pass (and lifts a refusal). */
export function igdbCredentialsKey(settings: Settings): string {
  const { clientId, clientSecret } = settings.scrapers.igdb
  return `${clientId?.trim() ?? ''}\n${clientSecret?.trim() ?? ''}`
}

class Stop extends Error {}

/** Steam's store API kept failing, or refused the request: the pass goes on with IGDB. */
class SteamDown extends Error {}

export function createReviewScores(deps: ReviewScoresDeps): ReviewScoresService {
  const { library, settings, log } = deps
  const steamReviews = deps.steamReviews ?? fetchSteamReviews
  const query =
    deps.query ??
    (<T>(s: Settings, endpoint: string, body: string) => igdbScraper.query<T>(s, endpoint, body))
  const isConfigured = deps.isConfigured ?? ((s: Settings) => igdbScraper.isConfigured(s))
  const loginRejected = deps.loginRejected ?? ((s: Settings) => igdbScraper.loginRejected(s))
  const now = deps.now ?? Date.now
  const sleep =
    deps.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)))
  let running: Promise<void> | null = null
  let again = false
  let disposed = false
  /** The credentials IGDB refused: IGDB is not asked until they change. */
  let refused: string | null = null
  /** The (incomplete) credentials the "IGDB backup is off" line was logged for. */
  let notedUnconfigured: string | null = null
  /** When "Refresh all metadata" was last pressed (ms; 0 never): every IGDB score read before is read again. */
  let refreshAllAt = 0
  if (deps.stateFile) {
    try {
      const saved = JSON.parse(readFileSync(deps.stateFile, 'utf8')) as {
        igdbRefreshAllAt?: unknown
      } | null
      const at =
        typeof saved?.igdbRefreshAllAt === 'string' ? Date.parse(saved.igdbRefreshAllAt) : NaN
      if (Number.isFinite(at) && at > 0) refreshAllAt = at
    } catch {
      // None saved yet (never pressed), or unreadable: no refresh pending.
    }
  }

  function saveState(): void {
    if (!deps.stateFile) return
    try {
      mkdirSync(dirname(deps.stateFile), { recursive: true })
      const tmp = `${deps.stateFile}.tmp`
      writeFileSync(
        tmp,
        JSON.stringify({ igdbRefreshAllAt: new Date(refreshAllAt).toISOString() }),
        'utf8'
      )
      renameSync(tmp, deps.stateFile)
    } catch (err) {
      log.warn('saving the review scores state failed', err)
    }
  }

  async function pass(): Promise<void> {
    if (disposed) return
    const current = settings.get()
    const key = igdbCredentialsKey(current)
    const igdbOn = isConfigured(current) && key !== refused && !loginRejected(current)
    if (!isConfigured(current) && key !== notedUnconfigured) {
      // Said once per credential state: games without a Steam score get none until IGDB is set up.
      notedUnconfigured = key
      log.info(
        'IGDB review scores (the backup for games without a Steam score) are off: Settings > Metadata > IGDB needs both the client ID and the client secret'
      )
    }
    // Installed games first: those are the ones being looked at. Due for Steam / IGDB (ratingDue), for Game Mag Ratings
    // (gmrDue), or both.
    const now0 = now()
    const igdbDue = new Set<string>()
    const gmrWanted = new Set<string>()
    const due = library
      .games()
      .filter((g) => {
        const forIgdb = ratingDue(g, now0, igdbOn, refreshAllAt)
        const forGmr = gmrDue(g, now0, refreshAllAt)
        if (forIgdb) igdbDue.add(g.id)
        if (forGmr) gmrWanted.add(g.id)
        return forIgdb || forGmr
      })
      .sort((a, b) => Number(b.installed) - Number(a.installed))
    if (!due.length) return
    /** Due only for GMR (an IGDB or GMR score asked once / again): a GMR miss leaves an IGDB score as it is. */
    const gmrOnly = (id: string): boolean => gmrWanted.has(id) && !igdbDue.has(id)
    /** Whether the Game Mag Ratings data was read this pass (games due for GMR were asked). */
    let gmrLoaded = false
    /**
     * A game that waits for GMR this pass: due only for GMR, or (the data could not be read) a GMR score a Refresh asked
     * for again: IGDB never replaces a GMR score GMR was not asked about; it stays due for both.
     */
    const gmrWaits = (id: string): boolean => {
      if (gmrOnly(id)) return true
      if (gmrLoaded || !gmrWanted.has(id)) return false
      const had = library.getGame(id)?.metadata.reviewScore
      return had?.source === 'gmr' && typeof had.score === 'number'
    }
    log.info(`reading the review score of ${due.length} game(s)`)
    let fromSteam = 0
    let fromIgdb = 0
    let fromGmr = 0
    /** Games Game Mag Ratings answered this pass (a hit or a miss): when. */
    const gmrStamp = new Map<string, string>()
    /** The log lines' Game Mag Ratings part (only for a pass that asked it). */
    const gmrNote = (): string => (gmrWanted.size ? `${fromGmr} from Game Mag Ratings, ` : '')
    let failedInRow = 0
    let pauses = 0

    /** What the bottom bar shows: games looked at of the pass's total, and the one being searched for. */
    const progress: RatingsProgress = {
      done: 0,
      total: due.length,
      stage: gmrWanted.size ? 'gmr' : 'steam'
    }
    let lastReport = 0
    function report(force = false): void {
      const at = Date.now()
      if (!force && at - lastReport < PROGRESS_INTERVAL_MS) return
      lastReport = at
      deps.onProgress?.(
        progress.total > 0
          ? {
              done: Math.min(progress.done, progress.total),
              total: progress.total,
              stage: progress.stage,
              ...(progress.paused ? { paused: true } : {}),
              ...(progress.current ? { current: progress.current } : {})
            }
          : { done: 0, total: 0, stage: 'steam' }
      )
    }
    report(true)

    /** Whether IGDB may still be asked this pass (credentials unchanged and not refused). */
    const igdbStill = (): boolean => {
      const s = settings.get()
      return (
        igdbOn &&
        isConfigured(s) &&
        igdbCredentialsKey(s) === key &&
        refused !== key &&
        !loginRejected(s)
      )
    }

    /** A failure that is not about the credentials or the query: pauses after three in a row, Stop after two pauses. */
    async function failed(err: unknown, what: string): Promise<void> {
      log.debug(`${what} failed: ${describeError(err)}`)
      if (++failedInRow < FAILURES_BEFORE_PAUSE) return
      failedInRow = 0
      if (++pauses > 2) {
        log.info(`${what} is still not answering; scores are read again at the next library change`)
        throw new Stop()
      }
      log.info(
        `${what} is not answering; scores are read again in ${PAUSE_AFTER_FAILURES_MS / 60_000} min`
      )
      progress.paused = true
      report(true)
      try {
        await sleep(PAUSE_AFTER_FAILURES_MS)
      } finally {
        progress.paused = false
        report(true)
      }
    }

    /**
     * One Steam GetItems request; retried after pauses while Steam does not answer. Throws SteamDown when Steam keeps
     * failing or refuses the request (an HTTP 4xx other than 429: asking again will not help), Stop when disposed.
     */
    async function askSteam(appIds: readonly number[]): Promise<Map<number, SteamReviewSummary>> {
      for (;;) {
        if (disposed) throw new Stop()
        try {
          const out = await steamReviews(appIds)
          failedInRow = 0
          return out
        } catch (err) {
          if (
            err instanceof HttpError &&
            err.status >= 400 &&
            err.status < 500 &&
            err.status !== 429
          )
            throw new SteamDown(describeError(err))
          try {
            await failed(err, 'Steam')
          } catch (stop) {
            if (stop instanceof Stop && !disposed) throw new SteamDown(describeError(err))
            throw stop
          }
        }
      }
    }

    /** One IGDB query; retried after pauses while IGDB does not answer. Throws Stop to end the pass. */
    async function ask<T>(endpoint: string, body: string): Promise<T> {
      for (;;) {
        if (disposed || !igdbStill()) throw new Stop()
        try {
          const out = await query<T>(settings.get(), endpoint, body)
          failedInRow = 0
          return out
        } catch (err) {
          if (isAuthError(err)) {
            refused = key
            // The scraper already said a refused login once (scrapers:igdb); a 401 / 403 of the API itself is news.
            if (isIgdbLoginRejected(err))
              log.info('IGDB login rejected; IGDB review scores wait for new credentials')
            else log.warn('IGDB refused the credentials; IGDB review scores wait for new ones')
            throw new Stop()
          }
          if (err instanceof HttpError && err.status === 400) throw new BadQuery(describeError(err))
          await failed(err, 'IGDB')
        }
      }
    }

    /** Each due game's lookup key when the pass sorted it (without the IGDB part): what its answer was looked up by. */
    const lookedUpBy = new Map(due.map((g) => [g.id, ratingLookupKey(g, true)]))

    /**
     * Store a record, unless the game changed key while this pass ran (it stays due, read by its new key). A Steam
     * score is keyed without the IGDB part, an IGDB score or a miss with it.
     */
    function write(gameId: string, steam: boolean, make: (via: string) => ReviewScoreRecord): void {
      const currentGame = library.getGame(gameId)
      if (!currentGame) return
      const base = lookedUpBy.get(gameId)
      if (base === undefined || base !== ratingLookupKey(currentGame, true)) return
      let record = make(steam ? base : ratingLookupKey(currentGame, igdbOn))
      // An IGDB score is never lost to a lookup that finds none (IGDB no longer rating the game, or not finding it by
      // its title again): it is kept, and the refresh counts as done. Not one of another IGDB game than the game's
      // match now (the user picked another match): that one was wrong. Nor a GMR score: one reaches here only when GMR
      // was asked again and no longer matches the game (a new title): another game's score is worse than none.
      const had = currentGame.metadata.reviewScore
      if (
        !steam &&
        record.score === undefined &&
        had?.source === 'igdb' &&
        typeof had.score === 'number' &&
        !igdbScoreOfOtherGame(currentGame, had)
      ) {
        const kept: ReviewScoreRecord = { ...had, updatedAt: nowIso() }
        delete kept.refreshAt
        record = kept
      }
      // Game Mag Ratings was asked (this pass, or before): said on every record, so the one lookup is not made again.
      // A game GMR was due for but not asked about (its data could not be read) carries no old stamp: it is asked
      // next time, not left with what Steam or IGDB wrote meanwhile.
      const gmrSkipped = gmrWanted.has(gameId) && !gmrStamp.has(gameId)
      const gmrAt = gmrSkipped
        ? undefined
        : (gmrStamp.get(gameId) ?? record.gmrAt ?? currentGame.metadata.reviewScore?.gmrAt)
      if (gmrAt) record = { ...record, gmrAt }
      else if (record.gmrAt || record.gmrOnce) {
        record = { ...record }
        delete record.gmrAt
        delete record.gmrOnce
      }
      library.applyMetadata(
        gameId,
        { metadata: { reviewScore: record } },
        { overwrite: true, quiet: record.score === undefined }
      )
      if (record.source === 'steam') fromSteam++
      else if (record.source === 'igdb') fromIgdb++
      else if (record.source === 'gmr') fromGmr++
    }

    const nowIso = (): string => new Date(now()).toISOString()

    /** IGDB games by id, any number (400 per query). */
    async function gamesById(ids: readonly number[]): Promise<Map<number, IgdbRatedGame>> {
      const out = new Map<number, IgdbRatedGame>()
      for (let i = 0; i < ids.length; i += IGDB_RATINGS_BATCH) {
        const rows = await ask<IgdbRatedGame[]>(
          'games',
          byIdQuery(ids.slice(i, i + IGDB_RATINGS_BATCH))
        )
        for (const row of rows) if (typeof row?.id === 'number') out.set(row.id, row)
      }
      return out
    }

    /**
     * The IGDB games linked to Steam apps. An answer that fills the 500-row limit may have left links out (an app
     * linked to several games): the batch is split and asked again.
     */
    async function steamLinks(appIds: readonly number[]): Promise<Map<number, number[]>> {
      const rows = await ask<IgdbExternalLink[]>('external_games', steamLinksQuery(appIds))
      if (rows.length < 500 || appIds.length < 2) return linksByApp(rows)
      const half = Math.ceil(appIds.length / 2)
      const out = await steamLinks(appIds.slice(0, half))
      for (const [app, games] of await steamLinks(appIds.slice(half))) out.set(app, games)
      return out
    }

    // Games without a Steam score, for IGDB, in `due` order (installed first).
    const forIgdb: string[] = []
    try {
      // 0. Game Mag Ratings for ROM games (one data file, no request per game).
      const gmrScored = new Set<string>()
      if (gmrWanted.size) {
        const index = deps.gmr ? await deps.gmr.get() : null
        if (disposed) throw new Stop()
        if (!index) {
          // Not read: nothing is marked as asked. Games due only for GMR wait for the next pass; the rest go on.
          progress.total = due.filter((g) => !gmrWaits(g.id)).length
        } else {
          gmrLoaded = true
          const at = nowIso()
          for (const game of due) {
            if (!gmrWanted.has(game.id)) continue
            const cur = library.getGame(game.id)
            if (!cur) continue
            gmrStamp.set(game.id, at)
            const row = matchGmr(cur, index)
            if (row) {
              write(game.id, false, (via) => gmrScoreRecord(row, at, via))
              gmrScored.add(game.id)
              progress.done++
            } else if (gmrOnly(game.id)) {
              const had = cur.metadata.reviewScore
              if (had?.source === 'gmr' && typeof had.score === 'number') {
                // A GMR score GMR no longer has for the game (a Refresh after a new title, or the row gone): another
                // game's score is worse than none. A miss (IGDB not asked: it is off or refused the login).
                write(game.id, false, (via) => igdbScoreRecord(null, at, via, steamAppFor(cur)))
              } else if (had) {
                // No GMR row for a game scored before (its one lookup, a month-old miss, or a Refresh while IGDB
                // cannot be asked): the record stays as it is, marked as asked. Its refreshAt is kept (an IGDB refresh
                // still waits for IGDB). The one lookup of an IGDB score from before GMR was used is not repeated by
                // age (gmrOnce); a later miss is asked again after a month.
                const once =
                  had.gmrOnce ||
                  (had.source === 'igdb' && typeof had.score === 'number' && !had.gmrAt)
                library.applyMetadata(
                  game.id,
                  {
                    metadata: {
                      reviewScore: { ...had, gmrAt: at, ...(once ? { gmrOnce: true } : {}) }
                    }
                  },
                  { overwrite: true, quiet: true }
                )
              }
              progress.done++
            }
            // Else also due for Steam / IGDB: it goes on below, and the record written there says GMR was asked.
          }
          log.info(
            `review scores: ${fromGmr} of ${gmrWanted.size} ROM game(s) from Game Mag Ratings`
          )
        }
        report(true)
      }
      /** The games left for Steam and IGDB. */
      const rest = due.filter((g) => !gmrScored.has(g.id) && !gmrWaits(g.id))
      const looked = gmrLoaded ? due.length : progress.total
      progress.stage = 'steam'

      // 1. Steam, 100 apps a request.
      const bySteam = new Map<number, string[]>()
      for (const game of rest) {
        const app = steamAppFor(game)
        if (app) bySteam.set(app, [...(bySteam.get(app) ?? []), game.id])
      }
      const apps = [...bySteam.keys()]
      const steamScored = new Set<string>()
      /** Apps Steam answered for (all of them unless Steam went down part way). */
      const steamAsked = new Set<number>()
      let steamDown = false
      try {
        for (let i = 0; i < apps.length; i += STEAM_REVIEWS_BATCH) {
          const batch = apps.slice(i, i + STEAM_REVIEWS_BATCH)
          const summaries = await askSteam(batch)
          for (const app of batch) {
            steamAsked.add(app)
            const summary = summaries.get(app)
            // Steam shows a score from about ten reviews; with fewer, IGDB's may say more.
            if (!summary || summary.score <= 0) continue
            for (const gameId of bySteam.get(app) ?? []) {
              write(gameId, true, (via) => steamScoreRecord(app, summary, nowIso(), via))
              steamScored.add(gameId)
              progress.done++
            }
          }
          report()
        }
      } catch (err) {
        if (!(err instanceof SteamDown)) throw err
        // The games Steam was not asked about stay due (read from Steam next time); the rest go on to IGDB.
        steamDown = true
        failedInRow = 0
        pauses = 0
        log.warn(
          `Steam's review scores are not answering (${err.message}); IGDB carries on for the games Steam cannot help`
        )
      }
      for (const game of rest) {
        if (steamScored.has(game.id)) continue
        const app = steamAppFor(game)
        if (steamDown && app && !steamAsked.has(app)) continue
        forIgdb.push(game.id)
      }
      // Games left for Steam next time count as looked at; the IGDB phase counts the rest as it goes.
      progress.done = looked - forIgdb.length
      log.info(
        `review scores: ${fromSteam} of ${rest.length} game(s) from Steam (${steamAsked.size} Steam app(s) in ` +
          `${Math.ceil(steamAsked.size / STEAM_REVIEWS_BATCH)} request(s)); ${forIgdb.length} for IGDB`
      )

      // 2. IGDB for the rest, or a miss for each while IGDB is not set up.
      progress.stage = 'igdb'
      report(true)
      if (!igdbOn) {
        for (const gameId of forIgdb) {
          const g = library.getGame(gameId)
          // An IGDB score read earlier is kept while IGDB cannot be asked (not set up, or the login refused): it is
          // read again once IGDB works, never replaced by a miss meanwhile.
          const had = g?.metadata.reviewScore
          if ((had?.source === 'igdb' || had?.source === 'gmr') && typeof had.score === 'number')
            continue
          write(gameId, false, (via) =>
            igdbScoreRecord(null, nowIso(), via, g ? steamAppFor(g) : undefined)
          )
        }
        progress.done = looked
      } else {
        await igdbPass()
      }
    } catch (err) {
      if (err instanceof BadQuery) {
        log.warn(`IGDB could not read a rating query: ${err.message}`)
        return
      }
      if (!(err instanceof Stop)) throw err
      log.info(
        `review scores stopped after ${progress.done} of ${due.length} game(s) (${gmrNote()}${fromSteam} from Steam, ${fromIgdb} from IGDB)` +
          (disposed ? '' : '; the rest are read at the next library change or start')
      )
      return
    } finally {
      progress.total = 0
      report(true)
    }
    log.info(
      `review scores: ${fromGmr + fromSteam + fromIgdb} of ${due.length} game(s) have one now (${gmrNote()}${fromSteam} from Steam, ${fromIgdb} from IGDB)`
    )

    async function igdbPass(): Promise<void> {
      // The IGDB game of each: by the Steam app (batched), the scrape's IGDB id (batched), else a title search.
      const refs = new Map<string, IgdbRatedGame | null>()
      const byId = new Map<number, string[]>()
      const bySteamApp = new Map<number, string[]>()
      const bySearch = new Set<string>()
      const add = (map: Map<number, string[]>, id: number, gameId: string): void => {
        map.set(id, [...(map.get(id) ?? []), gameId])
      }
      for (const gameId of forIgdb) {
        const game = library.getGame(gameId)
        if (!game) continue
        const record = game.metadata.reviewScore
        const app = steamAppFor(game)
        const scraped = scrapedIgdbId(game)
        if (record?.igdbId && record.via === lookedUpBy.get(gameId))
          add(byId, record.igdbId, gameId)
        else if (app) add(bySteamApp, app, gameId)
        else if (scraped) add(byId, scraped, gameId)
        else bySearch.add(gameId)
      }
      const steamIds = [...bySteamApp.keys()]
      for (let i = 0; i < steamIds.length; i += IGDB_RATINGS_BATCH) {
        const batch = steamIds.slice(i, i + IGDB_RATINGS_BATCH)
        const links = await steamLinks(batch)
        const games = await gamesById([...new Set([...links.values()].flat())])
        for (const appId of batch) {
          const match = bestOfLinked(
            (links.get(appId) ?? [])
              .map((id) => games.get(id))
              .filter((g): g is IgdbRatedGame => !!g)
          )
          for (const gameId of bySteamApp.get(appId) ?? []) {
            if (match) refs.set(gameId, match)
            else {
              // IGDB does not link this Steam app: the scrape's IGDB id, else a title search.
              const game = library.getGame(gameId)
              const scraped = game ? scrapedIgdbId(game) : undefined
              if (scraped) add(byId, scraped, gameId)
              else bySearch.add(gameId)
            }
          }
        }
      }
      const ids = [...byId.keys()]
      const found = await gamesById(ids)
      for (const id of ids) {
        for (const gameId of byId.get(id) ?? []) {
          const match = found.get(id)
          // An id IGDB no longer has is searched by title instead.
          if (match) refs.set(gameId, match)
          else bySearch.add(gameId)
        }
      }
      log.info(
        `review scores: IGDB found ${refs.size} game(s) by Steam app or IGDB id, ${bySearch.size} to search by title`
      )

      let searched = 0
      for (const gameId of forIgdb) {
        const game = library.getGame(gameId)
        if (game) {
          const app = steamAppFor(game)
          if (refs.has(gameId)) {
            const match = refs.get(gameId) ?? null
            write(gameId, false, (via) => igdbScoreRecord(match, nowIso(), via, app))
          } else if (bySearch.has(gameId)) {
            progress.current = titleOf(game)
            report()
            const match = await search(game)
            write(gameId, false, (via) => igdbScoreRecord(match, nowIso(), via, app))
            if (++searched % PROGRESS_LOG_EVERY === 0)
              log.info(
                `review scores: ${searched} of ${bySearch.size} IGDB title search(es) done, ${fromIgdb} from IGDB so far`
              )
          }
        }
        progress.done++
      }
      progress.current = undefined
    }

    /** A title search on IGDB, one request; the convincing match, if any. */
    async function search(game: Game): Promise<IgdbRatedGame | null> {
      const title = titleOf(game)
      const term = apicalypseString(title)
      if (!term) return null
      const platformId = platformIdFor('igdb', platformKeyForGame(game))
      const where = platformId ? ` where platforms = (${platformId});` : ''
      let rows: IgdbRatedGame[]
      try {
        rows = await ask<IgdbRatedGame[]>(
          'games',
          `fields ${IGDB_FIELDS},name,first_release_date,alternative_names.name; search "${term}";${where} limit ${SEARCH_LIMIT};`
        )
      } catch (err) {
        // A title IGDB cannot search for: recorded as not found (asked again in a month), the rest carry on.
        if (!(err instanceof BadQuery)) throw err
        log.debug(`IGDB could not search for "${title}": ${err.message}`)
        rows = []
      }
      return pickIgdbMatch(title, yearOf(game.metadata.releaseDate), rows)
    }
  }

  function start(): void {
    running = (async () => {
      do {
        again = false
        try {
          await pass()
        } catch (err) {
          log.error('review scores pass failed', err)
        }
      } while (again && !disposed)
      running = null
    })()
  }

  function kick(): void {
    if (disposed) return
    if (running) {
      again = true
      return
    }
    start()
  }

  return {
    kick,
    igdbAccepted() {
      if (disposed) return
      refused = null
      if (running) {
        again = true
        return
      }
      start()
    },
    refreshIgdb(gameIds) {
      if (disposed) return
      const at = now()
      if (gameIds === undefined) {
        refreshAllAt = at
        saveState()
      } else {
        const stamp = new Date(at).toISOString()
        for (const id of gameIds) {
          const record = library.getGame(id)?.metadata.reviewScore
          // A Steam score keeps its monthly re-read; a game never read is read anyway.
          if (!record || (record.source === 'steam' && typeof record.score === 'number')) continue
          library.applyMetadata(
            id,
            { metadata: { reviewScore: { ...record, refreshAt: stamp } } },
            { overwrite: true, quiet: true }
          )
        }
      }
      kick()
    },
    refreshMissing() {
      if (disposed) return
      const stamp = new Date(now()).toISOString()
      let asked = 0
      for (const game of library.games()) {
        const record = game.metadata.reviewScore
        // Never read: read anyway. A score, or the user's own: kept as it is.
        if (!record || typeof record.score === 'number') continue
        if (game.user.metadataEdits?.reviewScore !== undefined) continue
        library.applyMetadata(
          game.id,
          { metadata: { reviewScore: { ...record, refreshAt: stamp } } },
          { overwrite: true, quiet: true }
        )
        asked++
      }
      if (asked > 0)
        log.info(
          `review scores: ${asked} game(s) without a score looked up again (refresh missing)`
        )
      kick()
    },
    async idle() {
      while (running) await running
    },
    trim() {
      deps.gmr?.trim()
    },
    dispose() {
      disposed = true
      deps.gmr?.dispose()
    }
  }
}
