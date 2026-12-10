// PlayOut's backend on Android. On Windows the renderer talks to Electron's main process over IPC; on Android there
// is no main process, so the same services run inside the WebView, next to the renderer:
//
//   renderer -> window.playout (this file) -> main/ipc/handlers.ts (unchanged) -> services
//
// The services that are plain logic over files and HTTP are PlayOut's own (stores, library, scan, ROM scanner,
// scrapers, image cache, game database), running on the Node shims of android/web/shims. The ones tied to Windows
// are replaced: installed games (apps.ts), emulators and launching (emulation.ts, launcher.ts), the system status
// (system.ts). Windows-only features answer "not there" (unsupported.ts) and the UI hides them (isAndroid).
import { join } from 'path'
import { API_METHODS, type PlayOutApi } from '../../../src/shared/api'
import type {
  EmulationMovePlan,
  EmulationMoveRequest,
  EmulationMoveResult
} from '../../../src/shared/emulation-move'
import type {
  LocalDeletePlan,
  LocalDeleteResult,
  PlayOutEventName,
  PlayOutEvents,
  StorageDrive
} from '../../../src/shared/types'
import { EventBus } from '../../../src/main/events'
import { GameDatabaseService } from '../../../src/main/game-database/service'
import { setMainLanguage } from '../../../src/main/i18n'
import { createHandlers, type AppServices } from '../../../src/main/ipc/handlers'
import type { ApiHandlers } from '../../../src/main/ipc/register'
import { createLogger } from '../../../src/main/logger'
import { MetadataCloudOverlay } from '../../../src/main/metadata-edits/cloud-overlay'
import { MetadataCloudService } from '../../../src/main/metadata-cloud/service'
import { createRomProvider } from '../../../src/main/providers/rom'
import type { GameProvider, ProviderRegistry } from '../../../src/main/providers/types'
import { createImageCache, createMetadataService } from '../../../src/main/scrapers'
import { createGmrSource } from '../../../src/main/scrapers/gmr'
import { createReviewScores } from '../../../src/main/scrapers/review-scores'
import { LibraryService } from '../../../src/main/services/library-service'
import { createScanService } from '../../../src/main/services/scan-service'
import { LibraryStore } from '../../../src/main/store/library-store'
import { SessionsStore } from '../../../src/main/store/sessions-store'
import { SettingsStore } from '../../../src/main/store/settings-store'
import { resolveLanguage } from '../../../src/shared/i18n'
import mameAssets from '../../../resources/systems/mame-assets.json?raw'
import platformIds from '../../../resources/systems/platform-ids.json?raw'
import { nativeInfo, userDataDir } from '../shims/electron'
import { mountVirtualFile, promises as fs } from '../shims/fs'
import { ANDROID_PLATFORM, createAndroidAppsProvider, packageOf, showsAsGame } from './apps'
import { createBoxArt } from './box-art'
import { createAndroidEmulation } from './emulation'
import { createAndroidLauncher } from './launcher'
import { native } from './native'
import { createAndroidSystem } from './system'
import { unsupportedServices } from './unsupported'

const RESOURCES = '/__resources__/systems'
/** ROM folders people already have on a phone or handheld, tried in this order on the first start. */
const ROM_FOLDER_GUESSES = [
  'ROMs',
  'roms',
  'Roms',
  'Emulation/roms',
  'Emulation/ROMs',
  'RetroArch/roms'
]

type Listener = (payload: unknown) => void

