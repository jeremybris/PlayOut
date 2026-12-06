// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The Library is PlayOut's only screen: the Power button (the Home screen's, moved) sits right of the header's X,
 * styled like it, in the same focus row, and opens the Quick panel with its power menu. B has nothing to go back to.
 */

// Every api call the view makes answers with nothing (the lists it asks for stay empty).
vi.mock('../../api/client', () => ({
  api: new Proxy(
    { on: () => () => undefined },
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

const { getCurrentFocusKey, initFocus, setFocus, updateAllLayouts } =
  await import('../../input/focus')
const { dispatchAction } = await import('../../input/actions')
const { LibraryScreen } = await import('./Library')
const { POWER_KEY, tabFocusKey } = await import('./keys')
const { navFocusKey } = await import('../Settings/common')
const { useLibraryStore } = await import('../../state/library')
const { useSettingsStore } = await import('../../state/settings')
const { useUiStore } = await import('../../state/ui')
const { newTabDef } = await import('../../lib/libraryTabs')
const { LIBRARY_SETTINGS_TAB } = await import('../../lib/libraryView')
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
  const tabs = [newTabDef({}, 'a'), newTabDef({}, 'b')]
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

/** Give `el` a box at `left` (the focus engine reads offsetLeft / offsetTop / offsetWidth / offsetHeight). */
function place(el: HTMLElement, left: number): void {
  const box = { offsetLeft: left, offsetTop: 0, offsetWidth: 44, offsetHeight: 44 }
  for (const [key, value] of Object.entries(box))
    Object.defineProperty(el, key, { configurable: true, get: () => value })
}

const header = (): HTMLElement => host.querySelector('.library__header')!
const tabsGroup = (): HTMLElement => host.querySelector('.library__tabs-group')!
const power = (): HTMLButtonElement => host.querySelector('.library__power')!
const deleteTab = (): HTMLButtonElement => header().querySelector('.library__delete-tab')!
const addTab = (): HTMLButtonElement => host.querySelector('.library__tab--add')!

describe('the Library Power button', () => {
  it('sits at the top right, directly right of the RB glyph, styled like the X, with its name', async () => {
    await render()
    expect(power().previousElementSibling?.classList.contains('hint__glyph--rb')).toBe(true)
    expect(power().parentElement).toBe(tabsGroup())
    expect(power().nextElementSibling).toBeNull()
    // Only one, and not in the header row any more (the X ends it).
    expect(host.querySelectorAll('.library__power')).toHaveLength(1)
    expect(header().querySelector('.library__power')).toBeNull()
    expect(header().lastElementChild).toBe(deleteTab())
    expect(power().classList.contains('library__round-btn')).toBe(true)
    expect(power().classList.contains('library__delete-tab')).toBe(false)
    expect(power().getAttribute('aria-label')).toBe('Power')
    expect(power().title).toBe('Power')
    expect(power().querySelector('svg.lucide-power')).toBeTruthy()
  })

  it('is reached with right from the last tab control (the +), and left goes back', async () => {
    await render()
    // jsdom has no layout: the band's controls are placed as the CSS row does, the + and then the Power button.
    place(addTab(), 500)
    place(power(), 560)
    updateAllLayouts()
    await act(async () => {
      await setFocus('library:add-tab')
    })
    await settle()
    act(() => {
      dispatchAction('right', 'gamepad')
    })
    await settle()
    expect(getCurrentFocusKey()).toBe(POWER_KEY)
    act(() => {
      dispatchAction('left', 'gamepad')
    })
    await settle()
    expect(getCurrentFocusKey()).toBe('library:add-tab')
  })

  it('opens the Quick panel (its power menu) when pressed', async () => {
    await render()
    act(() => {
      power().dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }))
    })
    await settle()
    expect(useUiStore.getState().modals.map((m) => m.type)).toEqual(['quickpanel'])
  })
})

describe('the Settings tab', () => {
  beforeEach(() => {
    useUiStore.getState().setLibraryFilters({ tab: LIBRARY_SETTINGS_TAB })
  })

  it('draws its gear left of the LB glyph, outside the scrolling strip, marked as the tab shown', async () => {
    await render()
    const gear = host.querySelector<HTMLElement>(`[data-tab-id="${LIBRARY_SETTINGS_TAB}"]`)!
    expect(gear.parentElement).toBe(tabsGroup())
    expect(gear.nextElementSibling?.classList.contains('hint__glyph--lb')).toBe(true)
    expect(host.querySelector('.library__tabs-strip')!.contains(gear)).toBe(false)
    expect(gear.getAttribute('aria-selected')).toBe('true')
    // No underline under the strip's tabs while the gear's tab shows.
    expect(
      host
        .querySelector('.library__tab-underline')!
        .classList.contains('library__tab-underline--on')
    ).toBe(false)
  })

  it('keeps the Power button at the top right and has no header row above the Settings menu', async () => {
    await render()
    expect(host.querySelector('.library__header')).toBeNull()
    expect(power().previousElementSibling?.classList.contains('hint__glyph--rb')).toBe(true)
    act(() => {
      power().dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }))
    })
    await settle()
    expect(useUiStore.getState().modals.map((m) => m.type)).toEqual(['quickpanel'])
  })

  it('leaves down from the tabs to the Settings menu', async () => {
    await render()
    await act(async () => {
      await setFocus(tabFocusKey(LIBRARY_SETTINGS_TAB))
    })
    await settle()
    act(() => {
      dispatchAction('down', 'gamepad')
    })
    await settle()
    expect(getCurrentFocusKey()).toBe(navFocusKey('library'))
  })

  it('has the Power button as a focus target of the Library (the controller reaches it)', async () => {
    await render()
    await act(async () => {
      await setFocus(POWER_KEY)
    })
    await settle()
    expect(getCurrentFocusKey()).toBe(POWER_KEY)
    expect(power().getAttribute('data-focused')).toBe('true')
  })
})

describe('the Library with nothing behind it', () => {
  it('stays shown on B (no Home screen to go back to)', async () => {
    await render()
    act(() => {
      dispatchAction('back', 'gamepad')
    })
    await settle()
    expect(host.querySelector('.library-page')).toBeTruthy()
    expect(host.querySelector('.library__header')).toBeTruthy()
  })

  it('has no Home or Close hints', async () => {
    await render()
    const text = document.body.textContent ?? ''
    expect(text).not.toContain('Home')
    expect(text).not.toContain('Close')
  })
})
