import { describe, expect, it } from 'vitest'
import { gameDetails, libraryGame, screenRemoteLibrary, screenSnapshot } from './library-game'
import type { Game, RemoteLibrary } from './types'

const full = (): Game =>
  ({
    id: 'steam:620',
    title: 'Portal 2',
    metadata: {
      description: 'A long description ™',
      shortDescription: 'Short',
      steamScreenshots: { items: [{ thumbnail: 't', full: 'f' }], updatedAt: '2026-11-01' },
      genres: ['Puzzle'],
      links: { store: 'https://store.steampowered.com/app/620' },
      sources: { igdb: '72', 'art:hero:missing': '2026-11-01' },
      storage: { bytes: 10, how: 'steam', checkedAt: '2026-11-01' },
      nameMatchRules: 2,
      nameMatchChecked: { rules: 2, sources: ['igdb'] },
      rematch: 'title',
      rematchTried: { at: '2026-11-01', count: 1 },
      scrapeMissed: { at: '2026-11-01', count: 1 },
      coverMissing: { at: '2026-11-01', count: 1 }
    }
  }) as unknown as Game

describe('libraryGame', () => {
  it("leaves out the game page's long fields and the scrapers' bookkeeping, and keeps the rest", () => {
    const slim = libraryGame(full())
    expect(slim.metadata).toEqual({
      genres: ['Puzzle'],
      links: { store: 'https://store.steampowered.com/app/620' },
      sources: { igdb: '72', 'art:hero:missing': '2026-11-01' },
      storage: { bytes: 10, how: 'steam', checkedAt: '2026-11-01' }
    })
    expect(slim.title).toBe('Portal 2')
  })

  it('never changes the stored game, and gives a game without them back as it is', () => {
    const game = full()
    libraryGame(game)
    expect(game.metadata.description).toBe('A long description ™')
    expect(game.metadata.rematch).toBe('title')
    const plain = { id: 'rom:x', metadata: { genres: ['RPG'] } } as unknown as Game
    expect(libraryGame(plain)).toBe(plain)
    const bare = { id: 'rom:y' } as unknown as Game
    expect(libraryGame(bare)).toBe(bare)
  })

  it('slims the snapshot and the remote library, keeping their other fields', () => {
    const snapshot = screenSnapshot({ games: [full()], platforms: [], generatedAt: 'now' })
    expect(snapshot.generatedAt).toBe('now')
    expect(snapshot.games[0].metadata.description).toBeUndefined()
    const remote: RemoteLibrary = {
      games: [full()],
      alsoOnHost: { 'steam:1': [] },
      updatedAt: 'then'
    }
    const shown = screenRemoteLibrary(remote)
    expect(shown.alsoOnHost).toBe(remote.alsoOnHost)
    expect(shown.games[0].metadata.steamScreenshots).toBeUndefined()
    expect(remote.games[0].metadata.steamScreenshots?.items).toHaveLength(1)
  })
})

describe('gameDetails', () => {
  it('gives the long fields the game has, and nothing else', () => {
    expect(gameDetails(full())).toEqual({
      description: 'A long description ™',
      shortDescription: 'Short',
      steamScreenshots: { items: [{ thumbnail: 't', full: 'f' }], updatedAt: '2026-11-01' }
    })
    expect(gameDetails({ id: 'rom:x', metadata: {} } as unknown as Game)).toEqual({})
  })
})
