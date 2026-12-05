// @vitest-environment jsdom
import { act, type ReactElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The Library grid follows the cover size (settings.ui.libraryCoverScale, set in Settings > Library): more columns for
 * smaller covers, fewer for bigger ones, the same in every tab, the covers sized so the row fills the width.
 */

vi.mock('../../api/client', () => ({
  api: { on: () => () => undefined },
  isMock: false
}))

const { initFocus } = await import('../../input/focus')
const { LibraryGrid } = await import('./LibraryGrid')
const { useSettingsStore } = await import('../../state/settings')
const { defaultSettings } = await import('@shared/defaults')
const { COVER_SCALE_STEPS } = await import('@shared/cover-scale')

import type { Game } from '@shared/types'

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let host: HTMLDivElement
let root: Root

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  initFocus()
})

beforeEach(() => {
  vi.useFakeTimers()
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
  for (let i = 0; i < 4; i++)
    await act(async () => {
      await vi.runOnlyPendingTimersAsync()
      for (let j = 0; j < 10; j++) await Promise.resolve()
    })
}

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
const GAMES = Array.from({ length: 40 }, (_, i) => game(i))

/** Library's wiring: the size comes from settings, one value for every tab. */
function GridHarness({ tab }: { tab: string }): ReactElement {
  const coverScale = useSettingsStore((s) => s.settings?.ui.libraryCoverScale ?? 1)
  return (
    <LibraryGrid
      key={tab}
      games={GAMES}
      platformsById={new Map()}
      initialGameId={null}
      autoFocus={false}
      direction={0}
      onOpen={() => undefined}
      onCardFocus={() => undefined}
      onEmpty={() => undefined}
      copies={new Map()}
      sections={[]}
      sort="title-asc"
      sortReversed={false}
      active
      coverScale={coverScale}
    />
  )
}

function setScale(scale: number): void {
  const current = useSettingsStore.getState().settings!
  act(() =>
    useSettingsStore.setState({
      settings: { ...current, ui: { ...current.ui, libraryCoverScale: scale } }
    })
  )
}

describe('LibraryGrid cover size', () => {
  const saved: [object, string, PropertyDescriptor | undefined][] = []
  function stub(proto: object, name: string, get: (this: HTMLElement) => number): void {
    saved.push([proto, name, Object.getOwnPropertyDescriptor(proto, name)])
    Object.defineProperty(proto, name, { configurable: true, get })
  }
  const scaleOf = (el: HTMLElement): number =>
    parseFloat(
      el
        .closest<HTMLElement>('.library__viewport')
        ?.style.getPropertyValue('--library-cover-scale') || '1'
    )

  beforeEach(() => {
    // A 1440px-wide viewport with no gap (jsdom does not read the CSS), at 1u = 1px: six 240px covers fill it at
    // today's size. The probe is a 240x360 card times the scale the viewport has.
    stub(HTMLElement.prototype, 'offsetWidth', function () {
      return this.classList.contains('library__probe') ? 240 * scaleOf(this) : 0
    })
    stub(HTMLElement.prototype, 'offsetHeight', function () {
      return this.classList.contains('library__probe') ? 360 * scaleOf(this) : 0
    })
    stub(Element.prototype, 'clientWidth', function () {
      return this.classList.contains('library__viewport') ? 1440 : 0
    })
    stub(Element.prototype, 'clientHeight', function () {
      return this.classList.contains('library__viewport') ? 900 : 0
    })
  })
  afterEach(() => {
    for (const [proto, name, descriptor] of saved.splice(0).reverse()) {
      if (descriptor) Object.defineProperty(proto, name, descriptor)
      else delete (proto as Record<string, unknown>)[name]
    }
  })

  const cols = (): string =>
    host.querySelector<HTMLElement>('.library__grid')!.style.getPropertyValue('--cols')
  const viewportScale = (): string =>
    host
      .querySelector<HTMLElement>('.library__viewport')!
      .style.getPropertyValue('--library-cover-scale')

  it('uses today’s size by default and more or fewer columns with the setting, in every tab', async () => {
    useSettingsStore.setState({ settings: defaultSettings() })
    act(() => root.render(<GridHarness tab="a" />))
    await settle()
    expect(viewportScale()).toBe('1')
    expect(cols()).toBe('6')
    // no cover-size control in the Library any more (it is in Settings > Library)
    expect(host.querySelector('[role="slider"]')).toBeNull()

    // the smallest step: ten 144px columns fill the width
    setScale(0.6)
    await settle()
    expect(viewportScale()).toBe('0.6')
    expect(cols()).toBe('10')

    // another tab shows the same size
    act(() => root.render(<GridHarness tab="b" />))
    await settle()
    expect(viewportScale()).toBe('0.6')
    expect(cols()).toBe('10')

    // the biggest step: four 360px columns
    setScale(COVER_SCALE_STEPS[6])
    await settle()
    expect(viewportScale()).toBe('1.5')
    expect(cols()).toBe('4')

    // a step between: seven columns stretched to fill the row (1440 / 7 = 205.7px, 0.857 of 240px)
    setScale(0.86)
    await settle()
    expect(cols()).toBe('7')
    expect(parseFloat(viewportScale())).toBeCloseTo(6 / 7, 6)

    // a narrower window: fewer columns at the same step, the row still filled
    saved.push([
      Element.prototype,
      'clientWidth',
      Object.getOwnPropertyDescriptor(Element.prototype, 'clientWidth')
    ])
    Object.defineProperty(Element.prototype, 'clientWidth', {
      configurable: true,
      get(this: HTMLElement) {
        return this.classList.contains('library__viewport') ? 960 : 0
      }
    })
    // (960px fits four 240px covers, so today's step keeps four at 240px; the next bigger step takes three, and the
    // biggest stays at three too, as two would be wider than 450px)
    setScale(1)
    await settle()
    expect(cols()).toBe('4')
    expect(viewportScale()).toBe('1')
    setScale(1.2)
    await settle()
    expect(cols()).toBe('3')
    setScale(1.5)
    await settle()
    expect(cols()).toBe('3')
  })

  it('keeps the scroll on a later resize after a step that changed nothing', async () => {
    // A 400px viewport: steps 0.6 and 0.67 both give four columns (the 96px floor), so a change between them moves
    // nothing. A resize after it must not re-centre the remembered card as if the size had just changed.
    let width = 400
    stub(Element.prototype, 'clientWidth', function () {
      return this.classList.contains('library__viewport') ? width : 0
    })
    const observers: (() => void)[] = []
    const savedObserver = globalThis.ResizeObserver
    globalThis.ResizeObserver = class {
      constructor(callback: () => void) {
        observers.push(callback)
      }
      observe = (): void => undefined
      unobserve = (): void => undefined
      disconnect = (): void => undefined
    } as unknown as typeof ResizeObserver
    try {
      useSettingsStore.setState({ settings: defaultSettings() })
      setScale(0.6)
      act(() => root.render(<GridHarness tab="a" />))
      await settle()
      expect(cols()).toBe('4')
      const viewport = host.querySelector<HTMLElement>('.library__viewport')!
      let scrollTop = 450
      Object.defineProperty(viewport, 'scrollTop', {
        configurable: true,
        get: () => scrollTop,
        set: (value: number) => {
          scrollTop = value
        }
      })

      setScale(0.67)
      await settle()
      expect(cols()).toBe('4')
      expect(scrollTop).toBe(450)

      // narrower: three columns at 0.67 now, measured by the resize observer
      width = 380
      act(() => observers.forEach((callback) => callback()))
      await settle()
      expect(cols()).toBe('3')
      expect(scrollTop).toBe(450)
    } finally {
      globalThis.ResizeObserver = savedObserver
    }
  })
})
