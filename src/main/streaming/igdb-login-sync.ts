// The IGDB login (Settings › Metadata › IGDB: Twitch client ID and client secret), kept the same on a host and its
// paired clients, both ways. Twitch keeps one client secret per application: a new secret made for one PC ends the
// old one on every other PC, so a fill-only-empty copy (host-logins.ts, the other services) would leave the others
// with a dead login.
//
// Each PC stamps its pair with when the user last changed it there (`settings.scrapers.igdb.changedAt`; a pair taken
// from another PC keeps that PC's stamp; none, from before this sync, counts as 0) and knows whether Twitch gave it a
// token or refused it (igdb-login.ts). A client sends its pair, stamp and that knowledge to the host (POST
// /v1/logins/igdb) whenever it reaches the host and shortly after the pair changes there; the host decides, answers
// with its pair (after taking the client's when that won), and the client decides the same way on the answer.
//
// Which pair wins (pickIgdbLogin), in order: an incomplete or malformed pair never wins, nor one Twitch refused (on
// either PC); a PC without a pair or whose own pair was refused takes the other's; one whose pair works keeps it
// against a pair nobody has tried yet (the other PC tries its own and the two agree at the next exchange); otherwise
// the newest change wins, and on a tie the host's. Taking a pair copies its stamp too, so the next exchange finds the
// same pair on both PCs and nothing goes back: an old secret is either known refused or older, and never returns.
//
// The pairs travel only between paired PCs, over the host's pinned TLS connection with the client's own token, while
// "Share my logins" is on on both; they are never logged.

import { z } from 'zod'
import type { Settings } from '../../shared/types'
import type { IgdbLoginStatus } from '../scrapers/igdb-login'
import { CREDENTIAL_SCHEMAS } from '../store/settings-schema'
import { MAX_FUTURE_MS } from './favorites-sync'

/** Largest POST /v1/logins/igdb body (the host's request cap). */
export const MAX_IGDB_LOGIN_BODY_BYTES = 4096

/** One PC's IGDB login as the decision sees it. `changedAt`: milliseconds on this PC's clock (0 = never stamped). */
export interface IgdbLoginSide {
  clientId: string
  clientSecret: string
  changedAt: number
  works: IgdbLoginStatus
}

/** The IGDB login as it travels (each PC's own clock). */
export interface IgdbLoginWire {
  clientId: string
  clientSecret: string
  /** Milliseconds, 0 = never stamped. */
  changedAt: number
  works: IgdbLoginStatus
  now: number
}

export type IgdbLoginChoice = 'keep' | 'take' | 'verify-mine'

/** Clock differences below this are the request's own timing: ignored. */
const MIN_SKEW_MS = 1000
const MAX_FIELD = 500

const wireSchema = z.object({
  clientId: z.string().max(MAX_FIELD),
  clientSecret: z.string().max(MAX_FIELD),
  changedAt: z.number().finite().min(0).optional(),
  works: z.enum(['works', 'rejected', 'unknown']).optional()
})

/** A stamp (ISO) in milliseconds; none or unreadable = 0 (a pair from before the sync). */
export function stampMs(iso: string | undefined): number {
  const t = iso ? Date.parse(iso) : NaN
  return Number.isFinite(t) && t > 0 ? t : 0
}

/** This PC's IGDB login, as the decision and the wire see it. */
export function ownIgdbLogin(
  igdb: Settings['scrapers']['igdb'],
  status: (clientId: string, clientSecret: string) => IgdbLoginStatus
): IgdbLoginSide {
  const clientId = igdb.clientId?.trim() ?? ''
  const clientSecret = igdb.clientSecret?.trim() ?? ''
  return {
    clientId,
    clientSecret,
    changedAt: stampMs(igdb.changedAt),
    works: clientId && clientSecret ? status(clientId, clientSecret) : 'unknown'
  }
}

/** What a PC sends: its pair, stamp, knowledge and clock. */
export function igdbLoginWire(side: IgdbLoginSide, now: number): IgdbLoginWire {
  return { ...side, now }
}

/**
 * Another PC's IGDB login from its message, its stamp on this PC's clock (`skewMs`: their clock minus this PC's; a
 * stamp more than a day ahead of this PC's clock counts as 0, so a wrong clock never wins for good). Null when it is
 * not a readable login message.
 */
export function parseIgdbLogin(raw: unknown, now: number, skewMs: number): IgdbLoginSide | null {
  const parsed = wireSchema.safeParse(raw)
  if (!parsed.success) return null
  const { clientId, clientSecret, changedAt = 0, works = 'unknown' } = parsed.data
  let at = changedAt > 0 ? changedAt - (Math.abs(skewMs) >= MIN_SKEW_MS ? skewMs : 0) : 0
  if (at > now + MAX_FUTURE_MS || at < 0) at = 0
  return { clientId: clientId.trim(), clientSecret: clientSecret.trim(), changedAt: at, works }
}

const complete = (s: Pick<IgdbLoginSide, 'clientId' | 'clientSecret'>): boolean =>
  s.clientId !== '' && s.clientSecret !== ''

const same = (a: IgdbLoginSide, b: IgdbLoginSide): boolean =>
  a.clientId === b.clientId && a.clientSecret === b.clientSecret

/**
 * Whether this PC keeps its IGDB login or takes the other PC's (see the file comment for the order of the rules).
 * 'verify-mine': this PC's own pair was never tried and the other's works; ask Twitch for a token with this PC's own
 * pair first, then decide again with `verified` (a pair that still could not be tried goes by its stamp).
 * `rejectedHere`: whether this PC saw Twitch refuse a pair (its refusal memory).
 */
export function pickIgdbLogin(
  mine: IgdbLoginSide,
  theirs: IgdbLoginSide,
  options: {
    iAmHost: boolean
    rejectedHere: (clientId: string, clientSecret: string) => boolean
    verified?: boolean
  }
): IgdbLoginChoice {
  // 1. Only a complete pair that the settings file accepts.
  if (!complete(theirs)) return 'keep'
  if (
    !CREDENTIAL_SCHEMAS.igdb.safeParse({
      clientId: theirs.clientId,
      clientSecret: theirs.clientSecret
    }).success
  )
    return 'keep'
  // 2. The same pair: nothing to take.
  if (complete(mine) && same(mine, theirs)) return 'keep'
  // 3. Never a pair Twitch refused (on that PC or this one).
  if (theirs.works === 'rejected' || options.rejectedHere(theirs.clientId, theirs.clientSecret))
    return 'keep'
  // 4, 5. No pair of its own, or its own refused: the other's.
  if (!complete(mine) || mine.works === 'rejected') return 'take'
  // 6. Its own never tried, the other's works: try its own first.
  if (mine.works === 'unknown' && theirs.works === 'works' && !options.verified)
    return 'verify-mine'
  // 7. A working pair stays against an untried one; otherwise the newest change, a tie the host's.
  if (mine.works === 'works' && theirs.works === 'unknown') return 'keep'
  if (theirs.changedAt !== mine.changedAt)
    return theirs.changedAt > mine.changedAt ? 'take' : 'keep'
  return options.iAmHost ? 'keep' : 'take'
}
