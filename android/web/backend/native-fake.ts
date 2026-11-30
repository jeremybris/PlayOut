// An in-memory stand-in for the Android shell, used when the page runs in a plain browser (`npm run dev:android`):
// a small file system with a ROM folder, a few installed "apps" and emulators, and network requests through the
// browser's own fetch (which fails for hosts without CORS; the UI then shows what it shows offline).
import type {
  NativeApi,
  NativeApp,
  NativeDirEntry,
  NativeHttpRequest,
  NativeHttpResponse,
  NativeInfo,
  NativeIntent,
  NativeStat,
  NativeStatus
} from './native'

interface Node {
  type: 'file' | 'dir'
  data: string // base64 for files
  mtimeMs: number
}

const EXTERNAL = '/storage/emulated/0'
const FILES = '/data/user/0/com.playout.app/files'
const STORE_KEY = 'playout.android.fakefs'

function fail(code: string, message: string): never {
  const err = new Error(`${code}: ${message}`) as Error & { code: string }
  err.code = code
  throw err
}

const b64 = (text: string): string => btoa(unescape(encodeURIComponent(text)))
const unb64 = (data: string): string => decodeURIComponent(escape(atob(data)))

const APPS: NativeApp[] = [
  ['com.supercell.brawlstars', 'Brawl Stars', true],
  ['com.mojang.minecraftpe', 'Minecraft', true],
  ['com.innersloth.spacemafia', 'Among Us', true],
  ['com.chucklefish.stardewvalley', 'Stardew Valley', true],
  ['com.retroarch.aarch64', 'RetroArch', false],
  ['org.dolphinemu.dolphinemu', 'Dolphin Emulator', false],
  ['com.github.stenzek.duckstation', 'DuckStation', false],
  ['org.ppsspp.ppsspp', 'PPSSPP', false],
  ['com.android.chrome', 'Chrome', false]
].map(([packageName, label, isGame], i) => ({
  packageName: packageName as string,
  label: label as string,
  isGame: isGame as boolean,
  system: packageName === 'com.android.chrome',
  versionName: '1.0',
  firstInstallTime: Date.UTC(2026, 0, 1 + i),
  lastUpdateTime: Date.UTC(2026, 5, 1 + i),
  activity: `${packageName}/.MainActivity`,
  banner: false
}))

const ROMS: Record<string, string[]> = {
  snes: ['Super Mario World (USA).sfc', 'The Legend of Zelda - A Link to the Past (USA).sfc'],
  psx: ['Final Fantasy VII (USA) (Disc 1).chd', 'Crash Bandicoot (USA).chd'],
  gba: ['Metroid Fusion (USA).gba', 'Advance Wars (USA).gba'],
  n64: ['Super Mario 64 (USA).z64'],
  psp: ['Lumines (USA).iso']
}

