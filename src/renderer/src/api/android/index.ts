// PlayOutApi for the Android build. The renderer is the same as on the desktop; here it runs in a WebView and this
// module stands where the Electron main process does, on top of the shell's bridge (bridge.ts, Bridge.java):
//   * the library is the installed Android games and apps plus the ROM folder (ES-DE layout, Android emulators);
//   * settings, library and play sessions are JSON files in the app's files directory, as on the desktop;
//   * the system bar reads the device (battery, network, volume, brightness).
// Everything that only exists on a Windows PC (store clients and accounts, streaming, recompilations, co-op, the
// overlay, upgrades...) keeps the method the renderer calls but answers "nothing here": those methods come from the
// browser mock started empty, and the ones that would show sample content are replaced below.
import type { PlayOutApi } from '@shared/api'
import { defaultSettings } from '@shared/defaults'
import {
  effectiveGame,
  metadataLayers,
  withMetadataEdit,
  withoutMetadataEdit
} from '@shared/metadata-edit'
import {
  STORE_SOURCES,
  type AccountStatus,
  type Game,
  type GameUserData,
  type LaunchError,
  type LaunchResult,
  type LocalDeletePlan,
  type Platform,
  type PlaySession,
  type ScanResult,
  type Settings,
  type SettingsPatch,
  type SourceId,
  type SourceStatus,
  type StoreSourceId,
  type SystemStatus,
  type UpdateStatus
} from '@shared/types'
import { createMockApi } from '../mock'
import { createEmitter } from '../mock/emitter'
import { thumbnailUrls } from './art'
import {
  native,
  onNative,
  type AndroidApp,
  type AndroidAppInfo,
  type AndroidPad,
  type AndroidSystemStatus
} from './bridge'
import {
  buildLaunchIntent,
  chooseCommand,
  emulatorName,
  emulatorStatuses,
  emulatorsReferenced,
  findSystem,
  findSystemForFolder,
  systemIndex,
  systemInfos
} from './emulators'
import {
  ANDROID_PLATFORM,
  androidPackageOf,
  appMedia,
  mergeAndroidApps,
  mergeRoms,
  platformForSystem
} from './library'
import { basenameOf, dirnameOf, hashShort, joinPath, newId } from './paths'
import { scanRomListing } from './roms'

const OWN_PACKAGE = 'com.playout.app'
const RELEASES_URL = 'https://github.com/jeremybris/PlayOut/releases'
const SAVE_DELAY_MS = 400
/** A launch that never sent PlayOut to the background within this time did not start anything. */
const LAUNCH_GRACE_MS = 15_000
const WALK_MAX_ENTRIES = 250_000
const NOT_ON_ANDROID = 'This is not available on Android.'
const ALL_FILES_MESSAGE =
  'PlayOut needs the "All files access" permission to read your ROM folder. Allow it for PlayOut in Android settings, then scan again.'

const clone = <T>(value: T): T => structuredClone(value)
const view = (game: Game): Game => effectiveGame(clone(game))
const nowIso = (): string => new Date().toISOString()
const log = (...args: unknown[]): void => console.info('[android]', ...args)
const warn = (...args: unknown[]): void => console.warn('[android]', ...args)

interface StoredState {
  lastScanAt: Partial<Record<SourceId, string>>
  sourceErrors: Partial<Record<SourceId, string>>
  /** The game started last, until PlayOut is seen in front again (survives the WebView being killed meanwhile). */
  running: { gameId: string; startedAt: string; sessionId: string } | null
}

/** One-level-deep merge (SettingsPatch is one level deep); `library.sources` is merged per source as well. */
function mergeSettings(base: Settings, patch: SettingsPatch): Settings {
  const next = clone(base)
  for (const key of Object.keys(patch) as (keyof SettingsPatch)[]) {
    if (key === 'version') continue
    const section = patch[key]
    if (!section || typeof section !== 'object') continue
    if (!(key in next)) continue
    Object.assign(next[key] as object, section)
  }
  if (patch.library?.sources)
    next.library.sources = { ...base.library.sources, ...patch.library.sources }
  return next
}

/** The defaults of the Android build: no store clients here, and nothing to keep a window out of the way of. */
function androidDefaults(): Settings {
  const settings = defaultSettings()
  for (const id of STORE_SOURCES) settings.library.sources[id] = { enabled: false }
  settings.ui.minimizeWhilePlaying = false
  settings.input.homeButtonEnabled = false
  return settings
}

function parseJson<T>(text: string | null, what: string): T | null {
  if (!text) return null
  try {
    return JSON.parse(text) as T
  } catch (err) {
    warn(`${what} could not be read, starting fresh`, err)
    return null
  }
}

