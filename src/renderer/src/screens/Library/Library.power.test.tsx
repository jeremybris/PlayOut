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
const { DELETE_TAB_KEY, POWER_KEY, tabFocusKey } = await import('./keys')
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
const power = (): HTMLButtonElement => header().querySelector('.library__power')!
const deleteTab = (): HTMLButtonElement => header().querySelector('.library__delete-tab')!

describe('the Library Power button', () => {
  it('sits directly right of the X, styled like it, with its name', async () => {
    await render()
    const buttons = [...header().children]
    expect(buttons.indexOf(power())).toBe(buttons.indexOf(deleteTab()) + 1)
    // The same round-button look as the X, but none of the X's own rules (its last-tab dimming).
    expect(power().classList.contains('library__round-btn')).toBe(true)
    expect(deleteTab().classList.contains('library__round-btn')).toBe(true)
    expect(power().classList.contains('library__delete-tab')).toBe(false)
    expect(header().querySelectorAll('.library__delete-tab')).toHaveLength(1)
    expect(power().getAttribute('aria-label')).toBe('Power')
    expect(power().title).toBe('Power')
    expect(power().querySelector('svg.lucide-power')).toBeTruthy()
  })

  it('is reached with right from the X, and left goes back', async () => {
    await render()
    // jsdom has no layout: the header's controls are placed as the CSS row does, the X and then the Power button.
    place(deleteTab(), 500)
    place(power(), 560)
    updateAllLayouts()
    await act(async () => {
      await setFocus(DELETE_TAB_KEY)
    })
    await settle()
    expect(getCurrentFocusKey()).toBe(DELETE_TAB_KEY)
    act(() => {
      dispatchAction('right', 'gamepad')
    })
    await settle()
    expect(getCurrentFocusKey()).toBe(POWER_KEY)
    act(() => {
      dispatchAction('left', 'gamepad')
    })
    await settle()
    expect(getCurrentFocusKey()).toBe(DELETE_TAB_KEY)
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

describe('the Power button on the Settings tab', () => {
  beforeEach(() => {
    useUiStore.getState().setLibraryFilters({ tab: LIBRARY_SETTINGS_TAB })
  })

  it('stays at the top right, alone in a header above the Settings menu, and opens the Quick panel', async () => {
    await render()
    const row = host.querySelector('.library__header--settings')!
    expect(row).toBeTruthy()
    expect([...row.children]).toEqual([row.querySelector('.library__power')])
    // The header comes right before the Settings menu (its CSS moves the menu down to make room).
    expect(row.nextElementSibling?.classList.contains('library__settings')).toBe(true)
    act(() => {
      row
        .querySelector('.library__power')!
        .dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }))
    })
    await settle()
    expect(useUiStore.getState().modals.map((m) => m.type)).toEqual(['quickpanel'])
  })

  it('leaves down from the tabs to the Settings menu (it does not stand in the way)', async () => {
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

  it('is a focus target of the Library (the controller reaches it)', async () => {
    await render()
    await act(async () => {
      await setFocus(POWER_KEY)
    })
    await settle()
    expect(getCurrentFocusKey()).toBe(POWER_KEY)
    expect(host.querySelector('.library__power')!.getAttribute('data-focused')).toBe('true')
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
