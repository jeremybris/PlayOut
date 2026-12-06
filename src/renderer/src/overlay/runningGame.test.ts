import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Game } from '@shared/types'

// The store subscribes at import time: capture its listeners so the tests can play main's events.
const { listeners, api } = vi.hoisted(() => {
  const listeners = new Map<string, Set<(payload: unknown) => void>>()
  const api = {
    getGame: vi.fn(),
    getLibrary: vi.fn(),
    on: vi.fn((event: string, listener: (payload: unknown) => void) => {
      if (!listeners.has(event)) listeners.set(event, new Set())
      listeners.get(event)!.add(listener)
      return () => listeners.get(event)?.delete(listener)
    })
  }
  return { listeners, api }
})
vi.mock('../api/client', () => ({ api }))
// The overlay's page: state/library must stay empty there.
vi.mock('../lib/overlayPage', () => ({ isOverlayPage: () => true, isOverlayQuery: () => true }))

const { useRunningGameStore } = await import('./runningGame')
const { useLibraryStore } = await import('../state/library')

function emit(event: string, payload: unknown): void {
  for (const listener of listeners.get(event) ?? []) listener(payload)
}

function game(id: string, title = id): Game {
  return { id, title, media: {}, user: {} } as unknown as Game
}

async function settle(): Promise<void> {
  for (let i = 0; i < 5; i++) await Promise.resolve()
}

beforeEach(() => {
  vi.useFakeTimers()
  api.getGame.mockReset()
  api.getLibrary.mockReset()
  api.getGame.mockImplementation(async (id: string) => game(id))
  useRunningGameStore.setState({ gameId: null, game: null })
})

afterEach(() => {
  vi.useRealTimers()
})

describe('running game store', () => {
  it('asks for the running game alone when it is set', async () => {
    useRunningGameStore.getState().setGameId('a')
    await settle()
    expect(api.getGame).toHaveBeenCalledWith('a')
    expect(useRunningGameStore.getState().game?.id).toBe('a')
    expect(api.getLibrary).not.toHaveBeenCalled()
  })

  it('drops the game when the game ends', async () => {
    useRunningGameStore.getState().setGameId('a')
    await settle()
    useRunningGameStore.getState().setGameId(null)
    expect(useRunningGameStore.getState().game).toBeNull()
  })

  it('keeps a late answer for an older game out', async () => {
    let answerA: (g: Game) => void = () => undefined
    api.getGame.mockImplementationOnce(() => new Promise<Game>((resolve) => (answerA = resolve)))
    useRunningGameStore.getState().setGameId('a')
    useRunningGameStore.getState().setGameId('b')
    await settle()
    answerA(game('a'))
    await settle()
    expect(useRunningGameStore.getState().game?.id).toBe('b')
  })

  it("asks again on a 'library:changed' naming the running game, or naming none", async () => {
    useRunningGameStore.getState().setGameId('a')
    await settle()
    api.getGame.mockImplementation(async (id: string) => game(id, 'renamed'))
    emit('library:changed', { gameIds: ['x', 'a'] })
    vi.advanceTimersByTime(600)
    await settle()
    expect(api.getGame).toHaveBeenCalledTimes(2)
    expect(useRunningGameStore.getState().game?.title).toBe('renamed')

    emit('library:changed', {})
    vi.advanceTimersByTime(600)
    await settle()
    expect(api.getGame).toHaveBeenCalledTimes(3)
    expect(api.getLibrary).not.toHaveBeenCalled()
  })

  it("ignores a 'library:changed' for other games, however many", async () => {
    useRunningGameStore.getState().setGameId('a')
    await settle()
    emit('library:changed', { gameIds: Array.from({ length: 200 }, (_, i) => `g${i}`) })
    vi.advanceTimersByTime(600)
    await settle()
    expect(api.getGame).toHaveBeenCalledTimes(1)
    expect(api.getLibrary).not.toHaveBeenCalled()
  })

  it('takes a saved game (the playlist) only for the running game', async () => {
    useRunningGameStore.getState().setGameId('a')
    await settle()
    useRunningGameStore.getState().applyGame(game('b', 'other'))
    expect(useRunningGameStore.getState().game?.title).toBe('a')
    useRunningGameStore.getState().applyGame(game('a', 'saved'))
    expect(useRunningGameStore.getState().game?.title).toBe('saved')
  })
})

describe('the library store in the overlay page', () => {
  it('never loads the library', async () => {
    await useLibraryStore.getState().refresh()
    expect(api.getLibrary).not.toHaveBeenCalled()
    expect(useLibraryStore.getState().games).toEqual([])
  })

  it("never refreshes or patches on 'library:changed'", async () => {
    // No ids (a scan), more than the per-game limit, and a few ids: none reach the library store.
    emit('library:changed', {})
    emit('library:changed', { gameIds: Array.from({ length: 80 }, (_, i) => `g${i}`) })
    emit('library:changed', { gameIds: ['a'], movedTo: { a: 'b' } })
    vi.advanceTimersByTime(600)
    await settle()
    expect(api.getLibrary).not.toHaveBeenCalled()
    expect(api.getGame).not.toHaveBeenCalled()
    expect(useLibraryStore.getState().movedTo).toEqual({})
  })
})
