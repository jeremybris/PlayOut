// @vitest-environment jsdom
import { act, type ReactElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

vi.mock('../api/client', () => ({ api: { on: () => () => undefined } }))

const { STARTUP_TIMEOUT_MS, useLibraryShown } = await import('./useLibraryShown')
const { useLibraryStore } = await import('../state/library')
const { useSettingsStore } = await import('../state/settings')
const { useUiStore } = await import('../state/ui')

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let shown: boolean[] = []

function Probe(): ReactElement | null {
  shown.push(useLibraryShown())
  return null
}

describe('useLibraryShown (the start-up spinner or the Library)', () => {
  let root: Root
  beforeEach(() => {
    vi.useFakeTimers()
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    shown = []
    useUiStore.setState({ libraryReady: false })
    useLibraryStore.setState({ loaded: false, error: undefined })
    useSettingsStore.setState({ loaded: false })
    root = createRoot(document.createElement('div'))
  })
  afterEach(() => {
    act(() => root.unmount())
    vi.useRealTimers()
    vi.restoreAllMocks()
  })

  const last = (): boolean | undefined => shown[shown.length - 1]

  it('waits for the saved tab to be restored', () => {
    act(() => root.render(<Probe />))
    expect(last()).toBe(false)
    act(() => useUiStore.setState({ libraryReady: true }))
    expect(last()).toBe(true)
  })

  it('shows the Library once a failed library load ended (no tabs can be made)', () => {
    act(() => root.render(<Probe />))
    act(() => {
      useSettingsStore.setState({ loaded: true })
      useLibraryStore.setState({ loaded: true, error: 'failed' })
    })
    expect(last()).toBe(true)
  })

  it('shows the Library anyway when the loads never end, so the spinner never stays', () => {
    act(() => root.render(<Probe />))
    act(() => void vi.advanceTimersByTime(STARTUP_TIMEOUT_MS - 1))
    expect(last()).toBe(false)
    act(() => void vi.advanceTimersByTime(1))
    expect(last()).toBe(true)
  })

  it('never times out once the Library is shown', () => {
    act(() => root.render(<Probe />))
    act(() => useUiStore.setState({ libraryReady: true }))
    act(() => void vi.advanceTimersByTime(STARTUP_TIMEOUT_MS * 2))
    expect(console.warn).not.toHaveBeenCalled()
  })
})
