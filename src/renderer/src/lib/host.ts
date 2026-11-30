// Which PlayOut build the renderer runs in, known synchronously (the first render already hides what the system
// cannot do). Android: android/web/install.ts sets `window.__PLAYOUT_ANDROID__` before the renderer loads. Linux: Electron's user agent. Anything else,
// including the browser mock used for UI work and screenshots, is Windows.
import { hostCaps, type HostCaps, type HostPlatform } from '@shared/host-platform'

function detect(): HostPlatform {
  if (typeof window === 'undefined') return 'windows'
  if ((window as unknown as { __PLAYOUT_ANDROID__?: boolean }).__PLAYOUT_ANDROID__) return 'android'
  const ua = typeof navigator === 'undefined' ? '' : navigator.userAgent
  // The Electron shell only: the browser mock (`npm run dev:web`) looks the same on every system.
  if (/Electron\//.test(ua) && /Linux/.test(ua) && !/Android/.test(ua)) return 'linux'
  return 'windows'
}

export const hostPlatform: HostPlatform = detect()
export const host: HostCaps = hostCaps(hostPlatform)
export const isAndroid = hostPlatform === 'android'
export const isLinux = hostPlatform === 'linux'
