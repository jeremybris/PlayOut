// The bridge to the Android shell (android/app/src/main/java/com/playout/app/Bridge.java). The WebView exposes one
// object, `window.PlayOutAndroid`, with one method: invoke(callId, method, argsJson). Java runs the method on a
// background thread and answers with `window.__playoutAndroid.resolve(callId, ok, json)`; it pushes events (system
// status, controller state, the activity coming back to the front) with `window.__playoutAndroid.event(name, json)`.

/** An installed, launchable Android app as the shell lists it. */
export interface AndroidApp {
  packageName: string
  label: string
  /** ApplicationInfo.category is CATEGORY_GAME, or the old FLAG_IS_GAME. */
  isGame: boolean
  /** A system image app (preinstalled). */
  isSystem: boolean
  /** Epoch ms. */
  firstInstallTime: number
  lastUpdateTime: number
  /** Bytes of the APK(s); the app's data is not counted. */
  apkSize: number
  versionName?: string
}

export interface AndroidFileEntry {
  /** Absolute path. */
  path: string
  name: string
  dir: boolean
  size: number
  /** Epoch ms. */
  modified: number
}

export interface AndroidWalkResult {
  entries: AndroidFileEntry[]
  /** The walk stopped at the entry limit: the listing is incomplete. */
  truncated: boolean
}

export interface AndroidAppInfo {
  version: string
  filesDir: string
  /** /storage/emulated/0 */
  externalRoot: string
  defaultRomsRoot: string
  /** Build.VERSION.SDK_INT */
  sdk: number
  model: string
  /** Android TV / Google TV. */
  television: boolean
}

export interface AndroidSystemStatus {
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
}

export interface AndroidIntentExtra {
  type: 'string' | 'int' | 'bool' | 'stringArray'
  key: string
  value: string | number | boolean | string[]
}

/** An explicit activity start (Bridge.launchIntent). */
export interface AndroidIntentSpec {
  packageName: string
  /** Fully qualified activity class; absent: the package's launcher activity. */
  activity?: string
  action?: string
  category?: string
  /** Intent data as a URI string (a content:// document URI, or a bare word some emulators read). */
  data?: string
  /** Intent data as a file served through PlayOut's own FileProvider (read permission is granted to the target). */
  dataFile?: string
  mimeType?: string
  extras: AndroidIntentExtra[]
  flags: Array<'clearTask' | 'clearTop' | 'noHistory'>
}

export interface AndroidHttpRequest {
  url: string
  method?: 'GET' | 'POST'
  headers?: Record<string, string>
  body?: string
  /** Answer with the body as base64 instead of text. */
  binary?: boolean
  timeoutMs?: number
}

export interface AndroidHttpResponse {
  status: number
  headers: Record<string, string>
  text?: string
  base64?: string
}

/** A controller as MainActivity reads it: W3C standard-mapping button bits, sticks -1..1 (up negative), triggers 0..1. */
export interface AndroidPad {
  id: string
  name: string
  buttons: number
  axes: [number, number, number, number]
  triggers: [number, number]
}

/** Every native method: its arguments and what it answers. */
export interface AndroidMethods {
  getAppInfo: { args: void; result: AndroidAppInfo }
  listApps: { args: void; result: AndroidApp[] }
  launchApp: { args: { packageName: string }; result: void }
  launchIntent: { args: AndroidIntentSpec; result: void }
  uninstallApp: { args: { packageName: string }; result: void }
  openAppDetails: { args: { packageName: string }; result: void }
  walk: {
    args: { path: string; maxDepth: number; maxEntries: number }
    result: AndroidWalkResult
  }
  listDir: { args: { path: string }; result: AndroidFileEntry[] }
  stat: { args: { path: string }; result: AndroidFileEntry | null }
  /** A text file anywhere the app can read (playlists, .cue sheets, injected ids), at most maxBytes. */
  readExternalText: { args: { path: string; maxBytes?: number }; result: string | null }
  /** The JSON stores: files in the app's own files dir, by plain name. */
  readTextFile: { args: { name: string }; result: string | null }
  writeTextFile: { args: { name: string; text: string }; result: void }
  httpFetch: { args: AndroidHttpRequest; result: AndroidHttpResponse }
  /** Download `url` into the media cache as `name`; answers the page URL that serves it, or null (not found). */
  downloadToMedia: { args: { url: string; name: string }; result: string | null }
  /** Copy a local image into the media cache (custom art); answers its page URL. */
  importMedia: { args: { path: string; name: string }; result: string }
  deleteMedia: { args: { name: string }; result: void }
  getSystemStatus: { args: void; result: AndroidSystemStatus }
  setVolume: { args: { level: number }; result: void }
  setMuted: { args: { muted: boolean }; result: void }
  setBrightness: { args: { percent: number }; result: void }
  openSettings: { args: { page: string }; result: void }
  pickFolder: { args: void; result: string | null }
  pickFile: { args: { mimeTypes?: string[] }; result: string | null }
  hasAllFilesAccess: { args: void; result: boolean }
  requestAllFilesAccess: { args: void; result: boolean }
  openUrl: { args: { url: string }; result: void }
  showKeyboard: { args: void; result: void }
  moveToBack: { args: void; result: void }
  getMemory: { args: void; result: { usedMb: number; totalMb: number } }
}

