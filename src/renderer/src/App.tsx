import { playableHere } from '@shared/recomp-play'
import type { Game } from '@shared/types'
import { useCallback, useEffect, useRef, useState, type ReactElement } from 'react'
import { api } from './api/client'
import { ConfirmDialog } from './components/ConfirmDialog'
import { CoverMenuHost } from './components/CoverMenu'
import { ScanBars } from './components/ScanBars'
import { Spinner } from './components/Spinner'
import { LaunchErrorDialog } from './components/LaunchErrorDialog'
import { PcSaveConflictDialog } from './components/PcSaveConflictDialog'
import { LaunchChooser } from './components/LaunchChooser'
import { ToastHost } from './components/Toast'
import { ModalClosingContext, currentModalExitFallbackMs } from './hooks/modalClosing'
import { useActionHandlers } from './hooks/useActionHandlers'
import { useLibraryShown } from './hooks/useLibraryShown'
import { t, useT } from './i18n'
import { initInput, setGamepadNeedsFocus } from './input'
import { setInputFrozen } from './input/actions'
import { pauseGamepadWhileOverlayOpen } from './input/overlayPause'

import { gamesByPlatform, recentGames, visibleGames } from './lib/library'
import { LIBRARY_ALL_TAB, LIBRARY_SETTINGS_TAB, libraryTabs, sortLibrary } from './lib/libraryView'
import { currentDownloadingIds, downloadRanks } from './state/downloads'
import { createLog } from './lib/log'
import { isolatedStep } from './lib/startup'
import { AddGamesModal } from './screens/AddGames'
import { GameDetailModal } from './screens/GameDetail'
import { LibraryScreen } from './screens/Library'
import { QuickPanel } from './screens/QuickPanel'
import { RecompBrowser, RecompHeldDialog, RecompImageDialog, RecompPage } from './screens/Recomp'
import { RecompImportDialog } from './screens/Settings/RecompImportDialog'
import { VrBrowser } from './screens/VrMods'
import { FirstStartHosts } from './screens/FirstStart/FirstStartHosts'
import { EmulationMoveDialog } from './screens/Settings/EmulationMoveDialog'
import { SearchOverlay } from './screens/Search'
import { SettingsModal } from './screens/Settings'
import { SteamDlcDialog } from './screens/SteamDlc/SteamDlcDialog'
import { CustomFilterDialog } from './screens/CustomFilter/CustomFilterDialog'
// Subscribes to Trim Games' toasts at start, not only once Settings › Convert is opened.
import './state/convert'
import './state/metadataCloud'
import './state/ingameNotice'
import { useIgdbLoginStore } from './state/igdbLogin'
import { openFocusedCoverMenu } from './state/favorite'
import { useInstallQueueStore } from './state/installQueue'
import { useInstallsStore } from './state/installs'
import { useLibraryStore } from './state/library'
import {
  loadRecompHeldImages,
  loadRecompImageOffers,
  nextRecompHeld,
  nextRecompImageOffer,
  onRecompHeldNote,
  recompHeldNoteToast,
  useRecompHeldStore,
  useRecompImageStore
} from './state/recompImage'
import { activateTab, restoreLibraryTabs } from './state/libraryTabs'
import { useSettingsStore } from './state/settings'
import { useStreamingStore } from './state/streaming'
import { useSystemStore } from './state/system'
import {
  releaseEventToasts,
  showEventToast,
  showForNoticeEvent,
  useUiStore,
  type OpenModal
} from './state/ui'
import { startUpgradeProgress } from './state/upgrades'
import {
  installEndToast,
  replayParkedNotices,
  sessionEndedToast,
  titleOf
} from './state/eventToasts'
import { markShownWhenClosed, resumeParkedPlace } from './state/parkResume'
import { shownThisRun } from './lib/runFlags'

/** Once-a-run offers (lib/runFlags.ts). */
const FIRST_START_KEY = 'first-start-hosts'
const EMULATION_OFFER_KEY = 'emulation-folder-offer'

const log = createLog('app')

/** Source order used to pick the `library` / `detail-install*` screens' greyed game (the stores' tab order). */
const STORE_ORDER: readonly string[] = [
  'steam',
  'epic',
  'gog',
  'ea',
  'battlenet',
  'ubisoft',
  'xbox'
]