/** The controllers the shell reports, as the Gamepad objects the renderer's gamepad loop reads. */
function createPadSource(): {
  getGamepads(): ReadonlyArray<Gamepad | null>
  epoch(): number
  set(pads: AndroidPad[]): void
  bump(): void
} {
  const indexOf = new Map<string, number>()
  let list: Array<Gamepad | null> = []
  let epoch = 0
  return {
    getGamepads: () => list,
    epoch: () => epoch,
    bump() {
      epoch += 1
      list = []
    },
    set(pads) {
      const next: Array<Gamepad | null> = []
      const timestamp = typeof performance !== 'undefined' ? performance.now() : 0
      for (const pad of pads) {
        let index = indexOf.get(pad.id)
        if (index === undefined) {
          index = indexOf.size
          indexOf.set(pad.id, index)
        }
        while (next.length < index) next.push(null)
        const buttons = Array.from({ length: 17 }, (_, i) => {
          const held = (pad.buttons & (1 << i)) !== 0
          const trigger = i === 6 ? pad.triggers[0] : i === 7 ? pad.triggers[1] : undefined
          const value = Math.max(trigger ?? 0, held ? 1 : 0)
          const pressed = held || value > 0.5
          return { pressed, touched: pressed || value > 0, value } as GamepadButton
        })
        next[index] = {
          index,
          id: pad.name,
          mapping: 'standard',
          connected: true,
          timestamp,
          axes: [...pad.axes],
          buttons,
          vibrationActuator: null
        } as unknown as Gamepad
      }
      list = next
    }
  }
}