/** What the shell pushes on its own. */
export interface AndroidEvents {
  /** System bar data changed (battery, network, volume). */
  status: AndroidSystemStatus
  /** The controllers' state, sent whenever a button or axis changes. */
  pads: { pads: AndroidPad[] }
  /** PlayOut's activity is in front again (a game or emulator was left). */
  resume: { at: number }
  pause: { at: number }
  /** The system Back button / gesture. */
  back: Record<string, never>
  /** An app was installed, removed or updated. */
  packages: { packageName: string; action: 'added' | 'removed' | 'changed' }
}

interface NativeBridge {
  invoke(callId: string, method: string, argsJson: string): void
}

interface Callbacks {
  resolve(callId: string, ok: boolean, json: string): void
  event(name: string, json: string): void
}

declare global {
  interface Window {
    PlayOutAndroid?: NativeBridge
    __playoutAndroid?: Callbacks
  }
}

type Pending = { resolve: (value: unknown) => void; reject: (err: Error) => void }

const pending = new Map<string, Pending>()
const listeners = new Map<string, Set<(payload: unknown) => void>>()
let nextId = 1
let installed = false

function install(): void {
  if (installed || typeof window === 'undefined') return
  installed = true
  window.__playoutAndroid = {
    resolve(callId, ok, json) {
      const entry = pending.get(callId)
      if (!entry) return
      pending.delete(callId)
      if (!ok) {
        entry.reject(new Error(json || 'The Android shell reported an error.'))
        return
      }
      try {
        entry.resolve(json === '' || json === undefined ? undefined : JSON.parse(json))
      } catch (err) {
        entry.reject(err as Error)
      }
    },
    event(name, json) {
      const set = listeners.get(name)
      if (!set?.size) return
      let payload: unknown
      try {
        payload = json ? JSON.parse(json) : {}
      } catch {
        return
      }
      for (const listener of [...set]) {
        try {
          listener(payload)
        } catch (err) {
          console.error('[android] event listener failed', name, err)
        }
      }
    }
  }
}

/** Whether the page runs inside the Android shell (or the browser stand-in, dev-bridge.ts). */
export function hasAndroidBridge(): boolean {
  return typeof window !== 'undefined' && !!window.PlayOutAndroid
}

/** Call a native method. Rejects with the shell's message (already user-presentable) when it fails. */
export function native<M extends keyof AndroidMethods>(
  method: M,
  ...args: AndroidMethods[M]['args'] extends void ? [] : [AndroidMethods[M]['args']]
): Promise<AndroidMethods[M]['result']> {
  install()
  const bridge = window.PlayOutAndroid
  if (!bridge) return Promise.reject(new Error('The Android shell is not available.'))
  const callId = `c${nextId++}`
  return new Promise((resolve, reject) => {
    pending.set(callId, { resolve: resolve as (value: unknown) => void, reject })
    try {
      bridge.invoke(callId, method, JSON.stringify(args[0] ?? {}))
    } catch (err) {
      pending.delete(callId)
      reject(err as Error)
    }
  })
}

/** Listen to an event of the shell; returns the function that stops listening. */
export function onNative<E extends keyof AndroidEvents>(
  event: E,
  listener: (payload: AndroidEvents[E]) => void
): () => void {
  install()
  let set = listeners.get(event)
  if (!set) listeners.set(event, (set = new Set()))
  set.add(listener as (payload: unknown) => void)
  return () => {
    set.delete(listener as (payload: unknown) => void)
  }
}