/** The first owned, not installed game: Steam first, then by title (the mock's Spider-Man Remastered). */
function firstOwnedUninstalled(games: Game[]): Game | undefined {
  return sortLibrary(
    games.filter((g) => g.owned && !g.installed && !g.hidden),
    'title-asc'
  ).sort((a, b) => STORE_ORDER.indexOf(a.source) - STORE_ORDER.indexOf(b.source))[0]
}

/**
 * `?screen=` values the shell understands (scripts/screenshot.mjs passes them through --screen).
 * 'library-large' also makes the mock API generate a library of several hundred games; 'library-settings'
 * opens the Library on its Settings tab (the Settings menu); 'detail-install' opens the detail panel of an
 * owned, not installed game and 'detail-installing' the same with a tracked install (the mock seeds one).
 */
type StartScreen =
  | 'library'
  | 'library-large'
  | 'library-settings'
  | 'detail'
  | 'detail-coop'
  | 'detail-install'
  | 'detail-installing'
  | 'addgames'
  | 'settings'
  | 'settings-metadata'
  | 'settings-streaming'
  | 'search'
  | 'quickpanel'
  | 'empty'

function startScreen(): StartScreen | null {
  try {
    const value = new URLSearchParams(window.location.search).get('screen')
    if (
      value === 'library' ||
      value === 'library-large' ||
      value === 'library-settings' ||
      value === 'detail' ||
      value === 'detail-coop' ||
      value === 'detail-install' ||
      value === 'detail-installing' ||
      value === 'addgames' ||
      value === 'settings' ||
      value === 'settings-metadata' ||
      value === 'settings-streaming' ||
      value === 'search' ||
      value === 'quickpanel' ||
      value === 'empty'
    ) {
      return value
    }
  } catch (err) {
    log.warn('could not read the screen query parameter', err)
  }
  // No preset: the Library as the user left it (its saved tab).
  return null
}

/**
 * Application shell: loads settings, library and system status, starts the input engine, renders the Library
 * (PlayOut's only full-screen view: it opens on the tab the user was on last, behind a loading screen until its tabs
 * are restored), the modal stack, toasts, and wires main-process events to toasts and dialogs.
 */