export function createFakeNative(): NativeApi {
  const nodes = new Map<string, Node>()
  const listeners = new Map<string, Set<(payload: unknown) => void>>()
  let volume = { level: 60, muted: false }
  let brightness = 80

  const norm = (p: string): string => {
    const out: string[] = []
    for (const part of String(p).split('/')) {
      if (!part || part === '.') continue
      if (part === '..') out.pop()
      else out.push(part)
    }
    return '/' + out.join('/')
  }
  const parentOf = (p: string): string => norm(p + '/..')
  const mkdirp = (p: string): void => {
    const path = norm(p)
    if (path !== '/') mkdirp(parentOf(path))
    if (!nodes.has(path)) nodes.set(path, { type: 'dir', data: '', mtimeMs: Date.now() })
  }
  const put = (p: string, data: string): void => {
    mkdirp(parentOf(p))
    nodes.set(norm(p), { type: 'file', data, mtimeMs: Date.now() })
  }
  const get = (p: string): Node =>
    nodes.get(norm(p)) ?? fail('ENOENT', `no such file or directory, '${p}'`)

  // Seed, then lay the saved app data over it (settings and the library survive a reload).
  mkdirp(FILES)
  mkdirp(`${EXTERNAL}/Documents`)
  for (const [system, files] of Object.entries(ROMS))
    for (const f of files) put(`${EXTERNAL}/ROMs/${system}/${f}`, b64('rom'))
  try {
    const saved = JSON.parse(localStorage.getItem(STORE_KEY) || '{}') as Record<string, string>
    for (const [p, data] of Object.entries(saved)) put(p, data)
  } catch {
    /* a broken save starts empty */
  }
  let saveTimer: number | undefined
  const persist = (): void => {
    window.clearTimeout(saveTimer)
    saveTimer = window.setTimeout(() => {
      const out: Record<string, string> = {}
      for (const [p, n] of nodes)
        if (n.type === 'file' && p.startsWith(FILES) && n.data.length < 400_000) out[p] = n.data
      try {
        localStorage.setItem(STORE_KEY, JSON.stringify(out))
      } catch {
        /* over quota: the harness just forgets */
      }
    }, 300)
  }

  const info: NativeInfo = {
    version: '0.0.0-browser',
    sdkInt: 35,
    model: 'Browser',
    manufacturer: 'PlayOut',
    filesDir: FILES,
    cacheDir: '/data/user/0/com.playout.app/cache',
    externalDir: EXTERNAL,
    tv: false,
    locale: navigator.language
  }

  const status = (): NativeStatus => ({
    battery: { present: true, percent: 76, charging: false },
    network: { connected: navigator.onLine, kind: 'wifi', ssid: 'Browser', signal: 80 },
    bluetooth: { available: true, on: true },
    volume,
    brightness,
    memoryUsedMb: 3200,
    memoryTotalMb: 8000
  })

  async function http(req: NativeHttpRequest): Promise<NativeHttpResponse> {
    const res = await fetch(req.url, {
      method: req.method ?? 'GET',
      headers: req.headers,
      body: req.body ? Uint8Array.from(atob(req.body), (c) => c.charCodeAt(0)) : undefined,
      redirect: req.redirect === 'manual' ? 'manual' : 'follow'
    })
    const bytes = new Uint8Array(await res.arrayBuffer())
    let bin = ''
    for (let i = 0; i < bytes.length; i += 0x8000)
      bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000))
    const headers: Record<string, string> = {}
    res.headers.forEach((v, k) => (headers[k] = v))
    const body = btoa(bin)
    if (req.saveTo) put(req.saveTo, body)
    return {
      status: res.status,
      statusText: res.statusText,
      url: res.url,
      headers,
      body: req.saveTo ? '' : body
    }
  }

  const methods: Record<string, (...a: never[]) => unknown> = {
    'sys.info': () => info,
    'sys.status': status,
    'sys.setVolume': (level: number) => void (volume = { ...volume, level }),
    'sys.setMuted': (muted: boolean) => void (volume = { ...volume, muted }),
    'sys.setBrightness': (percent: number) => void (brightness = percent),
    'sys.openSettings': (page: string) => console.info('[fake] open settings', page),
    'sys.openUrl': (url: string) => void window.open(url, '_blank', 'noopener'),
    'sys.hasStorageAccess': () => true,
    'sys.requestStorageAccess': () => true,
    'sys.setFullscreen': () => undefined,
    'sys.showKeyboard': () => undefined,
    'sys.exit': () => console.info('[fake] exit'),
    'sys.minimize': () => console.info('[fake] minimize'),
    'sys.volumes': () => [
      {
        path: EXTERNAL,
        label: 'Internal storage',
        totalBytes: 128e9,
        freeBytes: 51e9,
        removable: false
      }
    ],
    'sys.clipboard': () => '',
    'sys.log': () => undefined,
    'apps.list': () => APPS,
    'apps.art': () => ({}),
    'dialog.pickApp': () => 'android-app://com.android.chrome',
    'sys.openPath': (path: string) => console.info('[fake] open', path),
    'apps.launch': (pkg: string) => console.info('[fake] launch app', pkg),
    'apps.details': (pkg: string) => console.info('[fake] app details', pkg),
    'apps.uninstall': (pkg: string) => console.info('[fake] uninstall', pkg),
    'apps.size': () => 0,
    'intent.start': (intent: NativeIntent) => console.info('[fake] start intent', intent),
    'intent.resolve': (components: string[]) =>
      components.find((c) => APPS.some((a) => a.packageName === c.split('/')[0])) ?? null,
    'dialog.pickFolder': () => `${EXTERNAL}/ROMs`,
    'dialog.pickFile': () => null,
    'http.fetch': http,
    'fs.stat': (p: string): NativeStat => {
      const n = get(p)
      return { type: n.type, size: n.type === 'file' ? atob(n.data).length : 0, mtimeMs: n.mtimeMs }
    },
    'fs.readdir': (p: string): NativeDirEntry[] => {
      const dir = norm(p)
      if (get(dir).type !== 'dir') fail('ENOTDIR', `not a directory, '${p}'`)
      const prefix = dir === '/' ? '/' : dir + '/'
      const out: NativeDirEntry[] = []
      for (const [path, n] of nodes) {
        if (path === dir || !path.startsWith(prefix)) continue
        const rest = path.slice(prefix.length)
        if (rest && !rest.includes('/')) out.push({ name: rest, type: n.type })
      }
      return out
    },
    'fs.readFile': (p: string, encoding: string, offset?: number, length?: number): string => {
      const n = get(p)
      if (n.type !== 'file') fail('EISDIR', `illegal operation on a directory, '${p}'`)
      if (offset != null || length != null) {
        const bin = atob(n.data).slice(offset ?? 0, (offset ?? 0) + (length ?? Infinity))
        return btoa(bin)
      }
      return encoding === 'utf8' ? unb64(n.data) : n.data
    },
    'fs.writeFile': (p: string, data: string, encoding: string, append?: boolean) => {
      const next = encoding === 'utf8' ? b64(data) : data
      const old = append ? nodes.get(norm(p)) : undefined
      put(p, old ? btoa(atob(old.data) + atob(next)) : next)
      persist()
    },
    'fs.mkdir': (p: string) => mkdirp(p),
    'fs.rm': (p: string) => {
      const path = norm(p)
      for (const key of [...nodes.keys()])
        if (key === path || key.startsWith(path + '/')) nodes.delete(key)
      persist()
    },
    'fs.rename': (from: string, to: string) => {
      const a = norm(from)
      const b = norm(to)
      get(a)
      mkdirp(parentOf(b))
      for (const [key, n] of [...nodes]) {
        if (key !== a && !key.startsWith(a + '/')) continue
        nodes.delete(key)
        nodes.set(b + key.slice(a.length), n)
      }
      persist()
    },
    'fs.copyFile': (from: string, to: string) => {
      put(to, get(from).data)
      persist()
    },
    'fs.utimes': (p: string, mtimeMs: number) => void (get(p).mtimeMs = mtimeMs),
    'fs.documentUri': (p: string) => `content://fake/document/${encodeURIComponent(p)}`,
    'fs.providerUri': (p: string) => `content://com.playout.app.files/root${p}`
  }

  const run = (method: string, args: unknown[]): unknown => {
    const fn = methods[method] as ((...a: unknown[]) => unknown) | undefined
    if (!fn) fail('ENOSYS', `the browser harness has no ${method}`)
    return fn(...args)
  }

  return {
    real: false,
    async call<T>(method: string, ...args: unknown[]): Promise<T> {
      return (await run(method, args)) as T
    },
    callSync<T>(method: string, ...args: unknown[]): T {
      return run(method, args) as T
    },
    on(event, listener) {
      let set = listeners.get(event)
      if (!set) listeners.set(event, (set = new Set()))
      set.add(listener)
      return () => set!.delete(listener)
    }
  }
}
