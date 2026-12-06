import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { EventBus } from './events'
import {
  createWindowPark,
  followOverlayForStatusPoll,
  isAbortedLoad,
  prepareMainPageUnload,
  PARKED_URL,
  statusPollAfterWake,
  type WindowPark,
  type WindowParkDeps
} from './window-park'
import { PARKED_NOTICE_LIMIT } from '../shared/parked-notices'
import type { AccountStatus } from '../shared/types'

const GRACE = 8_000
const FLUSH = 600

interface Harness {
  park: WindowPark
  bus: EventBus
  win: { outOfSight: boolean; tray: boolean; game: boolean; blocked: string | null }
  deps: {
    beforePark: ReturnType<typeof vi.fn>
    loadParked: ReturnType<typeof vi.fn>
    loadApp: ReturnType<typeof vi.fn>
    afterParked: ReturnType<typeof vi.fn>
    onResume: ReturnType<typeof vi.fn>
    afterResumed: ReturnType<typeof vi.fn>
  }
}

function setup(overrides: Partial<WindowParkDeps> = {}): Harness {
  const bus = new EventBus()
  const win = { outOfSight: false, tray: false, game: false, blocked: null as string | null }
  const deps = {
    beforePark: vi.fn(),
    loadParked: vi.fn(() => Promise.resolve()),
    loadApp: vi.fn(() => Promise.resolve()),
    afterParked: vi.fn(),
    onResume: vi.fn(),
    afterResumed: vi.fn()
  }
  const park = createWindowPark({
    outOfSight: () => win.outOfSight,
    hiddenToTray: () => win.tray,
    gameActive: () => win.game,
    blocked: () => win.blocked,
    ...deps,
    on: (event, listener) => bus.on(event, listener),
    log: { info: () => {}, warn: () => {} },
    now: () => Date.now(),
    ...overrides
  })
  return { park, bus, win, deps }
}

/** Away for a game, then the grace delay and the flush pass: parked. */
async function parkIt(h: Harness): Promise<void> {
  h.win.outOfSight = true
  h.win.game = true
  h.park.away()
  await vi.advanceTimersByTimeAsync(GRACE + FLUSH)
}

