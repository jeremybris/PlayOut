// @vitest-environment jsdom
import { act, useState, type ReactElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * Settings > Library > Cover size: the slider (drag / tap snap to the steps, the wheel and − / + change one step and
 * are dimmed at the ends, left / right on the focused track change it without moving focus, up / down leave it as on
 * any row) and the cover preview shown while the size is adjusted.
 */

vi.mock('../../api/client', () => ({
  api: { on: () => () => undefined },
  isMock: false
}))

const { initFocus, setFocus, pressArrow, pressEnter, focusedKey } =
  await import('../../input/focus')
const { useFocusableControl } = await import('../../hooks/useFocusableControl')
const { CoverSizeSlider } = await import('./CoverSizeSlider')
const { CoverSizeRow } = await import('./CoverSizeRow')
const { coverSizeButtonKeys, PREVIEW_LINGER_MS, previewGames } = await import('./coverSize')
const { useLibraryStore } = await import('../../state/library')

import type { Game } from '@shared/types'

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const TRACK_KEY = 'test:cover-size'
const { smaller: SMALLER_KEY, larger: LARGER_KEY } = coverSizeButtonKeys(TRACK_KEY)
const OTHER_KEY = 'test:other'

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

async function focus(key: string): Promise<void> {
  await act(async () => {
    setFocus(key)
  })
  await settle()
}

const onChange = vi.fn()

/** Another settings row, to move the focus off the slider. */
function Other(): ReactElement {
  const { ref, props } = useFocusableControl<HTMLButtonElement>({ focusKey: OTHER_KEY })
  return <button ref={ref} type="button" {...props} />
}

/** The slider with its value kept in state, as the settings store keeps it. */
function Harness({ start }: { start: number }): ReactElement {
  const [value, setValue] = useState(start)
  return (
    <CoverSizeSlider
      value={value}
      focusKey={TRACK_KEY}
      onChange={(next) => {
        onChange(next)
        setValue(next)
      }}
    />
  )
}

const slider = (): HTMLElement => host.querySelector<HTMLElement>('[role="slider"]')!
const rail = (): HTMLElement => host.querySelector<HTMLElement>('.cover-size__rail')!
const smaller = (): HTMLElement => host.querySelector<HTMLElement>('[aria-label="Smaller covers"]')!
const larger = (): HTMLElement => host.querySelector<HTMLElement>('[aria-label="Larger covers"]')!
const now = (): string | null => slider().getAttribute('aria-valuenow')

function mount(start: number): void {
  onChange.mockReset()
  act(() => root.render(<Harness key={start} start={start} />))
  // A 400px rail from x=100: step i (of 7) sits at 100 + i * 66.7.
  rail().getBoundingClientRect = () =>
    ({ left: 100, right: 500, width: 400, top: 0, bottom: 20, height: 20 }) as DOMRect
}

function pointer(type: string, target: Element, clientX: number): void {
  act(() => {
    target.dispatchEvent(
      new MouseEvent(type, { bubbles: true, cancelable: true, button: 0, clientX })
    )
  })
}

function click(element: Element): void {
  act(() => {
    element.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }))
  })
}

function wheel(deltaY: number): WheelEvent {
  const event = new WheelEvent('wheel', { bubbles: true, cancelable: true, deltaY })
  act(() => {
    host.querySelector('.cover-size')!.dispatchEvent(event)
  })
  return event
}

