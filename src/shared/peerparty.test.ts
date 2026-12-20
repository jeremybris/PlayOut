import { describe, expect, it } from 'vitest'
import {
  isXbox360BackwardCompatible,
  PEERPARTY_BLOCK_TAGS,
  PEERPARTY_MULTIPLAYER_TAGS,
  peerPartyBlockTags,
  peerPartyHasMultiplayer,
  peerPartyForOverlay,
  peerPartyKernelAntiCheat,
  offlinePlayState,
  splitScreenMaxPlayers,
  splitScreenPlan
} from './peerparty'
import type { Game } from './types'

const meta = (m: Partial<Game['metadata']>): Pick<Game, 'metadata'> => ({
  metadata: m as Game['metadata']
})

describe('PeerParty tags', () => {
  it('blocks Free to Play, Competitive, eSports and MMO, but not a plain PvP tag', () => {
    expect(PEERPARTY_BLOCK_TAGS).toContain('Free to Play')
    expect(PEERPARTY_BLOCK_TAGS).not.toContain('PvP')
    // TowerFall, Spelunky 2, Age of Mythology: PvP and LAN-friendly, no anti-cheat.
    expect(
      peerPartyBlockTags(meta({ steamTags: { tags: ['pvp', 'Online Co-Op'] } } as never))
    ).toEqual([])
    expect(
      peerPartyBlockTags(meta({ steamTags: { tags: ['PvP', 'Competitive'] } } as never))
    ).toEqual(['Competitive'])
    expect(peerPartyBlockTags(meta({ tags: ['Free To Play'] }))).toEqual(['Free to Play'])
    expect(peerPartyBlockTags(meta({ steamTags: { tags: ['Online Co-Op'] } } as never))).toEqual([])
  })

  it('blocks competitive genres and tags of games with no Steam tags', () => {
    expect(peerPartyBlockTags(meta({ genres: ['Shooter', 'PvP'] }))).toEqual([])
    expect(peerPartyBlockTags(meta({ tags: ['eSports', 'MMO'] }))).toEqual(['eSports', 'MMO'])
    expect(peerPartyBlockTags(meta({ genres: ['Massively Multiplayer'] }))).toEqual([
      'Massively Multiplayer'
    ])
  })

  it('knows the Call of Duty games whose Ricochet anti-cheat leaves no files, and no others', () => {
    for (const t of [
      'Call of Duty®',
      'Call of Duty HQ',
      'Call of Duty: Modern Warfare',
      'Call of Duty®: Modern Warfare® II',
      'Call of Duty®: Modern Warfare® III',
      'Call of Duty: Black Ops Cold War',
      'Call of Duty®: Black Ops 6',
      'Call of Duty: Vanguard',
      'Call of Duty: Warzone'
    ])
      expect(peerPartyKernelAntiCheat(t), t).toBe('Ricochet')
    for (const t of [
      'Call of Duty (2003)',
      'Call of Duty: United Offensive',
      'Call of Duty 4: Modern Warfare',
      'Call of Duty: Modern Warfare Remastered',
      'Call of Duty: Black Ops',
      'Call of Duty: World at War',
      'Factorio'
    ])
      expect(peerPartyKernelAntiCheat(t), t).toBeNull()
  })

  it("tells an Xbox 360 game in Windows' emulator from an Xbox app PC game", () => {
    const xbox = (externalId: string): Pick<Game, 'source' | 'externalId'> => ({
      source: 'xbox',
      externalId
    })
    expect(
      isXbox360BackwardCompatible(
        xbox('Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_ksqcvrsvwz2jp')
      )
    ).toBe(true)
    expect(
      isXbox360BackwardCompatible(
        xbox('SomeGame_8wekyb3d8bbwe'),
        'C:\\XboxGames\\Conker\\Content\\EmuMenu\\EmuMenu.exe'
      )
    ).toBe(true)
    expect(
      isXbox360BackwardCompatible(
        xbox('Microsoft.Halo_8wekyb3d8bbwe'),
        'C:\\XboxGames\\Halo\\Content\\halo.exe'
      )
    ).toBe(false)
    expect(
      isXbox360BackwardCompatible({ source: 'steam', externalId: '1' }, 'C:\\g\\EmuMenu.exe')
    ).toBe(false)
  })

  it('finds multiplayer from any tag list, case-insensitively', () => {
    expect(PEERPARTY_MULTIPLAYER_TAGS).toContain('Online Co-Op')
    expect(PEERPARTY_MULTIPLAYER_TAGS).toContain('LAN')
    expect(new Set(PEERPARTY_MULTIPLAYER_TAGS).size).toBe(PEERPARTY_MULTIPLAYER_TAGS.length)
    expect(peerPartyHasMultiplayer(meta({ genres: ['multiplayer'] }))).toBe(true)
    expect(peerPartyHasMultiplayer(meta({ genres: ['Puzzle'] }))).toBe(false)
  })
})

