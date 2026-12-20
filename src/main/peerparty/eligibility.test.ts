import { describe, expect, it } from 'vitest'
import type { Game } from '../../shared/types'
import {
  offlineFallsThrough,
  peerPartyEligibility,
  type PeerPartyProbe,
  type PeerPartyVerdict
} from './eligibility'

function makeGame(overrides: Partial<Game> = {}): Game {
  return {
    id: 'steam:620',
    source: 'steam',
    externalId: '620',
    platformId: 'windows',
    title: 'Portal 2',
    sortTitle: 'portal 2',
    installed: true,
    installDir: 'D:\\Games\\Portal 2',
    launch: { kind: 'uri', uri: 'steam://rungameid/620' },
    tracking: { mode: 'installDir', installDir: 'D:\\Games\\Portal 2' },
    hidden: false,
    favorite: false,
    playtimeMinutes: 0,
    playCount: 0,
    addedAt: '2026-01-01T00:00:00.000Z',
    metadata: { steamTags: { tags: ['Puzzle', 'Online Co-Op'], vac: false } } as Game['metadata'],
    media: {},
    metadataStatus: 'done',
    user: {},
    ...overrides
  }
}

const clean: PeerPartyProbe = {
  antiCheat: [],
  antiCheatComplete: true,
  exe: 'D:\\Games\\Portal 2\\portal2.exe',
  services: ['steamworks']
}

describe('peerPartyEligibility', () => {
  it('offers an installed multiplayer game with a supported service and no anti-cheat', () => {
    expect(peerPartyEligibility(makeGame(), clean)).toEqual({
      blocked: null,
      reason: null,
      services: ['steamworks'],
      antiCheat: [],
      exe: clean.exe,
      needsScan: false
    })
  })

  it('asks for a folder scan only once the metadata checks pass', () => {
    expect(peerPartyEligibility(makeGame()).needsScan).toBe(true)
    expect(peerPartyEligibility(makeGame({ installed: false })).needsScan).toBe(false)
  })

  it('checks in order: remote, ROM, recompilation, installed, folder, tags, multiplayer', () => {
    const block = (g: Partial<Game>): string | null =>
      peerPartyEligibility(makeGame(g), clean).blocked
    expect(block({ remote: {} as Game['remote'], installed: false })).toBe('remote')
    expect(block({ source: 'rom' })).toBe('rom')
    expect(block({ launch: { kind: 'emulator', systemId: 'snes', romPath: 'x.sfc' } })).toBe('rom')
    expect(block({ extra: { recompOnly: 'sm64' }, installed: false })).toBe('recomp')
    expect(block({ installed: false })).toBe('not-installed')
    expect(block({ installDir: undefined })).toBe('no-folder')
    expect(
      block({
        metadata: { steamTags: { tags: ['Competitive', 'Online Co-Op'] } } as Game['metadata']
      })
    ).toBe('competitive')
    // Ricochet (Call of Duty since 2019) leaves no files: known by the title.
    expect(block({ title: 'Call of Duty®: Modern Warfare® III' })).toBe('anti-cheat')
    // An Xbox 360 game in Windows' emulator.
    expect(
      block({ source: 'xbox', externalId: 'Xbox360BackwardCompatibil.PrimaryFuzion_ksqcvrsvwz2jp' })
    ).toBe('no-service')
    expect(
      block({ metadata: { genres: ['Free to Play', 'Multiplayer'] } as Game['metadata'] })
    ).toBe('competitive')
    expect(block({ metadata: { steamTags: { tags: ['Puzzle'] } } as Game['metadata'] })).toBe(
      'no-multiplayer'
    )
  })

  it('treats local multiplayer, LAN tags and 2+ players as multiplayer', () => {
    const ok = (metadata: Partial<Game['metadata']>): boolean =>
      peerPartyEligibility(
        makeGame({
          metadata: { steamTags: { tags: [], vac: false }, ...metadata } as Game['metadata']
        }),
        clean
      ).blocked === null
    expect(ok({ tags: ['split screen'] })).toBe(true)
    expect(ok({ genres: ['LAN'] })).toBe(true)
    expect(ok({ localPlayers: { max: 4 } } as Partial<Game['metadata']>)).toBe(true)
    expect(ok({ localPlayers: { max: 1 } } as Partial<Game['metadata']>)).toBe(false)
  })

  it('blocks Valve Anti-Cheat from Steam, and a Steam game whose VAC answer is not read yet', () => {
    const tags = (steamTags: object): Game['metadata'] =>
      ({ steamTags: { tags: ['Online Co-Op'], ...steamTags } }) as Game['metadata']
    const vac = peerPartyEligibility(makeGame({ metadata: tags({ vac: true }) }), clean)
    expect(vac.blocked).toBe('anti-cheat')
    expect(vac.reason).toContain('Valve Anti-Cheat')
    expect(peerPartyEligibility(makeGame({ metadata: tags({}) }), clean).blocked).toBe(
      'anti-cheat-unknown'
    )
    // Another store's game: VAC blocks it when its matched Steam app has it; no answer is not a block.
    const epic = { source: 'epic', launch: { kind: 'uri', uri: 'x' } } as Partial<Game>
    expect(
      peerPartyEligibility(makeGame({ ...epic, metadata: tags({ vac: true }) }), clean).blocked
    ).toBe('anti-cheat')
    expect(peerPartyEligibility(makeGame({ ...epic, metadata: tags({}) }), clean).blocked).toBe(
      null
    )
  })

  it('blocks anti-cheat found, an unknown anti-cheat answer, no program and no service', () => {
    const g = makeGame()
    const v = peerPartyEligibility(g, { ...clean, antiCheat: ['Easy Anti-Cheat'] })
    expect(v.blocked).toBe('anti-cheat')
    expect(v.reason).toContain('Easy Anti-Cheat')
    expect(peerPartyEligibility(g, { ...clean, antiCheatComplete: false }).blocked).toBe(
      'anti-cheat-unknown'
    )
    expect(
      peerPartyEligibility(g, { ...clean, antiCheatError: true, antiCheatComplete: false }).blocked
    ).toBe('anti-cheat-unknown')
    expect(peerPartyEligibility(g, { ...clean, exe: null }).blocked).toBe('no-exe')
    expect(peerPartyEligibility(g, { ...clean, services: [] }).blocked).toBe('no-service')
  })
})

