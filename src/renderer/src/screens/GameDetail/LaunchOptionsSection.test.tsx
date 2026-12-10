// @vitest-environment jsdom
import type { MetadataLayers } from '@shared/metadata-edit'
import type { Game, LaunchOption } from '@shared/types'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The Edit sheet's Launch options section: shown for PC games of this PC only, Steam's launch menu switch only for
 * Steam games, a program the user adds and the choice at Play saved as `user.launch` through api.updateGame.
 */

const DIR = 'C:\\GOG\\Fallout New Vegas'
const GAME_ONLY: LaunchOption = {
  id: 'gog:aaaaaaaaaa',
  name: 'Fallout: New Vegas (game only)',
  spec: { kind: 'exec', file: `${DIR}\\FalloutNV.exe`, args: [], cwd: DIR },
  isPlay: true,
  source: 'store'
}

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
    launchOptions: [GAME_ONLY],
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

const layers: MetadataLayers = {
  key: 'gog-1454587428',
  scraped: { title: 'Fallout: New Vegas' },
  cloud: null,
  local: {}
}

const api = vi.hoisted(() => ({
  on: () => () => undefined,
  getMetadataLayers: vi.fn(),
  setMetadataEdit: vi.fn(),
  updateGame: vi.fn(),
  getSystems: vi.fn(async () => []),
  chooseFile: vi.fn(),
  chooseFolder: vi.fn(),
  findLaunchPrograms: vi.fn()
}))

vi.mock('../../api/client', () => ({ api, isMock: false }))

const { initFocus } = await import('../../input/focus')
const { GameEditSheet } = await import('./GameEditSheet')

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let host: HTMLDivElement
let root: Root

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  initFocus()
})

beforeEach(() => {
  vi.useFakeTimers()
  api.getMetadataLayers.mockReset().mockResolvedValue(layers)
  api.updateGame.mockReset().mockImplementation(async () => makeGame())
  api.chooseFile.mockReset().mockResolvedValue('D:\\Tools\\MO2\\ModOrganizer.exe')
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

async function click(element: Element | null | undefined): Promise<void> {
  if (!element) throw new Error('no such element')
  act(() => {
    element.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }))
  })
  await settle()
}

const button = (text: string): HTMLElement | undefined =>
  [...document.querySelectorAll<HTMLElement>('button, [role="button"]')].find(
    (b) => b.textContent === text || b.getAttribute('aria-label') === text
  )
const section = (): HTMLElement | undefined =>
  [...document.querySelectorAll<HTMLElement>('.gsheet__section')].find((s) =>
    s.querySelector('.gsheet__title')?.textContent?.startsWith('Launch options')
  )
const rowLabels = (): string[] =>
  [...(section()?.querySelectorAll('[role="menuitem"] .u-grow') ?? [])].map(
    (r) => r.textContent ?? ''
  )
const row = (label: string): HTMLElement | undefined =>
  [...(section()?.querySelectorAll<HTMLElement>('[role="menuitem"]') ?? [])].find(
    (r) => r.querySelector('.u-grow')?.textContent === label
  )

async function openSheet(game: Game): Promise<void> {
  act(() => root.render(<GameEditSheet game={game} onClose={() => undefined} />))
  await settle()
}

describe('Edit sheet > Launch options', () => {
  it('lists the options of a PC game; no Steam switch outside Steam', async () => {
    await openSheet(makeGame())
    expect(rowLabels()).toEqual(['Fallout: New Vegas', 'Fallout: New Vegas (game only)'])
    expect(
      document.querySelector('[role="switch"][aria-label="Ask Steam which version to start"]')
    ).toBeNull()
    expect(button('Add a program')).toBeDefined()
  })

  it('is not shown for a ROM game; Steam games get the launch menu switch', async () => {
    await openSheet(
      makeGame({
        source: 'rom',
        launch: { kind: 'emulator', systemId: 'snes', romPath: 'C:\\r\\a.sfc' }
      })
    )
    expect(section()).toBeUndefined()
    act(() => root.unmount())
    root = createRoot(host)
    await openSheet(
      makeGame({
        id: 'steam:976730',
        source: 'steam',
        launch: { kind: 'uri', uri: 'steam://rungameid/976730' },
        launchOptions: undefined
      })
    )
    const toggle = document.querySelector(
      '[role="switch"][aria-label="Ask Steam which version to start"]'
    )
    expect(toggle).not.toBeNull()
    await click(toggle)
    await click(button('Save'))
    expect(api.updateGame).toHaveBeenCalledWith('steam:976730', {
      user: { launch: { steamDialog: true } }
    })
  })

  it('adds a program the user picks and saves it with the sheet', async () => {
    await openSheet(makeGame())
    await click(button('Add a program'))
    expect(api.chooseFile).toHaveBeenCalledWith(expect.objectContaining({ defaultPath: DIR }))
    await click(button('Done'))
    expect(rowLabels()).toEqual([
      'Fallout: New Vegas',
      'Fallout: New Vegas (game only)',
      'ModOrganizer'
    ])
    await click(button('Save'))
    const patch = api.updateGame.mock.calls[0]![1] as {
      user: { launch: { added: LaunchOption[] } }
    }
    expect(patch.user.launch.added).toEqual([
      {
        id: expect.stringMatching(/^user:[0-9a-f-]{36}$/),
        name: 'ModOrganizer',
        spec: {
          kind: 'exec',
          file: 'D:\\Tools\\MO2\\ModOrganizer.exe',
          args: [],
          cwd: 'D:\\Tools\\MO2'
        },
        isPlay: true,
        source: 'user'
      }
    ])
  })

  it("lets an added program's name be emptied; a blank name saves as the exe name", async () => {
    await openSheet(makeGame())
    await click(button('Add a program'))
    const input = section()?.querySelector<HTMLInputElement>('input')
    if (!input) throw new Error('no name field')
    const type = async (value: string): Promise<void> => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
      act(() => {
        setter.call(input, value)
        input.dispatchEvent(new Event('input', { bubbles: true }))
      })
      await settle()
    }
    await type('')
    expect(input.value).toBe('')
    await type('   ')
    await click(button('Done'))
    await click(button('Save'))
    const patch = api.updateGame.mock.calls[0]![1] as {
      user: { launch: { added: LaunchOption[] } }
    }
    expect(patch.user.launch.added[0]!.name).toBe('ModOrganizer')
  })

  it('"Ask every time" clears the remembered choice; hiding an option drops it', async () => {
    await openSheet(makeGame({ user: { launch: { defaultId: GAME_ONLY.id } } }))
    const select = document.querySelector<HTMLElement>(
      '[role="group"][aria-label="When I press Play"]'
    )!
    expect(select.textContent).toContain('Start Fallout: New Vegas (game only)')
    await click(select.querySelector('[aria-label="Previous option"]'))
    await click(select.querySelector('[aria-label="Previous option"]'))
    expect(select.textContent).toContain('Ask every time')
    await click(button('Save'))
    expect(api.updateGame).toHaveBeenCalledWith('gog:1454587428', {
      user: { launch: { alwaysAsk: true } }
    })

    api.updateGame.mockClear()
    act(() => root.unmount())
    root = createRoot(host)
    await openSheet(makeGame({ user: { launch: { defaultId: GAME_ONLY.id } } }))
    await click(row('Fallout: New Vegas (game only)'))
    await click(document.querySelector('[role="switch"][aria-label="Hide this option"]'))
    await click(button('Done'))
    await click(button('Save'))
    expect(api.updateGame).toHaveBeenCalledWith('gog:1454587428', {
      user: { launch: { hidden: [GAME_ONLY.id] } }
    })
  })
})