describe('split-screen set-up', () => {
  const players = (max?: number): Pick<Game, 'metadata'> =>
    meta(max === undefined ? {} : ({ localPlayers: { max } } as Partial<Game['metadata']>))

  it("gives one player per controller, 2 at least and the game's maximum (else 16) at most", () => {
    expect(splitScreenPlan(0, players())).toEqual({ players: 2, keyboardMouse: true })
    expect(splitScreenPlan(1, players())).toEqual({ players: 2, keyboardMouse: true })
    expect(splitScreenPlan(2, players())).toEqual({ players: 2, keyboardMouse: false })
    expect(splitScreenPlan(5, players())).toEqual({ players: 5, keyboardMouse: false })
    expect(splitScreenPlan(30, players())).toEqual({ players: 16, keyboardMouse: false })
    expect(splitScreenPlan(6, players(4))).toEqual({ players: 4, keyboardMouse: false })
    expect(splitScreenPlan(Number.NaN, players())).toEqual({ players: 2, keyboardMouse: true })
  })

  it('ignores a local maximum below 2 (an online game PeerParty joins over its LAN hook)', () => {
    expect(splitScreenMaxPlayers(players(1))).toBe(16)
    expect(splitScreenMaxPlayers(players(8))).toBe(8)
    expect(splitScreenMaxPlayers(players(64))).toBe(16)
    expect(splitScreenMaxPlayers(players())).toBe(16)
  })
})

describe('peerPartyForOverlay', () => {
  const lan = { gameId: 'g1', exe: 'D:\\Games\\G\\Game.exe', mode: 'lan' as const }
  it('follows the game, its program or any game, but never an Offline Mode session', () => {
    expect(peerPartyForOverlay(lan, { gameId: 'g1' })).toBe(true)
    expect(peerPartyForOverlay(lan, { gameId: 'g2' })).toBe(false)
    expect(peerPartyForOverlay(lan, { program: 'C:\\x\\game.EXE' })).toBe(true)
    expect(peerPartyForOverlay(lan, {})).toBe(true)
    expect(peerPartyForOverlay({ ...lan, mode: 'offline' }, { gameId: 'g1' })).toBe(false)
    expect(peerPartyForOverlay({ ...lan, mode: 'offline' }, {})).toBe(false)
    expect(peerPartyForOverlay(null, {})).toBe(false)
  })
})

describe('offlinePlayState', () => {
  const through = { through: true, checking: false, reason: null }
  const other = (title: string): string => `PeerParty is already running ${title}.`
  it("reads 'starts normally' while another game's PeerParty session runs", () => {
    expect(offlinePlayState(through, { gameId: 'a', title: 'A' }, 'b', other)).toEqual({
      through: false,
      checking: false,
      reason: 'PeerParty is already running A.'
    })
  })
  it("keeps main's answer for no session, the game's own session, or a game not going through", () => {
    expect(offlinePlayState(through, null, 'b', other)).toBe(through)
    expect(offlinePlayState(through, { gameId: 'b', title: 'B' }, 'b', other)).toBe(through)
    const normal = { through: false, checking: false, reason: 'anti-cheat' }
    expect(offlinePlayState(normal, { gameId: 'a', title: 'A' }, 'b', other)).toBe(normal)
    expect(offlinePlayState(null, { gameId: 'a', title: 'A' }, 'b', other)).toBeNull()
    expect(offlinePlayState(undefined, null, 'b', other)).toBeNull()
  })
})
