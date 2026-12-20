// The toasts main events make in the main window, one formatter per event (shared/parked-notices.ts lists the events).
// The live listeners (App.tsx and the state modules) and the replay of the notices kept while the main window was
// parked (main/window-park.ts) use the same formatters, so a replayed notice reads exactly like a live one, in the
// language shown now. A replay shows toasts only: it never touches a store (the page fetched the current state).
import {
  PARKED_NOTICE_REPLAY_LIMIT,
  type ParkedNotice,
  type ParkedNoticeChannel,
  type ParkedNoticePayload
} from '@shared/parked-notices'
import type { PlayOutEvents } from '@shared/types'
import { t } from '../i18n'
import { formatPlaytime } from '../lib/format'
import { displayTitle } from '../lib/library'
import { importEndToast } from './accounts'
import { trimSkippedToast, trimStartedToast } from './convert'
import { ingameNoticeToast } from './ingameNotice'
import { useLibraryStore } from './library'
import { metadataCloudNoticeToast } from './metadataCloud'
import { offlineNoticeToast } from './offlineMode'
import { ps3UpdateToast } from './ps3Updates'
import { recompHeldNoteToast } from './recompImage'
import { steamDlcAppliedToast } from './steamDlc'
import {
  streamingDownloadToast,
  streamingIgdbLoginToast,
  streamingLoginsToast,
  streamingSessionToast,
  streamingUpdatesToast
} from './streaming'
import { showEventToastNow, type EventToast } from './ui'
import { upgradeToast } from './upgrades'

/** A game's title as the library shows it ("game" while it is not known). */
export function titleOf(gameId: string): string {
  const game = useLibraryStore.getState().byId.get(gameId)
  return game ? displayTitle(game) : t('app.unknownGame')
}

export function sessionEndedToast({ gameId, minutes }: PlayOutEvents['session:ended']): EventToast {
  return { text: t('app.sessionEnded', { title: titleOf(gameId), time: formatPlaytime(minutes) }) }
}

/** Background installs (§4.8): the end of a tracked install, good or bad. */
export function installEndToast(progress: PlayOutEvents['install:progress']): EventToast | null {
  if (progress.state === 'done')
    return { text: t('app.installDone', { title: titleOf(progress.gameId) }), kind: 'success' }
  if (progress.state === 'failed')
    return {
      text: progress.message ?? t('app.installFailed', { title: titleOf(progress.gameId) }),
      kind: 'error'
    }
  return null
}

/**
 * A launch that failed while the page was parked (one from the overlay): a toast, not the dialog. It is old news by the
 * time the user is back, and the overlay already said it.
 */
export function launchFailedToast({ gameId, error }: PlayOutEvents['launch:error']): EventToast {
  return {
    text: t('app.launchFailed', { title: titleOf(gameId), message: error.message }),
    kind: 'error',
    durationMs: 8000
  }
}

type Formatter<C extends ParkedNoticeChannel> = (
  payload: ParkedNoticePayload<C>
) => EventToast | null

/** Every notice event's toast (the record's type makes a new channel in PARKED_NOTICE_CHANNELS need one here). */
export const NOTICE_TOASTS: { [C in ParkedNoticeChannel]: Formatter<C> } = {
  'session:ended': sessionEndedToast,
  'install:progress': installEndToast,
  'launch:error': launchFailedToast,
  'overlay:ingame-notice': ingameNoticeToast,
  'streaming:session': streamingSessionToast,
  'streaming:download': streamingDownloadToast,
  'streaming:updates': streamingUpdatesToast,
  'streaming:logins': streamingLoginsToast,
  'streaming:igdb-login': streamingIgdbLoginToast,
  'steam-dlc:applied': steamDlcAppliedToast,
  'metadata-cloud:notice': metadataCloudNoticeToast,
  'trim:started': trimStartedToast,
  'trim:skipped': trimSkippedToast,
  'accounts:changed': (account) => importEndToast(account),
  'upgrades:progress': upgradeToast,
  'ps3-update:progress': ps3UpdateToast,
  'recomp:held-images': recompHeldNoteToast,
  'peerparty:offline-notice': offlineNoticeToast
}

/** The toasts for notices kept while parked: the newest few, oldest first. Unknown or malformed ones are skipped. */
export function parkedNoticeToasts(notices: readonly ParkedNotice[]): EventToast[] {
  const toasts: EventToast[] = []
  for (const notice of notices) {
    const format = NOTICE_TOASTS[notice.channel] as Formatter<ParkedNoticeChannel> | undefined
    if (!format) continue
    try {
      const made = format(notice.payload)
      if (made) toasts.push(made)
    } catch {
      /* a notice from an older or newer main: skipped */
    }
  }
  return toasts.slice(-PARKED_NOTICE_REPLAY_LIMIT)
}

/** Show the notices kept while the page was parked. */
export function replayParkedNotices(notices: readonly ParkedNotice[]): void {
  for (const toast of parkedNoticeToasts(notices)) showEventToastNow(toast)
}
