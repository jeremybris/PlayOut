// The system service for Android (main/system/types.ts SystemService): battery, network, volume and brightness for
// the status bar and the quick panel, read from and set through the shell.
import type { PerfSample, SystemStatus, WindowsSettingsPage } from '../../../src/shared/types'
import type { Logger } from '../../../src/main/logger'
import type { SystemService } from '../../../src/main/system/types'
import { native, type NativeStatus } from './native'

const POLL_MS = 15_000

export function createAndroidSystem(deps: { log: Logger }): SystemService {
  let timer: number | undefined
  let listener: ((status: SystemStatus) => void) | null = null

  async function status(): Promise<SystemStatus> {
    const s = await native.call<NativeStatus>('sys.status')
    return {
      battery: s.battery,
      network: s.network,
      bluetooth: s.bluetooth,
      volume: s.volume,
      brightness: s.brightness,
      // Android has no user-facing power plans.
      powerMode: null,
      updatedAt: new Date().toISOString()
    }
  }

  const push = (): void => {
    if (!listener) return
    status().then(listener, (err) => deps.log.warn('system status failed', err))
  }

  // The shell reports battery, network and volume changes as they happen; the poll is the fallback.
  native.on('status', push)
  native.on('resume', push)

  return {
    status,
    start(onStatus, intervalMs = POLL_MS) {
      listener = onStatus
      window.clearInterval(timer)
      timer = window.setInterval(push, intervalMs)
      push()
    },
    stop() {
      window.clearInterval(timer)
      listener = null
    },
    async setVolume(level) {
      await native.call('sys.setVolume', level)
      push()
    },
    async setMuted(muted) {
      await native.call('sys.setMuted', muted)
      push()
    },
    async setBrightness(percent) {
      await native.call('sys.setBrightness', percent)
      push()
    },
    async setPowerMode() {
      throw new Error('Android has no power modes to switch between.')
    },
    // Sleep, restart and shut down belong to Android's own power menu.
    async powerAction() {
      await native.call('sys.openSettings', 'power')
    },
    async openWindowsSettings(page: WindowsSettingsPage) {
      await native.call('sys.openSettings', page)
    },
    async perf(): Promise<PerfSample> {
      const s = await native.call<NativeStatus>('sys.status')
      return {
        cpuPercent: null,
        memoryUsedMb: s.memoryUsedMb,
        memoryTotalMb: s.memoryTotalMb,
        gpuPercent: null,
        updatedAt: new Date().toISOString()
      }
    }
  }
}
