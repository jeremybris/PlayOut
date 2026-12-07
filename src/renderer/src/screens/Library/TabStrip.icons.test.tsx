// @vitest-environment jsdom
import { readFileSync } from 'fs'
import { join } from 'path'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * Settings > Library "Icons for tabs": with it on, a tab with filters shows its choices' icons (the Filters sub-menus'
 * ones), its name kept as its accessible name and tooltip; off, every tab shows its name as before. All Games and the
 * Settings tab are unchanged either way, and the strip measures itself again when the setting flips.
 */

vi.mock('../../api/client', () => ({
  api: { on: () => () => undefined, updateSettings: () => undefined },
  isMock: false
}))

const { initFocus } = await import('../../input/focus')
const { TabStrip } = await import('./TabStrip')
const { stripTabs, tabFiltersOf, newTabDef } = await import('../../lib/libraryTabs')
const { LIBRARY_SETTINGS_TAB } = await import('../../lib/libraryView')
const libraryCss = readFileSync(join(__dirname, 'library.css'), 'utf8')

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

/** The fake layout: with icons the tabs are narrower, so the strip fits its 500px box; with words it does not. */
const VIEWPORT = 500
const strip = (): HTMLElement | null => host.querySelector<HTMLElement>('.library__tabs-strip')
const drawsIcons = (): boolean => !!strip()?.querySelector('.library__tab-icons')
const descriptors: Array<[keyof HTMLElement, PropertyDescriptor | undefined]> = []
function fake(name: keyof HTMLElement, descriptor: PropertyDescriptor): void {
  descriptors.push([name, Object.getOwnPropertyDescriptor(HTMLElement.prototype, name)])
  Object.defineProperty(HTMLElement.prototype, name, { configurable: true, ...descriptor })
}

beforeAll(() => {
  initFocus()
  const has = (el: HTMLElement, name: string): boolean => el.classList.contains(name)
  fake('clientWidth', {
    get(this: HTMLElement) {
      return has(this, 'library__tabs') ? VIEWPORT : 0
    }
  })
  fake('scrollWidth', {
    get(this: HTMLElement) {
      return has(this, 'library__tabs') ? (drawsIcons() ? 400 : 1200) : 0
    }
  })
  fake('offsetWidth', {
    get(this: HTMLElement) {
      if (has(this, 'library__tabs-strip')) return drawsIcons() ? 400 : 1200
      return this.dataset.tabId ? (drawsIcons() ? 60 : 200) : 0
    }
  })
  fake('offsetLeft', {
    get(this: HTMLElement) {
      const index = [...(strip()?.querySelectorAll('[data-tab-id]') ?? [])].indexOf(this)
      return index < 0 ? 0 : 24 + index * (drawsIcons() ? 80 : 220)
    }
  })
  ;(HTMLElement.prototype as { scrollTo?: unknown }).scrollTo = function (): void {
    // The strip only reads its scroll position here.
  }
})

afterAll(() => {
  for (const [name, descriptor] of descriptors.reverse()) {
    if (descriptor) Object.defineProperty(HTMLElement.prototype, name, descriptor)
    else delete (HTMLElement.prototype as unknown as Record<string, unknown>)[name]
  }
})

let host: HTMLDivElement
let root: Root

beforeEach(() => {
  Element.prototype.scrollIntoView = vi.fn() as unknown as Element['scrollIntoView']
  host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
})

afterEach(() => {
  act(() => root.unmount())
  host.remove()
})

const TABS = stripTabs(
  [
    newTabDef({}, 'all'),
    newTabDef({ filters: tabFiltersOf({ stores: ['steam', 'epic'], tags: ['rpg'] }) }, 'pc'),
    newTabDef({ filters: tabFiltersOf({ stores: ['steam'], tags: ['rpg'] }) }, 'two'),
    newTabDef({ filters: tabFiltersOf({ developers: ['FromSoftware'], favorites: true }) }, 'dev'),
    newTabDef({ filters: tabFiltersOf({ developers: ['A', 'B', 'C', 'D', 'E', 'F'] }) }, 'devs'),
    newTabDef({ filters: tabFiltersOf({ platforms: ['snes', 'no-such-system', 'psx'] }) }, 'mixed'),
    newTabDef(
      {
        filters: tabFiltersOf({
          platforms: ['snes', 'psx', 'gba'],
          sizes: ['gb-0-1', 'gb-1-5'],
          hltb: ['h-0-3'],
          hidden: true
        })
      },
      'many'
    )
  ],
  (id) => id.toUpperCase()
)