describe('window park', () => {
  beforeEach(() => {
    vi.useFakeTimers()
  })
  afterEach(() => {
    vi.useRealTimers()
  })

  it('parks a window minimised for a game after the grace delay, not before', async () => {
    const h = setup()
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE - 1)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(1)
    expect(h.deps.beforePark).toHaveBeenCalledTimes(1)
    expect(h.deps.loadParked).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(FLUSH)
    expect(h.deps.loadParked).toHaveBeenCalledTimes(1)
    expect(h.park.state()).toBe('parked')
    expect(h.park.excluded()).toBe(true)
    expect(h.deps.afterParked).toHaveBeenCalledTimes(1)
  })

  it('parks a window hidden to the tray with no game running', async () => {
    const h = setup()
    h.win.outOfSight = true
    h.win.tray = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE + FLUSH)
    expect(h.park.state()).toBe('parked')
  })

  it('keeps the page of a plain minimise with no game', async () => {
    const h = setup()
    h.win.outOfSight = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE * 3)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
    expect(h.park.state()).toBe('live')
  })

  it('decides when the delay ends: a stream that only started after the minimise still parks', async () => {
    const h = setup()
    h.win.outOfSight = true
    h.park.away()
    h.win.game = true
    await vi.advanceTimersByTimeAsync(GRACE + FLUSH)
    expect(h.park.state()).toBe('parked')
  })

  it('a return during the grace delay cancels it', async () => {
    const h = setup()
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE / 2)
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(GRACE * 2)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
    expect(h.deps.loadApp).not.toHaveBeenCalled()
  })

  it('a return during the flush calls the park off without loading anything', async () => {
    const h = setup()
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE)
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(FLUSH)
    expect(h.deps.loadParked).not.toHaveBeenCalled()
    expect(h.park.state()).toBe('live')
    expect(h.park.excluded()).toBe(false)
  })

  it('a return while the parked page loads reloads the app once it settled', async () => {
    let finish: () => void = () => {}
    const h = setup({ loadParked: vi.fn(() => new Promise<void>((r) => (finish = r))) })
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE + FLUSH)
    expect(h.park.state()).toBe('parking')
    h.win.outOfSight = false
    h.park.back()
    h.park.back()
    expect(h.deps.loadApp).not.toHaveBeenCalled()
    finish()
    await vi.advanceTimersByTimeAsync(0)
    expect(h.deps.loadApp).toHaveBeenCalledTimes(1)
    expect(h.deps.afterParked).not.toHaveBeenCalled()
    expect(h.park.state()).toBe('live')
  })

  it('restore, show and focus in a row reload the app once', async () => {
    const h = setup()
    await parkIt(h)
    h.win.outOfSight = false
    h.park.back()
    h.park.back()
    h.park.back()
    await vi.advanceTimersByTimeAsync(0)
    expect(h.deps.loadApp).toHaveBeenCalledTimes(1)
    expect(h.deps.onResume).toHaveBeenCalledTimes(1)
    expect(h.deps.afterResumed).toHaveBeenCalledTimes(1)
  })

  it('the safety poll brings the app back when no restore event came', async () => {
    const h = setup()
    await parkIt(h)
    h.win.outOfSight = false
    await vi.advanceTimersByTimeAsync(1_500)
    expect(h.deps.loadApp).toHaveBeenCalledTimes(1)
  })

  it('an aborted or failed parked page never leaves the window blank', async () => {
    const aborted = Object.assign(new Error('ERR_ABORTED (-3) loading data:'), { errno: -3 })
    const h = setup({ loadParked: vi.fn(() => Promise.reject(aborted)) })
    await parkIt(h)
    await vi.advanceTimersByTimeAsync(0)
    expect(h.deps.loadApp).toHaveBeenCalledTimes(1)
    expect(h.park.state()).toBe('live')
  })

  it('retries a resume that failed, then lets events flow again', async () => {
    const loadApp = vi.fn(() => Promise.reject(new Error('ERR_FAILED')))
    const h = setup({ loadApp })
    await parkIt(h)
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(5_000)
    expect(loadApp).toHaveBeenCalledTimes(3)
    expect(h.park.state()).toBe('live')
    expect(h.park.excluded()).toBe(false)
  })

  it('does not park while the page holds it, and parks once the hold goes while still away', async () => {
    const h = setup()
    h.park.setHold(true)
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE * 2)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
    h.park.setHold(false)
    await vi.advanceTimersByTimeAsync(GRACE + FLUSH)
    expect(h.park.state()).toBe('parked')
  })

  it('a hold goes with the page that set it', async () => {
    const h = setup()
    h.park.setHold(true)
    h.park.pageReset()
    await parkIt(h)
    expect(h.park.state()).toBe('parked')
  })

  it('a hold older than the limit is dropped', async () => {
    const h = setup({ holdMaxMs: 1_000 })
    h.park.setHold(true)
    await vi.advanceTimersByTimeAsync(2_000)
    await parkIt(h)
    expect(h.park.state()).toBe('parked')
  })

  it('waits while something blocks (quitting, a dialog) and tries again later', async () => {
    const h = setup({ retryMs: 10_000 })
    h.win.blocked = 'quitting'
    await parkIt(h)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(10_000)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
    h.win.blocked = null
    await vi.advanceTimersByTimeAsync(10_000 + FLUSH)
    expect(h.park.state()).toBe('parked')
  })

  it('waits longer to park again soon after a return (an Alt-Tab mid-game)', async () => {
    const h = setup({ parkAgainAfterMs: 60_000 })
    await parkIt(h)
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(0)
    h.park.takeNotices()
    h.win.outOfSight = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE + FLUSH)
    expect(h.deps.loadParked).toHaveBeenCalledTimes(1)
    await vi.advanceTimersByTimeAsync(60_000)
    expect(h.deps.loadParked).toHaveBeenCalledTimes(2)
  })

  it('keeps toasting events as notices while parked, newest kept, until the page takes them', async () => {
    const h = setup()
    await parkIt(h)
    for (let i = 0; i < PARKED_NOTICE_LIMIT + 5; i++)
      h.bus.emit('session:ended', {
        gameId: `g${i}`,
        startedAt: '',
        endedAt: '',
        minutes: i
      })
    // State events are not kept: the page fetches the state when it loads.
    h.bus.emit('library:changed', { reason: 'scan' })
    h.bus.emit('install:progress', { gameId: 'x', state: 'downloading' } as never)
    // The parked page itself never ends the hold-back.
    expect(h.park.takeNotices()).toEqual([])
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(0)
    expect(h.park.excluded()).toBe(true)
    const notices = h.park.takeNotices()
    expect(notices).toHaveLength(PARKED_NOTICE_LIMIT)
    expect(notices.at(-1)).toMatchObject({ channel: 'session:ended', payload: { gameId: 'g24' } })
    expect(h.park.excluded()).toBe(false)
    expect(h.park.takeNotices()).toEqual([])
  })

  it('an account import that ended with an error while parked is one notice (its account)', async () => {
    const h = setup()
    const account = (importing: boolean, error?: string): AccountStatus =>
      ({ source: 'epic', importing, ...(error ? { error } : {}) }) as AccountStatus
    h.bus.emit('accounts:changed', [account(true)])
    await parkIt(h)
    h.bus.emit('accounts:changed', [account(false, 'down')])
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(0)
    expect(h.park.takeNotices()).toEqual([
      { channel: 'accounts:changed', payload: account(false, 'down') }
    ])
  })

  it('a resumed page that never asks gets the events again after a while', async () => {
    const h = setup({ noticeWaitMs: 20_000 })
    await parkIt(h)
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(19_000)
    expect(h.park.excluded()).toBe(true)
    await vi.advanceTimersByTimeAsync(1_000)
    expect(h.park.excluded()).toBe(false)
  })

  it('gives the resume state once, and only to a page loaded by a return', async () => {
    const h = setup()
    const place = { modals: [{ type: 'detail' as const, gameId: 'a' }], search: 'zel' }
    h.park.setResumeState(place)
    expect(h.park.takeResumeState()).toBeNull()
    await parkIt(h)
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(0)
    expect(h.park.takeResumeState()).toEqual(place)
    expect(h.park.takeResumeState()).toBeNull()
  })

  it('a hold that is never released stops counting at the limit while the window stays away', async () => {
    const h = setup({ holdMaxMs: 30_000, retryMs: 10_000 })
    h.park.setHold(true)
    await parkIt(h)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
    // Asked again every retry, and the hold expires with no away() or release in between.
    await vi.advanceTimersByTimeAsync(30_000 + FLUSH)
    expect(h.park.state()).toBe('parked')
  })

  it('a hold set during the flush calls the park off and tries again while still away', async () => {
    const h = setup({ retryMs: 10_000 })
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE)
    expect(h.deps.beforePark).toHaveBeenCalledTimes(1)
    h.park.setHold(true)
    await vi.advanceTimersByTimeAsync(FLUSH)
    expect(h.deps.loadParked).not.toHaveBeenCalled()
    expect(h.park.state()).toBe('live')
    h.park.setHold(false)
    // The release re-arms through away() only when no retry is pending; either way it parks without a new away().
    await vi.advanceTimersByTimeAsync(10_000 + GRACE + FLUSH)
    expect(h.park.state()).toBe('parked')
  })

  it('a dialog opened during the flush calls the park off and tries again while still away', async () => {
    const h = setup({ retryMs: 10_000 })
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE)
    h.win.blocked = 'a file dialog is open'
    await vi.advanceTimersByTimeAsync(FLUSH)
    expect(h.deps.loadParked).not.toHaveBeenCalled()
    h.win.blocked = null
    await vi.advanceTimersByTimeAsync(10_000 + FLUSH)
    expect(h.deps.loadParked).toHaveBeenCalledTimes(1)
    expect(h.park.state()).toBe('parked')
  })

  it('events reach the resumed page from its commit; notices are kept until the page asks for them', async () => {
    const h = setup()
    await parkIt(h)
    const ended = (gameId: string): void =>
      h.bus.emit('session:ended', { gameId, startedAt: '', endedAt: '', minutes: 1 })
    ended('before')
    // A commit while parked (the parked page itself) changes nothing.
    h.park.appCommitted()
    expect(h.park.excluded()).toBe(true)
    let commit: () => void = () => {}
    h.deps.loadApp.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          commit = resolve
        })
    )
    h.win.outOfSight = false
    h.park.back()
    expect(h.park.state()).toBe('resuming')
    expect(h.park.excluded()).toBe(true)
    h.park.appCommitted()
    expect(h.park.excluded()).toBe(false)
    // Sent to the page now, and kept as well: the page's listener may not exist yet (the page holds its live toast
    // back until its notices arrive, so it is not shown twice).
    ended('after')
    commit()
    await vi.advanceTimersByTimeAsync(0)
    expect(h.park.takeNotices().map((n) => (n.payload as { gameId: string }).gameId)).toEqual([
      'before',
      'after'
    ])
    // Asked for: no more notices kept.
    ended('later')
    expect(h.park.takeNotices()).toEqual([])
  })

  it('a page that never asks for its notices stops the keeping after the wait', async () => {
    const h = setup({ noticeWaitMs: 1_000 })
    await parkIt(h)
    h.win.outOfSight = false
    h.park.back()
    h.park.appCommitted()
    await vi.advanceTimersByTimeAsync(1_000)
    h.bus.emit('session:ended', { gameId: 'x', startedAt: '', endedAt: '', minutes: 1 })
    expect(h.park.takeNotices()).toEqual([])
  })

  it("says 'unloading' only for a park that goes ahead, before the page stops getting events", async () => {
    const order: string[] = []
    const h = setup({
      beforeUnload: () => order.push(`unloading excluded=${h.park.excluded()}`),
      loadParked: () => {
        order.push('loadParked')
        return Promise.resolve()
      }
    })
    // Called off during the flush: no 'unloading'.
    h.win.outOfSight = true
    h.win.game = true
    h.park.away()
    await vi.advanceTimersByTimeAsync(GRACE)
    h.win.outOfSight = false
    h.park.back()
    await vi.advanceTimersByTimeAsync(FLUSH)
    expect(order).toEqual([])
    expect(h.park.state()).toBe('live')
    await parkIt(h)
    expect(order).toEqual(['unloading excluded=false', 'loadParked'])
  })

  it('does nothing after dispose', async () => {
    const h = setup()
    h.park.dispose()
    await parkIt(h)
    expect(h.deps.beforePark).not.toHaveBeenCalled()
  })
})

