// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import type { Game, InstallProgress, InstallQueueEntry, RomDownloadProgress } from '@shared/types'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * With the playable-first button on, a game being downloaded (and the waiting install queue) leads the Library's
 * grid; a progress tick does not re-sort it.
 */

// Every api call the view makes answers with nothing (the lists it asks for stay empty); a settings save answers with
// the settings as they are.
vi.mock('../../api/client', () => ({
  api: new Proxy(
    {
      on: () => () => undefined,
      updateSettings: async () =>
        (await import('../../state/settings')).useSettingsStore.getState().settings
    },
    {
      get: (target, key) => (key in target ? target[key as 'on'] : () => Promise.resolve(undefined))
    }
  ),
  isMock: false
}))

// The Settings tab's menu is the Settings modal's panel (its own tests): a stand-in here, as its sections need data.
vi.mock('../Settings', async (importOriginal) => {
  const { useFocusableControl } = await import('../../hooks/useFocusableControl')
  const { navFocusKey } = await import('../Settings/common')
  function SettingsPanel(): React.ReactElement {
    const { ref, props } = useFocusableControl<HTMLButtonElement>({
      focusKey: navFocusKey('library'),
      onPress: () => undefined
    })
    return (
      <button ref={ref} type="button" className="settings-panel-stub" {...props}>
        Library
      </button>
    )
  }
  return { ...(await importOriginal<typeof import('../Settings')>()), SettingsPanel }
})

const { initFocus } = await import('../../input/focus')
const { LibraryScreen } = await import('./Library')
const { useInstallsStore } = await import('../../state/installs')
const { useInstallQueueStore } = await import('../../state/installQueue')
const { useStreamingStore } = await import('../../state/streaming')
const { useLibraryStore } = await import('../../state/library')
const { useSettingsStore } = await import('../../state/settings')
const { useUiStore } = await import('../../state/ui')
const { newTabDef } = await import('../../lib/libraryTabs')
const { activateTab } = await import('../../state/libraryTabs')
const { defaultSettings } = await import('@shared/defaults')
;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let host: HTMLDivElement
let root: Root

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  Element.prototype.scrollTo = () => undefined
  if (!('ResizeObserver' in globalThis))
    (globalThis as { ResizeObserver?: unknown }).ResizeObserver = class {
      observe = (): void => undefined
      unobserve = (): void => undefined
      disconnect = (): void => undefined
    }
  initFocus()
})

beforeEach(() => {
  vi.useFakeTimers()
  const base = defaultSettings()
  const tabs = [
    newTabDef({ sort: 'title-asc' }, 'a'),
    newTabDef({ sort: 'title-asc', playableFirst: false }, 'b')
  ]
  useSettingsStore.setState({
    settings: { ...base, ui: { ...base.ui, libraryTabs: tabs, libraryTab: 'a' } },
    loaded: true
  })
  useLibraryStore.setState({ loaded: true })
  useUiStore.getState().closeAll()
  useUiStore.getState().setLibraryFilters({ tab: 'a' })
  host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
})

afterEach(() => {
  act(() => root.unmount())
  host.remove()
  useUiStore.getState().closeAll()
  vi.useRealTimers()
})

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i++)
    await act(async () => {
      await vi.runOnlyPendingTimersAsync()
      for (let j = 0; j < 10; j++) await Promise.resolve()
    })
}

async function render(): Promise<void> {
  act(() => root.render(<LibraryScreen />))
  await settle()
}

function game(id: string, title: string, installed: boolean): Game {
  return {
    id,
    source: 'steam',
    externalId: id,
    platformId: 'steam',
    title,
    sortTitle: title.toLowerCase(),
    installed,
    launch: { kind: 'uri', uri: `steam://rungameid/${id}` },
    tracking: { mode: 'none' },
    hidden: false,
    favorite: false,
    playtimeMinutes: 0,
    playCount: 0,
    addedAt: '2026-01-01T00:00:00.000Z',
    metadata: {},
    media: {},
    metadataStatus: 'done',
    user: {}
  } as Game
}

function queued(gameId: string, state: InstallQueueEntry['state']): InstallQueueEntry {
  return {
    gameId,
    title: gameId,
    kind: 'store',
    source: 'steam',
    from: 'Steam',
    state,
    addedAt: '2026-12-01T00:00:00.000Z'
  }
}

const order = (): string[] =>
  [...host.querySelectorAll<HTMLElement>('.card[data-game-id]')].map((el) => el.dataset.gameId!)