export function createAndroidApi(): PlayOutApi {
  // Every method exists and answers in the right shape; the empty screen has no library, clients or accounts.
  const base = createMockApi({ search: '?screen=empty' })
  const emitter = createEmitter()

  const games = new Map<string, Game>()
  let sessions: PlaySession[] = []
  let settings = androidDefaults()
  let state: StoredState = { lastScanAt: {}, sourceErrors: {}, running: null }
  let appInfo: AndroidAppInfo = {
    version: '0.0.0',
    filesDir: '',
    externalRoot: '/storage/emulated/0',
    defaultRomsRoot: '/storage/emulated/0/ROMs',
    sdk: 0,
    model: 'Android',
    television: false
  }
  let installedPackages = new Set<string>()
  let lastStatus: SystemStatus | null = null
  /** Whether PlayOut went to the background since the running game was started. */
  let leftSinceLaunch = false
  let launchTimer: ReturnType<typeof setTimeout> | null = null

  // --- persistence ---------------------------------------------------------------

  const saveTimers = new Map<string, ReturnType<typeof setTimeout>>()
  function save(name: string, data: () => unknown): void {
    const pending = saveTimers.get(name)
    if (pending) clearTimeout(pending)
    saveTimers.set(
      name,
      setTimeout(() => {
        saveTimers.delete(name)
        native('writeTextFile', { name, text: JSON.stringify(data()) }).catch((err) =>
          warn(`${name} could not be saved`, err)
        )
      }, SAVE_DELAY_MS)
    )
  }
  const saveLibrary = (): void => save('library.json', () => ({ games: [...games.values()] }))
  const saveSessions = (): void => save('sessions.json', () => ({ sessions }))
  const saveSettings = (): void => save('settings.json', () => settings)
  const saveState = (): void => save('state.json', () => state)

  // --- library helpers -------------------------------------------------------------

  const requireGame = (id: string): Game => {
    const game = games.get(id)
    if (!game) throw new Error('This game is no longer in the library.')
    return game
  }
  const platforms = (): Platform[] => {
    const rows = new Map<string, Platform>()
    for (const game of games.values()) {
      if (rows.has(game.platformId)) continue
      if (game.platformId === ANDROID_PLATFORM.id) rows.set(game.platformId, ANDROID_PLATFORM)
      else {
        const system = findSystem(game.platformId)
        if (system) rows.set(system.id, platformForSystem(system, systemIndex(system.id)))
      }
    }
    return [...rows.values()].sort(
      (a, b) => a.sortOrder - b.sortOrder || a.name.localeCompare(b.name)
    )
  }
  const countOf = (source: SourceId): number =>
    [...games.values()].filter((g) => g.source === source && g.installed).length
  const romCounts = (): Record<string, number> => {
    const counts: Record<string, number> = {}
    for (const g of games.values())
      if (g.source === 'rom' && g.installed) counts[g.platformId] = (counts[g.platformId] ?? 0) + 1
    return counts
  }
  const changed = (
    reason: 'scan' | 'update' | 'metadata' | 'session' | 'remove' | 'import',
    gameIds?: string[]
  ): void => emitter.emit('library:changed', gameIds ? { reason, gameIds } : { reason })

  // --- start-up ----------------------------------------------------------------------

  const ready: Promise<void> = (async () => {
    try {
      appInfo = await native('getAppInfo')
    } catch (err) {
      warn('getAppInfo failed', err)
    }
    const [settingsText, libraryText, sessionsText, stateText] = await Promise.all(
      ['settings.json', 'library.json', 'sessions.json', 'state.json'].map((name) =>
        native('readTextFile', { name }).catch(() => null)
      )
    )
    const storedSettings = parseJson<SettingsPatch>(settingsText, 'settings.json')
    if (storedSettings) settings = mergeSettings(androidDefaults(), storedSettings)
    // Where ROMs usually are on Android (the default of ES-DE too), until the user chooses another folder.
    if (!settings.library.romsRoot) settings.library.romsRoot = appInfo.defaultRomsRoot
    const storedLibrary = parseJson<{ games: Game[] }>(libraryText, 'library.json')
    for (const game of storedLibrary?.games ?? []) if (game?.id) games.set(game.id, game)
    sessions = parseJson<{ sessions: PlaySession[] }>(sessionsText, 'sessions.json')?.sessions ?? []
    state = { ...state, ...(parseJson<StoredState>(stateText, 'state.json') ?? {}) }
    // PlayOut was closed (or killed for memory) while a game ran: it is in front again, so that session is over.
    if (state.running) {
      leftSinceLaunch = true
      endSession()
    }
    log(`ready: ${games.size} games, ROM folder ${settings.library.romsRoot ?? 'not set'}`)
  })()

  // The first look at the device: installed games, and the ROM folder when it can already be read. Never asks for
  // a permission; that only happens when the user chooses the ROM folder or presses Scan.
  void ready
    .then(() => runScan(['manual', 'rom'], false))
    .catch((err) => warn('start-up scan failed', err))

  // --- the shell's events ---------------------------------------------------------------

  const padSource = createPadSource()
  onNative('pads', ({ pads }) => padSource.set(pads))
  onNative('status', (status) => publishStatus(status))
  onNative('pause', () => {
    if (state.running) leftSinceLaunch = true
  })
  onNative('resume', () => {
    // Buttons still held from the game (its Exit, the Home combo) are not presses here.
    padSource.bump()
    if (state.running && leftSinceLaunch) endSession()
  })
  onNative('back', () => {
    // The system Back button or gesture is the keyboard's Escape: the same "back" everywhere in PlayOut.
    for (const type of ['keydown', 'keyup'] as const)
      window.dispatchEvent(
        new KeyboardEvent(type, { key: 'Escape', code: 'Escape', bubbles: true, cancelable: true })
      )
  })
  let packagesTimer: ReturnType<typeof setTimeout> | null = null
  onNative('packages', () => {
    // An install is several broadcasts: one rescan once they settle.
    if (packagesTimer) clearTimeout(packagesTimer)
    packagesTimer = setTimeout(() => {
      packagesTimer = null
      void runScan(['manual'], false).catch((err) => warn('package rescan failed', err))
    }, 1500)
  })
  // The gamepad loop reads the shell's controllers (the WebView is handed none of their key events, so that a
  // D-pad press is not also an arrow key). Loaded lazily: input/gamepad imports the settings store, which imports
  // the API.
  if (typeof window !== 'undefined')
    void import('../../input/gamepad')
      .then((m) => m.setGamepadSource(padSource))
      .catch((err) => warn('controller input could not be set up', err))

  // --- system status ----------------------------------------------------------------------

  function toStatus(status: AndroidSystemStatus): SystemStatus {
    return {
      battery: status.battery,
      network: status.network,
      bluetooth: status.bluetooth,
      volume: status.volume,
      brightness: status.brightness,
      powerMode: null,
      updatedAt: nowIso()
    }
  }
  function publishStatus(status: AndroidSystemStatus): SystemStatus {
    lastStatus = toStatus(status)
    emitter.emit('system:status', clone(lastStatus))
    return lastStatus
  }
  async function refreshStatus(): Promise<SystemStatus> {
    try {
      return publishStatus(await native('getSystemStatus'))
    } catch (err) {
      warn('system status failed', err)
      return (
        lastStatus ?? {
          battery: null,
          network: { connected: false, kind: 'none' },
          bluetooth: { available: false, on: false },
          volume: null,
          brightness: null,
          powerMode: null,
          updatedAt: nowIso()
        }
      )
    }
  }

  // --- sessions ------------------------------------------------------------------------------

  function beginSession(game: Game): string {
    const startedAt = nowIso()
    const sessionId = newId('s')
    sessions.push({ id: sessionId, gameId: game.id, startedAt, minutes: 0 })
    game.lastPlayed = startedAt
    game.playCount += 1
    state.running = { gameId: game.id, startedAt, sessionId }
    leftSinceLaunch = false
    if (launchTimer) clearTimeout(launchTimer)
    // Nothing came to the front: the start did nothing (the app refused the intent after all). No session then.
    launchTimer = setTimeout(() => {
      launchTimer = null
      if (state.running?.sessionId === sessionId && !leftSinceLaunch) endSession()
    }, LAUNCH_GRACE_MS)
    saveSessions()
    saveLibrary()
    saveState()
    emitter.emit('session:started', { gameId: game.id, startedAt })
    changed('session', [game.id])
    return startedAt
  }

  function endSession(): void {
    const running = state.running
    if (!running) return
    state.running = null
    if (launchTimer) clearTimeout(launchTimer)
    launchTimer = null
    const endedAt = nowIso()
    const minutes = leftSinceLaunch
      ? Math.max(0, Math.round((Date.parse(endedAt) - Date.parse(running.startedAt)) / 60_000))
      : 0
    const session = sessions.find((s) => s.id === running.sessionId)
    if (session) {
      session.endedAt = endedAt
      session.minutes = minutes
    }
    const game = games.get(running.gameId)
    if (game) game.playtimeMinutes += minutes
    saveSessions()
    saveLibrary()
    saveState()
    emitter.emit('session:ended', {
      gameId: running.gameId,
      startedAt: running.startedAt,
      endedAt,
      minutes
    })
    changed('session', [running.gameId])
  }

  const launchFailed = (gameId: string, error: LaunchError): LaunchResult => {
    warn(`launch of ${gameId} failed: ${error.message}`)
    emitter.emit('launch:error', { gameId, error })
    return { ok: false, error }
  }

  // --- scanning ------------------------------------------------------------------------------

  async function refreshPackages(): Promise<AndroidApp[]> {
    const apps = await native('listApps')
    installedPackages = new Set(apps.map((a) => a.packageName))
    return apps
  }

  const sourceName = (id: SourceId): string =>
    id === 'manual' ? 'Android games' : id === 'rom' ? 'ROMs' : id

  /** The two sources of the Android build; the store clients of a PC are not listed at all. */
  async function sourceStatuses(): Promise<SourceStatus[]> {
    return (['manual', 'rom'] as const).map((id) => ({
      id,
      name: sourceName(id),
      enabled: settings.library.sources[id]?.enabled !== false,
      client: { installed: true },
      gameCount: countOf(id),
      ...(state.lastScanAt[id] ? { lastScanAt: state.lastScanAt[id] } : {}),
      ...(state.sourceErrors[id] ? { error: state.sourceErrors[id] } : {})
    }))
  }

  interface ScanTotals {
    added: string[]
    updated: number
    removed: number
    unknownFolders: string[]
  }

  async function scanApps(totals: ScanTotals): Promise<void> {
    emitter.emit('scan:progress', { sourceId: 'manual', phase: 'detecting', found: 0 })
    try {
      const apps = await refreshPackages()
      const merged = mergeAndroidApps(games, apps, OWN_PACKAGE)
      log(
        `apps: ${apps.length} installed (${apps.filter((a) => a.isGame).length} games), ` +
          `${merged.added.length} added, ${merged.removed.length} removed`
      )
      totals.added.push(...merged.added)
      totals.updated += merged.updated.length
      totals.removed += merged.removed.length
      state.lastScanAt.manual = nowIso()
      delete state.sourceErrors.manual
      emitter.emit('scan:progress', { sourceId: 'manual', phase: 'done', found: countOf('manual') })
    } catch (err) {
      state.sourceErrors.manual = (err as Error).message
      emitter.emit('scan:progress', {
        sourceId: 'manual',
        phase: 'error',
        found: 0,
        message: (err as Error).message
      })
    }
  }

  /** `ask`: the user pressed Scan (or chose the folder), so the permission screen may open. */
  async function scanRoms(totals: ScanTotals, ask: boolean): Promise<void> {
    const romsRoot = settings.library.romsRoot
    if (!romsRoot) return
    const fail = (message: string): void => {
      state.sourceErrors.rom = message
      emitter.emit('scan:progress', { sourceId: 'rom', phase: 'error', found: 0, message })
    }
    emitter.emit('scan:progress', { sourceId: 'rom', phase: 'detecting', found: 0 })
    try {
      let allowed = await native('hasAllFilesAccess')
      if (!allowed && ask) allowed = await native('requestAllFilesAccess')
      if (!allowed) {
        // Nobody asked for this scan (start-up): no complaint about a permission the user was never asked for.
        if (ask) return fail(ALL_FILES_MESSAGE)
        emitter.emit('scan:progress', { sourceId: 'rom', phase: 'done', found: countOf('rom') })
        return
      }
      emitter.emit('scan:progress', {
        sourceId: 'rom',
        phase: 'scanning',
        found: 0,
        message: `Reading ${romsRoot}`
      })
      const root = await native('stat', { path: romsRoot })
      if (!root?.dir) {
        // The default folder of a device that has no ROMs is not an error either.
        if (ask || romsRoot !== appInfo.defaultRomsRoot)
          return fail(`The ROM folder ${romsRoot} does not exist.`)
        emitter.emit('scan:progress', { sourceId: 'rom', phase: 'done', found: 0 })
        return
      }
      const listing = await native('walk', {
        path: romsRoot,
        maxDepth: 10,
        maxEntries: WALK_MAX_ENTRIES
      })
      if (listing.truncated) warn(`ROM folder listing stopped at ${WALK_MAX_ENTRIES} entries`)
      const scan = await scanRomListing({
        romsRoot,
        entries: listing.entries,
        findSystemForFolder,
        readText: (path) =>
          native('readExternalText', { path, maxBytes: 262_144 }).catch(() => null)
      })
      const merged = mergeRoms(games, scan.games)
      totals.added.push(...merged.added)
      totals.updated += merged.updated.length
      totals.removed += merged.removed.length
      totals.unknownFolders.push(...scan.unknownFolders)
      state.lastScanAt.rom = nowIso()
      delete state.sourceErrors.rom
      emitter.emit('scan:progress', { sourceId: 'rom', phase: 'done', found: scan.games.length })
      log(`ROM scan: ${scan.games.length} games in ${scan.systemsScanned.length} systems`)
    } catch (err) {
      fail((err as Error).message)
    }
  }

  let scanChain: Promise<unknown> = Promise.resolve()
  /** One scan at a time: the start-up scan, the package watcher and the user's Scan never interleave. */
  function runScan(ids: SourceId[], ask: boolean): Promise<ScanResult> {
    const run = async (): Promise<ScanResult> => {
      const totals: ScanTotals = { added: [], updated: 0, removed: 0, unknownFolders: [] }
      const enabled = (id: SourceId): boolean =>
        ids.includes(id) && settings.library.sources[id]?.enabled !== false
      if (enabled('manual')) await scanApps(totals)
      if (enabled('rom')) await scanRoms(totals, ask)
      saveLibrary()
      saveState()
      changed('scan')
      if (settings.scrapers.autoScrape) queueArt(totals.added)
      const result: ScanResult = {
        sources: await sourceStatuses(),
        added: totals.added.length,
        updated: totals.updated,
        removed: totals.removed
      }
      if (totals.unknownFolders.length) result.unknownFolders = totals.unknownFolders
      return result
    }
    const next = scanChain.then(run, run)
    scanChain = next.catch(() => undefined)
    return next
  }

  // --- box art ----------------------------------------------------------------------------------

  const artQueue: string[] = []
  let artRunning = false
  let artDone = 0

  function queueArt(ids: string[]): number {
    let queued = 0
    for (const id of ids) {
      const game = games.get(id)
      if (!game || game.source !== 'rom' || artQueue.includes(id)) continue
      artQueue.push(id)
      queued++
    }
    if (queued && !artRunning) void drainArt()
    return queued
  }

  async function firstImage(urls: string[], name: string): Promise<string | null> {
    for (const url of urls) {
      try {
        const local = await native('downloadToMedia', { url, name })
        if (local) return local
      } catch (err) {
        // Offline, or the server is down: the rest would fail the same way.
        warn('art download failed', (err as Error).message)
        return null
      }
    }
    return null
  }

  async function drainArt(): Promise<void> {
    artRunning = true
    artDone = 0
    try {
      for (;;) {
        const id = artQueue[0]
        if (!id) break
        const total = artDone + artQueue.length
        emitter.emit('art:progress', { stage: 'cover', done: artDone, total })
        const game = games.get(id)
        if (game && game.romPath) {
          const key = hashShort(game.id)
          const file = basenameOf(game.romPath)
          const directory = game.extra?.directory === true
          const custom = game.user.customMedia ?? {}
          let found = false
          if (!custom.cover) {
            const cover = await firstImage(
              thumbnailUrls(game.platformId, file, 'Named_Boxarts', directory),
              `rom-${key}-cover.png`
            )
            if (cover) {
              game.media = { ...game.media, cover }
              found = true
            }
          }
          if (found || custom.cover) {
            const snap = await firstImage(
              thumbnailUrls(game.platformId, file, 'Named_Snaps', directory).slice(0, 2),
              `rom-${key}-snap.png`
            )
            if (snap) game.media = { ...game.media, screenshots: [snap] }
          }
          game.metadataStatus = found || !!game.media.cover ? 'done' : 'failed'
          game.metadata = { ...game.metadata, updatedAt: nowIso() }
          saveLibrary()
          changed('metadata', [id])
          emitter.emit('metadata:progress', {
            gameId: id,
            status: game.metadataStatus === 'done' ? 'done' : 'failed',
            remaining: artQueue.length - 1
          })
        }
        artQueue.shift()
        artDone++
      }
    } finally {
      artRunning = false
      emitter.emit('art:progress', { stage: 'cover', done: 0, total: 0 })
    }
  }

  // --- settings ------------------------------------------------------------------------------------

  function applySettings(patch: SettingsPatch): Settings {
    settings = mergeSettings(settings, patch)
    saveSettings()
    emitter.emit('settings:changed', clone(settings))
    return settings
  }

  /** The folder the user chose holds the ROM folders itself, or in `roms` / `ROMs` (an Emulation folder). */
  async function romsRootIn(folder: string): Promise<string> {
    try {
      const entries = await native('listDir', { path: folder })
      const dirs = entries.filter((e) => e.dir)
      if (dirs.some((e) => findSystemForFolder(e.name))) return folder
      const roms = dirs.find((e) => e.name.toLowerCase() === 'roms')
      if (roms) return roms.path
    } catch (err) {
      warn(`cannot look into ${folder}`, err)
    }
    return folder
  }

  const unsupportedAccounts = (): AccountStatus[] =>
    (STORE_SOURCES as readonly StoreSourceId[]).map((source) => ({
      source,
      supported: false,
      reason: NOT_ON_ANDROID,
      signedIn: false,
      importing: false
    }))

  const updateStatus = (): UpdateStatus => ({
    state: 'idle',
    currentVersion: appInfo.version,
    manual: true,
    releaseUrl: RELEASES_URL
  })

  const api: PlayOutApi = {
    ...base,

    // --- library -------------------------------------------------------------------------------
    async getLibrary() {
      await ready
      return { games: [...games.values()].map(view), platforms: platforms(), generatedAt: nowIso() }
    },
    async getGame(id) {
      await ready
      const game = games.get(id)
      return game ? view(game) : null
    },
    async getMetadataLayers(id) {
      await ready
      return metadataLayers(clone(requireGame(id)))
    },
    async setMetadataEdit(id, edit, clear) {
      await ready
      const game = requireGame(id)
      const user = clear?.length ? withoutMetadataEdit(game.user, clear) : game.user
      game.user = withMetadataEdit(user, edit)
      saveLibrary()
      changed('update', [id])
      return view(game)
    },
    async clearMetadataEdit(id, fields) {
      await ready
      const game = requireGame(id)
      game.user = withoutMetadataEdit(game.user, fields)
      saveLibrary()
      changed('update', [id])
      return view(game)
    },
    async updateGame(id, patch) {
      await ready
      const game = requireGame(id)
      if (patch.favorite !== undefined && patch.favorite !== game.favorite)
        game.favoriteAt = nowIso()
      if (patch.favorite !== undefined) game.favorite = patch.favorite
      if (patch.hidden !== undefined) game.hidden = patch.hidden
      if (patch.completed) game.completed = true
      else if (patch.completed === false) delete game.completed
      if (patch.user) {
        const user = { ...game.user }
        for (const [key, value] of Object.entries(patch.user) as [keyof GameUserData, unknown][]) {
          if (value === undefined) continue
          if (value === null || (key === 'preferredCopy' && value === false)) delete user[key]
          else if (key === 'customMedia')
            user.customMedia = {
              ...(game.user.customMedia ?? {}),
              ...(value as GameUserData['customMedia'])
            }
          else (user as Record<string, unknown>)[key] = value
        }
        game.user = user
      }
      saveLibrary()
      changed('update', [id])
      return view(game)
    },
    async removeGame(id) {
      await ready
      if (!games.delete(id)) return
      saveLibrary()
      changed('remove', [id])
    },
    async getLocalDeletePlan(id) {
      await ready
      const game = games.get(id)
      const refused = (reason: string): LocalDeletePlan => ({
        gameId: id,
        kind: 'refused',
        reason,
        paths: []
      })
      if (!game) return refused('This game is not in the library')
      if (!game.installed) return refused(`${game.title} is not installed on this device`)
      if (androidPackageOf(game))
        return { gameId: id, kind: 'store', paths: [], storeName: 'Android' }
      // ROM files are never deleted from here: PlayOut only reads the ROM folder.
      return {
        gameId: id,
        kind: 'remove-only',
        reason: 'PlayOut does not delete ROM files on Android. Delete the file in a file manager.',
        paths: []
      }
    },
    async deleteGameLocally(id) {
      await ready
      const game = games.get(id)
      const packageName = game ? androidPackageOf(game) : null
      if (!game || !packageName) {
        const plan = await api.getLocalDeletePlan(id)
        return { ok: false, kind: plan.kind, message: plan.reason ?? 'Cannot delete this game' }
      }
      await native('uninstallApp', { packageName })
      return {
        ok: true,
        kind: 'store',
        removed: false,
        message: `Android is asking whether to uninstall ${game.title}`
      }
    },
    async getSessions(gameId) {
      await ready
      return sessions.filter((s) => s.gameId === gameId).map(clone)
    },

    // --- sources / scanning -----------------------------------------------------------------------
    async getSources() {
      await ready
      return sourceStatuses()
    },
    async scanSources(ids) {
      await ready
      const wanted = (ids ?? ['manual', 'rom']).filter(
        (id): id is 'manual' | 'rom' => id === 'manual' || id === 'rom'
      )
      // The user's own scan may open Android's permission screen (only once a ROM folder is set).
      return runScan(wanted, wanted.includes('rom'))
    },
    async generateFolders() {
      return null
    },
    async planEmulationMove(request) {
      await ready
      const from = settings.library.emulationDir ?? settings.library.romsRoot ?? ''
      const to = (request.kind === 'default' ? appInfo.defaultRomsRoot : request.picked) ?? ''
      return {
        from,
        to,
        blocked: to ? null : 'Choose a folder first.',
        // Only a folder the user chose before counts as "already in use": confirming the default one is how the
        // storage permission gets asked for.
        same: !!to && to === settings.library.emulationDir,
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
    // Nothing is moved on Android: the chosen folder is read where it is.
    async startEmulationMove(to) {
      await ready
      if (!(await native('hasAllFilesAccess'))) await native('requestAllFilesAccess')
      const romsRoot = await romsRootIn(to)
      applySettings({ library: { emulationDir: to, romsRoot } })
      emitter.emit('emulation-move:progress', {
        phase: 'done',
        bytesDone: 0,
        filesDone: 0,
        bytesTotal: 0,
        filesTotal: 0
      })
      return { dir: romsRoot, moved: false, leftInOld: 0, keptOlder: 0 }
    },
    async cancelEmulationMove() {
      // Nothing to do on Android.
    },
    async getEmulationFolderOffer() {
      return null
    },
    async answerEmulationFolderOffer() {
      // Nothing to do on Android.
    },
    async addManualGame() {
      throw new Error('Android games are found on their own: install the app, then scan.')
    },
    async addGamesFromFolder() {
      return []
    },

    // --- accounts / installs (none on Android) -------------------------------------------------------
    async getAccounts() {
      return unsupportedAccounts()
    },
    async signIn(source) {
      return unsupportedAccounts().find((a) => a.source === source)!
    },
    async signOut(source) {
      return unsupportedAccounts().find((a) => a.source === source)!
    },
    async importOwned() {
      return { sources: [] }
    },
    async getInstalls() {
      return []
    },
    async getInstallQueue() {
      return []
    },
    async getStorageDrives() {
      return []
    },

    // --- emulation -------------------------------------------------------------------------------------
    async getSystems() {
      await ready
      return systemInfos(romCounts(), installedPackages, settings.emulators.overrides)
    },
    async getEmulators() {
      await ready
      await refreshPackages().catch((err) => warn('listApps failed', err))
      return emulatorStatuses(installedPackages, settings.emulators.overrides)
    },
    async setEmulatorPath(emulatorId, path) {
      await ready
      const overrides = { ...settings.emulators.overrides }
      if (path) overrides[emulatorId] = path
      else delete overrides[emulatorId]
      applySettings({ emulators: { overrides } })
      return emulatorStatuses(installedPackages, overrides)
    },
    async getEmulatorSetup() {
      await ready
      const root = settings.library.emulationDir ?? settings.library.romsRoot ?? ''
      return {
        ...(await base.getEmulatorSetup()),
        root,
        emulationDir: root,
        biosDir: root ? joinPath(dirnameOf(settings.library.romsRoot ?? root), 'bios') : '',
        items: [],
        notices: []
      }
    },
    async importEsde() {
      return {
        gamesUpdated: 0,
        mediaCopied: 0,
        message: 'Importing from ES-DE is not available on Android yet.'
      }
    },

    // --- launching --------------------------------------------------------------------------------------
    async launchGame(id, options) {
      await ready
      const game = requireGame(id)
      const title = game.user.titleOverride || game.title
      if (!game.installed)
        return launchFailed(id, { kind: 'file-missing', message: `${title} is not installed.` })
      // PlayOut is in front, so whatever was started before is no longer being played.
      if (state.running) endSession()

      const packageName = androidPackageOf(game)
      if (packageName) {
        try {
          await native('launchApp', { packageName })
        } catch (err) {
          return launchFailed(id, { kind: 'failed', message: (err as Error).message })
        }
        return { ok: true, startedAt: beginSession(game) }
      }

      if (game.launch.kind !== 'emulator' || !game.romPath)
        return launchFailed(id, {
          kind: 'failed',
          message: `${title} cannot be started on Android.`
        })
      const system = findSystem(game.launch.systemId)
      if (!system)
        return launchFailed(id, {
          kind: 'failed',
          message: `PlayOut does not know the system "${game.launch.systemId}".`
        })
      if (!system.emulators.length)
        return launchFailed(id, {
          kind: 'emulator-missing',
          message: `There is no Android emulator for ${system.name} yet.`
        })
      await refreshPackages().catch((err) => warn('listApps failed', err))
      const overrides = settings.emulators.overrides
      const command = chooseCommand(
        system,
        game,
        settings.emulators.preferred,
        installedPackages,
        overrides,
        options?.emulatorId
      )
      if (!command)
        return launchFailed(id, {
          kind: 'failed',
          message: `No emulator is set for ${system.name}.`
        })
      const plan = await buildLaunchIntent(command.command, {
        romPath: game.romPath,
        romsRoot: settings.library.romsRoot ?? dirnameOf(dirnameOf(game.romPath)),
        externalRoot: appInfo.externalRoot,
        installed: installedPackages,
        overrides,
        readText: (path) => native('readExternalText', { path, maxBytes: 4096 }).catch(() => null)
      })
      if (!plan.ok) {
        // Name what else would run it: "Install RetroArch or DuckStation".
        const others = [...new Set(system.emulators.flatMap((c) => emulatorsReferenced(c.command)))]
          .slice(0, 3)
          .map(emulatorName)
        const message =
          plan.kind === 'emulator-missing' && others.length > 1
            ? `${plan.message} ${system.name} games also run in ${others
                .filter((n) => n !== emulatorName(plan.emulatorId ?? ''))
                .join(' or ')}.`
            : plan.message
        return launchFailed(id, {
          kind: plan.kind,
          message,
          ...(plan.emulatorId ? { emulatorId: plan.emulatorId } : {})
        })
      }
      try {
        await native('launchIntent', plan.spec)
      } catch (err) {
        return launchFailed(id, {
          kind: 'failed',
          message: `${command.label} could not be started: ${(err as Error).message}`
        })
      }
      log(`launched ${title} with ${command.label}`)
      return { ok: true, startedAt: beginSession(game) }
    },
    async getRunningGame() {
      await ready
      return state.running
        ? { gameId: state.running.gameId, startedAt: state.running.startedAt }
        : null
    },
    async quitRunningGame() {
      return false
    },

    // --- metadata / art ---------------------------------------------------------------------------------
    async refreshMetadata(ids, options) {
      await ready
      const force = options?.force === true
      const targets = (ids ?? [...games.keys()]).filter((id) => {
        const game = games.get(id)
        if (!game || game.source !== 'rom' || !game.installed) return false
        if (ids || force) return true
        return !game.media.cover
      })
      return { queued: queueArt(targets) }
    },
    async searchMetadata() {
      return []
    },
    async applyMetadata(gameId) {
      await ready
      return view(requireGame(gameId))
    },
    async getAchievements() {
      return null
    },
    async getSteamScreenshots() {
      return null
    },
    async steamWorkshopCheck() {
      return null
    },
    async refreshInstallSize(gameId) {
      await ready
      const game = games.get(gameId)
      return game ? view(game) : null
    },
    async refreshLivePlayers(gameId) {
      await ready
      const game = games.get(gameId)
      return game ? view(game) : null
    },
    async refreshActivePlayers() {
      // Nothing to do on Android.
    },
    async refreshHltbTimes() {
      // Nothing to do on Android.
    },
    async stopHltbTimes() {
      // Nothing to do on Android.
    },
    async setCustomMedia(gameId, kind, filePath) {
      await ready
      const game = requireGame(gameId)
      const customMedia = { ...(game.user.customMedia ?? {}) }
      const name = `custom-${hashShort(game.id)}-${kind}`
      if (filePath === null) {
        delete customMedia[kind]
        await native('deleteMedia', { name }).catch(() => undefined)
        const packageName = androidPackageOf(game)
        const own = packageName ? appMedia(packageName, Date.now()) : {}
        const media = { ...game.media }
        if (kind !== 'logo' && own[kind]) media[kind] = own[kind]
        else delete media[kind]
        game.media = media
        if (!packageName && kind === 'cover') queueArt([game.id])
      } else {
        const url = await native('importMedia', { path: filePath, name })
        customMedia[kind] = filePath
        // The file keeps its name when replaced: the query makes the page load the new picture.
        game.media = { ...game.media, [kind]: `${url}?v=${Date.now()}` }
      }
      game.user = { ...game.user, customMedia }
      if (!Object.keys(customMedia).length) delete game.user.customMedia
      saveLibrary()
      changed('metadata', [gameId])
      return view(game)
    },
    async getGameRecomps() {
      return null
    },
    async checkRecompUpdates() {
      return {}
    },
    async browseRecomps() {
      return { ...(await base.browseRecomps()), titles: [] }
    },
    async getRecompSettings() {
      return { ...(await base.getRecompSettings()), rows: [] }
    },
    async getVrMods() {
      return { ...(await base.getVrMods()), mods: [] }
    },
    async getPcSaves() {
      return null
    },
    // A game page asks these for every game: there is nothing to offer here, said without an error in the log.
    async peerPartyStatus(gameId) {
      return {
        gameId,
        supported: false,
        checking: false,
        services: [],
        blocked: 'no-exe',
        reason: NOT_ON_ANDROID,
        antiCheat: [],
        exe: null,
        installedVersion: null,
        busy: null,
        running: false
      }
    },
    async isCoopHandlerExtracted() {
      return false
    },
    async upgradeStatus() {
      throw new Error(NOT_ON_ANDROID)
    },
    async runUpgrade() {
      throw new Error(NOT_ON_ANDROID)
    },
    async getCoopPlan() {
      throw new Error(NOT_ON_ANDROID)
    },
    async playCoop() {
      throw new Error(NOT_ON_ANDROID)
    },
    async steamDlc() {
      throw new Error(NOT_ON_ANDROID)
    },
    async setSteamDlc() {
      throw new Error(NOT_ON_ANDROID)
    },
    async installGame() {
      throw new Error(NOT_ON_ANDROID)
    },
    async playWithPeerParty() {
      throw new Error(NOT_ON_ANDROID)
    },
    async launchRecomp() {
      throw new Error(NOT_ON_ANDROID)
    },
    async streamGame() {
      throw new Error(NOT_ON_ANDROID)
    },

    // --- settings -------------------------------------------------------------------------------------------
    async getSettings() {
      await ready
      return clone(settings)
    },
    async updateSettings(patch) {
      await ready
      return clone(applySettings(patch))
    },
    // The sign-in art and metadata services, and RetroAchievements, are not wired up on Android: nothing is ever
    // reported as signed in or checked (the mock underneath would pretend).
    async testCredentials() {
      return { status: 'unchecked', message: NOT_ON_ANDROID }
    },
    async getIgdbLoginStatus() {
      return { rejected: false }
    },
    async getRetroAchievementsStatus() {
      return { state: 'signed-out', revision: 0 }
    },
    async syncRetroAchievements() {
      return { state: 'signed-out', revision: 0 }
    },
    async chooseFolder() {
      return native('pickFolder')
    },
    async chooseFile(options) {
      const extensions = (options?.filters ?? []).flatMap((f) => f.extensions)
      const images = extensions.some((e) => /^(png|jpe?g|webp|gif|bmp)$/i.test(e))
      return native('pickFile', images ? { mimeTypes: ['image/*'] } : {})
    },

    // --- system -----------------------------------------------------------------------------------------------
    async getSystemStatus() {
      return refreshStatus()
    },
    async setVolume(level) {
      await native('setVolume', { level })
      void refreshStatus()
    },
    async setMuted(muted) {
      await native('setMuted', { muted })
      void refreshStatus()
    },
    async setBrightness(percent) {
      await native('setBrightness', { percent })
      void refreshStatus()
    },
    async setPowerMode() {
      // Nothing to do on Android.
    },
    async powerAction(action) {
      // There is no window to close and no machine to switch off from an app: Exit goes back to the system's home.
      if (action === 'exit' || action === 'minimize') await native('moveToBack')
    },
    async openWindowsSettings(page) {
      await native('openSettings', { page })
    },
    async getPerfSample() {
      const memory = await native('getMemory').catch(() => null)
      return {
        cpuPercent: null,
        memoryUsedMb: memory?.usedMb ?? null,
        memoryTotalMb: memory?.totalMb ?? null,
        gpuPercent: null,
        updatedAt: nowIso()
      }
    },
    async getAppInfo() {
      await ready
      return {
        name: 'PlayOut',
        version: appInfo.version,
        userDataPath: appInfo.filesDir,
        documentsPath: appInfo.externalRoot,
        isPackaged: true,
        platform: 'android'
      }
    },
    async setFullscreen() {
      // Nothing to do on Android.
    },
    async isFullscreen() {
      return true
    },
    async openExternal(url) {
      await native('openUrl', { url })
    },
    async openPath() {
      // Nothing to do on Android.
    },
    async showItemInFolder() {
      // Nothing to do on Android.
    },
    async openFolders(paths) {
      return { opened: [], missing: paths }
    },
    async showTouchKeyboard() {
      await native('showKeyboard').catch(() => undefined)
    },
    async getMediaSession() {
      return null
    },
    async getDisplayStatus() {
      return null
    },

    // --- updates: a new APK is installed by hand from the releases page -----------------------------------------
    async getUpdateStatus() {
      await ready
      return updateStatus()
    },
    async checkForUpdates() {
      await ready
      return updateStatus()
    },
    async downloadUpdate() {
      await ready
      return updateStatus()
    },
    async installUpdate() {
      await ready
      return updateStatus()
    },

    // --- events ---------------------------------------------------------------------------------------------------
    on(event, listener) {
      return emitter.on(event, listener)
    }
  }

  log('Android API ready')
  return api
}
