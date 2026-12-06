/**
 * Parking the main window (docs/ARCHITECTURE.md "Main window parking"): while PlayOut is out of sight for a game (it
 * minimised itself at the game's or the stream's start, or the user minimised it while one runs) or hidden to the
 * tray, its page is swapped for a tiny dark page after a grace delay. The React app, its JS heap and its GPU tiles are
 * freed; the BrowserWindow itself stays, so the taskbar entry, the tray, 'closed' -> quit and every main-side flow are
 * unchanged. When the window comes back (restore, show, a focus while visible, or the safety poll) the app is loaded
 * again and puts the user back where they were (resume state pushed by the renderer; the Library's own place is in
 * settings.ui).
 *
 * Main never waits on the main window's page: it only broadcasts events to it. While parked (until the resumed app
 * page commits) the main window gets no events; the ones it would show as a toast are kept as notices
 * (shared/parked-notices.ts), and the resumed page shows them when it asks for them. The notices are kept until then,
 * not only until the commit: an event sent to the new page before its listeners exist is lost (the preload keeps no
 * buffer), so the page holds back its live toasts of these events until its notices arrive (renderer state/ui.ts).
 *
 * Electron is injected so the decisions can be unit-tested; index.ts wires the real window (window.ts park/unpark).
 */
import {
  PARKED_NOTICE_CHANNELS,
  PARKED_NOTICE_LIMIT,
  parkedNoticesOf,
  type ParkedNotice,
  type ParkedNoticeChannel
} from '../shared/parked-notices'
import type { ParkResumeState, PlayOutEvents } from '../shared/types'

/** Out of sight this long before the page is unloaded (longer than the renderer's own debounced saves, 1.5 s). */
export const PARK_GRACE_MS = 8_000
/** After a return, a new park waits at least this long since it (an Alt-Tab to PlayOut mid-game reloads it once). */
export const PARK_AGAIN_AFTER_MS = 60_000
/** Between 'window:parking' (the page saves what it has pending) and the unload. */
export const PARK_FLUSH_MS = 600
/** While parked: how often the window is checked for being back in sight ('restore' is not sent everywhere). */
export const PARKED_POLL_MS = 1_500
/** Something keeps the page (a native dialog, a sign-in window): asked again this much later while still away. */
export const PARK_RETRY_MS = 10_000
/** A resumed page that never asks for its notices gets the events again this long after it loaded. */
export const NOTICE_WAIT_MS = 20_000
/** A renderer hold older than this is dropped (a stuck page must not stop parking for the rest of the run). */
export const HOLD_MAX_MS = 2 * 60 * 60_000

/**
 * The page a parked main window shows: dark like the app (no white flash in a taskbar preview or on a restore) and
 * titled PlayOut (the taskbar and Alt-Tab label). It holds the app's start-up spinner (the large ring of
 * components.css, its rem sizes worked out for base.css's 1rem = 100vh / 108), so a return shows a loading state at
 * once instead of an empty window while the app loads again. CSS only: no script, and a window out of sight draws
 * nothing, so it costs nothing while parked. Encoded: a raw '#' would start the URL's fragment.
 */
export const PARKED_URL =
  'data:text/html;charset=utf-8,' +
  encodeURIComponent(
    '<!doctype html><html style="background:#1f1f1f;color-scheme:dark"><head><title>PlayOut</title><style>' +
      'html,body{margin:0;height:100%;overflow:hidden}' +
      'body{display:grid;place-items:center}' +
      'i{width:4.44vh;height:4.44vh;box-sizing:border-box;border-radius:50%;' +
      'border:.37vh solid rgba(255,255,255,.18);border-top-color:#0078d4;animation:s 1s linear infinite}' +
      '@keyframes s{to{transform:rotate(360deg)}}' +
      '</style></head><body><i></i></body></html>'
  )

export type ParkState = 'live' | 'parking' | 'parked' | 'resuming'

