import type { Game } from '@shared/types'
import { useEffect } from 'react'
import { create } from 'zustand'
import { api } from '../api/client'
import { createChangeCoalescer } from '../lib/changeCoalescer'
import { createLog } from '../lib/log'
import { useRunningGameId } from './shared'

const log = createLog('overlay-game')

/** Quiet time after a 'library:changed' naming the running game before it is asked for again, and the longest wait. */
const CHANGE_DEBOUNCE_MS = 150
const CHANGE_MAX_WAIT_MS = 500

/**
 * The overlay's one game: the running PlayOut game (useRunningGameId), fetched alone with api.getGame. The overlay
 * never loads the library (state/library.ts stays empty in the overlay's page): every overlay reader (the header's
 * "over" line, Quit game's title, the per-game power profile, the game's playlist) needs only this game, so a second
 * copy of the whole library never sits in the overlay's window or the in-game offscreen page. It is a store of its
 * own, not a one-game mode of the library store, so shared code never sees a one-game library.
 *
 * A screen that lists games in the overlay (recent games, a game switcher) would need its own fetch.
 */
export interface RunningGameState {
  /** The game the overlay is over (null: none). */
  gameId: string | null
  /** That game as main last sent it; null while asked for, when PlayOut does not know it, or with no game. */
  game: Game | null
  /** Follow another running game (or none): the old one is dropped and the new one asked for. */
  setGameId(id: string | null): void
  /** Ask main for the running game again (a 'library:changed' naming it, or the overlay opening). */
  reload(): Promise<void>
  /** Replace the game locally (e.g. with the Game returned by api.updateGame), if it is the running one. */
  applyGame(game: Game): void
}

// Only the latest request may answer: an older one finishing late must not put back an older game (or another one).
let asked = 0

export const useRunningGameStore = create<RunningGameState>()((set, get) => ({
  gameId: null,
  game: null,
  setGameId(id) {
    if (id === get().gameId) return
    set({ gameId: id, game: null })
    void get().reload()
  },
  async reload() {
    const id = get().gameId
    const mine = ++asked
    if (!id) return
    try {
      const game = await api.getGame(id)
      if (mine === asked && get().gameId === id) set({ game })
    } catch (err) {
      // Keep what was shown; the next change or open asks again.
      log.warn(`getGame(${id}) failed`, err)
    }
  },
  applyGame(game) {
    if (game.id === get().gameId) set({ game })
  }
}))

/**
 * 'library:changed' asks for the running game again only when it names that game, or names none (a scan: anything
 * may have changed). A burst of events (the art pipeline sends one every 250 ms) becomes one getGame.
 */
const changes = createChangeCoalescer({
  minMs: CHANGE_DEBOUNCE_MS,
  maxMs: CHANGE_MAX_WAIT_MS,
  onAll: () => void useRunningGameStore.getState().reload(),
  onGames: (ids) => {
    const { gameId, reload } = useRunningGameStore.getState()
    if (gameId && ids.includes(gameId)) void reload()
  }
})
api.on('library:changed', ({ gameIds }) => {
  const { gameId } = useRunningGameStore.getState()
  if (!gameId) return
  // Ids that are not the running game's change nothing here; they are not even kept for the coalescer.
  if (!gameIds) changes.note()
  else if (gameIds.includes(gameId)) changes.note([gameId])
})

/** OverlayApp, once: keep the store on the running game (the performance status's, the overlay's or the session's). */
export function useRunningGameSync(): void {
  const gameId = useRunningGameId()
  useEffect(() => {
    useRunningGameStore.getState().setGameId(gameId ?? null)
  }, [gameId])
}

/**
 * React hook: the running PlayOut game, when there is one and main has sent it. Only the game useRunningGameId names:
 * in the render before useRunningGameSync follows a new game, the old one is not shown under it.
 */
export function useRunningGame(): Game | undefined {
  const gameId = useRunningGameId()
  return useRunningGameStore((s) => (s.game && s.game.id === gameId ? s.game : undefined))
}
