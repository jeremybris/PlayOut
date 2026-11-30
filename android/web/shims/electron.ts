// The `electron` module for the Android build: the few Electron APIs PlayOut's reused main-process code calls, mapped
// onto the Android shell (dialogs become Android's pickers, shell.openExternal an intent, app.getPath the app's
// private and shared storage). Anything else is an inert stand-in, so importing a module never fails.
import { native, type NativeInfo } from '../backend/native'

let cachedInfo: NativeInfo | null = null
export function nativeInfo(): NativeInfo {
  return (cachedInfo ??= native.callSync<NativeInfo>('sys.info'))
}

/** Where PlayOut keeps settings.json, library.json, sessions.json and the media cache. */
export function userDataDir(): string {
  return `${nativeInfo().filesDir}/userdata`
}

export const app = {
  isPackaged: true,
  getName: (): string => 'PlayOut',
  getVersion: (): string => nativeInfo().version,
  getLocale: (): string => nativeInfo().locale || navigator.language,
  getPreferredSystemLanguages: (): string[] => [...navigator.languages],
  getAppPath: (): string => nativeInfo().filesDir,
  getPath(name: string): string {
    const info = nativeInfo()
    switch (name) {
      case 'userData':
      case 'sessionData':
      case 'logs':
        return userDataDir()
      case 'temp':
      case 'cache':
        return info.cacheDir
      case 'documents':
        return `${info.externalDir}/Documents`
      case 'downloads':
        return `${info.externalDir}/Download`
      case 'pictures':
        return `${info.externalDir}/Pictures`
      case 'music':
        return `${info.externalDir}/Music`
      case 'videos':
        return `${info.externalDir}/Movies`
      case 'home':
      case 'desktop':
        return info.externalDir
      default:
        return info.filesDir
    }
  },
  getLoginItemSettings: (): { openAtLogin: boolean } => ({ openAtLogin: false }),
  setLoginItemSettings: (): void => {},
  quit: (): void => void native.call('sys.exit'),
  exit: (): void => void native.call('sys.exit'),
  relaunch: (): void => window.location.reload(),
  on: (): void => {},
  once: (): void => {},
  whenReady: (): Promise<void> => Promise.resolve(),
  requestSingleInstanceLock: (): boolean => true,
  commandLine: { appendSwitch: (): void => {}, hasSwitch: (): boolean => false }
}

interface OpenDialogOptions {
  title?: string
  properties?: string[]
  filters?: { name: string; extensions: string[] }[]
}

export const dialog = {
  /** A folder: Android's folder picker (the tree it returns is mapped to its path). A file: the file picker. */
  async showOpenDialog(
    a: unknown,
    b?: OpenDialogOptions
  ): Promise<{ canceled: boolean; filePaths: string[] }> {
    const options = (b ?? a ?? {}) as OpenDialogOptions
    const folder = options.properties?.includes('openDirectory')
    const extensions = options.filters?.flatMap((f) => f.extensions) ?? []
    const picked = folder
      ? await native.call<string | null>('dialog.pickFolder', options.title ?? '')
      : // A Windows program (.exe) is what "Add a game" asks for: on Android that is an installed app.
        extensions.includes('exe')
        ? await native.call<string | null>('dialog.pickApp', options.title ?? '')
        : await native.call<string | null>('dialog.pickFile', options.title ?? '', extensions)
    return picked ? { canceled: false, filePaths: [picked] } : { canceled: true, filePaths: [] }
  },
  async showMessageBox(): Promise<{ response: number }> {
    return { response: 0 }
  },
  showErrorBox(title: string, content: string): void {
    console.error(title, content)
  }
}

export const shell = {
  async openExternal(url: string): Promise<void> {
    await native.call('sys.openUrl', url)
  },
  /** Folders cannot be shown by another app reliably on Android; files are offered to the apps that open them. */
  async openPath(path: string): Promise<string> {
    try {
      await native.call('sys.openPath', path)
      return ''
    } catch (err) {
      return (err as Error).message
    }
  },
  showItemInFolder(path: string): void {
    void native.call('sys.openPath', path.slice(0, path.lastIndexOf('/')) || path).catch(() => {})
  },
  /** There is no Recycle Bin: the file is deleted. */
  async trashItem(path: string): Promise<void> {
    await native.call('fs.rm', path)
  },
  beep(): void {}
}

export const clipboard = {
  readText: (): string => {
    try {
      return native.callSync<string>('sys.clipboard')
    } catch {
      return ''
    }
  },
  writeText: (): void => {}
}

/** Tokens are kept as they are: the app's private storage is not readable by other apps. */
export const safeStorage = {
  isEncryptionAvailable: (): boolean => false,
  encryptString: (text: string): Uint8Array => new TextEncoder().encode(text),
  decryptString: (data: Uint8Array): string => new TextDecoder().decode(data)
}

export class BrowserWindow {
  static getAllWindows(): BrowserWindow[] {
    return []
  }
  static getFocusedWindow(): BrowserWindow | null {
    return null
  }
  static fromWebContents(): BrowserWindow | null {
    return null
  }
  webContents = { send: (): void => {}, on: (): void => {} }
  isDestroyed(): boolean {
    return true
  }
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const inert: any = new Proxy(function () {}, {
  get: (_t, key) => (key === 'then' ? undefined : inert),
  apply: () => inert,
  construct: () => inert as object
})

export const net = {
  fetch: (...args: Parameters<typeof fetch>) => fetch(...args),
  isOnline: () => navigator.onLine
}
export const protocol = { registerSchemesAsPrivileged: (): void => {}, handle: (): void => {} }
export const screen = inert
export const nativeImage = inert
export const nativeTheme = inert
export const powerMonitor = inert
export const powerSaveBlocker = inert
export const ipcMain = inert
export const ipcRenderer = inert
export const contextBridge = inert
export const globalShortcut = inert
export const session = inert
export const webContents = inert
export const Notification = inert
export const Tray = inert
export const Menu = inert
export const MenuItem = inert
export const WebContentsView = inert
export const BrowserView = inert
export const crashReporter = inert
export const autoUpdater = inert
export const systemPreferences = inert
export const desktopCapturer = inert

export default { app, dialog, shell, clipboard, safeStorage, BrowserWindow, net, protocol }
