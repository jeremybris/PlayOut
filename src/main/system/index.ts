// System bar data and controls (docs/ARCHITECTURE.md section 4.7). Windows: status polling through one persistent
// PowerShell worker, plus volume, brightness, power mode, power actions and Windows Settings deep links (status.ts).
// Linux: the same service over sysfs and the desktop's command line tools (linux.ts).
import { createLinuxSystemService } from './linux'
import {
  createSystemService as createWindowsSystemService,
  type SystemServiceOptions
} from './status'
import type { SystemService } from './types'

export function createSystemService(options: SystemServiceOptions): SystemService {
  return process.platform === 'linux'
    ? createLinuxSystemService({ log: options.log })
    : createWindowsSystemService(options)
}

export { WORKER_INIT, type SystemServiceOptions } from './status'
export { runPowerShell, runPowerShellJson } from './powershell'
export { readRegistryKey, registryValue } from './registry'
export { createPsWorker, PsError, type PsRunner, type PsWorker } from './ps-worker'
export type { SystemDeps, SystemService } from './types'