describe('CoverSizeSlider', () => {
  it('is a horizontal slider of seven steps labelled with the covers per row, today’s size six', () => {
    mount(1)
    expect(slider().getAttribute('aria-orientation')).toBe('horizontal')
    expect(slider().getAttribute('aria-valuemin')).toBe('1')
    expect(slider().getAttribute('aria-valuemax')).toBe('7')
    expect(now()).toBe('5')
    expect(slider().getAttribute('aria-valuetext')).toBe('6 per row')
    expect(host.querySelector('.cover-size__value')!.textContent).toBe('6 per row')
    // the diamond sits on the default step (index 4 of 0..6), which has the long tick
    expect(
      parseFloat(host.querySelector<HTMLElement>('.cover-size__thumb')!.style.left)
    ).toBeCloseTo((4 / 6) * 100, 3)
    const ticks = host.querySelectorAll<HTMLElement>('.cover-size__tick')
    expect(ticks).toHaveLength(7)
    expect(ticks[4]!.classList.contains('cover-size__tick--default')).toBe(true)
    expect(ticks[0]!.style.left).toBe('0%')
    expect(ticks[6]!.style.left).toBe('100%')
  })

  it('shows the covers per row it is given for each step', () => {
    onChange.mockReset()
    act(() =>
      root.render(
        <CoverSizeSlider
          value={1.5}
          focusKey={TRACK_KEY}
          onChange={onChange}
          perRow={[15, 13, 12, 10, 9, 8, 1]}
        />
      )
    )
    expect(slider().getAttribute('aria-valuetext')).toBe('1 per row')
    expect(host.querySelector('.cover-size__value')!.textContent).toBe('1 per row')
    act(() =>
      root.render(
        <CoverSizeSlider
          value={1}
          focusKey={TRACK_KEY}
          onChange={onChange}
          perRow={[15, 13, 12, 10, 9, 8, 6]}
        />
      )
    )
    expect(host.querySelector('.cover-size__value')!.textContent).toBe('9 per row')
  })

  it('snaps a drag to the nearest step while dragging and on release; the left end is the smallest', () => {
    mount(1)
    pointer('pointerdown', slider(), 367) // step 4 (no change)
    pointer('pointermove', slider(), 160) // nearest step 1 (166.7)
    expect(now()).toBe('2')
    pointer('pointermove', slider(), 140) // nearer step 1 than 0
    expect(now()).toBe('2')
    pointer('pointerup', slider(), 95) // left of the rail: the left end
    expect(now()).toBe('1')
    expect(onChange.mock.calls.map((c) => c[0])).toEqual([0.67, 0.6])
    // released: moving no longer changes it
    pointer('pointermove', slider(), 480)
    expect(now()).toBe('1')
    expect(host.querySelector('.cover-size__value')!.textContent).toBe('10 per row')
  })

  it('jumps to the step under a tap on the track', () => {
    mount(1)
    pointer('pointerdown', slider(), 490)
    pointer('pointerup', slider(), 490)
    expect(now()).toBe('7')
  })

  it('changes one step per wheel turn (down bigger, up smaller) and keeps the page from scrolling', () => {
    mount(1)
    expect(wheel(100).defaultPrevented).toBe(true)
    expect(now()).toBe('6')
    // a burst of trackpad events right after counts once
    wheel(100)
    expect(now()).toBe('6')
    act(() => vi.advanceTimersByTime(200))
    wheel(-100)
    expect(now()).toBe('5')
  })

  it('steps with − and +, which are dimmed and do nothing at the ends', () => {
    mount(0.67)
    expect(smaller().getAttribute('aria-disabled')).toBeNull()
    click(smaller())
    expect(now()).toBe('1')
    expect(smaller().getAttribute('aria-disabled')).toBe('true')
    click(smaller())
    expect(now()).toBe('1')
    click(larger())
    expect(now()).toBe('2')

    mount(1.2)
    click(larger())
    expect(now()).toBe('7')
    expect(larger().getAttribute('aria-disabled')).toBe('true')
    click(larger())
    expect(now()).toBe('7')
    expect(onChange.mock.calls.map((c) => c[0])).toEqual([1.5])
  })

  it('changes with left / right on the focused track without moving focus; up / down are left to the page', async () => {
    mount(1)
    await focus(TRACK_KEY)
    expect(focusedKey()).toBe(TRACK_KEY)
    expect(slider().getAttribute('data-focused')).toBe('true')
    act(() => {
      expect(pressArrow('right')).toBe(true)
    })
    expect(now()).toBe('6')
    act(() => {
      pressArrow('left')
      pressArrow('left')
    })
    expect(now()).toBe('4')
    // at the end left is still taken (focus does not leave for −)
    for (let i = 0; i < 6; i++) act(() => void pressArrow('left'))
    expect(now()).toBe('1')
    await settle()
    expect(focusedKey()).toBe(TRACK_KEY)

    // up / down are not the slider's: the settings rows above and below get them
    act(() => {
      expect(pressArrow('up')).toBe(false)
      expect(pressArrow('down')).toBe(false)
    })
    expect(now()).toBe('1')
  })

  it('A steps on − / +; left / right there move to the track and step, up / down are left to the page', async () => {
    mount(1)
    await focus(LARGER_KEY)
    act(() => pressEnter())
    expect(now()).toBe('6')
    act(() => {
      expect(pressArrow('right')).toBe(true)
    })
    expect(now()).toBe('7')
    await settle()
    expect(focusedKey()).toBe(TRACK_KEY)

    await focus(SMALLER_KEY)
    act(() => pressEnter())
    expect(now()).toBe('6')
    act(() => void pressArrow('left'))
    expect(now()).toBe('5')
    await settle()
    expect(focusedKey()).toBe(TRACK_KEY)

    await focus(SMALLER_KEY)
    act(() => {
      expect(pressArrow('up')).toBe(false)
      expect(pressArrow('down')).toBe(false)
    })
    expect(now()).toBe('5')

    // at an end the press still moves to the track, without a change
    mount(0.6)
    await focus(SMALLER_KEY)
    act(() => void pressArrow('left'))
    expect(now()).toBe('1')
    await settle()
    expect(focusedKey()).toBe(TRACK_KEY)
  })
})

