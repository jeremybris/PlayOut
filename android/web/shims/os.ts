// Node's `os` for the Android build.
import { native, type NativeInfo } from '../backend/native'

let info: NativeInfo | null = null
const read = (): NativeInfo => (info ??= native.callSync<NativeInfo>('sys.info'))

export const EOL = '\n'
export const platform = (): string => 'android'
export const type = (): string => 'Linux'
export const arch = (): string => 'arm64'
export const release = (): string => String(read().sdkInt)
export const hostname = (): string => read().model || 'android'
export const homedir = (): string => read().filesDir
export const tmpdir = (): string => read().cacheDir
export const totalmem = (): number => 0
export const freemem = (): number => 0
export const cpus = (): unknown[] =>
  new Array(navigator.hardwareConcurrency || 4).fill({ model: '', speed: 0 })
export const networkInterfaces = (): Record<string, never> => ({})
export const userInfo = (): { username: string; homedir: string } => ({
  username: 'android',
  homedir: homedir()
})

export default {
  EOL,
  platform,
  type,
  arch,
  release,
  hostname,
  homedir,
  tmpdir,
  totalmem,
  freemem,
  cpus,
  networkInterfaces,
  userInfo
}
