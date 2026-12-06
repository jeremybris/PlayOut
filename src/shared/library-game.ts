// PlayOut — the game as the screens get it. The main window keeps the whole library in its store (the overlay pages
// fetch only the running game, overlay/runningGame.ts), so the fields only the game page shows (the description, the short description, the Steam store
// screenshots) stay in main: those came to tens of MB per window for a large library. The game page asks for them
// with api.getGameDetails. Applied at the IPC boundary only (main/ipc/handlers.ts, the remote library's event, the
// mock API): main's own users of the library (the in-game overlay suite, PeerParty, the scrapers) keep the full game.

import type {
  Game,
  GameBookkeepingKey,
  GameDetailKey,
  GameDetails,
  LibraryGame,
  LibrarySnapshot,
  RemoteLibrary,
  ScreenLibrarySnapshot,
  ScreenRemoteLibrary
} from './types'

/** The game page's long fields (api.getGameDetails). */
export const GAME_DETAIL_KEYS: readonly GameDetailKey[] = [
  'description',
  'shortDescription',
  'steamScreenshots'
]

/** The scrapers' bookkeeping no screen reads. */
const BOOKKEEPING_KEYS: readonly GameBookkeepingKey[] = [
  'nameMatchRules',
  'nameMatchChecked',
  'rematch',
  'rematchTried',
  'scrapeMissed',
  'coverMissing'
]

const LEFT_OUT: readonly string[] = [...GAME_DETAIL_KEYS, ...BOOKKEEPING_KEYS]

/**
 * `game` without the game page's long fields and the scrapers' bookkeeping. A game that has none of them is given
 * back as it is (no copy); otherwise a copy, the stored game untouched.
 */
export function libraryGame(game: Game): LibraryGame {
  const metadata = game.metadata as Record<string, unknown> | undefined
  if (!metadata || !LEFT_OUT.some((k) => metadata[k] !== undefined)) return game as LibraryGame
  const slim: Record<string, unknown> = {}
  for (const [k, v] of Object.entries(metadata)) if (!LEFT_OUT.includes(k)) slim[k] = v
  return { ...game, metadata: slim } as LibraryGame
}

export function libraryGames(games: readonly Game[]): LibraryGame[] {
  return games.map(libraryGame)
}

/** The library snapshot as the screens get it (api.getLibrary). */
export function screenSnapshot(snapshot: LibrarySnapshot): ScreenLibrarySnapshot {
  return { ...snapshot, games: libraryGames(snapshot.games) }
}

/** The paired hosts' games as the screens get them (api.getRemoteLibrary, 'streaming:library'). */
export function screenRemoteLibrary(remote: RemoteLibrary): ScreenRemoteLibrary {
  return { ...remote, games: libraryGames(remote.games) }
}

/** The long fields of a game as shown (the fields it does not have are absent). */
export function gameDetails(game: Game): GameDetails {
  const details: GameDetails = {}
  const meta = game.metadata
  if (!meta) return details
  if (meta.description !== undefined) details.description = meta.description
  if (meta.shortDescription !== undefined) details.shortDescription = meta.shortDescription
  if (meta.steamScreenshots !== undefined) details.steamScreenshots = meta.steamScreenshots
  return details
}