export interface WindowParkDeps {
  /** The window is minimised or hidden (to the tray, or by anything else). */
  outOfSight(): boolean
  /** Hidden to the tray (Settings > System > Minimize to tray, then closed). */
  hiddenToTray(): boolean
  /** A game PlayOut started, or a stream from a host, is running. */
  gameActive(): boolean
  /** Why the page must stay now (a native dialog, a sign-in window, devtools, quitting ...), or null. */
  blocked(): string | null
  /** Just before the unload: the page saves what it has pending, the web viewer and any capture close. */
  beforePark(): void
  /**
   * The park goes ahead: the parked page loads right after this ('window:unloading', the page's last event; a park
   * called off during the flush never gets here).
   */
  beforeUnload?(): void
  /** Load the parked page. Rejects when the load failed or was replaced by a newer one. */
  loadParked(): Promise<void>
  /** Load the app again (resumed). Rejects when the load failed or was replaced by a newer one. */
  loadApp(): Promise<void>
  /** After the parked page loaded: the main-process trims (caches, polling, GC). */
  afterParked?(): void
  /** When the app starts loading again: polling restarts, a memory note. */
  onResume?(): void
  /** The resumed app finished loading. */
  afterResumed?(): void
  /** Subscribe to a main event (EventBus.on). */
  on<E extends ParkedNoticeChannel>(
    event: E,
    listener: (payload: PlayOutEvents[E]) => void
  ): () => void
  log: { info(message: string): void; warn(message: string, err?: unknown): void }
  now?: () => number
  graceMs?: number
  parkAgainAfterMs?: number
  flushMs?: number
  pollMs?: number
  retryMs?: number
  noticeWaitMs?: number
  holdMaxMs?: number
}

export interface WindowPark {
  /** The window went out of sight (minimize, hide) or a game started while it was: arm the grace delay. */
  away(): void
  /** The window is back (restore, show, a focus while visible): cancel the delay, or load the app again. */
  back(): void
  /** Whether the main window must get no events now (parking, parked, or resuming until the app page commits). */
  excluded(): boolean
  state(): ParkState
  /** The renderer keeps its page now (an editor or a progress dialog is open). */
  setHold(hold: boolean): void
  /** The main window navigated or its renderer went away: a hold it set is gone with it. */
  pageReset(): void
  /**
   * The main window committed an app page (did-navigate to the app URL). While resuming, events reach it again from
   * now on: modules that subscribe and fetch at import time, before App asks for its notices, must not miss one. The
   * notices are still collected until the page asks for them (its listeners may not exist yet); the page shows no
   * live toast of a notice event until then, so nothing is shown twice.
   */
  appCommitted(): void
  setResumeState(state: ParkResumeState | null): void
  /** The resume state, once, for a page loaded by a return from parking; null otherwise. */
  takeResumeState(): ParkResumeState | null
  /** The notices kept while parked (cleared); the main window gets events again from now on, if it did not yet. */
  takeNotices(): ParkedNotice[]
  dispose(): void
}

/** ERR_ABORTED: a load replaced by a newer one (ours), which is expected and never an error. */
export function isAbortedLoad(err: unknown): boolean {
  const e = err as { code?: unknown; errno?: unknown; message?: unknown } | null
  return (
    !!e &&
    (e.code === 'ERR_ABORTED' ||
      e.errno === -3 ||
      (typeof e.message === 'string' && e.message.includes('ERR_ABORTED')))
  )
}

