import { describe, expect, it, vi } from 'vitest'

vi.mock('electron', () => ({
  app: {},
  BrowserWindow: class {},
  dialog: {},
  shell: {}
}))

import type { Game } from '../../shared/types'
import { createHandlers, type AppServices } from './handlers'

const LOCAL = {
  id: 'steam:620',
  title: 'Portal 2',
  metadata: {
    description: 'Shown description',
    shortDescription: 'Short',
    steamScreenshots: { items: [{ thumbnail: 't', full: 'f' }], updatedAt: '2026-11-01' },
    links: { store: 'https://store.steampowered.com/app/620' },
    scrapeMissed: { at: '2026-11-01', count: 1 }
  }
} as unknown as Game

const HOST_BASE = {
  id: 'remote:host-1:rom:psx:abc',
  title: 'Host game',
  metadata: { description: "The host's text" }
} as unknown as Game

function services(): {
  library: Record<string, ReturnType<typeof vi.fn>>
  handlers: ReturnType<typeof createHandlers>
} {
  const library = {
    snapshot: vi.fn(() => ({ games: [LOCAL], platforms: [], generatedAt: 'now' })),
    getGameView: vi.fn((id: string) => (id === LOCAL.id ? LOCAL : undefined)),
    // The user's own edit of the host's game laid over (main's viewRemote).
    viewRemote: vi.fn((g: Game) => ({ ...g, metadata: { ...g.metadata, description: 'Edited' } })),
    view: vi.fn((g: Game) => g),
    updateGame: vi.fn(() => LOCAL)
  }
  const streaming = {
    remoteGameBase: vi.fn(async (id: string) => (id === HOST_BASE.id ? HOST_BASE : undefined)),
    remoteLibrary: vi.fn(async () => ({ games: [HOST_BASE], alsoOnHost: {}, updatedAt: 'x' }))
  }
  return {
    library,
    handlers: createHandlers({
      library,
      streaming,
      log: { error: vi.fn(), warn: vi.fn() },
      window: { get: () => null }
    } as unknown as AppServices)
  }
}

describe('games sent to the screens', () => {
  it("leave out the game page's long fields (links stay); getGameDetails has them", async () => {
    const { handlers } = services()
    const snapshot = await handlers.getLibrary()
    expect(snapshot.games[0].metadata).toEqual({ links: LOCAL.metadata.links })
    const game = await handlers.getGame(LOCAL.id)
    expect(game?.metadata.description).toBeUndefined()
    expect((await handlers.updateGame(LOCAL.id, { favorite: true })).metadata.description).toBe(
      undefined
    )
    expect(await handlers.getGameDetails(LOCAL.id)).toEqual({
      description: 'Shown description',
      shortDescription: 'Short',
      steamScreenshots: LOCAL.metadata.steamScreenshots
    })
    // The stored game itself is untouched (main's own users keep the full game).
    expect(LOCAL.metadata.description).toBe('Shown description')
  })

  it("answer a paired host's game from the host's copy with this PC's edit, and an unknown game with null", async () => {
    const { handlers } = services()
    expect(await handlers.getGameDetails(HOST_BASE.id)).toEqual({ description: 'Edited' })
    expect(await handlers.getGameDetails('remote:host-1:nope')).toBeNull()
    expect(await handlers.getGameDetails('steam:1')).toBeNull()
    const remote = await handlers.getRemoteLibrary()
    expect(remote.games[0].metadata.description).toBeUndefined()
  })
})
