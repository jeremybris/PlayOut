import { describe, expect, it } from 'vitest'
import { buildPeerPartyCommand, peerPartyFailure } from './launch'

const base = {
  peerPartyExe: 'C:\\Data\\PeerParty\\peerparty.exe',
  logsDir: 'C:\\Data\\PeerParty\\logs',
  handoffDir: (d: string | undefined) => d
}

describe('buildPeerPartyCommand', () => {
  it('starts the game exe with the log folder, in the exe folder, with the Steam app id', () => {
    const cmd = buildPeerPartyCommand({
      ...base,
      gameExe: 'D:\\Games\\Portal 2\\portal2.exe',
      game: {
        source: 'steam',
        externalId: '620',
        installDir: 'D:\\Games\\Portal 2',
        launch: { kind: 'uri', uri: 'steam://rungameid/620' }
      },
      env: { PATH: 'x', PEERPARTY_GAME_ROOT: 'stale' }
    })
    expect(cmd.file).toBe(base.peerPartyExe)
    expect(cmd.args).toEqual(['--log-dir', base.logsDir, 'D:\\Games\\Portal 2\\portal2.exe'])
    expect(cmd.cwd).toBe('D:\\Games\\Portal 2')
    expect(cmd.env).toMatchObject({
      PATH: 'x',
      PEERPARTY_GAME_ROOT: 'D:\\Games\\Portal 2',
      SteamAppId: '620',
      SteamGameId: '620'
    })
  })

  it('passes the launch arguments only for the same program, and leaves out an unsafe game root', () => {
    const game = {
      source: 'manual' as const,
      externalId: 'x',
      installDir: 'D:\\',
      launch: { kind: 'exec' as const, file: 'D:\\Game\\Game.exe', args: ['-windowed'] }
    }
    const same = buildPeerPartyCommand({
      ...base,
      handoffDir: () => undefined,
      gameExe: 'd:\\game\\game.exe',
      game,
      env: { PEERPARTY_GAME_ROOT: 'stale' }
    })
    expect(same.args.slice(-1)).toEqual(['-windowed'])
    expect(same.env['PEERPARTY_GAME_ROOT']).toBeUndefined()
    expect(same.env['SteamAppId']).toBeUndefined()
    const other = buildPeerPartyCommand({ ...base, gameExe: 'D:\\Game\\Other.exe', game, env: {} })
    expect(other.args).toEqual(['--log-dir', base.logsDir, 'D:\\Game\\Other.exe'])
  })
})

describe('buildPeerPartyCommand split-screen', () => {
  const game = {
    source: 'manual' as const,
    externalId: 'x',
    installDir: 'D:\\Game',
    launch: { kind: 'exec' as const, file: 'D:\\Game\\Game.exe', args: ['-windowed'] }
  }
  const split = (players: number, keyboardMouse: boolean): string[] =>
    buildPeerPartyCommand({
      ...base,
      gameExe: 'D:\\Game\\Game.exe',
      game,
      env: {},
      split: { players, keyboardMouse }
    }).args

  it('puts every split-screen option before the game and its arguments', () => {
    expect(split(3, false)).toEqual([
      '--log-dir',
      base.logsDir,
      '--copy-saves',
      '--split-screen',
      '--instances',
      '3',
      '--inputs',
      'auto',
      '--no-kbm',
      '--stagger',
      'smart',
      'D:\\Game\\Game.exe',
      '-windowed'
    ])
  })

  it('keeps the keyboard and mouse for player 1 when a player has no controller', () => {
    const args = split(2, true)
    expect(args).not.toContain('--no-kbm')
    expect(args.slice(args.indexOf('--instances'), args.indexOf('--instances') + 2)).toEqual([
      '--instances',
      '2'
    ])
  })

  it('never names a player, a layout or a room (PeerParty picks the layout itself)', () => {
    for (const args of [split(2, true), split(16, false)]) {
      expect(args).not.toContain('--player')
      expect(args).not.toContain('--layout')
      expect(args).not.toContain('--room')
      expect(args.indexOf('--split-screen')).toBeLessThan(args.indexOf('D:\\Game\\Game.exe'))
    }
  })
})

describe('peerPartyFailure', () => {
  it("reads PeerParty's last error line", () => {
    expect(peerPartyFailure('noise\r\npeerparty: Steam is not running\r\n')).toBe(
      'Steam is not running'
    )
    expect(peerPartyFailure('nothing here')).toBeNull()
  })
})

describe('buildPeerPartyCommand for Offline Mode', () => {
  const game = {
    source: 'steam' as const,
    externalId: '620',
    installDir: 'D:\\Games\\Portal 2',
    launch: { kind: 'exec' as const, file: 'D:\\Games\\Portal 2\\portal2.exe', args: ['-novid'] },
    user: { extraArgs: '-windowed "-name x"' }
  }

  it('turns the room and internet play off, then the game, its arguments and its extra arguments', () => {
    const cmd = buildPeerPartyCommand({
      ...base,
      peerPartyExe: 'C:\\Data\\PeerPartyOffline\\peerparty.exe',
      gameExe: 'D:\\Games\\Portal 2\\portal2.exe',
      game,
      env: {
        PATH: 'x',
        PEERPARTY_ROOM: 'ABCD',
        PEERPARTY_DATA_DIR: 'C:\\elsewhere',
        PEERPARTY_INTERNET: '1'
      },
      offline: true
    })
    expect(cmd.file).toBe('C:\\Data\\PeerPartyOffline\\peerparty.exe')
    expect(cmd.args).toEqual([
      '--log-dir',
      base.logsDir,
      '--room',
      'off',
      '--set',
      'internet=off',
      'D:\\Games\\Portal 2\\portal2.exe',
      '-novid',
      '-windowed',
      '-name x'
    ])
    expect(cmd.env['PEERPARTY_INTERNET']).toBe('0')
    expect(cmd.env['PEERPARTY_ROOM']).toBeUndefined()
    expect(cmd.env['PEERPARTY_DATA_DIR']).toBeUndefined()
    expect(cmd.env).toMatchObject({ PATH: 'x', SteamAppId: '620', SteamGameId: '620' })
  })

  it('leaves the LAN and split-screen commands as they were (no extra arguments)', () => {
    const lan = buildPeerPartyCommand({
      ...base,
      gameExe: 'D:\\Games\\Portal 2\\portal2.exe',
      game,
      env: { PEERPARTY_ROOM: 'ABCD' }
    })
    expect(lan.args).toEqual([
      '--log-dir',
      base.logsDir,
      'D:\\Games\\Portal 2\\portal2.exe',
      '-novid'
    ])
    expect(lan.env['PEERPARTY_ROOM']).toBe('ABCD')
    expect(lan.env['PEERPARTY_INTERNET']).toBeUndefined()
  })
})
