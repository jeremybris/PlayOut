// The IGDB login's refusal memory: Twitch answered the token request with "invalid client" / "invalid client secret"
// (a secret regenerated or an application deleted at dev.twitch.tv). Until the credentials change, or Settings'
// check says they work, no IGDB user (the scraper, review scores, the cover lane's external-id lookups) asks Twitch
// again with them: each gets an immediate "login rejected" error instead of thousands of failing requests.
//
// Remembered by a hash of the client ID and secret (never the secret itself), in memory and in
// userData/igdb-login.json, so Settings › Metadata still shows the refusal after a restart.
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

export interface IgdbLogin {
  /** Whether Twitch refused exactly these credentials. */
  isRejected(clientId: string, clientSecret: string): boolean
  /** Twitch refused these credentials; true when that is news (they were not refused already). */
  reject(clientId: string, clientSecret: string): boolean
  /** These credentials work (a token, or Settings' check): a refusal of them is lifted; true when there was one. */
  accept(clientId: string, clientSecret: string): boolean
  /** The credentials changed: any refusal is lifted; true when there was one. */
  clear(): boolean
  /** Called after every change (a refusal recorded or lifted). Returns the unsubscribe. */
  onChange(listener: () => void): () => void
  /** Read the refusal of the last run from `file` and keep it there from now on. */
  attach(file: string, log?: Pick<Logger, 'warn'>): void
}

export function createIgdbLogin(): IgdbLogin {
  let rejected: string | null = null
  let file: string | null = null
  let log: Pick<Logger, 'warn'> | undefined
  const listeners = new Set<() => void>()

  function persist(): void {
    if (!file) return
    try {
      if (!rejected) {
        rmSync(file, { force: true })
        return
      }
      mkdirSync(dirname(file), { recursive: true })
      const tmp = `${file}.tmp`
      writeFileSync(tmp, JSON.stringify({ rejected }), 'utf8')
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

  return {
    isRejected(clientId, clientSecret) {
      return rejected !== null && rejected === igdbLoginKey(clientId, clientSecret)
    },
    reject(clientId, clientSecret) {
      const key = igdbLoginKey(clientId, clientSecret)
      if (rejected === key) return false
      rejected = key
      changed()
      return true
    },
    accept(clientId, clientSecret) {
      if (rejected === null || rejected !== igdbLoginKey(clientId, clientSecret)) return false
      rejected = null
      changed()
      return true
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
        const parsed = JSON.parse(readFileSync(path, 'utf8')) as { rejected?: unknown } | null
        const key = parsed?.rejected
        // Only a refusal recorded before this run's first token answer: one from this run is newer.
        if (rejected === null && typeof key === 'string' && /^[0-9a-f]{64}$/.test(key))
          rejected = key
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
