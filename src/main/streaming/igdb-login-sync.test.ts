import { describe, expect, it } from 'vitest'
import type { IgdbLoginStatus } from '../scrapers/igdb-login'
import {
  igdbLoginWire,
  ownIgdbLogin,
  parseIgdbLogin,
  pickIgdbLogin,
  stampMs,
  type IgdbLoginSide
} from './igdb-login-sync'

const NOW = Date.parse('2026-11-28T12:00:00Z')
const DAY = 24 * 60 * 60 * 1000

const side = (
  secret: string,
  works: IgdbLoginStatus = 'unknown',
  changedAt = 0,
  clientId = 'app-id'
): IgdbLoginSide => ({ clientId, clientSecret: secret, changedAt, works })

const nothingRejected = (): boolean => false
const asHost = { iAmHost: true, rejectedHere: nothingRejected }
const asClient = { iAmHost: false, rejectedHere: nothingRejected }

describe('pickIgdbLogin', () => {
  it('1. never takes an incomplete or malformed pair', () => {
    expect(pickIgdbLogin(side(''), side('', 'works', NOW, ''), asClient)).toBe('keep')
    expect(pickIgdbLogin(side('old'), side('', 'works', NOW), asClient)).toBe('keep')
    expect(pickIgdbLogin(side('old'), side('x'.repeat(600), 'works', NOW), asClient)).toBe('keep')
  })

  it('2. keeps the same pair', () => {
    expect(pickIgdbLogin(side('s', 'rejected', 1), side('s', 'works', NOW), asClient)).toBe('keep')
  })

  it('3. never takes a pair Twitch refused, on that PC or this one', () => {
    expect(pickIgdbLogin(side(''), side('bad', 'rejected', NOW), asClient)).toBe('keep')
    expect(pickIgdbLogin(side('old', 'rejected'), side('bad', 'rejected', NOW), asHost)).toBe(
      'keep'
    )
    const seenRefused = (_id: string, secret: string): boolean => secret === 'bad'
    expect(
      pickIgdbLogin(side('old', 'rejected'), side('bad', 'unknown', NOW), {
        iAmHost: true,
        rejectedHere: seenRefused
      })
    ).toBe('keep')
  })

  it('4. takes a pair when it has none', () => {
    expect(pickIgdbLogin(side(''), side('new'), asHost)).toBe('take')
    expect(pickIgdbLogin(side('', 'unknown', 0, ''), side('new'), asClient)).toBe('take')
  })

  it("5. takes the other's pair when its own was refused, whatever the stamps", () => {
    expect(pickIgdbLogin(side('old', 'rejected', NOW), side('new', 'unknown', 0), asHost)).toBe(
      'take'
    )
  })

  it("6. tries its own untried pair first when the other's works", () => {
    expect(pickIgdbLogin(side('mine', 'unknown', NOW), side('theirs', 'works', 0), asHost)).toBe(
      'verify-mine'
    )
    // Still untried (Twitch not reachable): the newest change.
    expect(
      pickIgdbLogin(side('mine', 'unknown', NOW), side('theirs', 'works', 0), {
        ...asHost,
        verified: true
      })
    ).toBe('keep')
    expect(
      pickIgdbLogin(side('mine', 'unknown', 0), side('theirs', 'works', NOW), {
        ...asHost,
        verified: true
      })
    ).toBe('take')
  })

  it('7. a working pair stays against an untried one; otherwise the newest change wins', () => {
    expect(pickIgdbLogin(side('mine', 'works', 0), side('theirs', 'unknown', NOW), asHost)).toBe(
      'keep'
    )
    expect(pickIgdbLogin(side('mine', 'works', 1), side('theirs', 'works', 2), asHost)).toBe('take')
    expect(pickIgdbLogin(side('mine', 'works', 2), side('theirs', 'works', 1), asClient)).toBe(
      'keep'
    )
    expect(pickIgdbLogin(side('mine', 'unknown', 5), side('theirs', 'unknown', 9), asHost)).toBe(
      'take'
    )
    // A stale "works" with an older stamp loses to a newer working pair.
    expect(
      pickIgdbLogin(side('stale', 'works', NOW - DAY), side('fresh', 'works', NOW), asHost)
    ).toBe('take')
  })

  it("ties go to the host's pair", () => {
    expect(pickIgdbLogin(side('host'), side('client'), asHost)).toBe('keep')
    expect(pickIgdbLogin(side('client'), side('host'), asClient)).toBe('take')
    expect(pickIgdbLogin(side('client', 'works'), side('host', 'works'), asClient)).toBe('take')
  })

  it("the user's case: a new secret typed on the client replaces the host's dead one, and nothing goes back", () => {
    // Twitch keeps one secret per app: the host's old one is now refused; both stamps from before the sync (0).
    const host = side('old-secret', 'rejected', 0)
    const client = side('new-secret', 'unknown', NOW)
    expect(pickIgdbLogin(host, client, asHost)).toBe('take')
    // The host's answer (now the client's pair, with its stamp) changes nothing on the client.
    const hostAfter = { ...client, works: 'unknown' as const }
    expect(pickIgdbLogin(client, hostAfter, asClient)).toBe('keep')
    // The old secret never returns: refused on the host, and older.
    expect(pickIgdbLogin(client, side('old-secret', 'rejected', 0), asClient)).toBe('keep')
    expect(
      pickIgdbLogin(side('new-secret', 'works', NOW), side('old-secret', 'unknown', 0), asClient)
    ).toBe('keep')
    // Same when the host had not noticed the refusal yet: the newer stamp wins.
    expect(pickIgdbLogin(side('old-secret', 'unknown', 0), client, asHost)).toBe('take')
  })

  it('a third PC with the stale pair cannot bring it back once the new one works', () => {
    const fresh = side('new-secret', 'works', NOW)
    expect(pickIgdbLogin(fresh, side('old-secret', 'works', 0), asHost)).toBe('keep')
    expect(pickIgdbLogin(side('old-secret', 'works', 0), fresh, asClient)).toBe('take')
  })
})