export function createWindowPark(deps: WindowParkDeps): WindowPark {
  const now = deps.now ?? Date.now
  const graceMs = deps.graceMs ?? PARK_GRACE_MS
  const parkAgainAfterMs = deps.parkAgainAfterMs ?? PARK_AGAIN_AFTER_MS
  const flushMs = deps.flushMs ?? PARK_FLUSH_MS
  const pollMs = deps.pollMs ?? PARKED_POLL_MS
  const retryMs = deps.retryMs ?? PARK_RETRY_MS
  const noticeWaitMs = deps.noticeWaitMs ?? NOTICE_WAIT_MS
  const holdMaxMs = deps.holdMaxMs ?? HOLD_MAX_MS

  let state: ParkState = 'live'
  let timer: ReturnType<typeof setTimeout> | null = null
  let poll: ReturnType<typeof setInterval> | null = null
  let noticeTimer: ReturnType<typeof setTimeout> | null = null
  /** A return asked for while the park was under way: the app loads again as soon as the park settles. */
  let wantBack = false
  let excluding = false
  let collecting = false
  let notices: ParkedNotice[] = []
  let holdSince: number | null = null
  let resumeState: ParkResumeState | null = null
  let resumePending = false
  let lastResumeAt = -Infinity
  let disposed = false
  /** Logged once per away spell, not at every retry. */
  let loggedWhy: string | null = null

  // Every notice channel is followed for the whole run: an account import's end needs the payload before it.
  const previous = new Map<ParkedNoticeChannel, unknown>()
  const unsubscribe = PARKED_NOTICE_CHANNELS.map((channel) =>
    deps.on(channel, (payload) => {
      const before = previous.get(channel)
      previous.set(channel, payload)
      if (!collecting) return
      const made = parkedNoticesOf(channel, payload, before as typeof payload | undefined)
      if (!made.length) return
      notices = [...notices, ...made].slice(-PARKED_NOTICE_LIMIT)
    })
  )

  const clearTimer = (): void => {
    if (timer) clearTimeout(timer)
    timer = null
  }
  const stopPoll = (): void => {
    if (poll) clearInterval(poll)
    poll = null
  }
  const stopNoticeWait = (): void => {
    if (noticeTimer) clearTimeout(noticeTimer)
    noticeTimer = null
  }

  const arm = (delayMs: number): void => {
    clearTimer()
    timer = setTimeout(fire, delayMs)
    ;(timer as { unref?: () => void }).unref?.()
  }

  const held = (): boolean => {
    if (holdSince === null) return false
    if (now() - holdSince > holdMaxMs) {
      deps.log.warn('park: a hold from the page was older than the limit; dropped')
      holdSince = null
      return false
    }
    return true
  }

  const note = (why: string): void => {
    if (loggedWhy === why) return
    loggedWhy = why
    deps.log.info(`park: not now (${why})`)
  }

  /** The grace delay ended: park when the window is still away for a game or the tray, and nothing keeps it. */
  function fire(): void {
    timer = null
    if (disposed || state !== 'live') return
    if (!deps.outOfSight()) return
    // A plain minimise with no game running keeps its page (only a game or the tray parks it).
    if (!deps.hiddenToTray() && !deps.gameActive()) return
    if (held()) {
      note('the page holds it')
      // Asked again while still away, and at the latest when the hold is too old to count: a stuck hold must not
      // keep the page for the whole game session.
      arm(Math.max(1, Math.min(retryMs, (holdSince ?? now()) + holdMaxMs - now() + 1)))
      return
    }
    const why = deps.blocked()
    if (why) {
      note(why)
      arm(retryMs)
      return
    }
    park()
  }

  function park(): void {
    state = 'parking'
    wantBack = false
    loggedWhy = null
    try {
      deps.beforePark()
    } catch (err) {
      deps.log.warn('park: preparing failed', err)
    }
    setTimeout(() => {
      if (disposed) return
      // Back already: no park after all.
      if (wantBack || !deps.outOfSight()) {
        state = 'live'
        wantBack = false
        return
      }
      // Still away, but held now or something opened (a dialog, a sign-in window): tried again later, as fire() does.
      const why = held() ? 'the page holds it' : deps.blocked()
      if (why) {
        state = 'live'
        note(why)
        arm(retryMs)
        return
      }
      try {
        deps.beforeUnload?.()
      } catch (err) {
        deps.log.warn('park: announcing the unload failed', err)
      }
      excluding = true
      collecting = true
      stopNoticeWait()
      deps.log.info('park: unloading the main window page')
      deps.loadParked().then(
        () => {
          if (disposed) return
          state = 'parked'
          if (wantBack) return resume()
          poll = setInterval(() => {
            if (!deps.outOfSight()) api.back()
          }, pollMs)
          ;(poll as { unref?: () => void }).unref?.()
          try {
            deps.afterParked?.()
          } catch (err) {
            deps.log.warn('park: trimming failed', err)
          }
        },
        (err: unknown) => {
          if (disposed) return
          // Never left on a broken page: the app loads again.
          if (!isAbortedLoad(err)) deps.log.warn('park: the parked page did not load', err)
          state = 'parked'
          resume()
        }
      )
    }, flushMs)
  }

  function resume(attempt = 0): void {
    state = 'resuming'
    wantBack = false
    stopPoll()
    resumePending = true
    if (attempt === 0) {
      deps.log.info('park: loading the main window page again')
      try {
        deps.onResume?.()
      } catch (err) {
        deps.log.warn('park: resuming failed', err)
      }
    }
    deps.loadApp().then(
      () => {
        if (disposed) return
        state = 'live'
        lastResumeAt = now()
        // A page that never asks for its notices (it failed early) still gets the events again.
        stopNoticeWait()
        noticeTimer = setTimeout(() => {
          noticeTimer = null
          endExclusion()
        }, noticeWaitMs)
        ;(noticeTimer as { unref?: () => void }).unref?.()
        try {
          deps.afterResumed?.()
        } catch (err) {
          deps.log.warn('park: after resuming failed', err)
        }
        // Gone again while it loaded.
        if (deps.outOfSight()) api.away()
      },
      (err: unknown) => {
        if (disposed) return
        if (isAbortedLoad(err) && state !== 'resuming') return
        deps.log.warn(`park: the page did not load again (try ${attempt + 1})`, err)
        if (attempt < 2) {
          setTimeout(() => !disposed && resume(attempt + 1), 1_000 * (attempt + 1))
          return
        }
        // Out of tries: events flow again so a manual reload (or the next return) finds a working app.
        state = 'live'
        lastResumeAt = now()
        endExclusion()
      }
    )
  }

  /** Events reach the main window again, and no more notices are kept; the ones kept stay for takeNotices. */
  function endExclusion(): void {
    excluding = false
    collecting = false
  }

  const api: WindowPark = {
    away() {
      if (disposed) return
      if (state === 'parked' || state === 'parking') return
      if (state === 'resuming') return // re-checked when the load ends
      loggedWhy = null
      arm(Math.max(graceMs, lastResumeAt + parkAgainAfterMs - now()))
    },
    back() {
      if (disposed) return
      clearTimer()
      loggedWhy = null
      if (state === 'parking') {
        wantBack = true
        return
      }
      if (state === 'parked') resume()
    },
    excluded: () => excluding,
    state: () => state,
    setHold(hold) {
      const before = holdSince !== null
      holdSince = hold ? (holdSince ?? now()) : null
      // Released while still away: park after the usual delay.
      if (before && !hold && state === 'live' && deps.outOfSight() && !timer) api.away()
    },
    pageReset() {
      holdSince = null
    },
    appCommitted() {
      if (state !== 'resuming') return
      // Events flow again; the notices are kept until takeNotices (or the wait for it ends).
      excluding = false
    },
    setResumeState(next) {
      resumeState = next
    },
    takeResumeState() {
      if (!resumePending) return null
      resumePending = false
      return resumeState
    },
    takeNotices() {
      // Only the page that loaded after a park ends it (not the parked page, which never asks).
      if (state === 'parking' || state === 'parked') return []
      const taken = notices
      notices = []
      stopNoticeWait()
      endExclusion()
      return taken
    },
    dispose() {
      disposed = true
      clearTimer()
      stopPoll()
      stopNoticeWait()
      for (const off of unsubscribe) off()
    }
  }
  return api
}