describe('downloads at the top of the Library', () => {
  beforeEach(() => {
    const games = [
      game('steam:a', 'Alpha', true),
      game('steam:b', 'Beta', false),
      game('steam:c', 'Celeste', true),
      game('steam:d', 'Doom', false),
      game('steam:e', 'Echo', false)
    ]
    useLibraryStore.setState({ games, byId: new Map(games.map((g) => [g.id, g])) })
    useInstallQueueStore.setState({ entries: [] })
    useInstallsStore.setState({ installs: new Map() })
  })

  it('moves the active download first, then the waiting queue in its order, with a bar on the active one', async () => {
    await render()
    expect(order()).toEqual(['steam:a', 'steam:c', 'steam:b', 'steam:d', 'steam:e'])
    act(() => {
      useInstallQueueStore.setState({
        entries: [
          queued('steam:e', 'active'),
          queued('steam:d', 'waiting'),
          queued('steam:b', 'waiting')
        ]
      })
    })
    await settle()
    expect(order()).toEqual(['steam:e', 'steam:d', 'steam:b', 'steam:a', 'steam:c'])
    const cards = host.querySelectorAll('.card[data-game-id]')
    expect(cards[0]!.querySelector('[role="progressbar"]')).toBeTruthy()
    expect(cards[1]!.querySelector('[role="progressbar"]')).toBeNull()
    expect(cards[1]!.querySelector('.card__marker--queued')).toBeTruthy()
    // The queue's order changes: so does the list's.
    act(() => {
      useInstallQueueStore.setState({
        entries: [
          queued('steam:e', 'active'),
          queued('steam:b', 'waiting'),
          queued('steam:d', 'waiting')
        ]
      })
    })
    await settle()
    expect(order()).toEqual(['steam:e', 'steam:b', 'steam:d', 'steam:a', 'steam:c'])
  })

  it("moves a grouped card for another copy's download: its bar, then its queue place, follow that copy", async () => {
    // Odyssey on Steam (shown) and Epic, grouped into one card; neither installed.
    const steam = game('steam:o', 'Odyssey', false)
    const epic = { ...game('epic:o', 'Odyssey', false), source: 'epic' } as Game
    const games = [
      game('steam:a', 'Alpha', true),
      game('steam:b', 'Beta', false),
      steam,
      epic,
      game('steam:e', 'Echo', false)
    ]
    useLibraryStore.setState({ games, byId: new Map(games.map((g) => [g.id, g])) })
    await render()
    expect(order()).toEqual(['steam:a', 'steam:b', 'steam:e', 'steam:o'])
    const odyssey = (): Element => host.querySelector('.card[data-game-id="steam:o"]')!

    // The Epic copy waits behind another download: the Steam card follows it, with its queue place.
    act(() => {
      useInstallQueueStore.setState({
        entries: [
          queued('steam:e', 'active'),
          { ...queued('epic:o', 'waiting'), source: 'epic', from: 'Epic Games' }
        ]
      })
    })
    await settle()
    expect(order()).toEqual(['steam:e', 'steam:o', 'steam:a', 'steam:b'])
    expect(odyssey().querySelector('[role="progressbar"]')).toBeNull()
    expect(odyssey().querySelector('.card__marker--queued')?.textContent).toBe('1')

    // Paused while it waits: the marker says so.
    act(() => {
      useInstallQueueStore.setState({
        entries: [
          queued('steam:e', 'active'),
          { ...queued('epic:o', 'waiting'), source: 'epic', from: 'Epic Games', paused: true }
        ]
      })
    })
    await settle()
    expect(odyssey().querySelector('.card__marker--queued')?.getAttribute('aria-label')).toMatch(
      /paused/i
    )

    // Its turn: the Epic install runs, and the Steam card shows its bar first in the list.
    act(() => {
      useInstallQueueStore.setState({
        entries: [{ ...queued('epic:o', 'active'), source: 'epic', from: 'Epic Games' }]
      })
      useInstallsStore.setState({
        installs: new Map([
          [
            'epic:o',
            {
              gameId: 'epic:o',
              source: 'epic',
              state: 'downloading',
              percent: 37,
              startedAt: '2026-12-01T00:00:00.000Z',
              updatedAt: '2026-12-01T00:00:00.000Z'
            }
          ]
        ])
      })
    })
    await settle()
    expect(order()[0]).toBe('steam:o')
    expect(odyssey().querySelector('[role="progressbar"]')?.getAttribute('aria-valuenow')).toBe(
      '37'
    )
    expect(odyssey().querySelector('.card__marker--queued')).toBeNull()
  })

  it('puts a host ROM paused part-way at the top, with its paused bar', async () => {
    const id = 'remote:host:rom:snes:x'
    const remoteGame = {
      ...game(id, 'Zelda', false),
      source: 'rom',
      platformId: 'snes',
      remote: {
        hostId: 'host',
        hostName: 'Den',
        hostGameId: 'rom:snes:x',
        streamable: true,
        downloadable: true
      }
    } as Game
    useStreamingStore.setState({
      remote: { games: [remoteGame], alsoOnHost: {}, updatedAt: '2026-12-01T00:00:00.000Z' }
    })
    try {
      await render()
      expect(order().at(-1)).toBe(id)
      act(() => {
        useStreamingStore.setState({
          downloads: {
            [id]: {
              gameId: id,
              hostId: 'host',
              state: 'paused',
              bytesDone: 30,
              bytesTotal: 100,
              percent: 30
            }
          }
        })
        useInstallQueueStore.setState({
          entries: [
            {
              gameId: id,
              title: 'Zelda',
              kind: 'host-rom',
              source: 'host',
              from: 'Den',
              state: 'waiting',
              paused: true,
              addedAt: '2026-12-01T00:00:00.000Z'
            }
          ]
        })
      })
      await settle()
      expect(order()[0]).toBe(id)
      const bar = host.querySelector(`.card[data-game-id="${id}"] [role="progressbar"]`)
      expect(bar?.classList.contains('card__progress--paused')).toBe(true)
      expect(bar?.getAttribute('aria-valuenow')).toBe('30')
    } finally {
      useStreamingStore.setState({ remote: null, downloads: {} })
    }
  })

  it('keeps the plain order with playable first off', async () => {
    activateTab('b')
    useInstallQueueStore.setState({ entries: [queued('steam:e', 'active')] })
    await render()
    expect(order()).toEqual(['steam:a', 'steam:b', 'steam:c', 'steam:d', 'steam:e'])
  })
})

