// Keeps the main window's page while something on it must not be lost (main/window-park.ts): an editor with the
// user's changes, a dialog that follows a move, an import or a scan, the home-button capture. Main does not unload a
// held page; it parks it later if the window is still away when the last hold goes.
import { useEffect } from 'react'
import { api } from '../api/client'
import { createLog } from '../lib/log'
import { isOverlayPage } from '../lib/overlayPage'

const log = createLog('park-hold')

let holds = 0
/** Holds outside React (a state module's own work), by name. */
const named = new Set<string>()
let sent = false

function send(): void {
  const hold = holds > 0 || named.size > 0
  if (hold === sent) return
  sent = hold
  // Never in the way of the page: a failure (an API without it) is only logged.
  Promise.resolve()
    .then(() => api.setParkHold(hold))
    .catch((err: unknown) => log.warn('setParkHold failed', err))
}

/** Hold the page while mounted (and `active`). The overlay pages are never parked: nothing is sent there. */
export function useParkHold(active = true): void {
  useEffect(() => {
    if (!active || isOverlayPage()) return undefined
    holds++
    send()
    return () => {
      holds = Math.max(0, holds - 1)
      send()
    }
  }, [active])
}

/** Hold the page (`on`) or let it go, under `key`, from outside a component. Never on the overlay pages. */
export function setParkHoldFor(key: string, on: boolean): void {
  if (isOverlayPage()) return
  if (on) named.add(key)
  else named.delete(key)
  send()
}

/** Tests: how many holds are on now. */
export function parkHoldCount(): number {
  return holds + named.size
}
