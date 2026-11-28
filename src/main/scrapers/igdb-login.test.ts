import { mkdtempSync, readFileSync, rmSync, existsSync, writeFileSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  createIgdbLogin,
  IGDB_CREDENTIALS_SETTLE_MS,
  IGDB_DEAD_LOGINS_KEPT,
  IGDB_WORKS_FRESH_MS,
  igdbLoginKey,
  whenCredentialsSettle
} from './igdb-login'
import { pickIgdbLogin, type IgdbLoginSide } from '../streaming/igdb-login-sync'

const dirs: string[] = []
function tempFile(): string {
  const dir = mkdtempSync(join(tmpdir(), 'playout-igdb-login-'))
  dirs.push(dir)
  return join(dir, 'igdb-login.json')
}

afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true })
})

describe('igdb-login', () => {
  it('remembers a refusal for exactly those credentials, and says each change once', () => {
    const login = createIgdbLogin()
    const changes = vi.fn()
    login.onChange(changes)
    expect(login.reject('id', 'secret')).toBe(true)
    expect(login.reject('id', 'secret')).toBe(false)
    expect(login.isRejected('id', 'secret')).toBe(true)
    expect(login.isRejected('id', 'new-secret')).toBe(false)
    expect(login.accept('id', 'new-secret')).toBe(false)
    expect(login.isRejected('id', 'secret')).toBe(true)
    expect(login.accept('id', 'secret')).toBe(true)
    expect(login.isRejected('id', 'secret')).toBe(false)
    login.reject('id', 'secret')
    expect(login.clear()).toBe(true)
    expect(login.clear()).toBe(false)
    expect(changes).toHaveBeenCalledTimes(4)
  })

  it('keeps the refusal across runs as a hash, never the secret; a lifted refusal stays dead for the sync', () => {
    const file = tempFile()
    const first = createIgdbLogin()
    first.attach(file)
    first.reject('my-client', 'my-very-secret-value')
    const saved = readFileSync(file, 'utf8')
    expect(saved).not.toContain('my-very-secret-value')
    expect(saved).not.toContain('my-client')
    const key = igdbLoginKey('my-client', 'my-very-secret-value')
    expect(JSON.parse(saved)).toEqual({ rejected: key, dead: [key] })

    const next = createIgdbLogin()
    next.attach(file)
    expect(next.isRejected('my-client', 'my-very-secret-value')).toBe(true)
    expect(next.isRejected('my-client', 'another')).toBe(false)
    next.clear()
    const third = createIgdbLogin()
    third.attach(file)
    // The refusal (Settings' red status, the scraper's guard) is lifted; the sync still knows the pair is dead.
    expect(third.isRejected('my-client', 'my-very-secret-value')).toBe(false)
    expect(third.status('my-client', 'my-very-secret-value')).toBe('rejected')
    // A token for it lifts that too: only the working pair is left to keep.
    third.accept('my-client', 'my-very-secret-value')
    expect(third.status('my-client', 'my-very-secret-value')).toBe('works')
    expect(existsSync(file)).toBe(true)
    expect(Object.keys(JSON.parse(readFileSync(file, 'utf8'))).sort()).toEqual([
      'accepted',
      'acceptedAt'
    ])
  })

  it('ignores an unreadable file', () => {
    const file = tempFile()
    const login = createIgdbLogin()
    login.attach(join(file, 'missing', 'x.json'))
    expect(login.isRejected('a', 'b')).toBe(false)
  })
})

describe('whenCredentialsSettle', () => {
  afterEach(() => {
    vi.useRealTimers()
  })

  it('waits until the Client ID and the Client Secret have both been saved before acting once', () => {
    vi.useFakeTimers()
    const action = vi.fn()
    const settle = whenCredentialsSettle(action)
    // Settings saves the new Client ID, then (a second later) the new Client Secret.
    settle.changed()
    vi.advanceTimersByTime(1000)
    settle.changed()
    vi.advanceTimersByTime(IGDB_CREDENTIALS_SETTLE_MS - 1)
    expect(action).not.toHaveBeenCalled()
    vi.advanceTimersByTime(1)
    expect(action).toHaveBeenCalledTimes(1)
    vi.advanceTimersByTime(IGDB_CREDENTIALS_SETTLE_MS * 2)
    expect(action).toHaveBeenCalledTimes(1)
  })

  it('does nothing once disposed', () => {
    vi.useFakeTimers()
    const action = vi.fn()
    const settle = whenCredentialsSettle(action)
    settle.changed()
    settle.dispose()
    vi.advanceTimersByTime(IGDB_CREDENTIALS_SETTLE_MS * 2)
    expect(action).not.toHaveBeenCalled()
  })
})