function mount(icons: boolean, active = 'pc'): void {
  act(() =>
    root.render(
      <TabStrip
        tabs={TABS}
        active={active}
        onSelect={() => undefined}
        onAdd={() => undefined}
        icons={icons}
      />
    )
  )
}

const tab = (id: string): HTMLElement => host.querySelector<HTMLElement>(`[data-tab-id="${id}"]`)!
const labelOf = (id: string): string => TABS.find((t) => t.id === id)!.label

describe('TabStrip "Icons for tabs"', () => {
  it('shows a tab’s choices as icons, its name kept as aria-label and tooltip', () => {
    mount(true)
    const pc = tab('two')
    expect(pc.querySelector('.library__tab-icons')).not.toBeNull()
    expect(pc.querySelectorAll('.library__tab-choice')).toHaveLength(2)
    expect(pc.textContent).toBe('')
    expect(pc.getAttribute('aria-label')).toBe(labelOf('two'))
    expect(pc.getAttribute('title')).toBe(labelOf('two'))
    // Two filters, both drawn: no dot, and the same gap as between one filter's choices.
    expect(pc.querySelector('.library__tab-filter--gap')).not.toBeNull()
    expect(libraryCss).toMatch(
      /\.library__tab-filter\s*\{[^}]*gap:\s*var\(--library-tab-icon-gap\)/
    )
    expect(libraryCss).toMatch(
      /\.library__tab-filter--gap\s*\{[^}]*margin-left:\s*var\(--library-tab-icon-gap\)/
    )
    expect(pc.querySelector('.library__tab-sep')).toBeNull()
  })

  it('keeps the words of a choice without an icon, a "·" between it and the next filter', () => {
    mount(true)
    const dev = tab('dev')
    expect(dev.querySelector('.library__tab-word')?.textContent).toBe('FromSoftware')
    expect(dev.querySelector('.library__tab-sep')?.textContent).toBe('·')
    expect(dev.querySelector('[data-choice="favorites:favorites"]')).not.toBeNull()
    expect(dev.getAttribute('aria-label')).toBe(labelOf('dev'))
  })

  it('draws the first three icons in one bubble, as All Platforms draws its three', () => {
    mount(true)
    const pc = tab('pc')
    const shared = pc.querySelectorAll('.library__tab-choice')
    expect(shared).toHaveLength(1)
    expect(
      [...shared[0]!.querySelectorAll('.tab-trio--choices > .tab-trio__item')].map((el) =>
        el.getAttribute('data-choice')
      )
    ).toEqual(['store:steam', 'store:epic', 'genre:rpg'])
    expect(pc.querySelector('.library__tab-sep')).toBeNull()
    // Each choice drawn as in a bubble of its own, shrunk into its circle (nothing cut).
    expect(shared[0]!.querySelectorAll('.tab-trio__item > .tab-trio__choice')).toHaveLength(3)
    expect(libraryCss).toMatch(/\.tab-trio__choice\s*\{[^}]*width:\s*calc\(54[^}]*zoom:\s*0\.43/)
  })

  it('draws at most six choices, three to a shared bubble, then +N', () => {
    mount(true)
    const many = tab('many')
    expect(many.querySelectorAll('[data-choice]')).toHaveLength(6)
    // Two shared bubbles: the three systems, then the two sizes and the H.L.T.B. band; Hidden is the +1.
    expect(many.querySelectorAll('.library__tab-choice')).toHaveLength(2)
    expect(
      [...many.querySelectorAll('.tab-trio--choices')].map((b) =>
        [...b.children].map((el) => el.getAttribute('data-choice'))
      )
    ).toEqual([
      ['platform:snes', 'platform:psx', 'platform:gba'],
      ['size:gb-0-1', 'size:gb-1-5', 'hltb:h-0-3']
    ])
    expect(many.querySelectorAll('.library__tab-filter')[1]?.classList).toContain(
      'library__tab-filter--gap'
    )
    expect(many.querySelector('.library__tab-more')?.textContent).toBe('+1')
  })

  it('keeps the name of a tab none of whose choices has an icon, all of it, with no +N', () => {
    mount(true)
    const devs = tab('devs')
    expect(devs.querySelector('.library__tab-icons')).toBeNull()
    expect(devs.textContent).toBe(labelOf('devs'))
    expect(devs.hasAttribute('aria-label')).toBe(false)
  })

  it('puts a "+" between an icon and a choice kept as words in one filter', () => {
    mount(true)
    const mixed = tab('mixed')
    const row = [...mixed.querySelector('.library__tab-filter')!.children].map((el) =>
      el.classList.contains('library__tab-sep') ? el.textContent : el.getAttribute('data-choice')
    )
    expect(row).toEqual(['platform:snes', '+', 'platform:no-such-system', '+', 'platform:psx'])
  })

  it('draws a dash between neighbouring tabs, never before the "+"', () => {
    expect(libraryCss).toMatch(
      /\.library-page--tab-icons\s+\.library__tabs-strip\s+>\s+\.library__tab:not\(\.library__tab--add\)\s+\+\s+\.library__tab:not\(\.library__tab--add\)::before\s*\{[^}]*content:\s*''/
    )
  })

  it('draws the icons in silver bubbles, the band taller to fit, and darkens the pale tinted ones', () => {
    expect(libraryCss).toMatch(/\.library__tab-choice\s*\{[^}]*zoom:\s*1\.333/)
    expect(libraryCss).toMatch(
      /\.library__tab-bubble,\s*\.library__tab-choice\s*\{[^}]*linear-gradient\(160deg/
    )
    // The active tab's bubbles: a glowing blue ring in place of the underline (Playable first's look).
    expect(libraryCss).toMatch(
      /\.library__tab--active \.library__tab-choice\s*\{[^}]*border-color:\s*#1a8fff[^}]*box-shadow:[^}]*rgba\(0, 120, 212/
    )
    expect(libraryCss).toMatch(/\.library-page--tab-icons\s*\{[^}]*--library-band-h:/)
    expect(libraryCss).toMatch(
      /\.library__tab-choice \[style\*='color'\] svg,\s*\.library__tab-choice svg\[style\*='color'\]\s*\{[^}]*filter:\s*brightness\(0\.6\)/
    )
  })

  it('lets hover reach the tab, so its tooltip is its full name, not a badge’s own title', () => {
    // A store badge keeps its own title; the icon row takes no pointer, so the tab's title is the one shown.
    expect(libraryCss).toMatch(/\.library__tab-icons\s*\{[^}]*pointer-events:\s*none/)
  })

  it('dims an inactive tab’s icons one by one, not the row, so words and flags are not dimmed', () => {
    // A child cannot undo its parent's opacity: the row itself must have none.
    expect(libraryCss).not.toMatch(/\.library__tab-icons\s*\{[^}]*opacity/)
    expect(libraryCss).toMatch(
      /\.library__tab-choice:where\(:not\(\.library__tab-choice--trio\)\):not\(:has\(\.library__tab-flag\)\)\s*>\s*\*,\s*\.tab-trio__choice:not\(:has\(\.library__tab-flag\)\)\s*>\s*\*\s*\{[^}]*opacity/
    )
    // The shared bubble's choices are dimmed one by one, so a flag among them stays at full strength alone.
    expect(libraryCss).toMatch(/\.library__tab--active \.tab-trio__choice > \*/)
  })

  it('leaves All Games and the Settings tab as they are', () => {
    mount(true)
    expect(tab('all').textContent).toBe(labelOf('all'))
    expect(tab('all').hasAttribute('aria-label')).toBe(false)
    expect(tab(LIBRARY_SETTINGS_TAB).querySelector('.library__tab-icon')).not.toBeNull()
    expect(tab(LIBRARY_SETTINGS_TAB).querySelector('.library__tab-icons')).toBeNull()
  })

  it('off: every tab shows its name as before', () => {
    mount(false)
    expect(host.querySelector('.library__tab-icons')).toBeNull()
    for (const id of ['all', 'pc', 'two', 'dev', 'many']) {
      expect(tab(id).textContent).toBe(labelOf(id))
      expect(tab(id).hasAttribute('aria-label')).toBe(false)
      expect(tab(id).hasAttribute('title')).toBe(false)
    }
  })

  it('measures the strip again when the setting flips: the scroll bar follows, bubbles replace the underline', () => {
    mount(false)
    const scrolls = (): boolean => !!host.querySelector('.library__tabs-group--scrolls')
    const line = (): HTMLElement => host.querySelector<HTMLElement>('.library__tab-underline')!
    const on = (): boolean => line().classList.contains('library__tab-underline--on')
    expect(scrolls()).toBe(true)
    expect(on()).toBe(true)
    const wordsX = line().style.getPropertyValue('--x')
    mount(true)
    expect(scrolls()).toBe(false)
    // The active tab is drawn as bubbles: their blue outline shows it, so the underline is hidden.
    expect(on()).toBe(false)
    mount(false)
    expect(scrolls()).toBe(true)
    expect(on()).toBe(true)
    expect(line().style.getPropertyValue('--x')).toBe(wordsX)
  })
})