// ---- the preview ------------------------------------------------------------------------------------------------

function game(i: number, extra: Partial<Game> = {}): Game {
  return {
    id: `manual:g${i}`,
    source: 'manual',
    externalId: `g${i}`,
    platformId: 'pc',
    title: `Game ${i}`,
    sortTitle: `game ${i}`,
    installed: true,
    hidden: false,
    favorite: false,
    addedAt: '2026-11-01T00:00:00.000Z',
    metadataStatus: 'done',
    metadata: {},
    media: { cover: `https://covers.test/${i}.jpg` },
    user: {},
    ...extra
  } as unknown as Game
}

describe('previewGames', () => {
  it('takes the most recently played games with art first, then the others in order, never hidden ones', () => {
    const games = [
      game(0),
      game(1, { media: {} }),
      game(2, { lastPlayed: '2026-10-01T00:00:00.000Z' }),
      game(3, { hidden: true, lastPlayed: '2026-12-01T00:00:00.000Z' }),
      game(4, { lastPlayed: '2026-11-01T00:00:00.000Z' }),
      game(5)
    ]
    expect(previewGames(games).map((g) => g.id)).toEqual([
      'manual:g4',
      'manual:g2',
      'manual:g0',
      'manual:g5'
    ])
    expect(previewGames(games, 2).map((g) => g.id)).toEqual(['manual:g4', 'manual:g2'])
    expect(previewGames([game(1, { media: {} })])).toEqual([])
  })
})

/** The row as Settings > Library wires it, with another row to move the focus to. */
function RowHarness({ start }: { start: number }): ReactElement {
  const [value, setValue] = useState(start)
  return (
    <>
      <Other />
      <CoverSizeRow
        value={value}
        focusKey={TRACK_KEY}
        onChange={(next) => {
          onChange(next)
          setValue(next)
        }}
      />
    </>
  )
}