/**
 * Whether the status poll starts again when the machine wakes up: only while something shows the status, the main
 * window's page in sight (not parked, not minimised, not hidden to the tray) or the overlay open. Otherwise the window
 * showing (or the return from parking, or the overlay opening) starts it.
 */
export function statusPollAfterWake(deps: {
  /** No main window (a run without one): the poll runs as it always did. */
  noWindow: boolean
  parked: boolean
  visible: boolean
  minimized: boolean
  overlayOpen: boolean
}): boolean {
  if (deps.noWindow || deps.overlayOpen) return true
  return !deps.parked && deps.visible && !deps.minimized
}

/**
 * The status poll while the main window's page is away (parked or hidden to the tray, where the poll is paused): the
 * overlay's battery, Wi-Fi and similar tiles show the status while it is open, so the poll runs while the overlay is
 * open and pauses again when it closes, if the page is still away then. Returns the 'overlay:state' listener.
 */
export function followOverlayForStatusPoll(deps: {
  mainPageAway(): boolean
  start(): void
  pause(): void
}): (state: { open: boolean }) => void {
  let open = false
  return (state) => {
    if (state.open === open) return
    open = state.open
    if (!deps.mainPageAway()) return
    if (open) deps.start()
    else deps.pause()
  }
}

/**
 * Just before the main window's page unloads (WindowParkDeps.beforePark): an unload runs no effect cleanup, so the
 * main-side work a page would stop in one is stopped here.
 */
export function prepareMainPageUnload(deps: {
  /** 'window:parking': the page saves its pending Library place now (state/libraryTabs.ts). */
  announce(): void
  closeWebViewer(): void
  /** Settings > Input's home-button capture: no page is left to stop it. */
  stopCapture(): void
  /**
   * The Library's H.L.T.B. sort looks the times up while it is shown and stops them in its effect's cleanup
   * (hooks/useHltbTimesRefresh.ts): stopped here, or the pass would scrape on in the background. The resumed page
   * starts it again when the sort is still shown.
   */
  stopHltbTimes(): void
}): void {
  deps.announce()
  deps.closeWebViewer()
  deps.stopCapture()
  deps.stopHltbTimes()
}
