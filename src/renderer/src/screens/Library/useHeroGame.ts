import type { Game } from '@shared/types'
import { useEffect, useState } from 'react'
import { findGame } from '../../lib/streaming'
import { useLibraryStore } from '../../state/library'
import { useStreamingStore } from '../../state/streaming'
import { useUiStore } from '../../state/ui'

/** Settle time after the last focus change before the backdrop follows the focused card. */
export const HERO_FOLLOW_MS = 150

/**
 * The game the Library's blurred hero backdrop shows: the last focused card's game, settled 150 ms after the
 * last focus change so fast D-pad repeats do not thrash the art (design 6.3); none before a card was focused. A paired host's
 * game (a Library card this PC does not have) resolves through the Streaming store.
 */
export function useHeroGame(): Game | undefined {
  const focusedId = useUiStore((s) => s.focusedGameId)
  const byId = useLibraryStore((s) => s.byId)
  const remote = useStreamingStore((s) => s.remote)
  const [settledId, setSettledId] = useState(focusedId)
  useEffect(() => {
    if (settledId === focusedId) return undefined
    const timer = setTimeout(() => setSettledId(focusedId), HERO_FOLLOW_MS)
    return () => clearTimeout(timer)
  }, [focusedId, settledId])
  return settledId ? findGame(settledId, byId, remote) : undefined
}