describe('CoverSizeRow preview', () => {
  // A 1920x1080 window (1u = 1px): the Library grid is 1920 - 2 * 88 = 1744px wide with 36px gaps.
  const windowSize: [string, PropertyDescriptor | undefined][] = []
  function setWindow(width: number, height: number): void {
    for (const [name, value] of [
      ['innerWidth', width],
      ['innerHeight', height]
    ] as const) {
      windowSize.push([name, Object.getOwnPropertyDescriptor(window, name)])
      Object.defineProperty(window, name, { configurable: true, value })
    }
  }
  beforeEach(() => setWindow(1920, 1080))
  afterEach(() => {
    for (const [name, descriptor] of windowSize.splice(0).reverse()) {
      if (descriptor) Object.defineProperty(window, name, descriptor)
    }
  })
  const scaleOf = (el: HTMLElement): number =>
    parseFloat(el.style.getPropertyValue('--library-cover-scale'))

  const preview = (): HTMLElement | null =>
    host.querySelector<HTMLElement>('[data-testid="cover-size-preview"]')
  const isOpen = (): boolean => !!preview()?.classList.contains('cover-size-preview--open')

  function mountRow(games: Game[], start = 1): void {
    onChange.mockReset()
    useLibraryStore.setState({ games, platformsById: new Map() })
    act(() => root.render(<RowHarness start={start} />))
  }

  it('shows the covers at the new size after a change and hides them 1.5 s after the last one', async () => {
    mountRow(Array.from({ length: 12 }, (_, i) => game(i)))
    await focus(OTHER_KEY)
    expect(preview()).toBeNull()

    // the wheel changes the size without taking the focus
    wheel(100)
    act(() => vi.advanceTimersByTime(20))
    expect(isOpen()).toBe(true)
    // five covers per row: each (1744 - 4 * 36) / 5 = 320px wide, 320 / 240 of the original size
    expect(scaleOf(preview()!)).toBeCloseTo(320 / 240, 6)
    expect(preview()!.getAttribute('aria-label')).toBe('Cover preview, 5 per row')
    // real covers, all twelve (up to 24, more than a row holds; the strip clips the rest)
    const covers = preview()!.querySelectorAll<HTMLImageElement>('img.card__cover')
    expect(covers).toHaveLength(12)
    expect(covers[0]!.getAttribute('src')).toBe('https://covers.test/0.jpg')
    // never a focus stop or a launcher
    expect(preview()!.querySelector('[tabindex], button, [role="button"]')).toBeNull()

    // another change restarts the wait
    act(() => vi.advanceTimersByTime(PREVIEW_LINGER_MS - 200))
    wheel(100)
    act(() => vi.advanceTimersByTime(PREVIEW_LINGER_MS - 200))
    expect(isOpen()).toBe(true)
    // four per row: (1744 - 3 * 36) / 4 = 409px
    expect(scaleOf(preview()!)).toBeCloseTo(409 / 240, 6)
    expect(preview()!.getAttribute('aria-label')).toBe('Cover preview, 4 per row')

    act(() => vi.advanceTimersByTime(250))
    expect(isOpen()).toBe(false)
    // faded out, then gone
    act(() => vi.advanceTimersByTime(250))
    expect(preview()).toBeNull()
  })

  it('stays while a part of the slider has the focus and goes when the focus leaves', async () => {
    mountRow([game(0), game(1)])
    await focus(TRACK_KEY)
    expect(isOpen()).toBe(true)
    act(() => vi.advanceTimersByTime(5000))
    expect(isOpen()).toBe(true)
    await focus(LARGER_KEY)
    expect(isOpen()).toBe(true)

    await focus(OTHER_KEY)
    act(() => vi.advanceTimersByTime(500))
    expect(preview()).toBeNull()
  })

  it('goes at once when the focus moves to another row after a change, without the 1.5 s wait', async () => {
    mountRow([game(0), game(1)])
    await focus(TRACK_KEY)
    act(() => {
      pressArrow('right')
    })
    expect(onChange).toHaveBeenLastCalledWith(1.2)
    expect(isOpen()).toBe(true)

    await focus(OTHER_KEY)
    expect(isOpen()).toBe(false)
    act(() => vi.advanceTimersByTime(250))
    expect(preview()).toBeNull()
  })

  it('draws the card shape for a cover whose picture fails to load', async () => {
    mountRow([game(0), game(1)])
    await focus(TRACK_KEY)
    const first = preview()!.querySelector<HTMLImageElement>('img.card__cover')!
    act(() => {
      first.dispatchEvent(new Event('error'))
    })
    expect(preview()!.querySelectorAll('img.card__cover')).toHaveLength(1)
    expect(preview()!.querySelectorAll('.card__placeholder')).toHaveLength(1)
  })

  it('shows while dragging the diamond', async () => {
    mountRow([game(0)])
    await focus(OTHER_KEY)
    pointer('pointerdown', slider(), 0)
    act(() => vi.advanceTimersByTime(20))
    expect(isOpen()).toBe(true)
  })

  it('draws card shapes when no game has cover art', async () => {
    mountRow([game(0, { media: {} })])
    await focus(TRACK_KEY)
    expect(preview()!.querySelectorAll('img')).toHaveLength(0)
    expect(preview()!.querySelectorAll('.card__placeholder').length).toBeGreaterThan(0)
  })
})

describe('CoverSizeRow value', () => {
  afterEach(() => {
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1024 })
    Object.defineProperty(window, 'innerHeight', { configurable: true, value: 768 })
  })

  it('counts the covers per row at the window’s width and again when it is resized', () => {
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1920 })
    Object.defineProperty(window, 'innerHeight', { configurable: true, value: 1080 })
    useLibraryStore.setState({ games: [], platformsById: new Map() })
    act(() => root.render(<RowHarness start={1} />))
    const value = (): string | null => host.querySelector('.cover-size__value')!.textContent
    expect(value()).toBe('6 per row')
    expect(slider().getAttribute('aria-valuetext')).toBe('6 per row')

    // a 21:9 window fits more
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 2560 })
    act(() => {
      window.dispatchEvent(new Event('resize'))
    })
    expect(value()).toBe('9 per row')
  })
})
