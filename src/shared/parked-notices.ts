// The main window "parked" (main/window-park.ts): while PlayOut is out of sight for a game, or hidden to the tray, its
// page is unloaded to free its memory, so main events reach no main-window listener. The events that the main window
// turns into a toast or a dialog are kept here as notices and shown, as toasts, when the page is back
// (renderer state/eventToasts.ts formats them). State events (progress, library, settings ...) are not kept: the page
// fetches the current state when it loads.
//
// This list is the one place that says which events make a toast in the main window; a test
// (renderer state/eventToasts.test.ts) checks that every main-window listener that toasts is in it or is exempt.
import type { AccountStatus, PlayOutEvents } from './types'

/** The events kept as notices while the main window is parked. */
export const PARKED_NOTICE_CHANNELS = [
  'session:ended',
  'install:progress',
  'launch:error',
  'overlay:ingame-notice',
  'streaming:session',
  'streaming:download',
  'streaming:updates',
  'streaming:logins',
  'streaming:igdb-login',
  'steam-dlc:applied',
  'metadata-cloud:notice',
  'coop:session',
  'trim:started',
  'trim:skipped',
  'accounts:changed',
  'upgrades:progress',
  'ps3-update:progress',
  'recomp:held-images'
] as const satisfies readonly (keyof PlayOutEvents)[]

export type ParkedNoticeChannel = (typeof PARKED_NOTICE_CHANNELS)[number]

/** A notice's payload: the event's, except an account import's end, kept as the one account it is about. */
export type ParkedNoticePayload<C extends ParkedNoticeChannel> = C extends 'accounts:changed'
  ? AccountStatus
  : PlayOutEvents[C]

export type ParkedNotice = {
  [C in ParkedNoticeChannel]: { channel: C; payload: ParkedNoticePayload<C> }
}[ParkedNoticeChannel]

/** The most notices kept while parked (the newest); the page shows only the last few of them. */
export const PARKED_NOTICE_LIMIT = 20

/** The most toasts shown for them when the page is back (the newest). */
export const PARKED_NOTICE_REPLAY_LIMIT = 3

/**
 * The notices an event makes, given the previous payload of the same event (only 'accounts:changed' needs it: an
 * import that just ended with an error). An event the main window would not toast makes none.
 */
export function parkedNoticesOf<C extends ParkedNoticeChannel>(
  channel: C,
  payload: PlayOutEvents[C],
  previous?: PlayOutEvents[C]
): ParkedNotice[] {
  const one = (): ParkedNotice[] => [{ channel, payload } as ParkedNotice]
  switch (channel) {
    case 'install:progress': {
      const p = payload as PlayOutEvents['install:progress']
      return p.state === 'done' || p.state === 'failed' ? one() : []
    }
    case 'streaming:session': {
      const p = payload as PlayOutEvents['streaming:session']
      return p.state === 'error' ? one() : []
    }
    case 'streaming:download': {
      const p = payload as PlayOutEvents['streaming:download']
      return p.state === 'done' || p.state === 'failed' ? one() : []
    }
    case 'coop:session': {
      const p = payload as PlayOutEvents['coop:session']
      return p.state === 'error' && p.message ? one() : []
    }
    case 'upgrades:progress': {
      const p = payload as PlayOutEvents['upgrades:progress']
      return p.state === 'done' || p.state === 'failed' ? one() : []
    }
    case 'ps3-update:progress': {
      const p = payload as PlayOutEvents['ps3-update:progress']
      if (p.manual) return []
      return (p.phase === 'done' && p.version) || (p.phase === 'failed' && p.message) ? one() : []
    }
    case 'recomp:held-images': {
      const p = payload as PlayOutEvents['recomp:held-images']
      return p.note ? one() : []
    }
    case 'accounts:changed': {
      const now = payload as PlayOutEvents['accounts:changed']
      const before = new Map(
        ((previous as PlayOutEvents['accounts:changed'] | undefined) ?? []).map((a) => [
          a.source,
          a
        ])
      )
      return now
        .filter((a) => before.get(a.source)?.importing && !a.importing && a.error)
        .map((a) => ({ channel: 'accounts:changed', payload: a }))
    }
    default:
      return one()
  }
}