export default function App(): ReactElement {
  const loadSettings = useSettingsStore((s) => s.load)
  const refreshLibrary = useLibraryStore((s) => s.refresh)
  const refreshSystem = useSystemStore((s) => s.refresh)
  const refreshInstalls = useInstallsStore((s) => s.refresh)
  const openModal = useUiStore((s) => s.openModal)
  const toast = useUiStore((s) => s.toast)

  // "Delete the original disc image?" (main/recomp/image-offer.ts): one question at a time, over whatever is open.
  const imageOffers = useRecompImageStore((s) => s.offers)
  const imageDismissed = useRecompImageStore((s) => s.dismissed)
  // A disc image moved aside for the recompilation's check, with a verdict (a crash: Restore?), comes first.
  const heldItems = useRecompHeldStore((s) => s.items)
  const heldDismissed = useRecompHeldStore((s) => s.dismissed)
  const askingImage = useUiStore((s) =>
    s.modals.some((m) => m.type === 'recomp-image' || m.type === 'recomp-held')
  )
  useEffect(() => {
    if (askingImage) return
    const item = nextRecompHeld(heldItems, heldDismissed)
    if (item) {
      openModal({ type: 'recomp-held', item })
      return
    }
    const offer = nextRecompImageOffer(imageOffers, imageDismissed)
    if (offer) openModal({ type: 'recomp-image', offer })
  }, [heldItems, heldDismissed, imageOffers, imageDismissed, askingImage, openModal])
  // The check passed: the image went to the Recycle Bin.
  useEffect(() => onRecompHeldNote((note) => showEventToast(recompHeldNoteToast({ note }))), [])

  useEffect(() => {
    // Upgrade toasts from the start, not only once an Upgrade menu was opened: Compress games automatically runs
    // without one.
    startUpgradeProgress()
    const stopInput = initInput()
    // Only while PlayOut is the active window: a game in front (or on the other screen) gets the pads to itself.
    setGamepadNeedsFocus(true)
    // The overlay window drives the pads while it is open over this window (both see the same pads).
    const stopOverlayPause = pauseGamepadWhileOverlayOpen(api)
    // Settings first: the stores and the input engine read them, and the library view depends on them.
    // The tracked installs and the install queue come along so a reloaded renderer restores its progress bars.
    // Each step is isolated (lib/startup): one that fails is logged and the later ones still run.
    const step = <T,>(label: string, run: () => T | Promise<T>): Promise<T | undefined> =>
      isolatedStep(label, run, (failed, err) => log.error(`initial load: ${failed} failed`, err))
    // Asked first, before any state below: main keeps the notice events as notices until this call (it sent this
    // page no events while it was parked, main/window-park.ts), so none is lost while the page's listeners were not
    // there yet. Shown once the library is there (their toasts name games).
    const parkedNotices = api
      .takeParkedNotices()
      .catch((err: unknown) => {
        log.warn('takeParkedNotices failed', err)
        return []
      })
      .then((notices) => {
        // The event toasts held since the page's first line (main.tsx): main kept none (not a return from parking),
        // so they are shown; else they are among the notices, shown below.
        releaseEventToasts(notices.length === 0)
        return notices
      })
    step('settings', loadSettings)
      // The paired hosts' games (Streaming) join the library pools once they arrive.
      .then(() =>
        Promise.all([
          step('library', refreshLibrary),
          step('system status', refreshSystem),
          step('installs', refreshInstalls),
          step('install queue', () => useInstallQueueStore.getState().refresh()),
          step('streaming', () => useStreamingStore.getState().load()),
          // Twitch refusing the IGDB login: the toast (once a run) and Settings' IGDB row.
          step('igdb login', () => useIgdbLoginStore.getState().load())
        ])
      )
      // What happened while the page was parked: the last few notices, as toasts.
      .then(() => parkedNotices)
      .then((notices) => replayParkedNotices(notices))
      // "Delete the original disc image?" questions left from before (asked one at a time below).
      .then(() => step('disc image questions', loadRecompImageOffers))
      // A disc image still kept aside from a check PlayOut did not finish (it closed) is asked about again.
      .then(() => step('held disc images', loadRecompHeldImages))
      // PlayOut's first start on this PC: a PlayOut host on the network is offered for pairing. Once a run (also
      // after a return from parking, or a reload), counted once it is answered or closed: a park that unloaded it
      // open (or before the chain got here) asks again on the return.
      .then(() =>
        shownThisRun(FIRST_START_KEY)
          ? undefined
          : step('first-start hosts', () => api.firstStartHosts())
      )
      .then((hosts) => {
        if (!hosts?.length) return
        markShownWhenClosed(openModal({ type: 'first-start-hosts', hosts }), FIRST_START_KEY)
      })
      // An Emulation folder inside PlayOut's install folder (an older setup): offered once to move it to Documents.
      .then(() =>
        shownThisRun(EMULATION_OFFER_KEY)
          ? undefined
          : step('emulation folder offer', () => api.getEmulationFolderOffer())
      )
      .then((offer) => {
        if (!offer) return
        const id = openModal({
          type: 'emulation-move',
          request: { kind: 'default' },
          offer: true,
          // The ROM folder followed: its games are found again under the new path.
          onDone: () =>
            void api.scanSources(['rom']).catch((err) => log.error('rom rescan failed', err))
        })
        markShownWhenClosed(id, EMULATION_OFFER_KEY)
      })
      .catch((err) => log.error('initial load failed', err))
    return () => {
      stopOverlayPause()
      setGamepadNeedsFocus(false)
      stopInput()
    }
  }, [loadSettings, refreshLibrary, refreshSystem, refreshInstalls, openModal])

  useEffect(() => {
    // The toasts' text is built when each event arrives (t() reads the language shown at that moment), by the same
    // formatters that show the notices kept while the page was parked (state/eventToasts.ts).
    const unsubscribe = [
      api.on('launch:error', ({ gameId, error, launchOptionId }) => {
        log.warn(`launch failed for ${gameId}: ${error.kind} ${error.message}`)
        // Kept as a notice too when it came while the page loaded back from parking: then its toast says it.
        showForNoticeEvent(() =>
          openModal({
            type: 'launch-error',
            gameId,
            error,
            ...(launchOptionId ? { launchOptionId } : {})
          })
        )
      }),
      api.on('session:started', ({ gameId }) => {
        toast(t('app.sessionStarted', { title: titleOf(gameId) }), 'success')
      }),
      api.on('session:ended', (event) => showEventToast(sessionEndedToast(event))),
      // Background installs (§4.8): the end of a tracked install, good or bad, next to the session toasts.
      api.on('install:progress', (progress) => showEventToast(installEndToast(progress)))
    ]
    return () => {
      for (const off of unsubscribe) off()
    }
  }, [openModal, toast])

  // Global buttons on the root layer: View / '/' F1 search, Start / F10 settings, Y / Menu key the focused
  // cover's options. The Library view takes View itself (it focuses its own search field). The Quick Panel is
  // reached from the Library's Power button (right of the X).
  useActionHandlers({
    y: () => openFocusedCoverMenu(),
    start: () => {
      openModal({ type: 'settings' })
    },
    select: () => {
      openModal({ type: 'search' })
    }
  })

  useRestoreLibraryTabs()
  useParkResume()
  useStartScreen()
  const libraryShown = useLibraryShown()

  return (
    <>
      {libraryShown ? <LibraryScreen /> : <StartupScreen />}
      <ModalHost />
      <CoverMenuHost />
      <ScanBars />
      <ToastHost />
    </>
  )
}