describe('parseIgdbLogin', () => {
  it('reads a login message, the stamp on this PC clock', () => {
    const wire = igdbLoginWire(side(' s ', 'works', NOW - 10_000, ' id '), NOW)
    expect(parseIgdbLogin(wire, NOW, 0)).toEqual({
      clientId: 'id',
      clientSecret: 's',
      changedAt: NOW - 10_000,
      works: 'works'
    })
    // Their clock is a minute ahead.
    expect(parseIgdbLogin({ ...wire, changedAt: NOW + 60_000 }, NOW, 60_000)?.changedAt).toBe(NOW)
    // Under a second of difference is the request's own timing.
    expect(parseIgdbLogin(wire, NOW, 500)?.changedAt).toBe(NOW - 10_000)
  })

  it('counts a stamp more than a day ahead as never stamped, and refuses what is not a login', () => {
    expect(
      parseIgdbLogin({ clientId: 'a', clientSecret: 'b', changedAt: NOW + 2 * DAY }, NOW, 0)
    ).toMatchObject({ changedAt: 0, works: 'unknown' })
    expect(parseIgdbLogin(null, NOW, 0)).toBeNull()
    expect(parseIgdbLogin({ clientId: 1, clientSecret: 'b' }, NOW, 0)).toBeNull()
    expect(parseIgdbLogin({ clientId: 'a', clientSecret: 'b', works: 'maybe' }, NOW, 0)).toBeNull()
  })
})

describe('ownIgdbLogin', () => {
  it("reads this PC's pair, its stamp (none = 0) and what Twitch said of it", () => {
    const status = (id: string, secret: string): IgdbLoginStatus =>
      id === 'id' && secret === 's' ? 'works' : 'unknown'
    expect(ownIgdbLogin({ clientId: ' id', clientSecret: 's ' }, status)).toEqual({
      clientId: 'id',
      clientSecret: 's',
      changedAt: 0,
      works: 'works'
    })
    expect(
      ownIgdbLogin(
        { clientId: '', clientSecret: '', changedAt: new Date(NOW).toISOString() },
        status
      )
    ).toEqual({ clientId: '', clientSecret: '', changedAt: NOW, works: 'unknown' })
    expect(stampMs('')).toBe(0)
    expect(stampMs('garbage')).toBe(0)
  })
})