async function start(emit: (event: string, payload: unknown) => void): Promise<ApiHandlers> {
  const log = createLogger('android')
  const info = nativeInfo()
  const userData = userDataDir()
  mountVirtualFile(`${RESOURCES}/mame-assets.json`, mameAssets)
  mountVirtualFile(`${RESOURCES}/platform-ids.json`, platformIds)
  await fs.mkdir(userData, { recursive: true })

  // --- stores -----------------------------------------------------------------------------------------------
  const firstStart = !(await fs.stat(join(userData, 'settings.json')).catch(() => null))
  const settings = new SettingsStore(join(userData, 'settings.json'))
  const libraryStore = new LibraryStore(join(userData, 'library.json'))
  const sessionsStore = new SessionsStore(join(userData, 'sessions.json'))
  await Promise.all([settings.load(), libraryStore.load(), sessionsStore.load()])

  if (!settings.get().system.language)
    settings.update({ system: { language: resolveLanguage(info.locale || navigator.language) } })
  setMainLanguage(settings.get().system.language)
  settings.onChange((next) => setMainLanguage(next.system.language))

  // The first start looks for a ROM folder that is already there; Windows-only automation stays off.
  if (firstStart) {
    for (const guess of ROM_FOLDER_GUESSES) {
      const path = `${info.externalDir}/${guess}`
      const isDir = await fs.stat(path).then(
        (s) => s.isDirectory(),
        () => false
      )
      if (!isDir) continue
      settings.mutate((d) => {
        d.library.romsRoot = path
      })
      log.info(`ROM folder found at ${path}`)
      break
    }
  }
  // Settings shows the ROM folder as "the Emulation folder" (the folder PlayOut reads): the two are one on Android.
  if (settings.get().library.romsRoot && !settings.get().library.emulationDir)
    settings.mutate((d) => {
      d.library.emulationDir = d.library.romsRoot
    })
  if (!settings.get().library.esdeHome) {
    const esde = `${info.externalDir}/ES-DE`
    if (await fs.stat(esde).catch(() => null))
      settings.mutate((d) => {
        d.library.esdeHome = esde
      })
  }

  // --- services ---------------------------------------------------------------------------------------------
  const events = new EventBus((_channel, message) => emit(message.event, message.payload))
  const library = new LibraryService(libraryStore, sessionsStore, events)
  const metadataCloud = new MetadataCloudOverlay()
  library.setCloudOverlay(metadataCloud)
  const metadataCloudService = new MetadataCloudService({
    dir: join(userData, 'metadata-cloud'),
    overlay: metadataCloud,
    library,
    events,
    log: createLogger('metadata-cloud'),
    appVersion: info.version
  })
  metadataCloudService.start().catch((err) => log.warn('metadata cloud: could not start', err))
  const gameDatabase = new GameDatabaseService({
    dir: join(userData, 'game-database'),
    library,
    settings,
    relay: metadataCloudService,
    appVersion: info.version,
    log: createLogger('game-database')
  })
  gameDatabase.start().catch((err) => log.warn('game database: could not start', err))
  const imageCache = createImageCache({
    dir: join(userData, 'media'),
    log: createLogger('image-cache')
  })

  const emulation = createAndroidEmulation({
    settings,
    resourcesDir: RESOURCES,
    info,
    log: createLogger('emulation')
  })
  const apps = createAndroidAppsProvider({
    library,
    mediaTempDir: join(info.cacheDir, 'app-art'),
    log: createLogger('apps')
  })
  const rom = createRomProvider({ emulation, log: createLogger('providers') })
  const all: GameProvider[] = [apps, rom]
  const providers: ProviderRegistry = {
    all: () => all,
    get: (id) => all.find((p) => p.id === id),
    manual: apps,
    rom
  }
  library.registerPlatforms([ANDROID_PLATFORM])

  const metadata = createMetadataService({
    settings,
    library,
    imageCache,
    events,
    resourcesDir: RESOURCES,
    log: createLogger('metadata'),
    gameDatabase
  })
  // Review scores in the background: ROM games take Game Mag Ratings' Final Score, IGDB's rating as the backup (while
  // its credentials are set). After the startup scan and whenever games arrive or get their titles.
  const ratings = createReviewScores({
    library,
    settings,
    log: createLogger('review-scores'),
    onProgress: (progress) => events.emit('ratings:progress', progress),
    stateFile: join(userData, 'review-scores.json'),
    gmr: createGmrSource({ dir: join(userData, 'gmr-cache'), log: createLogger('gmr') })
  })
  events.on('library:changed', ({ reason }) => {
    if (reason !== 'session' && reason !== 'remove') ratings.kick()
  })
  const scan = createScanService({
    providers,
    library,
    settings,
    events,
    metadata,
    resourcesDir: RESOURCES,
    log: createLogger('scan')
  })
  const system = createAndroidSystem({ log: createLogger('system') })
  const launcher = createAndroidLauncher({
    library,
    emulation,
    events,
    log: createLogger('launcher')
  })

  let settingsTimer: number | undefined
  settings.onChange(() => {
    window.clearTimeout(settingsTimer)
    settingsTimer = window.setTimeout(() => events.emit('settings:changed', settings.get()), 100)
  })

  let fullscreen = true
  const services = {
    ...unsupportedServices({ settings, library, info }),
    settings,
    library,
    providers,
    scan,
    emulation,
    launcher,
    metadata,
    imageCache,
    system,
    ratings,
    metadataCloud: metadataCloudService,
    events,
    log: createLogger('ipc'),
    window: {
      get: () => null,
      setFullscreen(next: boolean) {
        fullscreen = next
        void native.call('sys.setFullscreen', next)
      },
      isFullscreen: () => fullscreen,
      minimize: () => void native.call('sys.minimize'),
      restore: () => {},
      focus: () => {}
    },
    exitApp: () => void native.call('sys.exit'),
    showTouchKeyboard: async () => void (await native.call('sys.showKeyboard'))
  } as unknown as AppServices

  const handlers = createHandlers(services)

  // --- Android's own answers, over the shared handlers ---------------------------------------------------------
  const base = { ...handlers }
  let storageAsked = false
  // Back from Android's "All files access" page: the ROM folder may be readable now.
  native.on('storage', () => {
    if (settings.get().library.romsRoot)
      void scan.run(['rom']).catch((err) => log.warn('ROM rescan failed', err))
  })
  Object.assign(handlers, {
    // Launch options: Android starts apps and emulators, never other programs of a game's folder.
    async findLaunchPrograms(id: string) {
      const game = await base.getGame(id)
      if (!game) throw new Error(`Unknown game ${id}`)
      return game
    },
    async getAppInfo() {
      return { ...(await base.getAppInfo()), platform: 'android' }
    },
    // A scan the user asked for, with a ROM folder set and no access to shared storage yet: Android's "All files
    // access" page opens (once per run); the ROMs are scanned again when the user comes back from it.
    async scanSources(ids?: Parameters<ApiHandlers['scanSources']>[0]) {
      if (settings.get().library.romsRoot && !storageAsked) {
        const allowed = await native.call<boolean>('sys.hasStorageAccess').catch(() => true)
        if (!allowed) {
          storageAsked = true
          await native.call('sys.requestStorageAccess').catch(() => false)
        }
      }
      return base.scanSources(ids)
    },
    // "Delete from this device": an app goes through Android's own uninstall prompt; a ROM's file is deleted.
    async getLocalDeletePlan(id: string): Promise<LocalDeletePlan> {
      const game = library.requireGame(id)
      if (packageOf(game))
        return { gameId: game.id, kind: 'store', paths: [], storeName: 'Android' }
      if (game.source === 'rom' && game.romPath)
        return {
          gameId: game.id,
          kind: 'files',
          paths: [game.romPath],
          ...(game.installSize?.bytes ? { totalBytes: game.installSize.bytes } : {})
        }
      return { gameId: game.id, kind: 'remove-only', paths: [] }
    },
    async deleteGameLocally(id: string): Promise<LocalDeleteResult> {
      const game = library.requireGame(id)
      const pkg = packageOf(game)
      if (pkg) {
        await native.call('apps.uninstall', pkg)
        return {
          ok: true,
          kind: 'store',
          message: 'Android asks whether to uninstall ' + game.title + '.'
        }
      }
      if (game.source === 'rom' && game.romPath) {
        await fs.rm(game.romPath, { force: true })
        library.removeGame(game.id)
        return { ok: true, kind: 'files', removed: true, message: game.title + ' was deleted.' }
      }
      return { ok: false, kind: 'remove-only', message: 'This game has no files to delete.' }
    },
    // Settings › Library and Add games choose "the Emulation folder". Nothing is moved on Android: the folder the
    // user picks is read where it is, as the ROM folder (its own roms folder when it has one, like an EmuDeck
    // layout; else the folder itself, like ES-DE's ROMs).
    async planEmulationMove(request: EmulationMoveRequest): Promise<EmulationMovePlan> {
      const lib = settings.get().library
      const to = (request.kind === 'default' ? `${info.externalDir}/ROMs` : request.picked) ?? ''
      return {
        from: lib.emulationDir ?? lib.romsRoot ?? '',
        to,
        blocked: to ? null : 'Choose a folder first.',
        same: !!to && to === lib.emulationDir,
        hasContent: false,
        bytes: 0,
        files: 0,
        sameDrive: true,
        freeBytes: null,
        neededBytes: 0,
        targetHasContent: false,
        targetIsEmulation: false
      }
    },
    async startEmulationMove(to: string): Promise<EmulationMoveResult> {
      if (!(await native.call<boolean>('sys.hasStorageAccess').catch(() => true))) {
        storageAsked = true
        await native.call('sys.requestStorageAccess').catch(() => false)
      }
      await fs.mkdir(to, { recursive: true }).catch(() => undefined)
      const names = (await fs.readdir(to).catch(() => [])) as string[]
      const inner = names.find((n) => n.toLowerCase() === 'roms')
      const romsRoot = inner ? `${to}/${inner}` : to
      settings.mutate((d) => {
        d.library.emulationDir = to
        d.library.romsRoot = romsRoot
      })
      events.emit('emulation-move:progress', {
        phase: 'done',
        bytesDone: 0,
        filesDone: 0,
        bytesTotal: 0,
        filesTotal: 0
      })
      return { dir: romsRoot, moved: false, leftInOld: 0, keptOlder: 0 }
    },
    async cancelEmulationMove() {},
    async getEmulationFolderOffer() {
      return null
    },
    async answerEmulationFolderOffer() {},
    async openExternal(url: string) {
      if (!/^(https?|market|android-app):/i.test(String(url)))
        throw new Error('This link cannot be opened.')
      await native.call('sys.openUrl', String(url))
    },
    async getStorageDrives() {
      const volumes = await native.call<
        {
          path: string
          label: string
          totalBytes: number
          freeBytes: number
          removable: boolean
        }[]
      >('sys.volumes')
      return volumes.map((v): StorageDrive => ({
        root: v.path,
        label: v.label,
        totalBytes: v.totalBytes,
        freeBytes: v.freeBytes
      }))
    }
  } satisfies Partial<Record<keyof ApiHandlers, unknown>>)

  // --- start-up work, in the background ------------------------------------------------------------------------
  // Box art without an account (libretro thumbnails) for ROMs that have no cover: new ROMs as scans find them, and
  // everything still without one a little after the start (the scrapers, when signed in, go first).
  const boxArt = createBoxArt({ library, imageCache, dir: userData, log: createLogger('box-art') })
  scan.onNewGames((source, gameIds) => {
    if (source === 'rom') {
      boxArt.queue(gameIds)
      return
    }
    // Android apps that are not games (a browser, a streaming app, an emulator) arrive hidden: the library shows
    // games, and Show hidden games + Unhide adds the apps the user wants beside them.
    void apps.apps().then((installed) => {
      const byPackage = new Map(installed.map((a) => [a.packageName, a]))
      for (const id of gameIds) {
        const game = library.getGame(id)
        const app = game ? byPackage.get(game.externalId) : undefined
        if (game && app && !showsAsGame(app) && !game.hidden)
          library.updateGame(id, { hidden: true })
      }
    })
  })
  window.setTimeout(() => boxArt.queue(), 20_000)

  system.start((status) => events.emit('system:status', status))
  // Apps come and go while PlayOut runs: the shell says when a package was added or removed.
  let packagesTimer: number | undefined
  native.on('packages', () => {
    apps.invalidate()
    emulation.invalidateEmulators()
    window.clearTimeout(packagesTimer)
    packagesTimer = window.setTimeout(
      () => void scan.run(['manual']).catch((err) => log.warn('app rescan failed', err)),
      1500
    )
  })
  window.setTimeout(() => {
    scan
      .run()
      .catch((err) => log.error('startup scan failed', err))
      // Review scores after the startup scan (a scan that changes nothing says no library change).
      .finally(() => ratings.kick())
  }, 400)
  // Settings and the library are written when PlayOut goes to the background: Android may end the process there.
  native.on('pause', () => {
    // Game Mag Ratings' index is let go in the background (read again from its cached file when needed).
    ratings.trim()
    void Promise.all([settings.tryFlush(), libraryStore.tryFlush(), sessionsStore.tryFlush()])
  })
  return handlers
}

