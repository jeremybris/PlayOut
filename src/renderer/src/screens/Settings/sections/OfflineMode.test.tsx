// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { defaultSettings } from '@shared/defaults'
import { hostCaps } from '@shared/host-platform'
import type { OfflineModeStatus } from '@shared/peerparty'
import type { SettingsPatch } from '@shared/types'

/**
 * Settings › Library › Offline Mode: the toggle (Windows and Linux only), what it warns about, and the state of its
 * PeerParty download while it is on, with Try again after a failure.
 */

const { state, listeners, caps } = vi.hoisted(() => ({
  state: {
    status: null as OfflineModeStatus | null,
    refreshed: 0
  },
  listeners: new Map<string, (payload: unknown) => void>(),
  caps: { current: null as unknown }
}))

vi.mock('../../../api/client', () => {
  const known: Record<string, unknown> = {
    on: (channel: string, fn: (payload: unknown) => void) => {
      listeners.set(channel, fn)
      return () => undefined
    },
    peerPartyOfflineStatus: () => Promise.resolve(state.status),
    peerPartyOfflineRefresh: () => {
      state.refreshed++
      return Promise.resolve({ ...state.status!, error: null, installed: true, name: 'PP' })
    }
  }
  // Anything else Settings › Library asks for (sources, tabs...) never answers.
  const api = new Proxy(known, {
    get: (target, name: string) => target[name] ?? (() => new Promise(() => undefined))
  })
  return { api, isMock: false }
})

vi.mock('../../../lib/host', async (importOriginal) => {
  const real = await importOriginal<typeof import('../../../lib/host')>()
  return {
    ...real,
    get host() {
      return caps.current ?? real.host
    }
  }
})

const { initFocus, doesFocusableExist } = await import('../../../input/focus')
const { LibrarySection } = await import('./Library')
const { useOfflineModeStore } = await import('../../../state/offlineMode')

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let el: HTMLDivElement
let root: Root

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  initFocus()
})

beforeEach(() => {
  el = document.createElement('div')
  document.body.appendChild(el)
  root = createRoot(el)
  caps.current = hostCaps('windows')
  state.status = null
  state.refreshed = 0
  useOfflineModeStore.setState({ status: null, retrying: false })
})

afterEach(() => {
  act(() => root.unmount())
  el.remove()
})

const status = (over: Partial<OfflineModeStatus> = {}): OfflineModeStatus => ({
  installed: false,
  name: null,
  commit: null,
  checkedAt: null,
  progress: null,
  error: null,
  ...over
})

async function render(
  on: boolean,
  patch: (p: SettingsPatch) => void = () => undefined
): Promise<void> {
  const settings = defaultSettings()
  settings.library.offlineMode = on
  await act(async () => {
    root.render(<LibrarySection settings={settings} patch={patch} />)
  })
}

const offlineSwitch = (): HTMLElement | undefined =>
  [...el.querySelectorAll<HTMLElement>('[role="switch"]')].find((s) =>
    (s.getAttribute('aria-label') ?? '').includes('Offline Mode')
  )

describe('Settings › Library › Offline Mode', () => {
  it('is off by default, warns about anti-cheat and cloud saves, and the switch writes the setting', async () => {
    const patches: SettingsPatch[] = []
    await render(false, (p) => patches.push(p))
    const sw = offlineSwitch()
    expect(sw).toBeDefined()
    expect(sw!.getAttribute('aria-checked')).toBe('false')
    expect(el.textContent).toMatch(/anti-cheat/)
    expect(el.textContent).toMatch(/Cloud saves may not sync/)
    expect(el.textContent).toMatch(/internet play off/)
    expect(doesFocusableExist('settings:library:offlineMode')).toBe(true)
    act(() => sw!.click())
    expect(patches).toEqual([{ library: { offlineMode: true } }])
  })

  it('is not offered on Android', async () => {
    caps.current = hostCaps('android')
    await render(false)
    expect(offlineSwitch()).toBeUndefined()
    expect(el.textContent).not.toMatch(/Offline Mode/)
  })

  it('says when its PeerParty is ready, and shows the download progress', async () => {
    state.status = status({ installed: true, name: 'PeerParty Nightly (111f72c)' })
    await render(true)
    expect(el.textContent).toContain('Ready: PeerParty Nightly (111f72c)')
    act(() =>
      listeners.get('peerparty:offline')!(
        status({ progress: { gameId: null, phase: 'downloading', percent: 42 } })
      )
    )
    expect(el.textContent).toContain('Downloading PeerParty… 42%')
  })

  it('shows a failed download with Try again', async () => {
    state.status = status({ error: 'HTTP 503' })
    await render(true)
    expect(el.textContent).toContain('Download failed: HTTP 503')
    const retry = [...el.querySelectorAll<HTMLElement>('button')].find((b) =>
      (b.textContent ?? '').includes('Try again')
    )
    expect(retry).toBeDefined()
    await act(async () => {
      retry!.click()
    })
    expect(state.refreshed).toBe(1)
    expect(el.textContent).toContain('Ready: PP')
  })

  it('says a build not downloaded yet downloads in the background, not only at the first play', async () => {
    state.status = status()
    await render(true)
    expect(el.textContent).toContain('isn’t downloaded yet. It downloads in the background')
    expect(el.textContent).not.toContain('when you first play')
  })

  it('shows no status line while off', async () => {
    state.status = status({ installed: true, name: 'PeerParty Nightly (111f72c)' })
    await render(false)
    expect(el.textContent).not.toContain('Ready:')
  })
})
