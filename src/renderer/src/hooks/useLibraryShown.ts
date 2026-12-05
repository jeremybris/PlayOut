import { useEffect, useState } from 'react'
import { createLog } from '../lib/log'
import { useLibraryStore } from '../state/library'
import { useSettingsStore } from '../state/settings'
import { useUiStore } from '../state/ui'

const log = createLog('app')

/** How long the start-up spinner may show before the Library shows anyway (a load that never ends). */
export const STARTUP_TIMEOUT_MS = 10_000

/**
 * The Library can show: its tabs are restored on the last session's tab (ui.libraryReady). A library that failed to
 * load with no saved tabs never restores them (there are no games to make the first run's tabs from): the Library
 * shows anyway once both loads ended, as before, rather than a loading screen that never ends. A load that never ends
 * (a hung settings or library call) shows it after STARTUP_TIMEOUT_MS, so the Power button and the tabs are reachable;
 * the saved tab is then restored whenever the load does end.
 */
export function useLibraryShown(): boolean {
  const ready = useUiStore((s) => s.libraryReady)
  const stuck = useLibraryStore((s) => s.loaded && !!s.error)
  const settingsLoaded = useSettingsStore((s) => s.loaded)
  const [timedOut, setTimedOut] = useState(false)
  const shown = ready || (stuck && settingsLoaded)
  useEffect(() => {
    if (shown) return undefined
    const timer = setTimeout(() => {
      log.warn('the library or the settings took too long to load: showing the Library anyway')
      setTimedOut(true)
    }, STARTUP_TIMEOUT_MS)
    return () => clearTimeout(timer)
  }, [shown])
  return shown || timedOut
}
