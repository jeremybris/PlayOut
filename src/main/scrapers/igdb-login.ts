// The IGDB login's refusal memory: Twitch answered the token request with "invalid client" / "invalid client secret"
// (a secret regenerated or an application deleted at dev.twitch.tv). Until the credentials change, or Settings'
// check says they work, no IGDB user (the scraper, review scores, the cover lane's external-id lookups) asks Twitch
// again with them: each gets an immediate "login rejected" error instead of thousands of failing requests.
//
// Remembered by a hash of the client ID and secret (never the secret itself), in memory and in
// userData/igdb-login.json, so Settings › Metadata still shows the refusal after a restart. The same file keeps the
// hash of the last credentials Twitch gave a token for (`accepted`, and when: `acceptedAt`) and the last few pairs
// Twitch refused (`dead`): the paired PCs' IGDB login sync (streaming/igdb-login-sync.ts) tells the other PCs whether
// this PC's login works without asking Twitch again, and never takes a pair this PC saw refused. Unlike the refusal
// above, `dead` outlives a change of the credentials (an old secret stays dead after the user or the sync replaced
// it); only a token for that very pair lifts it.
import { createHash } from 'crypto'
import { mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'fs'
import { dirname } from 'path'
import type { Logger } from '../logger'

export const IGDB_LOGIN_FILE = 'igdb-login.json'

/** A hash of the credentials: tells two pairs apart, gives nothing away. */
export function igdbLoginKey(clientId: string, clientSecret: string): string {
  return createHash('sha256')
    .update(`playout-igdb-login\n${clientId.trim()}\n${clientSecret.trim()}`)
    .digest('hex')
}

/** What this PC knows of a pair of credentials: Twitch gave a token for them, refused them, or neither yet. */
export type IgdbLoginStatus = 'works' | 'rejected' | 'unknown'

/** Refused pairs remembered for the sync (the newest first). */
export const IGDB_DEAD_LOGINS_KEPT = 8
/**
 * How long a token counts as proof that a pair works. Older, the pair is 'unknown' again: IGDB scores are read once,
 * so a PC can go weeks without asking Twitch, and its secret may have been replaced on another PC meanwhile.
 */
export const IGDB_WORKS_FRESH_MS = 24 * 60 * 60 * 1000
/** A token for the pair already known to work is written again once the last written one is this old. */
const ACCEPTED_REWRITE_MS = 60 * 60 * 1000

export interface IgdbLogin {
  /** Whether Twitch refused exactly these credentials. */
  isRejected(clientId: string, clientSecret: string): boolean
  /** Twitch refused these credentials; true when that is news (they were not refused already). */
  reject(clientId: string, clientSecret: string): boolean
  /**
   * These credentials work (a token, or Settings' check): they are remembered as working, and a refusal of them is
   * lifted; true when there was one.
   */
  accept(clientId: string, clientSecret: string): boolean
  /**
   * Whether Twitch gave a token for exactly these credentials within IGDB_WORKS_FRESH_MS ('works'), refused them (the
   * current refusal, or one of the last refused pairs even after the credentials changed: 'rejected'), or neither.
   */
  status(clientId: string, clientSecret: string): IgdbLoginStatus
  /** The credentials changed: any refusal is lifted; true when there was one. The dead pairs stay dead. */
  clear(): boolean
  /** Called after every change of the refusal (recorded or lifted). Returns the unsubscribe. */
  onChange(listener: () => void): () => void
  /** Read the state of the last run from `file` and keep it there from now on. */
  attach(file: string, log?: Pick<Logger, 'warn'>): void
}

const isHash = (v: unknown): v is string => typeof v === 'string' && /^[0-9a-f]{64}$/.test(v)

export function createIgdbLogin(clock: () => number = Date.now): IgdbLogin {
  let rejected: string | null = null
  /** The credentials Twitch last gave a token for, and when (ms; 0 unknown). */
  let accepted: string | null = null
  let acceptedAt = 0
  /** The pairs Twitch refused (newest first): kept across credential changes, lifted only by a token for the pair. */
  let dead: string[] = []
  let file: string | null = null
  let log: Pick<Logger, 'warn'> | undefined
  const listeners = new Set<() => void>()

  function persist(): void {
    if (!file) return
    try {
      if (!rejected && !accepted && !dead.length) {
        rmSync(file, { force: true })
        return
      }
      mkdirSync(dirname(file), { recursive: true })
      const tmp = `${file}.tmp`
      writeFileSync(
        tmp,
        JSON.stringify({
          ...(rejected ? { rejected } : {}),
          ...(accepted ? { accepted, acceptedAt } : {}),
          ...(dead.length ? { dead } : {})
        }),
        'utf8'
      )
      renameSync(tmp, file)
    } catch (err) {
      log?.warn('saving the IGDB login state failed', err)
    }
  }

  function changed(): void {
    persist()
    for (const listener of [...listeners]) {
      try {
        listener()
      } catch (err) {
        log?.warn('an IGDB login listener failed', err)
      }
    }
  }

  /** Remember a refused pair for the sync; true when that changed the list. */
  function markDead(key: string): boolean {
    if (dead[0] === key) return false
    dead = [key, ...dead.filter((k) => k !== key)].slice(0, IGDB_DEAD_LOGINS_KEPT)
    return true
  }

  return {
    isRejected(clientId, clientSecret) {
      return rejected !== null && rejected === igdbLoginKey(clientId, clientSecret)
    },
    reject(clientId, clientSecret) {
      const key = igdbLoginKey(clientId, clientSecret)
      const listChanged = markDead(key)
      const wasAccepted = accepted === key
      if (wasAccepted) {
        accepted = null
        acceptedAt = 0
      }
      if (rejected === key) {
        if (listChanged || wasAccepted) persist()
        return false
      }
      rejected = key
      changed()
      return true
    },
    accept(clientId, clientSecret) {
      const key = igdbLoginKey(clientId, clientSecret)
      const t = clock()
      const wasDead = dead.includes(key)
      if (wasDead) dead = dead.filter((k) => k !== key)
      if (rejected === null || rejected !== key) {
        // No refusal lifted (no listener call): only remembered as working, written when that is news (a new pair, a
        // pair no longer dead, or a proof an hour old renewed).
        if (accepted !== key || wasDead || t - acceptedAt >= ACCEPTED_REWRITE_MS) {
          accepted = key
          acceptedAt = t
          persist()
        }
        return false
      }
      rejected = null
      accepted = key
      acceptedAt = t
      changed()
      return true
    },
    status(clientId, clientSecret) {
      const key = igdbLoginKey(clientId, clientSecret)
      if (rejected === key || dead.includes(key)) return 'rejected'
      // A token proves the pair works only for a while (another PC may have made a new secret since).
      return accepted === key && clock() - acceptedAt < IGDB_WORKS_FRESH_MS ? 'works' : 'unknown'
    },
    clear() {
      if (rejected === null) return false
      rejected = null
      changed()
      return true
    },
    onChange(listener) {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
    attach(path, logger) {
      file = path
      log = logger
      try {
        const parsed = JSON.parse(readFileSync(path, 'utf8')) as {
          rejected?: unknown
          accepted?: unknown
          acceptedAt?: unknown
          dead?: unknown
        } | null
        // Only what was recorded before this run's first token answer: an answer from this run is newer.
        if (rejected === null && accepted === null && !dead.length) {
          if (isHash(parsed?.rejected)) rejected = parsed.rejected
          if (Array.isArray(parsed?.dead))
            dead = [...new Set(parsed.dead.filter(isHash))].slice(0, IGDB_DEAD_LOGINS_KEPT)
          // A file from before `dead`: its refusal is the one dead pair known.
          if (rejected && !dead.includes(rejected))
            dead = [rejected, ...dead].slice(0, IGDB_DEAD_LOGINS_KEPT)
          if (isHash(parsed?.accepted) && !dead.includes(parsed.accepted)) {
            accepted = parsed.accepted
            // No time (a file from before it): no proof until the next token.
            const at = typeof parsed.acceptedAt === 'number' ? parsed.acceptedAt : 0
            acceptedAt = Number.isFinite(at) && at > 0 ? at : 0
          }
        }
      } catch {
        // No file (nothing was refused) or an unreadable one: nothing is refused.
      }
    }
  }
}

/**
 * How long the IGDB credentials must stay unchanged before the review scores are read with them. Settings saves
 * the Client ID and the Client Secret one field at a time, so without the wait a half-entered pair (the new ID
 * with the old secret) would be sent to Twitch, refused, and use up the run's one "IGDB rejected your login" toast.
 */
export const IGDB_CREDENTIALS_SETTLE_MS = 3000

/** Runs `action` once the calls to the returned function have stopped for `delayMs`. */
export function whenCredentialsSettle(
  action: () => void,
  delayMs = IGDB_CREDENTIALS_SETTLE_MS
): { changed(): void; dispose(): void } {
  let timer: ReturnType<typeof setTimeout> | null = null
  return {
    changed() {
      if (timer) clearTimeout(timer)
      timer = setTimeout(() => {
        timer = null
        action()
      }, delayMs)
      timer.unref?.()
    },
    dispose() {
      if (timer) clearTimeout(timer)
      timer = null
    }
  }
}

/** The app's one IGDB login state, shared by every IGDB user (igdb.ts's `igdbScraper`). */
export const igdbLogin: IgdbLogin = createIgdbLogin()