describe('useDownloadingKey', () => {
  it('changes when a download starts or the queue changes, not on a progress tick', async () => {
    const { useDownloadingKey } = await import('../../state/downloads')
    const keys: string[] = []
    function Probe(): null {
      keys.push(useDownloadingKey())
      return null
    }
    useInstallQueueStore.setState({ entries: [] })
    useInstallsStore.setState({ installs: new Map() })
    act(() => root.render(<Probe />))
    const progress = (percent: number): Map<string, InstallProgress> =>
      new Map([
        [
          'steam:e',
          {
            gameId: 'steam:e',
            source: 'steam' as const,
            state: 'downloading' as const,
            percent,
            startedAt: '2026-12-01T00:00:00.000Z',
            updatedAt: '2026-12-01T00:00:00.000Z'
          }
        ]
      ])
    act(() => useInstallsStore.setState({ installs: progress(10) }))
    const renders = keys.length
    act(() => useInstallsStore.setState({ installs: progress(11) }))
    act(() => useInstallsStore.setState({ installs: progress(12) }))
    expect(keys.length).toBe(renders)
    expect(keys.at(-1)).toBe('steam:e')
    act(() => useInstallQueueStore.setState({ entries: [queued('steam:d', 'waiting')] }))
    expect(keys.at(-1)).toBe('steam:e\nsteam:d')
    expect(keys[0]).toBe('')
  })

  it('lists a host ROM download (paused part-way too), not one paused before its first bytes', async () => {
    const { useDownloadingKey } = await import('../../state/downloads')
    const keys: string[] = []
    function Probe(): null {
      keys.push(useDownloadingKey())
      return null
    }
    useInstallQueueStore.setState({ entries: [] })
    useInstallsStore.setState({ installs: new Map() })
    useStreamingStore.setState({ downloads: {} })
    act(() => root.render(<Probe />))
    const rom = (
      state: 'downloading' | 'paused',
      bytesDone: number
    ): Record<string, RomDownloadProgress> => ({
      'remote:h:r': {
        gameId: 'remote:h:r',
        hostId: 'h',
        state,
        bytesDone,
        bytesTotal: 100,
        percent: bytesDone
      }
    })
    try {
      act(() => useStreamingStore.setState({ downloads: rom('paused', 0) }))
      expect(keys.at(-1)).toBe('')
      act(() => useStreamingStore.setState({ downloads: rom('downloading', 5) }))
      expect(keys.at(-1)).toBe('remote:h:r')
      const renders = keys.length
      act(() => useStreamingStore.setState({ downloads: rom('downloading', 6) }))
      expect(keys.length).toBe(renders)
      act(() => useStreamingStore.setState({ downloads: rom('paused', 6) }))
      expect(keys.at(-1)).toBe('remote:h:r')
    } finally {
      useStreamingStore.setState({ downloads: {} })
    }
  })
})
