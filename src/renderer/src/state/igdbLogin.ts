// Twitch refused the saved IGDB credentials (main/scrapers/igdb-login.ts): Settings › Metadata's IGDB row shows it
// until working ones are saved, and the main window says it once per run (a toast), wherever the user is. Loaded at
// start (App, after the settings, so the toast is in the user's language) and kept current by 'igdb:login'. The
// overlay pages load the same bundle and skip the event.
import type { IgdbLoginStatus } from '@shared/types'
import { create } from 'zustand'
import { api } from '../api/client'
import { t } from '../i18n'
import { createLog } from '../lib/log'
import { markShownThisRun, resetRunFlags, shownThisRun } from '../lib/runFlags'
import { useUiStore } from './ui'

const log = createLog('igdb-login')

export interface IgdbLoginState {
  /** Whether Twitch refused the saved credentials; false until the status arrives. */
  rejected: boolean
  load: () => Promise<void>
}

/** This run's toast was shown already (said once per run, not at every refusal, also after the page loaded again). */
const NOTICE_KEY = 'igdb-rejected'

/** Take a status: store it and, the first time in this run it says "rejected", show the toast. */
export function applyIgdbLoginStatus(status: IgdbLoginStatus): void {
  useIgdbLoginStore.setState({ rejected: status.rejected })
  if (!status.rejected || shownThisRun(NOTICE_KEY)) return
  markShownThisRun(NOTICE_KEY)
  useUiStore.getState().toast(t('settingsMetadata.igdb.rejectedNotice'), 'error', 12000)
}

/** Tests: forget that the toast was shown. */
export function resetIgdbLoginNotice(): void {
  resetRunFlags()
}

export const useIgdbLoginStore = create<IgdbLoginState>()(() => ({
  rejected: false,
  async load() {
    try {
      applyIgdbLoginStatus(await api.getIgdbLoginStatus())
    } catch (err) {
      log.error('getIgdbLoginStatus failed', err)
    }
  }
}))

const overlayPage =
  typeof location !== 'undefined' && new URLSearchParams(location.search).get('overlay') === '1'

if (!overlayPage) api.on('igdb:login', applyIgdbLoginStatus)
