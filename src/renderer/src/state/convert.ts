import type { ConvertRequest, ConvertStatus } from '@shared/convert'
import type { PlayOutEvents } from '@shared/types'
import { create } from 'zustand'
import { api } from '../api/client'
import { setParkHoldFor } from '../hooks/useParkHold'
import { t } from '../i18n'
import { showEventToast, useUiStore, type EventToast } from './ui'

/** Settings › Convert's run as main reports it ('convert:progress'): the converter's download and each file's state. */
export const useConvertStore = create<{ status: ConvertStatus | null }>()(() => ({ status: null }))

/** Conversions started from a game's Play menu, by path: their outcome is toasted when the run ends. */
const watched = new Map<string, { title: string; to: string }>()

/**
 * Start the conversion of `path` from a game's Play menu and toast its outcome when its run ends. Its outcome is
 * toasted from this page, so the page is kept until the run ends (main/window-park.ts). The hold is set before the
 * start is asked for: main may report the run's end ('convert:progress', not running) before it answers, and a hold set
 * after that release would stay.
 */
export async function startWatchedConversion(
  request: ConvertRequest,
  path: string,
  title: string,
  to: string
): Promise<ConvertStatus> {
  setParkHoldFor('conversion', true)
  let next: ConvertStatus
  try {
    next = await api.startConvert(request)
  } catch (err) {
    // Nothing started; a run already going (one watched before) keeps the hold until it ends.
    if (!useConvertStore.getState().status?.running) setParkHoldFor('conversion', false)
    throw err
  }
  useConvertStore.setState({ status: next })
  if (next.running) {
    watched.set(path.toLowerCase(), { title, to })
    return next
  }
  // Ended already (stopped while its paths were checked): its outcome now, and nothing is held.
  setParkHoldFor('conversion', false)
  const item = next.items.find((i) => i.path.toLowerCase() === path.toLowerCase())
  const outcome = item ? conversionOutcome(item, title, to) : null
  if (outcome)
    useUiStore
      .getState()
      .toast(outcome.text, outcome.kind, outcome.kind === 'error' ? 8000 : undefined)
  return next
}

/** The toast for one watched item that ended: its text and kind, or null while it has not ended. */
export function conversionOutcome(
  item: ConvertStatus['items'][number],
  title: string,
  to: string
): { text: string; kind: 'success' | 'error' | 'info' } | null {
  switch (item.state) {
    case 'done':
      return {
        text: item.detail
          ? t('state.convert.doneDetail', { title, format: to, detail: item.detail })
          : t('state.convert.done', { title, format: to }),
        kind: 'success'
      }
    case 'failed':
      return {
        text: item.detail
          ? t('state.convert.failedDetail', { title, detail: item.detail })
          : t('state.convert.failed', { title }),
        kind: 'error'
      }
    case 'skipped':
      return {
        text: item.detail
          ? t('state.convert.skippedDetail', { title, detail: item.detail })
          : t('state.convert.skipped', { title }),
        kind: 'info'
      }
    case 'stopped':
      return { text: t('state.convert.stopped', { title }), kind: 'info' }
    default:
      return null
  }
}

api.on('convert:progress', (status) => {
  useConvertStore.setState({ status })
  if (status.running) return
  // The run ended: no outcome is waiting for this page any more.
  setParkHoldFor('conversion', false)
  if (!watched.size) return
  for (const item of status.items) {
    const key = item.path.toLowerCase()
    const w = watched.get(key)
    if (!w) continue
    watched.delete(key)
    const outcome = conversionOutcome(item, w.title, w.to)
    if (outcome)
      useUiStore
        .getState()
        .toast(outcome.text, outcome.kind, outcome.kind === 'error' ? 8000 : undefined)
  }
})

export async function refreshConvertStatus(): Promise<void> {
  const status = await api.getConvertStatus()
  useConvertStore.setState({ status })
}

/**
 * The toast when Trim Games (Settings › Library) starts converting games: new ones, or (`fromLibrary`) the games
 * already in the library, looked at when it was switched on.
 */
export function trimStartedText(count: number, titles: string[], fromLibrary = false): string {
  if (count === 1 && titles[0]) return t('state.convert.trimmingOne', { title: titles[0] })
  return fromLibrary
    ? t('state.convert.trimmingLibrary', { count })
    : t('state.convert.trimmingNew', { count })
}

/** The toast when Trim Games leaves a game (or, with `count`, several for one reason) as it is. */
export function trimSkippedText(title: string, reason: string, count?: number): string {
  return count && count > 1
    ? t('state.convert.trimSkippedMany', { count, reason })
    : t('state.convert.trimSkipped', { title, reason })
}

// Trim Games converts ROM games in the background (main/convert/auto-trim.ts): its runs and skips are toasted.
export function trimStartedToast({
  count,
  titles,
  fromLibrary
}: PlayOutEvents['trim:started']): EventToast {
  return { text: trimStartedText(count, titles, fromLibrary) }
}
export function trimSkippedToast({
  title,
  reason,
  count
}: PlayOutEvents['trim:skipped']): EventToast {
  return { text: trimSkippedText(title, reason, count), kind: 'error', durationMs: 8000 }
}
api.on('trim:started', (event) => showEventToast(trimStartedToast(event)))
api.on('trim:skipped', (event) => showEventToast(trimSkippedToast(event)))
