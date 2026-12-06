import { describe, expect, it } from 'vitest'
import {
  MAX_STEAM_READS,
  parseSteamId,
  parseSteamReads,
  sameSteamAccount,
  steamReadsToSend
} from './steam-achievements-sync'

const NOW = 1_800_000_000_000

describe('parseSteamReads', () => {
  it('keeps readable answers, on this PC clock, and drops broken ones', () => {
    const out = parseSteamReads(
      [
        { gameId: 'steam:620', appId: 620, at: NOW - 5000, kind: 'counts', unlocked: 3, total: 51 },
        { gameId: 'steam:2640', appId: 2640, at: NOW - 4000, kind: 'none' },
        { gameId: 'steam:440', appId: 440, at: NOW - 3000, kind: 'empty' },
        // An id naming another app, counts without a total, more unlocked than total, an unknown kind, not a Steam id.
        { gameId: 'steam:1', appId: 2, at: NOW, kind: 'none' },
        { gameId: 'steam:3', appId: 3, at: NOW, kind: 'counts', unlocked: 1 },
        { gameId: 'steam:4', appId: 4, at: NOW, kind: 'counts', unlocked: 9, total: 3 },
        { gameId: 'steam:5', appId: 5, at: NOW, kind: 'maybe' },
        { gameId: 'gog:5', appId: 5, at: NOW, kind: 'none' },
        'junk'
      ],
      NOW,
      // Their clock is 10 s ahead.
      10_000
    )
    expect(out).toEqual([
      { gameId: 'steam:620', appId: 620, at: NOW - 15_000, kind: 'counts', unlocked: 3, total: 51 },
      { gameId: 'steam:2640', appId: 2640, at: NOW - 14_000, kind: 'none' },
      { gameId: 'steam:440', appId: 440, at: NOW - 13_000, kind: 'empty' }
    ])
  })

  it('ignores a tiny clock difference, drops answers from the future and caps the list', () => {
    expect(
      parseSteamReads([{ gameId: 'steam:1', appId: 1, at: NOW, kind: 'none' }], NOW, 500)?.[0].at
    ).toBe(NOW)
    expect(
      parseSteamReads(
        [{ gameId: 'steam:1', appId: 1, at: NOW + 25 * 3600_000, kind: 'none' }],
        NOW,
        0
      )
    ).toEqual([])
    const many = Array.from({ length: MAX_STEAM_READS + 5 }, (_, i) => ({
      gameId: `steam:${i + 1}`,
      appId: i + 1,
      at: NOW,
      kind: 'none'
    }))
    expect(parseSteamReads(many, NOW, 0)).toHaveLength(MAX_STEAM_READS)
    expect(parseSteamReads({}, NOW, 0)).toBeNull()
  })
})

describe('steamReadsToSend and the account check', () => {
  const reads = [
    { gameId: 'steam:620', appId: 620, at: 1, kind: 'counts' as const, unlocked: 1, total: 2 },
    { gameId: 'steam:2640', appId: 2640, at: 3, kind: 'none' as const },
    { gameId: 'steam:440', appId: 440, at: 2, kind: 'empty' as const }
  ]

  it('sends everything, newest first, to a PC reading the same Steam account', () => {
    expect(steamReadsToSend(reads, true).map((r) => r.gameId)).toEqual([
      'steam:2640',
      'steam:440',
      'steam:620'
    ])
  })

  it('sends only "no achievements" to a PC reading another account (or none)', () => {
    expect(steamReadsToSend(reads, false).map((r) => r.gameId)).toEqual(['steam:2640'])
  })

  it('matches accounts by SteamID64 only when both are known', () => {
    expect(parseSteamId('76561197984228275')).toBe('76561197984228275')
    expect(parseSteamId('123')).toBeNull()
    expect(parseSteamId(76561197984)).toBeNull()
    expect(sameSteamAccount('76561197984228275', '76561197984228275')).toBe(true)
    expect(sameSteamAccount('76561197984228275', '76561197984228276')).toBe(false)
    expect(sameSteamAccount(null, null)).toBe(false)
  })
})