describe('igdb-login status', () => {
  it('knows which credentials worked, which were refused, and which were never tried', () => {
    const login = createIgdbLogin()
    const changes = vi.fn()
    login.onChange(changes)
    expect(login.status('id', 'a')).toBe('unknown')
    // A token with no refusal to lift: remembered as working, no listener call.
    expect(login.accept('id', 'a')).toBe(false)
    expect(changes).not.toHaveBeenCalled()
    expect(login.status('id', 'a')).toBe('works')
    expect(login.status('id', 'b')).toBe('unknown')
    login.reject('id', 'a')
    expect(login.status('id', 'a')).toBe('rejected')
    expect(login.accept('id', 'a')).toBe(true)
    expect(login.status('id', 'a')).toBe('works')
    // New credentials: the refusal memory is cleared, the working pair stays known by its hash.
    login.clear()
    expect(login.status('id', 'a')).toBe('works')
  })

  it('keeps the working pair across runs as a hash, and still reads a file of the old format', () => {
    const file = tempFile()
    const first = createIgdbLogin(() => 5000)
    first.attach(file)
    first.accept('my-client', 'my-very-secret-value')
    first.reject('my-client', 'old-secret')
    const saved = readFileSync(file, 'utf8')
    expect(saved).not.toContain('my-very-secret-value')
    expect(JSON.parse(saved)).toEqual({
      rejected: igdbLoginKey('my-client', 'old-secret'),
      accepted: igdbLoginKey('my-client', 'my-very-secret-value'),
      acceptedAt: 5000,
      dead: [igdbLoginKey('my-client', 'old-secret')]
    })
    const next = createIgdbLogin(() => 6000)
    next.attach(file)
    expect(next.status('my-client', 'my-very-secret-value')).toBe('works')
    expect(next.status('my-client', 'old-secret')).toBe('rejected')

    const old = tempFile()
    writeFileSync(old, JSON.stringify({ rejected: igdbLoginKey('a', 'b') }))
    const fromOld = createIgdbLogin()
    fromOld.attach(old)
    expect(fromOld.status('a', 'b')).toBe('rejected')
    expect(fromOld.status('a', 'c')).toBe('unknown')
  })
})

describe('igdb-login for the paired PCs (dead pairs, fresh proof)', () => {
  it('keeps the last refused pairs dead across credential changes; only a token for that pair lifts it', () => {
    const login = createIgdbLogin()
    login.reject('id', 's1')
    // The credentials change (the user, or a pair taken from another PC): the refusal is lifted, the pair stays dead.
    login.clear()
    expect(login.isRejected('id', 's1')).toBe(false)
    expect(login.status('id', 's1')).toBe('rejected')
    login.reject('id', 's2')
    expect(login.status('id', 's1')).toBe('rejected')
    expect(login.status('id', 's2')).toBe('rejected')
    login.accept('id', 's1')
    expect(login.status('id', 's1')).toBe('works')
    expect(login.status('id', 's2')).toBe('rejected')
    // Only the newest few are kept.
    for (let i = 0; i < IGDB_DEAD_LOGINS_KEPT; i++) login.reject('id', 'x' + i)
    expect(login.status('id', 's2')).toBe('unknown')
    expect(login.status('id', 'x0')).toBe('rejected')
  })

  it('counts a token as proof that a pair works for a day only, renewed by the next token', () => {
    let t = 1_000_000
    const login = createIgdbLogin(() => t)
    const file = tempFile()
    login.attach(file)
    login.accept('id', 'a')
    t += IGDB_WORKS_FRESH_MS - 1
    expect(login.status('id', 'a')).toBe('works')
    t += 1
    expect(login.status('id', 'a')).toBe('unknown')
    login.accept('id', 'a')
    expect(login.status('id', 'a')).toBe('works')
    expect(JSON.parse(readFileSync(file, 'utf8')).acceptedAt).toBe(t)
    // A file without the time (from before it): no proof until the next token.
    const old = tempFile()
    writeFileSync(old, JSON.stringify({ accepted: igdbLoginKey('id', 'a') }))
    const fromOld = createIgdbLogin(() => t)
    fromOld.attach(old)
    expect(fromOld.status('id', 'a')).toBe('unknown')
  })

  it('never lets a dead secret come back to a PC that took the working one (no ping-pong)', () => {
    let t = 10 * IGDB_WORKS_FRESH_MS
    const ID = 'abcdefghij0123456789abcdefghij'
    const S1 = 'dead0123456789abcdefghij012345'
    const S2 = 'live0123456789abcdefghij012345'
    const side = (
      secret: string,
      changedAt: number,
      works: IgdbLoginSide['works']
    ): IgdbLoginSide => ({
      clientId: ID,
      clientSecret: secret,
      changedAt,
      works
    })
    const host = createIgdbLogin(() => t)
    const rejectedHere = (id: string, secret: string): boolean =>
      host.status(id, secret) === 'rejected'
    host.reject(ID, S1)
    // The host takes client C's new secret; the credential change lifts the refusal (index.ts calls clear()).
    expect(
      pickIgdbLogin(side(S1, 1000, 'rejected'), side(S2, 2000, 'works'), {
        iAmHost: true,
        rejectedHere
      })
    ).toBe('take')
    host.clear()
    host.accept(ID, S2)
    // Client C2 still has the dead S1, says it works and (a clock changed since) looks newer: the host keeps S2.
    expect(
      pickIgdbLogin(side(S2, 2000, 'works'), side(S1, 2500, 'works'), {
        iAmHost: true,
        rejectedHere
      })
    ).toBe('keep')
    // C2's own proof of S1 from weeks ago is not sent as 'works' any more.
    const c2 = createIgdbLogin(() => t)
    c2.accept(ID, S1)
    t += 14 * IGDB_WORKS_FRESH_MS
    expect(c2.status(ID, S1)).toBe('unknown')
  })
})