/** What shows while the settings and the library load: the page colour and a spinner, never another tab. */
function StartupScreen(): ReactElement {
  const t = useT()
  return (
    <div className="startup-screen">
      <Spinner size="lg" label={t('library.loading')} />
    </div>
  )
}

/**
 * The Library's saved tabs, once settings and the library are loaded: the first run makes them from the platform tabs
 * earlier versions showed; then the tab of the last session is shown again with each tab's saved card.
 */
function useRestoreLibraryTabs(): void {
  const loaded = useLibraryStore((s) => s.loaded)
  const settingsLoaded = useSettingsStore((s) => s.loaded)
  // Settings that failed to load are the defaults: the tabs are made for this session but never written (they would
  // replace the saved ones). A library that failed to load has no games to make the first run's tabs from: that waits
  // for a refresh that works; saved tabs do not need it.
  const libraryFailed = useLibraryStore((s) => !!s.error)
  const settingsFailed = useSettingsStore((s) => s.loadFailed)
  useEffect(() => {
    if (!loaded || !settingsLoaded) return
    const settings = useSettingsStore.getState().settings
    if (libraryFailed && !settings?.ui.libraryTabs?.length) return
    const { games, platforms } = useLibraryStore.getState()
    restoreLibraryTabs(libraryTabs(gamesByPlatform(visibleGames(games, settings), platforms)), {
      save: !settingsFailed
    })
  }, [loaded, settingsLoaded, libraryFailed, settingsFailed])
}

/**
 * After a return from parking (main/window-park.ts): once the Library's tab is restored, the pages that were open
 * open again and the search comes back. Only from then on is the place kept current in main (state/parkResume.ts).
 */
function useParkResume(): void {
  const loaded = useLibraryStore((s) => s.loaded)
  const settingsLoaded = useSettingsStore((s) => s.loaded)
  const applied = useRef(false)
  const stop = useRef<(() => void) | null>(null)
  useEffect(() => () => stop.current?.(), [])
  useEffect(() => {
    if (applied.current || !loaded || !settingsLoaded) return
    applied.current = true
    stop.current = resumeParkedPlace()
  }, [loaded, settingsLoaded])
}

