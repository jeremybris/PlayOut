// @vitest-environment jsdom
import { act, type ReactElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The Library grid follows the cover size (settings.ui.libraryCoverScale, set in Settings > Library): more columns for
 * smaller covers, fewer for bigger ones, the same in every tab.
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
    // A 1620px-wide viewport (1920 minus the side insets); the probe is a 240x360 card times the size.
    stub(HTMLElement.prototype, 'offsetWidth', function () {
      return this.classList.contains('library__probe') ? 240 * scaleOf(this) : 0
    })
    stub(HTMLElement.prototype, 'offsetHeight', function () {
      return this.classList.contains('library__probe') ? 360 * scaleOf(this) : 0
    })
    stub(Element.prototype, 'clientWidth', function () {
      return this.classList.contains('library__viewport') ? 1620 : 0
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

    // 60%: ten 144px columns fit (capped at ten)
    setScale(0.6)
    await settle()
    expect(viewportScale()).toBe('0.6')
    expect(cols()).toBe('10')

    // another tab shows the same size
    act(() => root.render(<GridHarness tab="b" />))
    await settle()
    expect(viewportScale()).toBe('0.6')
    expect(cols()).toBe('10')

    // the biggest step: four 384px columns
    setScale(COVER_SCALE_STEPS[8])
    await settle()
    expect(viewportScale()).toBe('1.6')
    expect(cols()).toBe('4')
  })
})
