// The main window's place while its page is parked (main/window-park.ts): the open pages and the Library's search are
// pushed to main (kept in its memory only) as they change, and opened again when the page loads back. The Library's
// tab, card and scroll are saved in settings.ui already (state/libraryTabs.ts).
import type { ParkResumeModal, ParkResumeState } from '@shared/types'
import { api } from '../api/client'
import { createLog } from '../lib/log'
import { markShownThisRun } from '../lib/runFlags'
import { isOverlayPage } from '../lib/overlayPage'
import { useUiStore, type OpenModal } from './ui'

const log = createLog('park-resume')

/** How often at most the place is sent to main. */
export const RESUME_PUSH_MS = 300

/** The open pages that can be opened again from their ids (dialogs and questions are not: they are of their moment). */
export function resumeModalsOf(modals: readonly OpenModal[]): ParkResumeModal[] {
  const out: ParkResumeModal[] = []
  for (const m of modals) {
    switch (m.type) {
      case 'detail':
        out.push({ type: 'detail', gameId: m.gameId })
        break
      case 'settings':
        out.push(m.section ? { type: 'settings', section: m.section } : { type: 'settings' })
        break
      case 'recomp':
        out.push(
          m.recompId
            ? { type: 'recomp', gameId: m.gameId, recompId: m.recompId }
            : { type: 'recomp', gameId: m.gameId }
        )
        break
      case 'recomp-browser':
      case 'vr-browser':
      case 'quickpanel':
        out.push({ type: m.type })
        break
      default:
        break
    }
  }
  return out
}

/** The place as main keeps it. */
export function resumeStateOf(state: {
  modals: readonly OpenModal[]
  library: { query: string }
}): ParkResumeState {
  return { modals: resumeModalsOf(state.modals), search: state.library.query }
}

let started = false

/**
 * Send the place to main now and whenever it changes (at most every RESUME_PUSH_MS). The main window only; once.
 * Started only once the saved place was taken (resumeParkedPlace): an earlier send would replace it.
 */
export function startParkResumeSync(): () => void {
  if (started || isOverlayPage()) return () => {}
  started = true
  let sent = ''
  let timer: ReturnType<typeof setTimeout> | null = null
  const push = (): void => {
    timer = null
    const next = resumeStateOf(useUiStore.getState())
    const key = JSON.stringify(next)
    if (key === sent) return
    sent = key
    Promise.resolve()
      .then(() => api.setParkResumeState(next))
      .catch((err: unknown) => log.warn('setParkResumeState failed', err))
  }
  // The place as it is now (opened again from main's copy, or changed before the sync started) is main's from here.
  timer = setTimeout(push, RESUME_PUSH_MS)
  const off = useUiStore.subscribe((s, before) => {
    if (s.modals === before.modals && s.library.query === before.library.query) return
    if (!timer) timer = setTimeout(push, RESUME_PUSH_MS)
  })
  return () => {
    off()
    if (timer) clearTimeout(timer)
    started = false
  }
}

/** Open the pages of a return from parking again, over the restored Library tab, and put its search back. */
export function applyParkResumeState(state: ParkResumeState | null): void {
  if (!state) return
  const ui = useUiStore.getState()
  if (state.search) ui.setLibraryFilters({ query: state.search })
  for (const modal of state.modals) ui.openModal(modal)
}

/**
 * After a return from parking: take the saved place from main, open it again, and only then start keeping it current
 * in main (a page opened while the place was still being loaded must not replace it). Returns the stop.
 */
export function resumeParkedPlace(): () => void {
  let stopped = false
  let stopSync: (() => void) | null = null
  Promise.resolve()
    .then(() => api.takeParkResumeState())
    .then((state) => {
      if (!stopped) applyParkResumeState(state)
    })
    .catch((err: unknown) => log.warn('takeParkResumeState failed', err))
    .finally(() => {
      if (!stopped) stopSync = startParkResumeSync()
    })
  return () => {
    stopped = true
    stopSync?.()
  }
}

/**
 * A once-a-run question (the first-start host offer, the Emulation folder offer) counts as asked only once the user
 * answered or closed it: `key` is marked for the run (lib/runFlags.ts) when the modal `id` leaves the stack. A park
 * that unloads the page with it still open marks nothing, so the return asks again.
 */
export function markShownWhenClosed(id: number, key: string): void {
  const off = useUiStore.subscribe((s) => {
    if (s.modals.some((m) => m.id === id)) return
    off()
    markShownThisRun(key)
  })
}
