// Offline Mode (Settings › Library, main/peerparty/offline-release.ts): the state of its own PeerParty (downloaded,
// downloading, failed) for the Settings status line, from 'peerPartyOfflineStatus' and 'peerparty:offline', and the
// toast main sends when Offline Mode is on but a game started normally ('peerparty:offline-notice': anti-cheat, no
// program …). The overlay pages load the same bundle and ignore the notice (the main window shows it).
import type { OfflineModeStatus } from '@shared/peerparty'
import type { PlayOutEvents } from '@shared/types'
import { useEffect } from 'react'
import { create } from 'zustand'
import { api } from '../api/client'
import { createLog } from '../lib/log'
import { showEventToast, type EventToast } from './ui'

const log = createLog('offline-mode')

const overlayPage =
  typeof location !== 'undefined' && new URLSearchParams(location.search).get('overlay') === '1'

interface OfflineModeState {
  /** The latest status, null until first asked. */
  status: OfflineModeStatus | null
  /** Try again was pressed and has not answered yet. */
  retrying: boolean
}

export const useOfflineModeStore = create<OfflineModeState>(() => ({
  status: null,
  retrying: false
}))

export function offlineNoticeToast({
  message
}: PlayOutEvents['peerparty:offline-notice']): EventToast {
  return { text: message, kind: 'info', durationMs: 8000 }
}

let listening = false

function listen(): void {
  if (listening) return
  listening = true
  api.on('peerparty:offline', (status) => useOfflineModeStore.setState({ status }))
}

/** Offline Mode's PeerParty while `active` (the toggle is on): asked of main, then kept current by its events. */
export function useOfflineModeStatus(active: boolean): OfflineModeStatus | null {
  useEffect(() => {
    listen()
    if (!active) return
    let live = true
    api
      .peerPartyOfflineStatus()
      .then((status) => {
        if (live) useOfflineModeStore.setState({ status })
      })
      .catch((err) => log.warn('peerPartyOfflineStatus failed', err))
    return () => {
      live = false
    }
  }, [active])
  return useOfflineModeStore((s) => s.status)
}

/** Settings › Library's Try again: download Offline Mode's PeerParty now. */
export function retryOfflineDownload(): void {
  listen()
  if (useOfflineModeStore.getState().retrying) return
  useOfflineModeStore.setState({ retrying: true })
  api
    .peerPartyOfflineRefresh()
    .then((status) => useOfflineModeStore.setState({ status }))
    .catch((err) => log.warn('peerPartyOfflineRefresh failed', err))
    .finally(() => useOfflineModeStore.setState({ retrying: false }))
}

if (!overlayPage) {
  api.on('peerparty:offline-notice', (notice) => showEventToast(offlineNoticeToast(notice)))
}
