// The services of main/ipc/handlers.ts AppServices that exist only on Windows (store clients and accounts, PeerParty,
// DLSS / OptiScaler upgrades, recompilations, VR mods, Sunshine / Moonlight streaming, the in-game overlay,
// the installer-based updater...). The shared handlers still call them, so each one answers what "nothing here"
// looks like on Windows: an empty list, a status that says unavailable, or an error for an action the Android UI
// does not offer (renderer lib/platform.ts isAndroid hides those entries).
import type { ControllerWakeStatus } from '../../../src/shared/controller-wake'
import type { ConvertStatus } from '../../../src/shared/convert'
import type { SteamFriendsStatus } from '../../../src/shared/friends'
import type { MemoryStatus } from '../../../src/shared/memory'
import type {
  HomeButtonStatus,
  MusicLibrary,
  OverlayState,
  PerformanceStatus
} from '../../../src/shared/overlay'
import type {
  IntelGraphicsStatus,
  LiveStats,
  OverlayExtrasStatus
} from '../../../src/shared/overlay-extras'
import type {
  OfflineModeStatus,
  OfflinePlayOutcome,
  PeerPartyCompatible,
  PeerPartyInviteResult,
  PeerPartyOverlayStatus,
  PeerPartyStatus
} from '../../../src/shared/peerparty'
import type {
  RecompBrowseView,
  RecompCatalogStatus,
  RecompSettingsView
} from '../../../src/shared/recomp'
import {
  STORE_SOURCES,
  type AccountStatus,
  type EmulatorSetupStatus,
  type ImportOwnedResult,
  type RemoteLibrary,
  type RetroAchievementsStatus,
  type StoreSourceId,
  type StreamingStatus,
  type UpdateStatus
} from '../../../src/shared/types'
import type { VrModsView } from '../../../src/shared/vr-mods'
import type { LibraryService } from '../../../src/main/services/library-service'
import type { SettingsStore } from '../../../src/main/store/settings-store'
import { native, type NativeInfo } from './native'

const RELEASES_URL = 'https://github.com/jeremybris/PlayOut/releases'
const WINDOWS_ONLY = 'This is part of PlayOut for Windows.'

/**
 * A service whose listed methods answer as given and whose every other method rejects with a plain message (the
 * renderer shows a failed action as a toast; nothing crashes on a method that is not there).
 */
function service<T extends object>(name: string, methods: T): T {
  return new Proxy(methods, {
    get(target, key) {
      if (key in target) return (target as Record<string | symbol, unknown>)[key]
      if (typeof key === 'symbol' || key === 'then') return undefined
      return () => {
        throw new Error(`${name} is not available in PlayOut for Android.`)
      }
    }
  })
}

