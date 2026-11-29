// A stand-in for the Android shell in a plain browser: `npm run dev:android-web`, then open the page with
// `?android=1`. It installs a fake `window.PlayOutAndroid` (a handful of apps, a small ROM folder, files kept in
// localStorage) so the Android API and the screens can be worked on and screenshot without a device. Imported first
// by main.tsx: the bridge must exist before anything asks which system PlayOut runs on. Does nothing anywhere else.
import type { AndroidApp, AndroidFileEntry, AndroidIntentSpec, AndroidSystemStatus } from './bridge'

const STORE_PREFIX = 'playout.android.dev.'
const EXTERNAL = '/storage/emulated/0'

const APP_ROWS: Array<[packageName: string, label: string, isGame: boolean]> = [
  ['com.supercell.brawlstars', 'Brawl Stars', true],
  ['com.innersloth.spacemafia', 'Among Us', true],
  ['com.mojang.minecraftpe', 'Minecraft', true],
  ['com.chucklefish.stardewvalley', 'Stardew Valley', true],
  ['com.playdigious.deadcells.mobile', 'Dead Cells', true],
  ['com.retroarch.aarch64', 'RetroArch', false],
  ['org.ppsspp.ppsspp', 'PPSSPP', false],
  ['com.github.stenzek.duckstation', 'DuckStation', false],
  ['com.valvesoftware.steamlink', 'Steam Link', false],
  ['com.android.chrome', 'Chrome', false]
]

const APPS: AndroidApp[] = APP_ROWS.map(([packageName, label, isGame], i) => ({
  packageName,
  label,
  isGame,
  isSystem: packageName === 'com.android.chrome',
  firstInstallTime: Date.UTC(2026, 8, 1 + i),
  lastUpdateTime: Date.UTC(2026, 10, 1 + i),
  apkSize: (40 + i * 37) * 1024 * 1024
}))

const FILES: Array<[path: string, size: number, text?: string]> = [
  ['ROMs/snes/Super Mario World (USA).sfc', 524_288],
  ['ROMs/snes/Chrono Trigger (USA).sfc', 4_194_304],
  ['ROMs/snes/Legend of Zelda, The - A Link to the Past (USA).sfc', 1_048_576],
  ['ROMs/gba/Metroid Fusion (USA).gba', 8_388_608],
  ['ROMs/gba/Advance Wars (USA).gba', 4_194_304],
  ['ROMs/psx/Final Fantasy VII (USA) (Disc 1).chd', 450_000_000],
  ['ROMs/psx/Final Fantasy VII (USA) (Disc 2).chd', 440_000_000],
  [
    'ROMs/psx/Final Fantasy VII (USA).m3u',
    70,
    'Final Fantasy VII (USA) (Disc 1).chd\nFinal Fantasy VII (USA) (Disc 2).chd\n'
  ],
  ['ROMs/psp/Lumines (USA).iso', 300_000_000],
  ['ROMs/n64/Super Mario 64 (USA).z64', 8_388_608],
  ['ROMs/switch/Some Game.nsp', 3_000_000_000],
  ['ROMs/bios/scph1001.bin', 524_288],
  ['ROMs/not-a-system/readme.txt', 12]
]

function listing(): AndroidFileEntry[] {
  const entries = new Map<string, AndroidFileEntry>()
  for (const [relative, size] of FILES) {
    const parts = relative.split('/')
    for (let i = 1; i <= parts.length; i++) {
      const path = `${EXTERNAL}/${parts.slice(0, i).join('/')}`
      if (entries.has(path)) continue
      const dir = i < parts.length
      entries.set(path, { path, name: parts[i - 1], dir, size: dir ? 0 : size, modified: 0 })
    }
  }
  return [...entries.values()]
}

/** What the fake shell was asked to start, for a look from the console or a test. */
export interface DevBridgeCalls {
  launches: Array<
    { kind: 'app'; packageName: string } | { kind: 'intent'; spec: AndroidIntentSpec }
  >
}

declare global {
  interface Window {
    __playoutAndroidDev?: DevBridgeCalls
  }
}

function wanted(): boolean {
  if (typeof window === 'undefined' || window.PlayOutAndroid) return false
  try {
    return new URLSearchParams(window.location.search).get('android') === '1'
  } catch {
    return false
  }
}

function imageExists(url: string): Promise<boolean> {
  return new Promise((resolve) => {
    const img = new Image()
    img.onload = () => resolve(true)
    img.onerror = () => resolve(false)
    img.src = url
  })
}