describe('peerPartyEligibility for Offline Mode', () => {
  const offline = (g: Partial<Game>, probe: PeerPartyProbe = clean): PeerPartyVerdict =>
    peerPartyEligibility(makeGame(g), probe, 'offline')
  const solo = { metadata: { steamTags: { tags: ['Puzzle'], vac: false } } as Game['metadata'] }

  it('passes a single-player game with no multiplayer service', () => {
    expect(offline(solo, { ...clean, services: [] })).toMatchObject({
      blocked: null,
      exe: clean.exe,
      needsScan: false
    })
    expect(peerPartyEligibility(makeGame(solo), undefined, 'offline').needsScan).toBe(true)
    // The LAN verdict for the same game is unchanged.
    expect(peerPartyEligibility(makeGame(solo), { ...clean, services: [] }).blocked).toBe(
      'no-multiplayer'
    )
    expect(peerPartyEligibility(makeGame(), { ...clean, services: [] }).blocked).toBe('no-service')
  })

  it('keeps every anti-cheat check: VAC, VAC unknown, kernel titles, competitive tags, the scan', () => {
    const vac = { metadata: { steamTags: { tags: ['Puzzle'], vac: true } } as Game['metadata'] }
    expect(offline(vac).blocked).toBe('anti-cheat')
    expect(
      offline({ metadata: { steamTags: { tags: ['Puzzle'] } } as Game['metadata'] }).blocked
    ).toBe('anti-cheat-unknown')
    expect(offline({ ...solo, title: 'Call of Duty: Black Ops 6' }).blocked).toBe('anti-cheat')
    expect(
      offline({
        metadata: { steamTags: { tags: ['Free to Play'], vac: false } } as Game['metadata']
      }).blocked
    ).toBe('competitive')
    expect(offline(solo, { ...clean, antiCheat: ['EasyAntiCheat'] }).blocked).toBe('anti-cheat')
    expect(offline(solo, { ...clean, antiCheatComplete: false }).blocked).toBe('anti-cheat-unknown')
    expect(offline(solo, { ...clean, antiCheatError: true }).blocked).toBe('anti-cheat-unknown')
  })

  it('counts a Battle.net game as anti-cheat unknown (Warden leaves no files), before any scan', () => {
    const d2r = { ...solo, source: 'battlenet' as const, title: 'Diablo II: Resurrected' }
    const v = offline(d2r)
    expect(v.blocked).toBe('anti-cheat-unknown')
    expect(v.reason).toMatch(/Battle\.net/)
    expect(peerPartyEligibility(makeGame(d2r), undefined, 'offline')).toMatchObject({
      blocked: 'anti-cheat-unknown',
      needsScan: false
    })
    expect(offlineFallsThrough(v.blocked)).toBe(false)
    // Other stores still go by the scan.
    expect(offline({ ...solo, source: 'gog' }).blocked).toBeNull()
  })

  it('blocks a game with no program and an Xbox 360 game', () => {
    expect(offline(solo, { ...clean, exe: null }).blocked).toBe('no-exe')
    expect(
      offline(
        { ...solo, source: 'xbox', externalId: 'Microsoft.Xbox360BackwardCompatibility_x' },
        clean
      ).reason
    ).toMatch(/Xbox 360/)
  })

  it('lets games it never applies to fall through silently', () => {
    for (const g of [
      { remote: {} as Game['remote'] },
      { source: 'rom' as const },
      { extra: { recompOnly: 'sm64' }, installed: false },
      { installed: false },
      { installDir: undefined }
    ]) {
      const v = offline({ ...solo, ...g })
      expect(offlineFallsThrough(v.blocked)).toBe(true)
    }
    expect(offlineFallsThrough('anti-cheat')).toBe(false)
    expect(offlineFallsThrough('no-exe')).toBe(false)
    expect(offlineFallsThrough(null)).toBe(false)
  })
})
