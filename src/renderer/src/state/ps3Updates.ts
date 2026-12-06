import type { Ps3UpdateProgress } from '@shared/types'
import { create } from 'zustand'
import { api } from '../api/client'
import { t } from '../i18n'
import { showEventToast, type EventToast } from './ui'

/**
 * PS3 game updates as main reports them ('ps3-update:progress', main/emulation/ps3-update-service.ts): the one being
 * checked, downloaded or installed shows as a bottom bar; the automatic pass's finished install or failure shows as a
 * toast (one started from the game menu toasts its result there).
 */
export const usePs3UpdateStore = create<{ current: Ps3UpdateProgress | null }>()(() => ({
  current: null
}))

api.on('ps3-update:progress', (p) => {
  const active = p.phase === 'checking' || p.phase === 'downloading' || p.phase === 'installing'
  usePs3UpdateStore.setState({ current: active ? p : null })
  showEventToast(ps3UpdateToast(p))
})

/** The automatic pass's finished install or failure (one started from the game menu toasts its result there). */
export function ps3UpdateToast(p: Ps3UpdateProgress): EventToast | null {
  if (p.manual) return null
  if (p.phase === 'done' && p.version)
    return {
      text: t('state.ps3Updates.updated', { title: p.title, version: p.version }),
      kind: 'success'
    }
  if (p.phase === 'failed' && p.message) return { text: p.message, kind: 'error' }
  return null
}