function installDevBridge(): void {
  const calls: DevBridgeCalls = { launches: [] }
  window.__playoutAndroidDev = calls
  const status: AndroidSystemStatus = {
    battery: { present: true, percent: 76, charging: false },
    network: { connected: true, kind: 'wifi', ssid: 'Home', signal: 80 },
    bluetooth: { available: true, on: true },
    volume: { level: 60, muted: false },
    brightness: 70
  }
  let allFiles = new URLSearchParams(window.location.search).get('files') !== 'denied'
  const send = (name: string, payload: unknown): void =>
    window.__playoutAndroid?.event(name, JSON.stringify(payload))
  /** A started app covers PlayOut for a few seconds, then the user comes back. */
  const leaveAndReturn = (): void => {
    setTimeout(() => send('pause', { at: Date.now() }), 300)
    setTimeout(() => send('resume', { at: Date.now() }), 4000)
  }
  const files = listing()

  const methods: Record<string, (args: Record<string, unknown>) => unknown> = {
    getAppInfo: () => ({
      version: '0.0.0-dev',
      filesDir: '/data/user/0/com.playout.app/files',
      externalRoot: EXTERNAL,
      defaultRomsRoot: `${EXTERNAL}/ROMs`,
      sdk: 34,
      model: 'Browser',
      television: false
    }),
    listApps: () => APPS,
    launchApp: ({ packageName }) => {
      calls.launches.push({ kind: 'app', packageName: String(packageName) })
      console.info('[android-dev] launchApp', packageName)
      leaveAndReturn()
    },
    launchIntent: (spec) => {
      calls.launches.push({ kind: 'intent', spec: spec as unknown as AndroidIntentSpec })
      console.info('[android-dev] launchIntent', JSON.stringify(spec))
      leaveAndReturn()
    },
    uninstallApp: ({ packageName }) => console.info('[android-dev] uninstallApp', packageName),
    openAppDetails: () => undefined,
    walk: ({ path }) => ({
      entries: files.filter((e) => e.path.startsWith(`${String(path)}/`)),
      truncated: false
    }),
    listDir: ({ path }) =>
      files.filter((e) => e.path.slice(0, e.path.lastIndexOf('/')) === String(path)),
    stat: ({ path }) => files.find((e) => e.path === String(path)) ?? null,
    readExternalText: ({ path }) =>
      FILES.find(([relative]) => `${EXTERNAL}/${relative}` === String(path))?.[2] ?? null,
    readTextFile: ({ name }) => localStorage.getItem(STORE_PREFIX + String(name)),
    writeTextFile: ({ name, text }) =>
      localStorage.setItem(STORE_PREFIX + String(name), String(text)),
    httpFetch: async ({ url }) => {
      const response = await fetch(String(url))
      return { status: response.status, headers: {}, text: await response.text() }
    },
    downloadToMedia: async ({ url }) => ((await imageExists(String(url))) ? String(url) : null),
    importMedia: ({ path }) => String(path),
    deleteMedia: () => undefined,
    getSystemStatus: () => status,
    setVolume: ({ level }) => {
      status.volume = { level: Number(level), muted: false }
      send('status', status)
    },
    setMuted: ({ muted }) => {
      status.volume = { level: status.volume?.level ?? 0, muted: muted === true }
      send('status', status)
    },
    setBrightness: ({ percent }) => {
      status.brightness = Number(percent)
    },
    openSettings: ({ page }) => console.info('[android-dev] openSettings', page),
    pickFolder: () => `${EXTERNAL}/ROMs`,
    pickFile: () => null,
    hasAllFilesAccess: () => allFiles,
    requestAllFilesAccess: () => (allFiles = true),
    openUrl: ({ url }) => {
      window.open(String(url), '_blank', 'noopener,noreferrer')
    },
    showKeyboard: () => undefined,
    moveToBack: () => console.info('[android-dev] moveToBack'),
    getMemory: () => ({ usedMb: 5200, totalMb: 12000 })
  }

  window.PlayOutAndroid = {
    invoke(callId, method, argsJson) {
      void (async () => {
        try {
          const impl = methods[method]
          if (!impl) throw new Error(`Unknown method ${method}`)
          const result = await impl(JSON.parse(argsJson || '{}') as Record<string, unknown>)
          window.__playoutAndroid?.resolve(
            callId,
            true,
            result === undefined ? '' : JSON.stringify(result)
          )
        } catch (err) {
          window.__playoutAndroid?.resolve(callId, false, (err as Error).message)
        }
      })()
    }
  }
}

if (wanted()) installDevBridge()