describe('isAbortedLoad', () => {
  it('knows a replaced load', () => {
    expect(isAbortedLoad({ code: 'ERR_ABORTED' })).toBe(true)
    expect(isAbortedLoad({ errno: -3 })).toBe(true)
    expect(isAbortedLoad(new Error("ERR_ABORTED (-3) loading 'file:///x'"))).toBe(true)
    expect(isAbortedLoad(new Error('ERR_FILE_NOT_FOUND (-6)'))).toBe(false)
    expect(isAbortedLoad(null)).toBe(false)
  })
})

describe('PARKED_URL', () => {
  it('is a whole dark page titled PlayOut (no raw # cutting it short)', () => {
    expect(PARKED_URL.startsWith('data:text/html;charset=utf-8,')).toBe(true)
    expect(PARKED_URL).not.toContain('#')
    const html = decodeURIComponent(PARKED_URL.slice('data:text/html;charset=utf-8,'.length))
    expect(html).toContain('background:#1f1f1f')
    expect(html).toContain('<title>PlayOut</title>')
    expect(html.trim().endsWith('</html>')).toBe(true)
  })

  it('shows a CSS-only loading ring (no script) so a return is never an empty window', () => {
    const html = decodeURIComponent(PARKED_URL.slice('data:text/html;charset=utf-8,'.length))
    expect(html).toContain('<i></i>')
    expect(html).toContain('animation:')
    expect(html).toContain('@keyframes')
    expect(html).not.toContain('<script')
  })
})

