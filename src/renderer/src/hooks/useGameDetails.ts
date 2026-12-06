import type { GameDetails } from '@shared/types'
import { useEffect, useState } from 'react'
import { api } from '../api/client'
import { createLog } from '../lib/log'

const log = createLog('game-details')

/** The longest the game page waits for the first answer before it shows its text block anyway (useGameDetails `loaded`). */
export const GAME_DETAILS_WAIT_MS = 400

export interface GameDetailsState {
  /** The game's description, short description and Steam store screenshots as shown; null before (or without) them. */
  details: GameDetails | null
  /** The first answer for this game is in (or took longer than GAME_DETAILS_WAIT_MS, or failed). */
  loaded: boolean
}

/**
 * The game page's long fields (shared/library-game.ts): the library the screens keep leaves them out, so the page asks
 * main for them (api.getGameDetails) when it opens on a game, and again whenever main says that game changed
 * ('library:changed' naming it, or naming none: a scan; a paired host's game: 'streaming:library'), so a first scrape,
 * a Refresh metadata, a rematch or an Edit sheet save shows its new text while the page stays open. The last answer
 * stays shown while a new one is asked for (no flicker); another game starts empty.
 */
export function useGameDetails(gameId: string | null | undefined): GameDetailsState {
  const [answer, setAnswer] = useState<{ id: string; details: GameDetails | null } | null>(null)
  const [waitedFor, setWaitedFor] = useState<string | null>(null)

  useEffect(() => {
    if (!gameId) return undefined
    let live = true
    // Only the latest request may answer: an older one finishing late must not put back older text.
    let asked = 0
    const load = (): void => {
      const mine = ++asked
      api
        .getGameDetails(gameId)
        .then((details) => {
          if (live && mine === asked) setAnswer({ id: gameId, details })
        })
        .catch((err) => {
          log.warn('getGameDetails failed', err)
          // Keep what this game showed; a first ask that failed shows the page without them.
          if (live && mine === asked)
            setAnswer((prev) => (prev?.id === gameId ? prev : { id: gameId, details: null }))
        })
    }
    load()
    const timer = setTimeout(() => {
      if (live) setWaitedFor(gameId)
    }, GAME_DETAILS_WAIT_MS)
    const offLibrary = api.on('library:changed', ({ gameIds }) => {
      if (!gameIds || gameIds.includes(gameId)) load()
    })
    const offRemote = gameId.startsWith('remote:')
      ? api.on('streaming:library', () => load())
      : () => {}
    return () => {
      live = false
      clearTimeout(timer)
      offLibrary()
      offRemote()
    }
  }, [gameId])

  const mine = gameId && answer?.id === gameId ? answer : null
  return {
    details: mine?.details ?? null,
    loaded: !gameId || !!mine || waitedFor === gameId
  }
}
