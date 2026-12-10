// @vitest-environment jsdom
import type { Game, LaunchOption } from '@shared/types'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The launch chooser (Play on a game with more than one way to start): a row per play choice, A starts the focused
 * one, B closes without starting, Y starts it and remembers it; the remembered one is focused first. pressPlay opens
 * it only when the game asks.
 */

const DIR = 'C:\\GOG\\Fallout New Vegas'
const GAME_ONLY: LaunchOption = {
  id: 'gog:aaaaaaaaaa',
  name: 'Fallout: New Vegas (game only)',
  spec: { kind: 'exec', file: `${DIR}\\FalloutNV.exe`, args: [], cwd: DIR },
  isPlay: true,
  source: 'store'
}
const GECK: LaunchOption = { ...GAME_ONLY, id: 'gog:bbbbbbbbbb', name: 'G.E.C.K.', isPlay: false }

function makeGame(overrides: Partial<Game> = {}): Game {
  return {
    id: 'gog:1454587428',
    source: 'gog',
    externalId: '1454587428',
    platformId: 'gog',
    title: 'Fallout: New Vegas',
    sortTitle: 'fallout: new vegas',
    installed: true,
    installDir: DIR,
    launch: { kind: 'exec', file: `${DIR}\\FalloutNVLauncher.exe`, args: [], cwd: DIR },
    tracking: { mode: 'installDir', installDir: DIR },
    launchOptions: [GAME_ONLY, GECK],
    launchName: 'Fallout: New Vegas',
    hidden: false,
    favorite: false,
    playtimeMinutes: 0,
    playCount: 0,
    addedAt: '2026-01-01T00:00:00.000Z',
    metadata: {},
    media: {},
    metadataStatus: 'done',
    user: {},
    ...overrides
  }
}

const api = vi.hoisted(() => ({
  on: () => () => undefined,
  launchGame: vi.fn(async () => ({ ok: true })),
  setLaunchDefault: vi.fn()
}))

vi.mock('../api/client', () => ({ api, isMock: false }))

const { getCurrentFocusKey, initFocus } = await import('../input/focus')
const { dispatchAction } = await import('../input/actions')
const { LaunchChooser } = await import('./LaunchChooser')
const { useLibraryStore } = await import('../state/library')
const { useUiStore } = await import('../state/ui')
const { pressPlay } = await import('../state/launch')

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let host: HTMLDivElement
let root: Root
let closed: number

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  initFocus()
})

beforeEach(() => {
  vi.useFakeTimers()
  api.launchGame.mockClear()
  api.setLaunchDefault
    .mockReset()
    .mockImplementation(async (_id: string, optionId: string) =>
      makeGame({ user: { launch: { defaultId: optionId } } })
    )
  closed = 0
  host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
})

afterEach(() => {
  act(() => root.unmount())
  host.remove()
  vi.useRealTimers()
})

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i++)
    await act(async () => {
      await vi.runOnlyPendingTimersAsync()
      for (let j = 0; j < 10; j++) await Promise.resolve()
    })
}

async function open(game: Game): Promise<void> {
  useLibraryStore.getState().applyGames([game])
  act(() => root.render(<LaunchChooser gameId={game.id} onClose={() => closed++} />))
  await settle()
}

const rows = (): HTMLElement[] => [
  ...document.querySelectorAll<HTMLElement>('.modal [role="menuitem"]')
]

describe('LaunchChooser', () => {
  it('lists the play choices (no tools) and focuses the first; A starts the focused one', async () => {
    await open(makeGame())
    expect(rows().map((r) => r.querySelector('.u-grow')?.textContent)).toEqual([
      'Fallout: New Vegas',
      'Fallout: New Vegas (game only)'
    ])
    expect(getCurrentFocusKey()).toMatch(/^launchchooser-\d+:opt:default$/)
    act(() => void dispatchAction('down', 'gamepad'))
    await settle()
    act(() => void dispatchAction('accept', 'gamepad'))
    await settle()
    expect(closed).toBe(1)
    expect(api.launchGame).toHaveBeenCalledWith('gog:1454587428', {
      launchOptionId: 'gog:aaaaaaaaaa'
    })
    expect(api.setLaunchDefault).not.toHaveBeenCalled()
  })

  it('B closes without starting anything', async () => {
    await open(makeGame())
    act(() => void dispatchAction('back', 'gamepad'))
    await settle()
    expect(closed).toBe(1)
    expect(api.launchGame).not.toHaveBeenCalled()
  })

  it('Y remembers the focused option, then starts it', async () => {
    await open(makeGame())
    act(() => void dispatchAction('down', 'gamepad'))
    await settle()
    act(() => void dispatchAction('y', 'gamepad'))
    await settle()
    expect(api.setLaunchDefault).toHaveBeenCalledWith('gog:1454587428', 'gog:aaaaaaaaaa')
    expect(api.launchGame).toHaveBeenCalledWith('gog:1454587428', {
      launchOptionId: 'gog:aaaaaaaaaa'
    })
    expect(closed).toBe(1)
  })

  it('focuses the remembered option first (when the game asks every time anyway)', async () => {
    await open(makeGame({ user: { launch: { defaultId: 'gog:aaaaaaaaaa', alwaysAsk: true } } }))
    expect(getCurrentFocusKey()).toMatch(/^launchchooser-\d+:opt:gog:aaaaaaaaaa$/)
    expect(rows()[1]!.textContent).toContain('Default')
  })
})

describe('pressPlay', () => {
  it('opens the chooser when the game asks, and starts at once otherwise', () => {
    const openModal = vi.spyOn(useUiStore.getState(), 'openModal')
    useUiStore.setState({ openModal })
    pressPlay(makeGame())
    expect(openModal).toHaveBeenCalledWith({ type: 'launch-chooser', gameId: 'gog:1454587428' })
    expect(api.launchGame).not.toHaveBeenCalled()

    pressPlay(makeGame({ user: { launch: { defaultId: 'gog:aaaaaaaaaa' } } }))
    expect(api.launchGame).toHaveBeenCalledWith('gog:1454587428', undefined)
    pressPlay(makeGame(), { launchOptionId: 'default' })
    expect(api.launchGame).toHaveBeenLastCalledWith('gog:1454587428', { launchOptionId: 'default' })
    pressPlay(makeGame({ launchOptions: [GECK] }))
    expect(openModal).toHaveBeenCalledTimes(1)
  })
})