/** window.playout for Android: every call waits for the backend to be up, then runs the shared handler. */
export function createAndroidApi(): PlayOutApi {
  const listeners = new Map<string, Set<Listener>>()
  const emit = (event: string, payload: unknown): void => {
    for (const l of listeners.get(event) ?? []) {
      try {
        // A copy, as IPC hands the renderer one: the renderer must never hold the services' own objects.
        l(payload === undefined ? payload : structuredClone(payload))
      } catch (err) {
        console.error(`listener of ${event} failed`, err)
      }
    }
  }
  const ready = start(emit)
  ready.catch((err) => console.error('PlayOut backend failed to start', err))

  const api: Record<string, unknown> = {}
  for (const method of API_METHODS) {
    api[method] = async (...args: unknown[]) => {
      const handlers = await ready
      const handler = (handlers as unknown as Record<string, (...a: unknown[]) => unknown>)[method]
      if (!handler) throw new Error(`${method} is not available on Android`)
      const result = await handler(...args)
      return result === undefined || result === null ? result : structuredClone(result)
    }
  }
  api['on'] = <E extends PlayOutEventName>(
    event: E,
    listener: (payload: PlayOutEvents[E]) => void
  ): (() => void) => {
    let set = listeners.get(event)
    if (!set) listeners.set(event, (set = new Set()))
    set.add(listener as Listener)
    return () => set!.delete(listener as Listener)
  }
  return api as unknown as PlayOutApi
}