/** Open the modal (or view) named by ?screen= once the data it needs is loaded. */
function useStartScreen(): void {
  const loaded = useLibraryStore((s) => s.loaded)
  const settingsLoaded = useSettingsStore((s) => s.loaded)
  const applied = useRef(false)
  useEffect(() => {
    if (applied.current || !loaded || !settingsLoaded) return
    applied.current = true
    const screen = startScreen()
    if (!screen) return
    const { openModal, rememberLibraryFocus } = useUiStore.getState()
    switch (screen) {
      case 'library': {
        // Opened on the first greyed (owned, not installed) card when there is one, so the capture shows the
        // greyed cards among the installed ones (the playable-first button puts them after the installed ones).
        const { games } = useLibraryStore.getState()
        const greyed = firstOwnedUninstalled(games)
        activateTab(LIBRARY_ALL_TAB)
        if (greyed) rememberLibraryFocus(useUiStore.getState().library.tab, greyed.id)
        break
      }
      case 'library-large': {
        // The mock's generated library (several hundred games), opened on a card half-way down so the
        // grid's windowing (spacers, pinned row, scroll position) is exercised in the capture.
        const { games } = useLibraryStore.getState()
        const settings = useSettingsStore.getState().settings
        activateTab(LIBRARY_ALL_TAB)
        const view = useUiStore.getState().library
        const shown = sortLibrary(
          visibleGames(games, settings),
          view.sort,
          view.sortReversed,
          undefined,
          undefined,
          view.playableFirst,
          undefined,
          undefined,
          undefined,
          undefined,
          // The same Downloads part the Library puts first (a ?queue=1 capture's install).
          view.playableFirst ? downloadRanks(currentDownloadingIds()) : undefined
        )
        const middle = shown[Math.floor(shown.length / 2)]
        if (middle) rememberLibraryFocus(view.tab, middle.id)
        break
      }
      case 'library-settings':
        activateTab(LIBRARY_SETTINGS_TAB)
        break
      case 'detail-coop': {
        // The first installed game with a Co-Op handler (the Co-Op badge and the Play | Co-Op button).
        const { games } = useLibraryStore.getState()
        const first = games.find((g) => g.installed && g.metadata.coop)
        if (first) openModal({ type: 'detail', gameId: first.id })
        else log.warn('?screen=detail-coop: no installed game with a Co-Op handler')
        break
      }
      case 'detail': {
        // The most recently played game this PC can play (else the most recently added one).
        const { games } = useLibraryStore.getState()
        const settings = useSettingsStore.getState().settings
        const first = recentGames(
          visibleGames(games, settings).filter((g) => playableHere(g)),
          1
        )[0]
        if (first) openModal({ type: 'detail', gameId: first.id })
        else log.warn('?screen=detail: the library is empty')
        break
      }
      case 'detail-install':
      case 'detail-installing': {
        // The first owned, not installed game (Steam first, then by title): the mock seeds its install for
        // 'detail-installing' before the renderer asks for the library.
        const first = firstOwnedUninstalled(useLibraryStore.getState().games)
        if (first) openModal({ type: 'detail', gameId: first.id })
        else log.warn(`?screen=${screen}: no owned, uninstalled game in the library`)
        break
      }
      case 'addgames':
        openModal({ type: 'addgames' })
        break
      case 'settings':
        openModal({ type: 'settings' })
        break
      case 'settings-metadata':
        openModal({ type: 'settings', section: 'metadata' })
        break
      case 'settings-streaming':
        openModal({ type: 'settings', section: 'streaming' })
        break
      case 'search':
        openModal({ type: 'search' })
        break
      case 'quickpanel':
        openModal({ type: 'quickpanel' })
        break
      case 'empty':
        break
    }
  }, [loaded, settingsLoaded])
}

interface HostedModal {
  modal: OpenModal
  /** Left the store's stack; stays mounted until its exit animation ends. */
  closing: boolean
}

/**
 * Renders the ui store's modal stack in order; the topmost one owns the action layer. A modal that left
 * the stack is kept mounted as `closing` until its Modal reports the end of its exit animation (or the
 * fallback timer fires), so closing animates instead of vanishing.
 */
function ModalHost(): ReactElement | null {
  const modals = useUiStore((s) => s.modals)
  const closeModal = useUiStore((s) => s.closeModal)
  const [hosted, setHosted] = useState<HostedModal[]>([])
  const [seen, setSeen] = useState(modals)

  // Derive the hosted list from the store during render (React's "previous props" pattern): open modals
  // in stack order, with every one that just left the stack kept in place and marked closing.
  if (seen !== modals) {
    setSeen(modals)
    setHosted((previous) => mergeHosted(previous, modals))
  }

  const remove = useCallback((id: number) => {
    setHosted((previous) => previous.filter((h) => h.modal.id !== id))
  }, [])

  // While any modal is closing, directions and A are frozen (its fading controls are still Norigin
  // focusables; a quick B then A must not activate them). Fallback: a closing modal whose animationend
  // never arrives is removed just after the real exit duration (--dur-modal), so the freeze stays short.
  const closingIds = hosted
    .filter((h) => h.closing)
    .map((h) => h.modal.id)
    .join(',')
  useEffect(() => {
    if (!closingIds) return undefined
    setInputFrozen(true)
    const ids = closingIds.split(',').map(Number)
    const timer = setTimeout(() => {
      setHosted((previous) => previous.filter((h) => !(h.closing && ids.includes(h.modal.id))))
    }, currentModalExitFallbackMs())
    return () => {
      clearTimeout(timer)
      setInputFrozen(false)
    }
  }, [closingIds])

  if (hosted.length === 0) return null
  return (
    <>
      {hosted.map(({ modal, closing }) => (
        <ModalClosingContext.Provider
          key={modal.id}
          value={{ closing, onClosed: () => remove(modal.id) }}
        >
          <ModalView modal={modal} onClose={() => closeModal(modal.id)} />
        </ModalClosingContext.Provider>
      ))}
    </>
  )
}

