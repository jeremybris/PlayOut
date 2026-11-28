import { mkdtempSync, readFileSync, rmSync, existsSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  createIgdbLogin,
  IGDB_CREDENTIALS_SETTLE_MS,
  igdbLoginKey,
  whenCredentialsSettle
} from './igdb-login'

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

  it('keeps the refusal across runs as a hash, never the secret, and removes the file once lifted', () => {
    const file = tempFile()
    const first = createIgdbLogin()
    first.attach(file)
    first.reject('my-client', 'my-very-secret-value')
    const saved = readFileSync(file, 'utf8')
    expect(saved).not.toContain('my-very-secret-value')
    expect(saved).not.toContain('my-client')
    expect(JSON.parse(saved)).toEqual({
      rejected: igdbLoginKey('my-client', 'my-very-secret-value')
    })

    const next = createIgdbLogin()
    next.attach(file)
    expect(next.isRejected('my-client', 'my-very-secret-value')).toBe(true)
    expect(next.isRejected('my-client', 'another')).toBe(false)
    next.clear()
    expect(existsSync(file)).toBe(false)
    const third = createIgdbLogin()
    third.attach(file)
    expect(third.isRejected('my-client', 'my-very-secret-value')).toBe(false)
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
