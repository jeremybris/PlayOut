import { describe, expect, it, vi } from 'vitest'

const { api } = vi.hoisted(() => ({
  api: {
    on: () => () => {},
    setParkResumeState: vi.fn((...args: unknown[]) => Promise.resolve(void args)),
    takeParkResumeState: vi.fn((): Promise<unknown> => Promise.resolve(null))
  }
}))
vi.mock('../api/client', () => ({ api, isMock: true }))

const {
  applyParkResumeState,
  markShownWhenClosed,
  resumeModalsOf,
  resumeParkedPlace,
  startParkResumeSync,
  RESUME_PUSH_MS
} = await import('./parkResume')
const { resetRunFlags, shownThisRun } = await import('../lib/runFlags')
const { useUiStore } = await import('./ui')

describe('park resume state', () => {
  it('keeps the pages that open again from their ids, in order, and nothing else', () => {
    const modals = [
      { id: 1, type: 'detail', gameId: 'steam:1' },
      { id: 2, type: 'confirm', title: 'x', message: 'y', onConfirm: () => {} },
      { id: 3, type: 'settings', section: 'system' },
      { id: 4, type: 'launch-error', gameId: 'g', error: { kind: 'x', message: 'm' } },
      { id: 5, type: 'recomp', gameId: 'g', recompId: 'r', focus: 'files' },
      { id: 6, type: 'quickpanel', focus: 'downloads' },
      { id: 7, type: 'first-start-hosts', hosts: [] }
    ] as never
    expect(resumeModalsOf(modals)).toEqual([
      { type: 'detail', gameId: 'steam:1' },
      { type: 'settings', section: 'system' },
      { type: 'recomp', gameId: 'g', recompId: 'r' },
      { type: 'quickpanel' }
    ])
  })

  it('opens the pages again and puts the search back', () => {
    useUiStore.getState().closeAll()
    applyParkResumeState({
      modals: [
        { type: 'detail', gameId: 'steam:1' },
        { type: 'settings', section: 'input' }
      ],
      search: 'zelda'
    })
    const s = useUiStore.getState()
    expect(s.modals.map((m) => m.type)).toEqual(['detail', 'settings'])
    expect(s.library.query).toBe('zelda')
    applyParkResumeState(null)
    expect(useUiStore.getState().modals).toHaveLength(2)
  })

  it('sends the place to main when it changes, at most every few hundred ms', async () => {
    vi.useFakeTimers()
    useUiStore.getState().closeAll()
    const stop = startParkResumeSync()
    useUiStore.getState().openModal({ type: 'detail', gameId: 'a' })
    useUiStore.getState().setLibraryFilters({ query: 'q' })
    expect(api.setParkResumeState).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(RESUME_PUSH_MS)
    expect(api.setParkResumeState).toHaveBeenCalledTimes(1)
    expect(api.setParkResumeState).toHaveBeenLastCalledWith({
      modals: [{ type: 'detail', gameId: 'a' }],
      search: 'q'
    })
    // A change that leaves the same place sends nothing.
    useUiStore.getState().setLibraryFilters({ query: 'q' })
    await vi.advanceTimersByTimeAsync(RESUME_PUSH_MS)
    expect(api.setParkResumeState).toHaveBeenCalledTimes(1)
    stop()
    vi.useRealTimers()
  })

  it('sends nothing before the saved place is taken and opened again, then keeps it current', async () => {
    vi.useFakeTimers()
    api.setParkResumeState.mockClear()
    useUiStore.getState().closeAll()
    useUiStore.getState().setLibraryFilters({ query: '' })
    let answer: (state: unknown) => void = () => {}
    api.takeParkResumeState.mockImplementationOnce(
      () => new Promise((resolve) => (answer = resolve))
    )
    const stop = resumeParkedPlace()
    // A page opened while the place is still loading (the Home button's quick panel) replaces nothing in main.
    useUiStore.getState().openModal({ type: 'quickpanel' })
    await vi.advanceTimersByTimeAsync(RESUME_PUSH_MS * 3)
    expect(api.setParkResumeState).not.toHaveBeenCalled()
    answer({ modals: [{ type: 'detail', gameId: 'g' }], search: 'zelda' })
    await vi.advanceTimersByTimeAsync(RESUME_PUSH_MS)
    expect(useUiStore.getState().modals.map((m) => m.type)).toEqual(['quickpanel', 'detail'])
    // From then on main has the place as shown.
    expect(api.setParkResumeState).toHaveBeenCalledTimes(1)
    expect(api.setParkResumeState).toHaveBeenLastCalledWith({
      modals: [{ type: 'quickpanel' }, { type: 'detail', gameId: 'g' }],
      search: 'zelda'
    })
    stop()
    vi.useRealTimers()
  })

  it('a once-a-run offer counts as asked only once it is closed, not while it is open', () => {
    resetRunFlags()
    useUiStore.setState({ modals: [] })
    const ui = useUiStore.getState()
    const id = ui.openModal({ type: 'first-start-hosts', hosts: [] })
    markShownWhenClosed(id, 'first-start-hosts')
    // Another page opening or closing is not this one closing.
    ui.closeModal(ui.openModal({ type: 'search' }))
    expect(shownThisRun('first-start-hosts')).toBe(false)
    useUiStore.getState().closeModal(id)
    expect(shownThisRun('first-start-hosts')).toBe(true)
    resetRunFlags()
  })
})