/** Open modals in stack order; modals that vanished from the stack stay where they were, marked closing. */
function mergeHosted(previous: HostedModal[], modals: OpenModal[]): HostedModal[] {
  const open = new Map(modals.map((m) => [m.id, m]))
  const out: HostedModal[] = []
  const placed = new Set<number>()
  for (const entry of previous) {
    const current = open.get(entry.modal.id)
    out.push(current ? { modal: current, closing: false } : { ...entry, closing: true })
    placed.add(entry.modal.id)
  }
  for (const modal of modals) {
    if (!placed.has(modal.id)) out.push({ modal, closing: false })
  }
  return out
}

function ModalView({ modal, onClose }: { modal: OpenModal; onClose: () => void }): ReactElement {
  switch (modal.type) {
    case 'detail':
      return <GameDetailModal gameId={modal.gameId} onClose={onClose} />
    case 'addgames':
      return <AddGamesModal onClose={onClose} />
    case 'settings':
      return <SettingsModal section={modal.section} onClose={onClose} />
    case 'search':
      return <SearchOverlay onClose={onClose} />
    case 'quickpanel':
      return <QuickPanel focus={modal.focus} onClose={onClose} />
    case 'launch-error':
      // A game the user added with a saves question open: the question itself (PC Saves).
      if (modal.error.kind === 'save-conflict')
        return (
          <PcSaveConflictDialog
            gameId={modal.gameId}
            error={modal.error}
            {...(modal.launchOptionId ? { launchOptionId: modal.launchOptionId } : {})}
            onClose={onClose}
          />
        )
      return <LaunchErrorDialog gameId={modal.gameId} error={modal.error} onClose={onClose} />
    case 'launch-chooser':
      return <LaunchChooser gameId={modal.gameId} onClose={onClose} />
    case 'recomp':
      return (
        <RecompPage
          gameId={modal.gameId}
          focus={modal.focus}
          {...(modal.recompId ? { recompId: modal.recompId } : {})}
          onClose={onClose}
        />
      )
    case 'recomp-image':
      return <RecompImageDialog offer={modal.offer} onClose={onClose} />
    case 'recomp-held':
      return <RecompHeldDialog item={modal.item} onClose={onClose} />
    case 'recomp-browser':
      return <RecompBrowser onClose={onClose} />
    case 'recomp-import':
      return <RecompImportDialog onClose={onClose} />
    case 'vr-browser':
      return <VrBrowser onClose={onClose} />
    case 'first-start-hosts':
      return <FirstStartHosts hosts={modal.hosts} onClose={onClose} />
    case 'emulation-move':
      return (
        <EmulationMoveDialog
          request={modal.request}
          offer={modal.offer}
          onDone={modal.onDone}
          onClose={onClose}
        />
      )
    case 'steam-dlc':
      return <SteamDlcDialog gameId={modal.gameId} mode={modal.mode} onClose={onClose} />
    case 'custom-filter':
      return (
        <CustomFilterDialog
          gameId={modal.gameId}
          filterId={modal.filterId}
          focus={modal.focus}
          onClose={onClose}
        />
      )
    case 'confirm':
      return (
        <ConfirmDialog
          title={modal.title}
          message={modal.message}
          confirmLabel={modal.confirmLabel}
          cancelLabel={modal.cancelLabel}
          danger={modal.danger}
          option={modal.option}
          onConfirm={modal.onConfirm}
          onClose={onClose}
        />
      )
  }
}
