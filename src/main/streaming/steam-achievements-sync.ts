// The Steam achievements scan's answers, shared between a host and its paired clients (POST /v1/steam-achievements): a
// game one PC read from Steam (its unlocked / total, or Steam's "no achievements") is taken by the other PCs, so they
// need not ask Steam for it. That matters most for a Steam account read with a Web API key, one game per request
// (achievements/steam.ts), where a large library's first pass takes a while.
//
// Both directions in one request, like the other syncs: the client sends its answers newer than those it sent the host
// before, and the host answers with its own newer than the last answer the client took. A Steam game has the same id on
// every PC (`steam:<app id>`), so no matching is needed; each side takes only games it has, read by the same app id,
// and only answers newer than its own (achievements-service.ts takeSteamReads).
//
// Counts belong to an account: they cross only when both PCs read the same Steam account (SteamID64). Steam's "no
// achievements" is no account's, so it always crosses.

import { z } from 'zod'
import type { SteamRead } from '../achievements/achievements-service'
import { MAX_FUTURE_MS } from './favorites-sync'

/** Most answers in one message (a large Steam library has a few thousand games). */
export const MAX_STEAM_READS = 20_000
/** Largest POST /v1/steam-achievements body (the host's request cap). */
export const MAX_STEAM_ACHIEVEMENTS_BODY_BYTES = 4 * 1024 * 1024
/** Clock differences below this are the request's own timing: ignored. */
const MIN_SKEW_MS = 1000
/** A count no game reaches. */
const MAX_COUNT = 100_000

const readSchema = z.object({
  gameId: z
    .string()
    .max(40)
    .regex(/^steam:\d{1,10}$/),
  appId: z.number().int().positive().max(1e10),
  at: z.number().finite().min(0),
  kind: z.enum(['counts', 'none', 'empty']),
  unlocked: z.number().int().min(0).max(MAX_COUNT).optional(),
  total: z.number().int().min(1).max(MAX_COUNT).optional()
})

/** A SteamID64 as either side sends it: 17 digits, else none. */
export function parseSteamId(raw: unknown): string | null {
  return typeof raw === 'string' && /^\d{17}$/.test(raw) ? raw : null
}

/** Whether counts may cross: both PCs read the same Steam account. */
export function sameSteamAccount(mine: string | null, theirs: string | null): boolean {
  return !!mine && !!theirs && mine === theirs
}

/**
 * Another PC's answers from its message, their times on this PC's clock (`skewMs`: their clock minus this PC's; a time
 * ahead of this PC's clock is now). Unreadable answers are left out (counts without a total, more unlocked than total,
 * an id that does not name its app id); null when it is not a list.
 */
export function parseSteamReads(raw: unknown, now: number, skewMs: number): SteamRead[] | null {
  if (!Array.isArray(raw)) return null
  const shift = Math.abs(skewMs) >= MIN_SKEW_MS ? skewMs : 0
  const out: SteamRead[] = []
  for (const item of raw.slice(0, MAX_STEAM_READS)) {
    const parsed = readSchema.safeParse(item)
    if (!parsed.success) continue
    const r = parsed.data
    if (r.gameId !== `steam:${r.appId}`) continue
    if (r.kind === 'counts' && (r.total === undefined || (r.unlocked ?? 0) > r.total)) continue
    const at = r.at - shift
    if (at > now + MAX_FUTURE_MS) continue
    out.push({
      gameId: r.gameId,
      appId: r.appId,
      at: Math.max(0, Math.min(at, now)),
      kind: r.kind,
      ...(r.kind === 'counts' ? { unlocked: r.unlocked ?? 0, total: r.total } : {})
    })
  }
  return out
}

/**
 * The answers to send to a PC: only Steam games (`steam:` ids, the same on every PC), at most MAX_STEAM_READS (newest
 * first), and only "no achievements" when the two PCs read different Steam accounts (or either reads none).
 */
export function steamReadsToSend(reads: SteamRead[], sameAccount: boolean): SteamRead[] {
  return reads
    .filter((r) => r.gameId === `steam:${r.appId}` && (sameAccount || r.kind === 'none'))
    .sort((a, b) => b.at - a.at)
    .slice(0, MAX_STEAM_READS)
}
