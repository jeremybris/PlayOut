import type { PlayOutApi } from '@shared/api'
import { createAndroidApi } from './android'
import { hasAndroidBridge } from './android/bridge'
import { createMockApi } from './mock'

/** True in the Android build: the page runs in the Android shell's WebView (src/renderer/src/api/android). */
export const isAndroidShell = hasAndroidBridge()

function shouldUseMock(): boolean {
  if (isAndroidShell) return false
  if (typeof window === 'undefined' || !window.playout) return true
  try {
    return new URLSearchParams(window.location.search).get('mock') === '1'
  } catch {
    return false
  }
}

/** True when the in-memory mock backs the UI (browser dev, --mock, screenshots). */
export const isMock = shouldUseMock()

/** The one API instance the whole renderer uses. */
export const api: PlayOutApi = isAndroidShell
  ? createAndroidApi()
  : isMock
    ? createMockApi()
    : window.playout!