describe('followOverlayForStatusPoll', () => {
  it('polls while the overlay is open over a parked or hidden page, and pauses when it closes', () => {
    const start = vi.fn()
    const pause = vi.fn()
    let away = true
    const follow = followOverlayForStatusPoll({ mainPageAway: () => away, start, pause })
    follow({ open: true })
    expect(start).toHaveBeenCalledTimes(1)
    // The same state again (a gameId or pause change) is not a new open.
    follow({ open: true })
    expect(start).toHaveBeenCalledTimes(1)
    follow({ open: false })
    expect(pause).toHaveBeenCalledTimes(1)
    // The page is back: the poll is the window's own, left alone.
    away = false
    follow({ open: true })
    follow({ open: false })
    expect(start).toHaveBeenCalledTimes(1)
    expect(pause).toHaveBeenCalledTimes(1)
  })
})

describe('statusPollAfterWake', () => {
  const shown = {
    noWindow: false,
    parked: false,
    visible: true,
    minimized: false,
    overlayOpen: false
  }
  it('starts the poll only while the main page is in sight or the overlay is open', () => {
    expect(statusPollAfterWake(shown)).toBe(true)
    // Minimised (and parked) for a game: a minimised window still counts as visible.
    expect(statusPollAfterWake({ ...shown, minimized: true })).toBe(false)
    expect(statusPollAfterWake({ ...shown, minimized: true, parked: true })).toBe(false)
    expect(statusPollAfterWake({ ...shown, parked: true })).toBe(false)
    // Hidden to the tray.
    expect(statusPollAfterWake({ ...shown, visible: false })).toBe(false)
    // The overlay's tiles show the status.
    expect(
      statusPollAfterWake({ ...shown, minimized: true, parked: true, overlayOpen: true })
    ).toBe(true)
    expect(statusPollAfterWake({ ...shown, noWindow: true, visible: false })).toBe(true)
  })
})

describe('prepareMainPageUnload', () => {
  it('announces the park and stops what only the page would stop, the H.L.T.B. lookups included', () => {
    const deps = {
      announce: vi.fn(),
      closeWebViewer: vi.fn(),
      stopCapture: vi.fn(),
      stopHltbTimes: vi.fn()
    }
    prepareMainPageUnload(deps)
    for (const fn of Object.values(deps)) expect(fn).toHaveBeenCalledTimes(1)
  })
})
