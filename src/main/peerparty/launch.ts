import { dirname, resolve } from 'path'
import { tokenizeArgs } from '../../shared/launch-options'
import type { Game } from '../../shared/types'

/**
 * The command that starts a game through PeerParty: `peerparty.exe --log-dir <logs> <game.exe> [game args]`, or for
 * split-screen `peerparty.exe --log-dir <logs> --copy-saves --split-screen --instances N --inputs auto [--no-kbm]
 * --stagger smart <game.exe> [game args]` (PeerParty's options always come before the game). PeerParty
 * stays running until the last of the game's programs ends and then returns the game's exit code, so PlayOut tracks it
 * as the spawned process (its children are the game) and also watches the game's folder (an Xbox app game is started
 * by Windows, not by PeerParty).
 */

export interface PeerPartyCommand {
  file: string
  args: string[]
  cwd: string
  env: NodeJS.ProcessEnv
}

const samePath = (a: string, b: string): boolean =>
  resolve(a).toLowerCase() === resolve(b).toLowerCase()

/**
 * `peerPartyExe` is PlayOut's copy, `gameExe` the program resolvePeerPartyExe chose. The game's own launch arguments
 * go along only when PlayOut starts that same program itself (an exec launch). A Steam game gets SteamAppId and
 * SteamGameId (PeerParty finds the app id from them when the game is not started by Steam). PEERPARTY_GAME_ROOT names
 * the game's folder when it is a safe one (`handoffDir` gives undefined for a drive root or a system folder).
 */
export function buildPeerPartyCommand(input: {
  peerPartyExe: string
  logsDir: string
  gameExe: string
  game: Pick<Game, 'source' | 'externalId' | 'installDir' | 'launch'> & {
    user?: Pick<Game['user'], 'extraArgs'>
  }
  env: NodeJS.ProcessEnv
  handoffDir: (dir: string | undefined) => string | undefined
  /**
   * Split-screen: `players` copies on this PC. PeerParty picks the layout for the count (no --layout), each pane takes
   * the first controller pressed in it (--inputs auto), players 2 and up start from player 1's saves (--copy-saves),
   * each copy waits for the one before to show a window (--stagger smart), and the keyboard and mouse are left out
   * (--no-kbm) when every player has a controller (`keyboardMouse` false).
   */
  split?: { players: number; keyboardMouse: boolean }
  /**
   * Offline Mode (Offline Mode's own PeerParty, offline-release.ts): no internet room and internet play off
   * (`--room off --set internet=off`, and PEERPARTY_INTERNET=0, since PeerParty lets the environment win over its
   * flags), the game's extra arguments after its own (as a normal Play passes them), and PEERPARTY_ROOM and
   * PEERPARTY_DATA_DIR left out so the portable peerparty-data folder beside it applies.
   */
  offline?: boolean
}): PeerPartyCommand {
  const { game } = input
  const gameArgs =
    game.launch.kind === 'exec' && samePath(game.launch.file, input.gameExe) ? game.launch.args : []
  const env: NodeJS.ProcessEnv = { ...input.env }
  const root = input.handoffDir(game.installDir)
  if (root) env['PEERPARTY_GAME_ROOT'] = root
  else delete env['PEERPARTY_GAME_ROOT']
  if (game.source === 'steam' && /^\d+$/.test(game.externalId)) {
    env['SteamAppId'] = game.externalId
    env['SteamGameId'] = game.externalId
  }
  if (input.offline) {
    env['PEERPARTY_INTERNET'] = '0'
    delete env['PEERPARTY_ROOM']
    delete env['PEERPARTY_DATA_DIR']
    return {
      file: input.peerPartyExe,
      args: [
        '--log-dir',
        input.logsDir,
        '--room',
        'off',
        '--set',
        'internet=off',
        input.gameExe,
        ...gameArgs,
        ...tokenizeArgs(game.user?.extraArgs ?? '')
      ],
      cwd: dirname(input.gameExe),
      env
    }
  }
  return {
    file: input.peerPartyExe,
    args: ['--log-dir', input.logsDir, ...splitArgs(input.split), input.gameExe, ...gameArgs],
    cwd: dirname(input.gameExe),
    env
  }
}

function splitArgs(split: { players: number; keyboardMouse: boolean } | undefined): string[] {
  if (!split) return []
  return [
    '--copy-saves',
    '--split-screen',
    '--instances',
    String(split.players),
    '--inputs',
    'auto',
    ...(split.keyboardMouse ? [] : ['--no-kbm']),
    '--stagger',
    'smart'
  ]
}

/** PeerParty's own failure line (`peerparty: <error>`) in what it wrote to stderr, else null. */
export function peerPartyFailure(stderr: string): string | null {
  const lines = stderr.split(/\r?\n/).reverse()
  for (const line of lines) {
    const m = /^\s*peerparty:\s*(.+?)\s*$/i.exec(line)
    if (m) return m[1]!
  }
  return null
}
