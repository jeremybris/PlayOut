// The in-game overlay was turned off for a game after a crash or a fault (main/overlay/ingame/session.ts): the main
// window says so once, with the Borderless tip. The overlay pages (window and in-game) load the same bundle and ignore it.
import type { PlayOutEvents } from '@shared/types'
import { api } from '../api/client'
import { showEventToast, type EventToast } from './ui'

const overlayPage =
  typeof location !== 'undefined' && new URLSearchParams(location.search).get('overlay') === '1'

export function ingameNoticeToast({ message }: PlayOutEvents['overlay:ingame-notice']): EventToast {
  return { text: message, kind: 'error', durationMs: 10000 }
}

if (!overlayPage) {
  api.on('overlay:ingame-notice', (notice) => showEventToast(ingameNoticeToast(notice)))
}