export function unsupportedServices(deps: {
  settings: SettingsStore
  library: LibraryService
  info: NativeInfo
}): Record<string, unknown> {
  const { settings, info } = deps
  const emulationDir = (): string =>
    settings.get().library.emulationDir ?? `${info.externalDir}/Emulation`

  const updateStatus: UpdateStatus = {
    state: 'unsupported',
    currentVersion: info.version,
    manual: true,
    releaseUrl: RELEASES_URL
  }
  const emulatorSetup = (): EmulatorSetupStatus => ({
    root: '',
    emulationDir: emulationDir(),
    biosDir: `${emulationDir()}/bios`,
    items: [],
    progress: { done: 0, total: 0 },
    notices: []
  })
  const retro: RetroAchievementsStatus = { state: 'signed-out', revision: 0 }
  const remoteLibrary = (): RemoteLibrary => ({
    games: [],
    alsoOnHost: {},
    updatedAt: new Date(0).toISOString()
  })
  const streaming: StreamingStatus = {
    host: {
      enabled: false,
      state: 'off',
      listening: false,
      sunshine: { state: 'missing' },
      portForwarding: { state: 'off' },
      lanAddresses: [],
      port: 0,
      pairing: null,
      clients: [],
      controllerDriver: false,
      streaming: null
    },
    client: { moonlight: { state: 'missing' }, hosts: [] }
  }
  const peerParty = (gameId: string): PeerPartyStatus => ({
    gameId,
    supported: false,
    checking: false,
    services: [],
    blocked: null,
    reason: null,
    antiCheat: [],
    exe: null,
    installedVersion: null,
    busy: null,
    running: false,
    offline: null
  })
  const offlineStatus: OfflineModeStatus = {
    installed: false,
    name: null,
    commit: null,
    checkedAt: null,
    progress: null,
    error: null
  }
  const catalog: RecompCatalogStatus = {
    fetchedAt: { 'decomp-buddy': null, recomplauncher: null },
    entries: 0,
    titles: 0,
    matchedGames: 0,
    offline: [],
    refreshing: false
  }
  const off = { available: false } as const
  const extras: OverlayExtrasStatus = {
    rtss: { state: 'missing' },
    rtssTiles: false,
    osdTile: false,
    frameLimit: { ...off, fps: 0, chosen: 0, options: [] },
    sync: { ...off, enabled: false },
    perfOverlay: { ...off, level: 0, drawing: false },
    autoHdr: { ...off, enabled: null, hdrOn: null, note: '' },
    cpuBoost: { ...off, enabled: false, profile: null, overridden: false }
  }
  const performance: PerformanceStatus = {
    active: null,
    source: null,
    watts: { state: 'unsupported' }
  }
  const memory: MemoryStatus = {
    enabled: false,
    running: false,
    systemWide: 'unavailable',
    last: null
  }

  return {
    // Emulators are installed from an app store, not by PlayOut.
    emulatorSetup: service('Emulator setup', {
      status: emulatorSetup,
      managedExe: () => null,
      startup: async () => {}
    }),
    accounts: service('Store accounts', {
      getAccounts: async (): Promise<AccountStatus[]> =>
        (STORE_SOURCES as readonly StoreSourceId[]).map((source) => ({
          source,
          supported: false,
          signedIn: false,
          importing: false,
          reason: WINDOWS_ONLY
        })),
      importOwned: async (): Promise<ImportOwnedResult> => ({ sources: [] })
    }),
    achievements: service('Achievements', {
      get: async () => null,
      getRemote: async () => null,
      retroStatus: () => retro,
      syncRetro: async () => retro,
      recompChanged: async () => {}
    }),
    installSizes: service('Install sizes', {
      refresh: async (id: string) => deps.library.getGameView(id) ?? null
    }),
    installs: service('Installs', {
      getInstalls: () => [],
      getInstallQueue: () => [],
      cancelInstallTracking: () => {},
      removeFromInstallQueue: () => {},
      moveInInstallQueue: () => {},
      pauseInstall: () => {},
      resumeInstall: () => {}
    }),
    updates: service('Updates', {
      status: () => updateStatus,
      check: async () => updateStatus,
      download: async () => updateStatus,
      install: async () => updateStatus
    }),
    peerParty: service('PeerParty', {
      status: async (gameId: string) => peerParty(gameId),
      compatible: async (): Promise<PeerPartyCompatible> => ({ ids: [], scanning: false }),
      session: () => null,
      // Offline Mode is a desktop feature (host caps): Play always starts the game normally here.
      playOffline: async (): Promise<OfflinePlayOutcome> => ({ kind: 'normal', notice: null }),
      offlineStatus: async (): Promise<OfflineModeStatus> => offlineStatus,
      refreshOffline: async (): Promise<OfflineModeStatus> => offlineStatus
    }),
    peerPartyOverlay: service('PeerParty', {
      status: async (): Promise<PeerPartyOverlayStatus> => ({ active: false, lan: 'off' }),
      invite: async (): Promise<PeerPartyInviteResult> => ({ result: 'none' })
    }),
    convert: service('Convert', {
      status: (): ConvertStatus => ({ tool: null, downloading: null, running: false, items: [] }),
      check: async () => []
    }),
    recomp: service('Recompilations', {
      getGameRecomps: async () => null,
      getRecompSettings: async (): Promise<RecompSettingsView> => ({
        catalog,
        root: '',
        savesDir: '',
        rows: [],
        busy: []
      }),
      browseRecomps: async (): Promise<RecompBrowseView> => ({ catalog, titles: [], newCount: 0 }),
      refreshRecompCatalog: async () => catalog,
      getRecompImageOffers: () => [],
      getRecompHeldImages: () => [],
      checkRecompUpdates: async () => ({}),
      installRoot: async () => '',
      readRecompClipboard: async () => native.call<string>('sys.clipboard').catch(() => '')
    }),
    pcSaves: service('PC Saves', { view: async () => null }),
    vrMods: service('VR mods', {
      getVrMods: async (): Promise<VrModsView> => ({
        root: '',
        source: '',
        updated: null,
        mods: [],
        installed: {},
        updates: {}
      }),
      checkVrModUpdates: async () => ({})
    }),
    streaming: service('Streaming', {
      status: async () => streaming,
      remoteLibrary,
      refreshRemoteLibrary: async () => remoteLibrary(),
      findHosts: async () => [],
      firstStartHosts: async () => [],
      scanHosts: async () => {},
      remoteGameBase: async () => null,
      achievementsFor: async () => null,
      stopStream: async () => {}
    }),
    localDelete: service('Delete', {}),
    steamDlc: service('Steam DLC', {}),
    upgrades: service('Upgrades', { busyFor: () => false }),
    storageDrives: async () => [],
    ps3Updates: service('PS3 updates', {}),
    controllerWake: service('Controller wake', {
      status: async (): Promise<ControllerWakeStatus> => ({
        enabled: false,
        capable: [],
        armed: [],
        programmable: [],
        readable: false,
        adapter: false,
        step: 'idle'
      })
    }),
    overlay: service('The overlay', {
      homeStatus: async (): Promise<HomeButtonStatus> => ({
        enabled: false,
        reader: { state: 'unavailable', message: WINDOWS_ONLY },
        pads: [],
        steam: { state: 'off' },
        gameBar: { state: 'off' }
      }),
      overlayState: (): OverlayState => ({ open: false }),
      overlayWindow: () => null,
      performance: async () => performance,
      applyPowerProfile: async () => performance,
      memory: async () => memory,
      display: async () => null,
      extras: async () => extras,
      liveStats: async (): Promise<LiveStats> => ({ fps: null, fpsSource: null, watts: null }),
      intel: async (): Promise<IntelGraphicsStatus> => ({}),
      mediaSession: async () => null,
      mediaControl: async () => null,
      musicLibrary: async (): Promise<MusicLibrary> => ({ folder: null, tracks: [] }),
      open: async () => {},
      close: async () => {},
      showPlayOut: async () => {},
      quitRunningGame: async () => false,
      startCapture: async () => {},
      stopCapture: async () => {}
    }),
    friends: service('Friends', {
      list: async (): Promise<SteamFriendsStatus> => ({ friends: [], fetchedAt: Date.now() })
    }),
    webViewer: service('The web viewer', {
      close: async () => {},
      setBounds: async () => {},
      setVisible: async () => {}
    }),
    steamScreenshots: service('Steam screenshots', { forGame: async () => null })
  }
}
