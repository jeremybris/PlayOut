// @vitest-environment jsdom
import { act, type ReactElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The focused card moves in the list (a download takes it to the top of the Library, or a finished one goes back
 * among the games): the grid scrolls its row into view only when the user was looking at it, never after they
 * wheel-scrolled away from it.
 */

vi.mock('../../api/client', () => ({
  api: { on: () => () => undefined },
  isMock: false
}))

const { initFocus, getCurrentFocusKey } = await import('../../input/focus')
const { LibraryGrid } = await import('./LibraryGrid')
const { useSettingsStore } = await import('../../state/settings')
const { defaultSettings } = await import('@shared/defaults')

import type { Game } from '@shared/types'

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let host: HTMLDivElement
let root: Root

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  initFocus()
})

function game(i: number): Game {
  return {
    id: `manual:g${i}`,
    source: 'manual',
    externalId: `g${i}`,
    platformId: 'pc',
    title: `Game ${i}`,
    sortTitle: `game ${i}`,
    installed: true,
    launch: { kind: 'exe', path: 'C:/g.exe' },
    tracking: { mode: 'spawned' },
    hidden: false,
    favorite: false,
    addedAt: '2026-11-01T00:00:00.000Z',
    metadataStatus: 'done',
    metadata: {},
    media: {},
    user: {}
  } as unknown as Game
}
const GAMES = Array.from({ length: 60 }, (_, i) => game(i))
// g0 moved to index 30 (row 5 at six columns): the rest keep their order.
const MOVED = [...GAMES.slice(1, 31), GAMES[0]!, ...GAMES.slice(31)]

function Grid({ games }: { games: Game[] }): ReactElement {
  return (
    <LibraryGrid
      games={games}
      platformsById={new Map()}
      initialGameId="manual:g0"
      autoFocus
      direction={0}
      onOpen={() => undefined}
      onCardFocus={() => undefined}
      onEmpty={() => undefined}
      copies={new Map()}
      sections={[]}
      sort="title-asc"
      sortReversed={false}
      active
      coverScale={1}
    />
  )
}

async function settle(): Promise<void> {
  for (let i = 0; i < 4; i++)
    await act(async () => {
      await vi.runOnlyPendingTimersAsync()
      for (let j = 0; j < 10; j++) await Promise.resolve()
    })
}

describe('LibraryGrid follows a focused card that moved', () => {
  const saved: [object, string, PropertyDescriptor | undefined][] = []
  function stub(proto: object, name: string, get: (this: HTMLElement) => number): void {
    saved.push([proto, name, Object.getOwnPropertyDescriptor(proto, name)])
    Object.defineProperty(proto, name, { configurable: true, get })
  }
  let scrollTop = 0
  let scrolledTo: number[] = []

  beforeEach(() => {
    vi.useFakeTimers()
    useSettingsStore.setState({ settings: defaultSettings() })
    // A 1440x900 viewport at 1u = 1px: six 240x360 covers a row, no gap (jsdom reads no CSS).
    stub(HTMLElement.prototype, 'offsetWidth', function () {
      return this.classList.contains('library__probe') ? 240 : 0
    })
    stub(HTMLElement.prototype, 'offsetHeight', function () {
      return this.classList.contains('library__probe') ? 360 : 0
    })
    stub(Element.prototype, 'clientWidth', function () {
      return this.classList.contains('library__viewport') ? 1440 : 0
    })
    stub(Element.prototype, 'clientHeight', function () {
      return this.classList.contains('library__viewport') ? 900 : 0
    })
    scrollTop = 0
    scrolledTo = []
    host = document.createElement('div')
    document.body.appendChild(host)
    root = createRoot(host)
  })

  afterEach(() => {
    act(() => root.unmount())
    host.remove()
    for (const [proto, name, descriptor] of saved.splice(0).reverse()) {
      if (descriptor) Object.defineProperty(proto, name, descriptor)
      else delete (proto as Record<string, unknown>)[name]
    }
    vi.useRealTimers()
  })

  async function mount(): Promise<HTMLElement> {
    act(() => root.render(<Grid games={GAMES} />))
    await settle()
    const viewport = host.querySelector<HTMLElement>('.library__viewport')!
    Object.defineProperty(viewport, 'scrollTop', {
      configurable: true,
      get: () => scrollTop,
      set: (value: number) => {
        scrollTop = value
      }
    })
    viewport.scrollTo = ((options: ScrollToOptions) => {
      scrolledTo.push(options.top ?? 0)
      scrollTop = options.top ?? 0
    }) as typeof viewport.scrollTo
    expect(getCurrentFocusKey()).toContain('manual:g0')
    return viewport
  }

  it('scrolls to the focused card when it moves out of view while the user looked at it', async () => {
    await mount()
    act(() => root.render(<Grid games={MOVED} />))
    await settle()
    // row 5 of 360px rows
    expect(scrolledTo).toEqual([1800])
  })

  it('keeps the place a user wheel-scrolled to, away from the focused card', async () => {
    await mount()
    // a wheel scroll: neither focus nor the pin moves
    scrollTop = 4000
    act(() => root.render(<Grid games={MOVED} />))
    await settle()
    expect(scrolledTo).toEqual([])
    expect(scrollTop).toBe(4000)
  })
})
