// The bridge between PlayOut's JavaScript backend and the Android shell (android/app, PlayOutBridge.java).
//
// Every native feature is one method name with JSON arguments and a JSON answer:
//   native.call('fs.readdir', path)   -> Promise (runs on a native worker thread)
//   native.callSync('fs.stat', path)  -> the answer at once (blocks the page: only for the *Sync calls of the fs shim)
// A failure is an Error carrying Node's `code` (ENOENT, EEXIST, EACCES...), so the reused main-process code can test
// it as it does on Windows. In a plain browser (`npm run dev:android`) the bridge is the in-memory one of
// native-fake.ts, so the whole Android backend can be developed without a device.
import { createFakeNative } from './native-fake'

export interface NativeApi {
  call<T = unknown>(method: string, ...args: unknown[]): Promise<T>
  callSync<T = unknown>(method: string, ...args: unknown[]): T
  /** Events the shell sends on its own: 'resume', 'pause', 'packages', 'status', 'back', 'key'. */
  on(event: string, listener: (payload: unknown) => void): () => void
  /** True on a device, false in the browser harness. */
  readonly real: boolean
}

interface AndroidInterface {
  invoke(id: number, method: string, argsJson: string): void
  invokeSync(method: string, argsJson: string): string
}

interface NativeAnswer {
  ok: boolean
  value?: unknown
  code?: string
  message?: string
}

export class NativeError extends Error {
  code: string
  errno = -1
  constructor(code: string, message: string) {
    super(message)
    this.name = 'Error'
    this.code = code
  }
}

function unwrap<T>(answer: NativeAnswer): T {
  if (answer.ok) return answer.value as T
  throw new NativeError(
    answer.code || 'EFAIL',
    answer.message || 'The Android shell reported an error'
  )
}

function createRealNative(bridge: AndroidInterface): NativeApi {
  let nextId = 1
  const pending = new Map<number, { resolve(v: unknown): void; reject(e: Error): void }>()
  const listeners = new Map<string, Set<(payload: unknown) => void>>()
  const w = window as unknown as Record<string, unknown>
  // Called by the shell (evaluateJavascript) with the answer of an asynchronous call.
  w['__playoutNativeResult'] = (id: number, answer: NativeAnswer): void => {
    const p = pending.get(id)
    if (!p) return
    pending.delete(id)
    try {
      p.resolve(unwrap(answer))
    } catch (err) {
      p.reject(err as Error)
    }
  }
  w['__playoutNativeEvent'] = (event: string, payload: unknown): void => {
    for (const l of listeners.get(event) ?? []) {
      try {
        l(payload)
      } catch (err) {
        console.error(`native event ${event}`, err)
      }
    }
  }
  return {
    real: true,
    call<T>(method: string, ...args: unknown[]): Promise<T> {
      return new Promise<T>((resolve, reject) => {
        const id = nextId++
        pending.set(id, { resolve: resolve as (v: unknown) => void, reject })
        try {
          bridge.invoke(id, method, JSON.stringify(args))
        } catch (err) {
          pending.delete(id)
          reject(err as Error)
        }
      })
    },
    callSync<T>(method: string, ...args: unknown[]): T {
      return unwrap<T>(JSON.parse(bridge.invokeSync(method, JSON.stringify(args))) as NativeAnswer)
    },
    on(event, listener) {
      let set = listeners.get(event)
      if (!set) listeners.set(event, (set = new Set()))
      set.add(listener)
      return () => set!.delete(listener)
    }
  }
}

const bridge = (window as unknown as { PlayOutNative?: AndroidInterface }).PlayOutNative

export const native: NativeApi = bridge ? createRealNative(bridge) : createFakeNative()

// --- typed answers of the shell ---------------------------------------------------------------------------------

export interface NativeInfo {
  /** versionName of the APK. */
  version: string
  sdkInt: number
  model: string
  manufacturer: string
  /** App-private data (settings, library, media cache). */
  filesDir: string
  cacheDir: string
  /** The shared storage root, usually /storage/emulated/0. */
  externalDir: string
  /** True on Android TV / Google TV. */
  tv: boolean
  locale: string
}

export interface NativeApp {
  packageName: string
  label: string
  /** ApplicationInfo.category is CATEGORY_GAME, or the old FLAG_IS_GAME is set. */
  isGame: boolean
  system: boolean
  versionName: string
  firstInstallTime: number
  lastUpdateTime: number
  /** The launcher activity, 'package/activity'. */
  activity: string
  /** Has a leanback (TV) banner. */
  banner: boolean
}

export interface NativeStat {
  type: 'file' | 'dir'
  size: number
  mtimeMs: number
}

export interface NativeDirEntry {
  name: string
  type: 'file' | 'dir'
}

export interface NativeHttpRequest {
  url: string
  method?: string
  headers?: Record<string, string>
  /** Request body, base64. */
  body?: string
  timeoutMs?: number
  /** 'follow' (default) or 'manual'. */
  redirect?: string
  /** Save the body to this file instead of returning it. */
  saveTo?: string
}

export interface NativeHttpResponse {
  status: number
  statusText: string
  url: string
  headers: Record<string, string>
  /** Response body, base64 ('' with saveTo). */
  body: string
}

export interface NativeIntent {
  /** 'package/activity' (the activity may start with '.'), or just 'package' for its launcher activity. */
  component?: string
  action?: string
  data?: string
  mimeType?: string
  categories?: string[]
  /** Intent flag names: ACTIVITY_CLEAR_TASK, ACTIVITY_CLEAR_TOP, ACTIVITY_NO_HISTORY. */
  flags?: string[]
  extras?: { name: string; type: 'string' | 'boolean' | 'int' | 'stringArray'; value: unknown }[]
  /** Grant the receiver read access to `data` (a content:// address of PlayOut's file provider). */
  grantRead?: boolean
}

export interface NativeStatus {
  battery: { present: boolean; percent: number; charging: boolean } | null
  network: {
    connected: boolean
    kind: 'wifi' | 'ethernet' | 'none'
    ssid?: string
    signal?: number
  }
  bluetooth: { available: boolean; on: boolean }
  volume: { level: number; muted: boolean } | null
  brightness: number | null
  memoryUsedMb: number | null
  memoryTotalMb: number | null
}
