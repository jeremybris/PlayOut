import { spawn as nodeSpawn, type ChildProcess, type SpawnOptions } from 'child_process'
import { closeSync, mkdirSync, openSync, promises as fs, writeFileSync } from 'fs'
import { isAbsolute, join, resolve } from 'path'
import {
  PEERPARTY_FOLDER,
  PEERPARTY_OFFLINE_FOLDER,
  splitScreenPlan,
  type OfflineModeStatus,
  type OfflinePlayOutcome,
  type PeerPartyCompatible,
  type PeerPartyMode,
  type PeerPartyPlayOptions,
  type PeerPartyProgress,
  type PeerPartyService as PeerPartyServiceId,
  type PeerPartySession,
  type PeerPartySessionMode,
  type PeerPartyStatus
} from '../../shared/peerparty'
import {
  chosenOption,
  DEFAULT_OPTION_ID,
  gameWithOption,
  rememberedRun
} from '../../shared/launch-options'
import type { Game, LaunchError, LaunchResult } from '../../shared/types'
import type { EventBus } from '../events'
import { safeHandoffDir } from '../launcher/launcher'
import type { ProcessInfo } from '../launcher/process-monitor'
import type { LauncherService } from '../launcher/types'
import type { Logger } from '../logger'
import { AntiCheatScanError, nodeFsIo, scanAntiCheat, type FsIo } from '../upgrades/anticheat'
import {
  offlineFallsThrough,
  peerPartyEligibility,
  type EligibilityPurpose,
  type PeerPartyProbe,
  type PeerPartyVerdict
} from './eligibility'
import { nodeExeIo, resolvePeerPartyExe, type ExeIo } from './exe'
import { buildPeerPartyCommand, peerPartyFailure, type PeerPartyCommand } from './launch'
import {
  ensureOfflinePeerParty,
  offlineInstalled,
  offlinePrograms,
  readOfflineRecord
} from './offline-release'
import { DATA_DIR_NAME, ensurePortablePrefs } from './prefs'
import { ensurePeerParty, peerPartyAsset, readInstallRecord } from './release'
import { scanNetworkServices } from './scan'
import { tMain } from '../i18n'

/**
 * PeerParty (LAN play for games without it, and split-screen: several copies of the game on this PC, joined over the
 * same LAN hook): which installed games may be started through it, starting one (PeerParty is downloaded or updated
 * first) and the session while it runs. Both modes use the same list of games and one session at a time. Offline Mode
 * (Settings > Library) starts every PC game without anti-cheat through another build, code-reviewer-x/PeerParty's
 * nightly (offline-release.ts, its own folder), from Play (playOffline); it shares the one session at a time.
 */

export interface PeerPartyService {
  status(gameId: string): Promise<PeerPartyStatus>
  /** Start the game through PeerParty: LAN play (the default) or split-screen with one player per controller. */
  play(gameId: string, options?: PeerPartyPlayOptions): Promise<LaunchResult>
  /**
   * The overlay's Close game for a split-screen session of `gameId`: PeerParty's window is asked to close (it gives
   * every copy a few seconds to save), and the launcher ends whatever is left after that. Null when no split-screen
   * session of the game runs (the launcher's own stop applies).
   */
  stop(gameId: string): Promise<boolean> | null
  /** Filters > L.A.N. Party: the games offered PeerParty now; starts a background check of unscanned folders. */
  compatible(): Promise<PeerPartyCompatible>
  session(): PeerPartySession | null
  /**
   * Play with Offline Mode on: starts the game through Offline Mode's PeerParty (downloaded first when it is not
   * there), or answers that the launcher should start it normally (anti-cheat, an unknown answer, no program, another
   * PeerParty running …), with a notice saying why when the user should know.
   */
  playOffline(gameId: string, options?: { launchOptionId?: string }): Promise<OfflinePlayOutcome>
  /** Offline Mode's PeerParty: downloaded or not, a download running, the last failure. */
  offlineStatus(): Promise<OfflineModeStatus>
  /**
   * Downloads Offline Mode's PeerParty, or looks for a newer nightly build (at most daily unless `force`); every step
   * is sent as 'peerparty:offline'. A newer build waits while a PeerParty of ours runs.
   */
  refreshOffline(options?: { force?: boolean }): Promise<OfflineModeStatus>
  dispose(): void
}

export interface PeerPartyServiceDeps {
  library: {
    getGame(id: string): Game | undefined
    getGameView?(id: string): Game | undefined
    /** Every game of the library (Filters > L.A.N. Party). */
    games?(): Game[]
  }
  /** `launch`: an Offline Mode start PeerParty refused or failed early starts the game normally through it. */
  launcher: Pick<LauncherService, 'running' | 'track'> &
    Partial<Pick<LauncherService, 'stop' | 'launch'>>
  events: EventBus
  log: Logger
  userData: string
  /** Every running process (busy check, Steam check). */
  processes(): Promise<ProcessInfo[]>
  /** Why the game must not start now (an Upgrade menu action), else null. */
  launchBlocked?(game: Game): string | null
  /** Opens a URL with the shell (steam://open/main). */
  openExternal(url: string): Promise<void>
  fetch?: typeof fetch
  io?: { fs?: FsIo; exe?: ExeIo }
  spawn?: (file: string, args: string[], options: SpawnOptions) => ChildProcess
  sleep?: (ms: number) => Promise<void>
  /** Tests: replace the folder scan. */
  probe?: (game: Game) => Promise<PeerPartyProbe>
  /** Tests: replace the anti-cheat scan made again before every start. */
  probeAntiCheat?: (game: Game) => Promise<AntiCheatProbe>
  /** The system PeerParty runs on (default: this one): which build is downloaded, and how processes are named. */
  platform?: NodeJS.Platform
  /**
   * Windows: ask PeerParty (pid) to close its session window, as its own Close button does. Default: `taskkill /PID`
   * without /F (a close message to its windows). Not used on Linux, where PeerParty takes SIGTERM as a crash and
   * dies at once without closing its copies: there the copies themselves are signalled (see `signal`).
   */
  closeGently?: (pid: number) => Promise<void>
  /** Linux: send a signal to one process (default process.kill, a process already gone is ignored). */
  signal?: (pid: number, signal: NodeJS.Signals) => void
  /** Whether Offline Mode is on (Settings > Library, on a system that has it). Default: off. */
  offlineMode?(): boolean
  /** Before an Offline Mode start, as before a normal one (PC Saves): an error refuses the start. */
  beforeGameLaunch?(game: Game, context: { streamed: boolean }): Promise<LaunchError | null>
}

/** The anti-cheat part of a folder scan. */
export type AntiCheatProbe = Pick<
  PeerPartyProbe,
  'antiCheat' | 'antiCheatComplete' | 'antiCheatError'
>

/** Bumped when the scan's rules change, so older cached answers are scanned again. */
export const SCAN_VERSION = 1
/** A scan taking longer than this is noted in the log. */
const SCAN_SLOW_MS = 30_000
const STEAM_WAIT_MS = 60_000
/** A PeerParty that exits this soon with an error failed to start the game. */
const EARLY_EXIT_MS = 20_000
/** The most split-screen copies PeerParty 1.x runs (2.0 runs 16). */
const LEGACY_MAX_PLAYERS = 4
/** How long a split-screen session gets to close by itself (PeerParty gives its copies 6 s to save) before it is ended. */
export const SPLIT_CLOSE_MS = 12_000

/** Windows: asks a process to close without forcing it, its windows get a close message. */
function defaultCloseGently(pid: number): Promise<void> {
  return new Promise<void>((resolve) => {
    const child = nodeSpawn('taskkill', ['/PID', String(pid)], {
      windowsHide: true,
      stdio: 'ignore'
    })
    child.once('error', () => resolve())
    child.once('exit', () => resolve())
  })
}

function defaultSignal(pid: number, signal: NodeJS.Signals): void {
  try {
    process.kill(pid, signal)
  } catch {
    /* already gone */
  }
}

/**
 * Every process below `root` in the list (children, their children, …), each once, `root` itself left out. PeerParty
 * on Linux starts each copy in a process group of its own, so the copies are found by parent, not by group.
 */
export function descendantsOf(list: ProcessInfo[], root: number): ProcessInfo[] {
  const byParent = new Map<number, ProcessInfo[]>()
  for (const p of list)
    if (p.parentPid !== null && p.pid !== p.parentPid)
      byParent.set(p.parentPid, [...(byParent.get(p.parentPid) ?? []), p])
  const out: ProcessInfo[] = []
  const seen = new Set<number>([root])
  const queue = [root]
  while (queue.length) {
    for (const child of byParent.get(queue.shift()!) ?? []) {
      if (seen.has(child.pid)) continue
      seen.add(child.pid)
      out.push(child)
      queue.push(child.pid)
    }
  }
  return out
}

interface CacheEntry {
  key: string
  services: PeerPartyServiceId[]
  antiCheat: string[]
  acComplete: boolean
  acError?: boolean
  exe: string | null
  sdkComplete: boolean
  at: string
}

const defaultSleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms))

const errorText = (err: unknown): string => (err instanceof Error ? err.message : String(err))

export function createPeerPartyService(deps: PeerPartyServiceDeps): PeerPartyService {
  const { log, events } = deps
  const root = join(deps.userData, PEERPARTY_FOLDER)
  const platform = deps.platform ?? process.platform
  const asset = peerPartyAsset(platform)
  const exePath = join(root, asset.name)
  /** Process names a PeerParty of ours may run under (the AppImage's own name, or its program inside). */
  const processNames = new Set(
    [asset.name, platform === 'linux' ? 'peerparty' : '']
      .filter(Boolean)
      .map((n) => n.toLowerCase())
  )
  // Offline Mode's own PeerParty (offline-release.ts), its portable data and logs: apart from the LAN copy's.
  const offlineRoot = join(deps.userData, PEERPARTY_OFFLINE_FOLDER)
  const offlineExePaths = offlinePrograms(platform).map((f) => join(offlineRoot, f).toLowerCase())
  const offlineDataDir = join(offlineRoot, DATA_DIR_NAME)
  const offlineLogsDir = join(offlineRoot, 'logs')
  const offlineOn = (): boolean => deps.offlineMode?.() ?? false
  const closeGently = deps.closeGently ?? defaultCloseGently
  const signal = deps.signal ?? defaultSignal
  const dataDir = join(root, DATA_DIR_NAME)
  const logsDir = join(root, 'logs')
  const cacheFile = join(root, 'scan-cache.json')
  const fsIo = deps.io?.fs ?? nodeFsIo
  const exeIo = deps.io?.exe ?? nodeExeIo
  const spawn = deps.spawn ?? nodeSpawn
  const sleep = deps.sleep ?? defaultSleep

  let current: { session: PeerPartySession; game: Game; child: ChildProcess } | null = null
  const progress = new Map<string, PeerPartyProgress>()
  let installedVersion: string | null = null
  let disposed = false
  /** The game being started through PeerParty now: one start at a time, for every game. */
  let starting: Game | null = null
  /** Offline Mode's PeerParty as last read from its folder, a download or check running, the last failure. */
  let offlineInfo: Omit<OfflineModeStatus, 'progress' | 'error'> = {
    installed: false,
    name: null,
    commit: null,
    checkedAt: null
  }
  let offlineProgress: PeerPartyProgress | null = null
  let offlineError: string | null = null
  /** A Play waiting for Offline Mode's PeerParty to download: its game gets the download's progress too. */
  let offlineWaiter: string | null = null

  const cache = new Map<string, CacheEntry>()
  let cacheLoaded: Promise<void> | null = null
  const loadCache = (): Promise<void> =>
    (cacheLoaded ??= (async () => {
      try {
        const value = JSON.parse(await fs.readFile(cacheFile, 'utf8')) as {
          v?: unknown
          entries?: Record<string, CacheEntry>
        }
        if (value?.v === SCAN_VERSION && value.entries && typeof value.entries === 'object')
          for (const [id, e] of Object.entries(value.entries)) cache.set(id, e)
      } catch {
        /* no cache yet */
      }
      installedVersion = (await readInstallRecord(root))?.tag ?? null
    })())
  let saveTimer: ReturnType<typeof setTimeout> | null = null
  const saveCache = (): void => {
    if (saveTimer || disposed) return
    saveTimer = setTimeout(() => {
      saveTimer = null
      void fs
        .mkdir(root, { recursive: true })
        .then(() => fs.writeFile(cacheFile, cacheText()))
        .catch((err) => log.warn(`PeerParty: scan cache not saved: ${errorText(err)}`))
    }, 1000)
  }
  const cacheText = (): string =>
    JSON.stringify({ v: SCAN_VERSION, entries: Object.fromEntries(cache) })

  const view = (id: string): Game | undefined =>
    deps.library.getGameView?.(id) ?? deps.library.getGame(id)

  /** What identifies a scanned folder: its path and change time, and the program's size and change time. */
  async function cacheKey(installDir: string, exe: string | null): Promise<string> {
    const dir = await fs.stat(installDir).catch(() => null)
    const file = exe ? await fs.stat(exe).catch(() => null) : null
    return [installDir, dir?.mtimeMs ?? 0, exe ?? '', file?.size ?? 0, file?.mtimeMs ?? 0].join('|')
  }

  async function realAntiCheatProbe(game: Game): Promise<AntiCheatProbe> {
    const installDir = game.installDir!
    try {
      const scan = await scanAntiCheat(installDir, fsIo)
      return { antiCheat: scan.names, antiCheatComplete: scan.complete }
    } catch (err) {
      if (!(err instanceof AntiCheatScanError))
        log.warn(`PeerParty: anti-cheat scan of ${installDir}: ${errorText(err)}`)
      return { antiCheat: [], antiCheatComplete: false, antiCheatError: true }
    }
  }
  const antiCheatProbe =
    deps.probeAntiCheat ?? (deps.probe ? (g: Game) => deps.probe!(g) : realAntiCheatProbe)

  async function realProbe(game: Game): Promise<PeerPartyProbe> {
    const installDir = game.installDir!
    const exe = await resolvePeerPartyExe(game, exeIo).catch(() => null)
    const ac = await antiCheatProbe(game)
    const net = await scanNetworkServices({ installDir, exe, source: game.source }, fsIo, log)
    return { ...ac, exe, services: net.services, sdkComplete: net.complete }
  }

  const probeOf = (e: CacheEntry): PeerPartyProbe => ({
    antiCheat: e.antiCheat,
    antiCheatComplete: e.acComplete,
    ...(e.acError ? { antiCheatError: true } : {}),
    exe: e.exe,
    services: e.services
  })

  // One scan at a time; a game asked for again while queued shares the queued scan.
  let queue: Promise<unknown> = Promise.resolve()
  const scanning = new Map<string, Promise<CacheEntry>>()
  function scan(game: Game): Promise<CacheEntry> {
    const running = scanning.get(game.id)
    if (running) return running
    const work = queue.then(async () => {
      // A long scan is only logged: the game page shows "checking" until the real answer is sent.
      const timer = setTimeout(
        () => log.info(`PeerParty: scanning ${game.installDir} takes long`),
        SCAN_SLOW_MS
      )
      try {
        const p = await (deps.probe ?? realProbe)(game)
        const entry: CacheEntry = {
          key: await cacheKey(game.installDir!, p.exe),
          services: p.services,
          antiCheat: p.antiCheat,
          acComplete: p.antiCheatComplete,
          ...(p.antiCheatError ? { acError: true } : {}),
          exe: p.exe,
          sdkComplete: p.sdkComplete ?? true,
          at: new Date().toISOString()
        }
        cache.set(game.id, entry)
        saveCache()
        return entry
      } finally {
        clearTimeout(timer)
      }
    })
    const done = work.finally(() => scanning.delete(game.id))
    queue = done.catch(() => {})
    scanning.set(game.id, done)
    return done
  }

  function busyProgress(gameId: string): PeerPartyProgress | null {
    const mine = progress.get(gameId)
    if (mine && mine.phase !== 'done' && mine.phase !== 'failed') return mine
    for (const p of progress.values())
      if (p.gameId === null && p.phase !== 'done' && p.phase !== 'failed') return p
    return null
  }

  function toStatus(
    gameId: string,
    verdict: PeerPartyVerdict,
    checking: boolean,
    offline: PeerPartyStatus['offline'] = null
  ): PeerPartyStatus {
    return {
      gameId,
      supported: !checking && verdict.blocked === null && !verdict.needsScan,
      checking,
      services: verdict.services,
      blocked: verdict.blocked,
      reason: verdict.reason,
      antiCheat: verdict.antiCheat,
      exe: verdict.exe,
      installedVersion,
      busy: busyProgress(gameId),
      running: current?.session.gameId === gameId,
      offline
    }
  }

  async function emitStatus(gameId: string): Promise<void> {
    if (disposed) return
    try {
      events.emit('peerparty:status', await status(gameId, false))
    } catch (err) {
      log.warn(`PeerParty: status of ${gameId}: ${errorText(err)}`)
    }
  }

  /** The cached verdict when its key still holds, else null. */
  async function cachedVerdict(
    game: Game,
    purpose: EligibilityPurpose = 'lan'
  ): Promise<PeerPartyVerdict | null> {
    const entry = cache.get(game.id)
    if (!entry || !entry.key) return null
    if ((await cacheKey(game.installDir!, entry.exe)) !== entry.key) return null
    return peerPartyEligibility(game, probeOf(entry), purpose)
  }

  /**
   * The program Offline Mode starts for the launch option Play uses: the verdict's for the game's own launch, else the
   * option's own program when PeerParty can start it (inside the game folder, an .exe), else null. resolvePeerPartyExe
   * falls back to the folder's main program; that other program must never start in place of the one picked.
   */
  async function offlineProgram(
    run: Game,
    optionId: string,
    verdictExe: string | null
  ): Promise<string | null> {
    if (optionId === DEFAULT_OPTION_ID) return verdictExe
    const own = run.launch.kind === 'exec' ? run.launch.file : run.exePath
    const dir = run.installDir
    if (!own || !dir) return null
    const exe = await resolvePeerPartyExe(run, exeIo).catch(() => null)
    if (!exe) return null
    const full = isAbsolute(own) ? resolve(own) : resolve(dir, own)
    return resolve(exe).toLowerCase() === full.toLowerCase() ? exe : null
  }

  /** A "through Offline Mode" status checked against what Play does now (see playOffline). */
  async function offlineNow(
    game: Game,
    offline: NonNullable<PeerPartyStatus['offline']>
  ): Promise<PeerPartyStatus['offline']> {
    const no = (reason: string): PeerPartyStatus['offline'] => ({
      through: false,
      checking: false,
      reason
    })
    if (current && current.session.gameId !== game.id)
      return no(
        tMain('mainPeerParty.offline.alreadyRunningOther', { title: current.session.title })
      )
    const chosen = chosenOption(game, {})
    // A tool starts as a tool, with no notice (as playOffline).
    if ('error' in chosen || !chosen.isPlay) return null
    if (chosen.id === DEFAULT_OPTION_ID) return offline
    const run = gameWithOption(game, chosen, { streamed: true })
    return (await offlineProgram(run, chosen.id, null))
      ? offline
      : no(tMain('mainPeerParty.blocked.noExe'))
  }

  async function status(gameId: string, startScan = true): Promise<PeerPartyStatus> {
    await loadCache()
    const game = view(gameId)
    if (!game)
      return toStatus(
        gameId,
        {
          blocked: 'not-installed',
          reason: tMain('mainPeerParty.notInLibrary'),
          services: [],
          antiCheat: [],
          exe: null,
          needsScan: false
        },
        false
      )
    let needScan = false
    let lan: { verdict: PeerPartyVerdict; checking: boolean }
    const first = peerPartyEligibility(game)
    if (!first.needsScan) lan = { verdict: first, checking: false }
    else {
      const cached = await cachedVerdict(game)
      if (cached) lan = { verdict: cached, checking: false }
      else {
        lan = { verdict: first, checking: true }
        needScan = true
      }
    }
    // Offline Mode: whether Play starts the game through it (a game without multiplayer is scanned too).
    let offline: PeerPartyStatus['offline'] = null
    if (offlineOn()) {
      const quick = peerPartyEligibility(game, undefined, 'offline')
      if (offlineFallsThrough(quick.blocked)) offline = null
      else if (!quick.needsScan) offline = { through: false, checking: false, reason: quick.reason }
      else {
        const cached = await cachedVerdict(game, 'offline')
        if (cached)
          offline = { through: cached.blocked === null, checking: false, reason: cached.reason }
        else {
          offline = { through: false, checking: true, reason: null }
          needScan = true
        }
      }
      // What Play would really do now (as playOffline): another PeerParty running, or the remembered launch option.
      if (offline?.through) offline = await offlineNow(game, offline)
    }
    if (needScan && startScan)
      void scan(game)
        .then(() => emitStatus(gameId))
        .catch((err) => log.warn(`PeerParty: scan of ${game.title}: ${errorText(err)}`))
    return toStatus(gameId, lan.verdict, lan.checking, offline)
  }

  /**
   * The verdict for a start: scans the folder now when no valid answer is cached. With a cached answer the folder is
   * still checked for anti-cheat again, since an update can add anti-cheat in a subfolder without changing the key.
   */
  async function verdictForPlay(
    game: Game,
    purpose: EligibilityPurpose = 'lan'
  ): Promise<PeerPartyVerdict> {
    await loadCache()
    const first = peerPartyEligibility(game, undefined, purpose)
    if (!first.needsScan) return first
    const entry = cache.get(game.id)
    if (!(await cachedVerdict(game, purpose)) || !entry)
      return peerPartyEligibility(game, probeOf(await scan(game)), purpose)
    const ac = await antiCheatProbe(game)
    const fresh: CacheEntry = {
      ...entry,
      antiCheat: ac.antiCheat,
      acComplete: ac.antiCheatComplete,
      at: new Date().toISOString()
    }
    delete fresh.acError
    if (ac.antiCheatError) fresh.acError = true
    if (cache.get(game.id) === entry) {
      cache.set(game.id, fresh)
      saveCache()
    }
    return peerPartyEligibility(game, probeOf(fresh), purpose)
  }

  /** The verdict known without a new scan (the quick checks, else a cached scan), or null when a scan is needed. */
  async function knownVerdict(game: Game): Promise<PeerPartyVerdict | null> {
    const first = peerPartyEligibility(game)
    if (!first.needsScan) return first
    return cachedVerdict(game)
  }

  const offered = (v: PeerPartyVerdict): boolean => v.blocked === null && !v.needsScan

  /** The background check of unscanned folders, while it runs. */
  let sweep: Promise<void> | null = null
  /** The list was asked for again while a sweep ran (a game installed meanwhile): look again when it ends. */
  let sweepAgain = false

  async function compatibleNow(): Promise<{ ids: string[]; unscanned: Game[] }> {
    await loadCache()
    const ids: string[] = []
    const unscanned: Game[] = []
    for (const raw of deps.library.games?.() ?? []) {
      const game = view(raw.id) ?? raw
      const verdict = await knownVerdict(game).catch(() => null)
      if (!verdict) unscanned.push(game)
      else if (offered(verdict)) ids.push(game.id)
    }
    return { ids, unscanned }
  }

  /**
   * Scans the folders never scanned (or changed since), one game at a time: each scan waits for the one before it, so
   * a start pressed meanwhile (verdictForPlay) waits for one scan at most, never the whole sweep.
   */
  function startSweep(games: Game[]): void {
    if (disposed) return
    if (sweep) {
      sweepAgain = true
      return
    }
    sweep = (async () => {
      for (const game of games) {
        if (disposed) return
        // Asked again: the game may have been uninstalled or rescanned (a game page opened) meanwhile.
        const now = view(game.id)
        if (!now || (await knownVerdict(now).catch(() => null))) continue
        try {
          await scan(now)
        } catch (err) {
          log.warn(`PeerParty: scan of ${now.title}: ${errorText(err)}`)
          continue
        }
        await emitStatus(now.id)
      }
    })().finally(() => {
      sweep = null
      if (disposed) return
      // Asked again during the sweep (a game installed meanwhile): games still unscanned get a sweep of their own,
      // which reports when it ends; otherwise the list is sent now.
      const again = sweepAgain
      sweepAgain = false
      void (again ? compatible() : compatibleNow().then(({ ids }) => ({ ids, scanning: false })))
        .then(({ ids, scanning }) => {
          if (!scanning && !disposed) events.emit('peerparty:compatible', { ids, scanning: false })
        })
        .catch((err) => log.warn(`PeerParty: compatible games: ${errorText(err)}`))
    })
  }

  async function compatible(): Promise<PeerPartyCompatible> {
    const { ids, unscanned } = await compatibleNow()
    if (unscanned.length) startSweep(unscanned)
    return { ids, scanning: !!sweep }
  }

  function setProgressAll(p: PeerPartyProgress): void {
    progress.set(p.gameId ?? '', p)
    if (!disposed) events.emit('peerparty:progress', p)
  }

  /**
   * Whether a PeerParty of ours runs that this PlayOut did not start (one left running when PlayOut was restarted);
   * null when the process list could not be read. A peerparty.exe whose path the list does not give counts as ours.
   */
  async function strayPeerParty(): Promise<boolean | null> {
    try {
      const list = await deps.processes()
      const ours = exePath.toLowerCase()
      // An AppImage runs from a mount of its own (/tmp/.mount_…), so on Linux its name counts even with a path.
      // Offline Mode's PeerParty is ours too (its launcher and, on Linux, the Windows build beside it).
      const found = list.some(
        (p) =>
          p.pid !== current?.child.pid &&
          (p.path
            ? p.path.toLowerCase() === ours ||
              offlineExePaths.includes(p.path.toLowerCase()) ||
              (platform === 'linux' && processNames.has(p.name.toLowerCase()))
            : processNames.has(p.name.toLowerCase()))
      )
      return found
    } catch {
      return null
    }
  }

  async function busy(): Promise<boolean> {
    if (current) return true
    // Unknown: assume one runs, so neither the exe nor its settings are replaced under it.
    return (await strayPeerParty()) ?? true
  }

  async function ensureSteam(game: Game): Promise<void> {
    if (game.source !== 'steam') return
    const steamName = platform === 'win32' ? 'steam.exe' : 'steam'
    const steamRuns = async (): Promise<boolean> =>
      (await deps.processes().catch(() => [] as ProcessInfo[])).some(
        (p) => p.name.toLowerCase() === steamName
      )
    if (await steamRuns()) return
    log.info(`PeerParty: starting Steam before ${game.title}`)
    await deps
      .openExternal('steam://open/main')
      .catch((err) => log.warn(`Steam: ${errorText(err)}`))
    const deadline = Date.now() + STEAM_WAIT_MS
    while (Date.now() < deadline) {
      await sleep(1000)
      if (await steamRuns()) {
        await sleep(3000)
        return
      }
    }
    log.warn('PeerParty: Steam did not start in time; starting the game anyway')
  }

  const failed = (message: string): LaunchResult => ({
    ok: false,
    error: { kind: 'failed', message }
  })

  async function play(gameId: string, options?: PeerPartyPlayOptions): Promise<LaunchResult> {
    const game = view(gameId)
    if (!game) return failed(tMain('mainPeerParty.notInLibrary'))
    if (current)
      return failed(tMain('mainPeerParty.alreadyRunning', { title: current.session.title }))
    // One start at a time for every game: two would download PeerParty at once and both start a game.
    if (starting) return failed(tMain('mainPeerParty.alreadyStarting', { title: starting.title }))
    if (busyProgress(gameId)?.gameId === gameId)
      return failed(tMain('mainPeerParty.alreadyStartingThis', { title: game.title }))
    starting = game
    try {
      return await start(game, options?.mode ?? 'lan', options?.pads ?? 0)
    } finally {
      starting = null
    }
  }

  async function start(game: Game, mode: PeerPartyMode, pads: number): Promise<LaunchResult> {
    const gameId = game.id
    // Split-screen: one player per controller (2 at least, the game's maximum at most), decided now.
    let split = mode === 'split' ? splitScreenPlan(pads, game) : null
    const setProgress = (p: PeerPartyProgress): void =>
      setProgressAll(p.gameId === gameId ? { ...p, mode } : p)
    setProgress({ gameId, phase: 'checking', message: tMain('mainPeerParty.checking') })
    try {
      if (await strayPeerParty()) throw new Error(tMain('mainPeerParty.busy'))
      const verdict = await verdictForPlay(game)
      if (verdict.blocked || !verdict.exe)
        throw new Error(
          tMain('mainPeerParty.notOffered', {
            title: game.title,
            reason: verdict.reason ?? 'unknown'
          })
        )
      // The remembered launch option's program when it is one PeerParty can start (inside the scanned game folder).
      const { run, optionId } = rememberedRun(game)
      const optionExe =
        run === game ? null : await resolvePeerPartyExe(run, exeIo).catch(() => null)
      const gameExe = optionExe ?? verdict.exe
      const { tag } = await ensurePeerParty(
        {
          dir: root,
          platform,
          log,
          busy,
          onProgress: setProgress,
          ...(deps.fetch ? { fetch: deps.fetch } : {})
        },
        { gameId }
      )
      installedVersion = tag
      // A PeerParty before 2.0 (kept when GitHub could not be reached) runs 4 copies at most.
      if (split && /^v?[01]\./i.test(tag) && split.players > LEGACY_MAX_PLAYERS)
        split = { players: LEGACY_MAX_PLAYERS, keyboardMouse: pads < LEGACY_MAX_PLAYERS }
      if (!(await busy())) await ensurePortablePrefs(dataDir, log)
      else await fs.mkdir(dataDir, { recursive: true })
      const blocked = deps.launchBlocked?.(game) ?? null
      if (blocked) throw new Error(blocked)
      await ensureSteam(game)
      setProgress({
        gameId,
        phase: 'starting',
        message: tMain(split ? 'mainPeerParty.startingSplit' : 'mainPeerParty.starting')
      })
      await fs.mkdir(logsDir, { recursive: true })
      const cmd = buildPeerPartyCommand({
        peerPartyExe: exePath,
        logsDir,
        gameExe,
        game: run,
        env: process.env,
        handoffDir: safeHandoffDir,
        ...(split ? { split } : {})
      })
      const result = await spawnTracked({
        game,
        gameExe,
        cmd,
        mode,
        optionId,
        logsDir,
        reason: split ? 'PeerParty split-screen' : 'PeerParty',
        describe: (pid) =>
          `PeerParty ${tag}: started ${game.title} (${gameExe})${
            split
              ? ` in split-screen, ${split.players} players${split.keyboardMouse ? ' (player 1 on keyboard and mouse)' : ''}`
              : ''
          }, pid ${pid}`,
        ...(split ? { players: split.players } : {})
      })
      setProgress({ gameId, phase: 'done' })
      return result
    } catch (err) {
      const message = errorText(err)
      const code = (err as NodeJS.ErrnoException | null)?.code
      const shown =
        code === 'EPERM' || code === 'EACCES' || code === 'ENOENT'
          ? tMain(
              platform === 'win32'
                ? 'mainPeerParty.blockedByWindows'
                : 'mainPeerParty.blockedBySystem',
              { code }
            )
          : message
      log.warn(`PeerParty: ${game.title}: ${message}`)
      setProgress({ gameId, phase: 'failed', message: shown })
      return failed(shown)
    }
  }

  /**
   * Spawns PeerParty detached (its error line goes to a launch log), has the launcher track it as the game, and keeps
   * it as the session until it exits. Throws when it could not be spawned.
   */
  async function spawnTracked(input: {
    game: Game
    gameExe: string
    cmd: PeerPartyCommand
    mode: PeerPartySessionMode
    optionId: string
    logsDir: string
    reason: string
    describe: (pid: number | undefined) => string
    players?: number
  }): Promise<LaunchResult> {
    const { game, gameExe, cmd, mode, optionId } = input
    const launchLog = join(input.logsDir, `launch-${Date.now()}.txt`)
    // A file, not a pipe, takes PeerParty's error line: a pipe broken when PlayOut quits could end it.
    const fd = openSync(launchLog, 'w')
    let child: ChildProcess
    try {
      child = spawn(cmd.file, cmd.args, {
        cwd: cmd.cwd,
        env: cmd.env,
        detached: true,
        windowsHide: false,
        stdio: ['ignore', 'ignore', fd]
      })
      await new Promise<void>((resolve, reject) => {
        child.once('spawn', () => resolve())
        child.once('error', reject)
      })
    } finally {
      closeSync(fd)
    }
    child.on('error', (err) => log.warn(`PeerParty: ${errorText(err)}`))
    child.unref()
    log.info(input.describe(child.pid))
    // PeerParty lives until its last copy exits, so tracking it alone covers every copy of a split-screen session.
    deps.launcher.track(game, child, {
      ...(game.installDir ? { handoffDir: game.installDir } : {}),
      reason: input.reason,
      launched: { optionId, ...(optionId !== DEFAULT_OPTION_ID ? { exe: gameExe } : {}) }
    })
    const startedAt = new Date().toISOString()
    const session: PeerPartySession = {
      gameId: game.id,
      title: game.title,
      startedAt,
      exe: gameExe,
      ...(child.pid !== undefined ? { pid: child.pid } : {}),
      mode,
      ...(input.players !== undefined ? { players: input.players } : {})
    }
    current = { session, game, child }
    events.emit('peerparty:session', { session })
    const spawnedAt = Date.now()
    child.once('exit', (code) => {
      if (current?.child === child) {
        current = null
        if (!disposed) events.emit('peerparty:session', { session: null })
      }
      void onExit(game, launchLog, code, Date.now() - spawnedAt, { mode, optionId })
      // After an Offline Mode session: a newer nightly build waited for it (at most one check a day).
      if (mode === 'offline' && offlineOn() && !disposed)
        void refreshOffline().catch((err) => log.warn(`PeerParty Offline: ${errorText(err)}`))
    })
    return { ok: true, startedAt }
  }

  // --- Offline Mode -------------------------------------------------------------------------------------------

  const offlineSnapshot = (): OfflineModeStatus => ({
    ...offlineInfo,
    progress: offlineProgress,
    error: offlineError
  })

  function emitOffline(): void {
    if (!disposed) events.emit('peerparty:offline', offlineSnapshot())
  }

  async function reloadOfflineInfo(): Promise<void> {
    const [record, installed] = await Promise.all([
      readOfflineRecord(offlineRoot),
      offlineInstalled(offlineRoot, platform)
    ])
    offlineInfo = {
      installed,
      name: installed ? (record?.name ?? null) : null,
      commit: installed ? (record?.commit ?? null) : null,
      checkedAt: record?.checkedAt || null
    }
  }

  /** Every step of an Offline Mode download: Settings' status line, and the game of a Play waiting for it. */
  function onOfflineProgress(p: PeerPartyProgress): void {
    offlineProgress = p.phase === 'done' || p.phase === 'failed' ? null : { ...p, gameId: null }
    emitOffline()
    if (offlineWaiter) setProgressAll({ ...p, gameId: offlineWaiter, mode: 'offline' })
  }

  const offlineDeps = {
    dir: offlineRoot,
    platform,
    log,
    busy,
    onProgress: onOfflineProgress,
    ...(deps.fetch ? { fetch: deps.fetch } : {})
  }

  async function offlineStatus(): Promise<OfflineModeStatus> {
    await reloadOfflineInfo()
    return offlineSnapshot()
  }

  async function refreshOffline(options: { force?: boolean } = {}): Promise<OfflineModeStatus> {
    // A newer build never replaces the one running a game (ensureOfflinePeerParty also checks, for any PeerParty).
    if (current?.session.mode === 'offline') return offlineStatus()
    offlineError = null
    try {
      await ensureOfflinePeerParty(offlineDeps, {
        reason: 'refresh',
        ...(options.force ? { force: true } : {})
      })
    } catch (err) {
      offlineError = errorText(err)
      log.warn(`PeerParty Offline: ${offlineError}`)
    }
    offlineProgress = null
    await reloadOfflineInfo()
    emitOffline()
    return offlineSnapshot()
  }

  const normal = (notice: string | null): OfflinePlayOutcome => ({ kind: 'normal', notice })
  const refused = (message: string): OfflinePlayOutcome => ({
    kind: 'failed',
    result: failed(message)
  })
  const startsNormally = (game: Game, reason: string): string =>
    tMain('mainPeerParty.offline.startedNormally', { title: game.title, reason })

  async function playOffline(
    gameId: string,
    options: { launchOptionId?: string } = {}
  ): Promise<OfflinePlayOutcome> {
    const game = view(gameId)
    if (!game || !offlineOn()) return normal(null)
    if (current) {
      if (current.session.gameId === gameId)
        return refused(tMain('mainPeerParty.alreadyRunning', { title: current.session.title }))
      return normal(
        startsNormally(
          game,
          tMain('mainPeerParty.offline.alreadyRunningOther', { title: current.session.title })
        )
      )
    }
    if (starting) {
      if (starting.id === gameId)
        return refused(tMain('mainPeerParty.alreadyStartingThis', { title: game.title }))
      // Another game being started through PeerParty: this one starts normally, as with one running (above).
      return normal(
        startsNormally(game, tMain('mainPeerParty.alreadyStarting', { title: starting.title }))
      )
    }
    // Running already (started normally): the launcher answers as it always does.
    if (deps.launcher.running()?.gameId === gameId) return normal(null)
    const chosen = chosenOption(game, options)
    // A launch option gone is the launcher's to report; a tool starts as a tool.
    if ('error' in chosen || !chosen.isPlay) return normal(null)
    // PeerParty starts the game's program, so Steam's launch-option menu never applies (as rememberedRun).
    const run = gameWithOption(game, chosen, { streamed: true })
    starting = game
    try {
      return await startOffline(game, run, chosen.id)
    } finally {
      starting = null
    }
  }

  async function startOffline(
    game: Game,
    run: Game,
    optionId: string
  ): Promise<OfflinePlayOutcome> {
    const gameId = game.id
    const setProgress = (p: Omit<PeerPartyProgress, 'gameId'>): void =>
      setProgressAll({ ...p, gameId, mode: 'offline' })
    const finish = (outcome: OfflinePlayOutcome): OfflinePlayOutcome => {
      setProgress(
        outcome.kind === 'failed'
          ? { phase: 'failed', message: outcome.result.error?.message ?? '' }
          : { phase: 'done' }
      )
      return outcome
    }
    setProgress({ phase: 'checking', message: tMain('mainPeerParty.checking') })
    try {
      const verdict = await verdictForPlay(game, 'offline')
      if (verdict.blocked) {
        if (offlineFallsThrough(verdict.blocked)) return finish(normal(null))
        log.info(`PeerParty Offline: ${game.title} starts normally: ${verdict.reason}`)
        return finish(normal(startsNormally(game, verdict.reason ?? '')))
      }
      // The chosen launch option's own program; one PeerParty cannot start is no reason to start another program.
      const gameExe = await offlineProgram(run, optionId, verdict.exe)
      if (!gameExe) {
        log.info(`PeerParty Offline: ${game.title} starts normally: no program found`)
        return finish(normal(startsNormally(game, tMain('mainPeerParty.blocked.noExe'))))
      }
      if (await strayPeerParty())
        return finish(normal(startsNormally(game, tMain('mainPeerParty.offline.busy'))))
      let exe: string
      offlineWaiter = gameId
      try {
        exe = (await ensureOfflinePeerParty(offlineDeps, { reason: 'play', gameId })).exe
        offlineError = null
      } catch (err) {
        offlineError = errorText(err)
        log.warn(`PeerParty Offline: ${game.title} starts normally: ${offlineError}`)
        // The error says what failed ("PeerParty for Offline Mode could not be downloaded: …").
        return finish(normal(startsNormally(game, offlineError)))
      } finally {
        offlineWaiter = null
        offlineProgress = null
        await reloadOfflineInfo().catch(() => {})
        emitOffline()
      }
      if (!(await busy())) await ensurePortablePrefs(offlineDataDir, log)
      else await fs.mkdir(offlineDataDir, { recursive: true })
      const blocked = deps.launchBlocked?.(game) ?? null
      if (blocked) return finish(refused(blocked))
      if (deps.beforeGameLaunch) {
        let before: LaunchError | null = null
        try {
          before = await deps.beforeGameLaunch(run, { streamed: false })
        } catch (err) {
          log.warn(`before-launch step for ${game.title} failed: ${errorText(err)}`)
        }
        if (before) return finish({ kind: 'failed', result: { ok: false, error: before } })
      }
      await ensureSteam(game)
      setProgress({ phase: 'starting', message: tMain('mainPeerParty.offline.starting') })
      await fs.mkdir(offlineLogsDir, { recursive: true })
      const cmd = buildPeerPartyCommand({
        peerPartyExe: exe,
        logsDir: offlineLogsDir,
        gameExe,
        game: run,
        env: process.env,
        handoffDir: safeHandoffDir,
        offline: true
      })
      try {
        const result = await spawnTracked({
          game,
          gameExe,
          cmd,
          mode: 'offline',
          optionId,
          logsDir: offlineLogsDir,
          reason: 'PeerParty Offline Mode',
          describe: (pid) =>
            `PeerParty Offline (${offlineInfo.name ?? 'nightly'}): started ${game.title} (${gameExe}), pid ${pid}`
        })
        return finish({ kind: 'started', result })
      } catch (err) {
        const code = (err as NodeJS.ErrnoException | null)?.code
        const why =
          code === 'EPERM' || code === 'EACCES' || code === 'ENOENT'
            ? tMain(
                platform === 'win32'
                  ? 'mainPeerParty.blockedByWindows'
                  : 'mainPeerParty.blockedBySystem',
                { code }
              )
            : errorText(err)
        log.warn(`PeerParty Offline: ${game.title} could not be started through it: ${why}`)
        return finish(normal(startsNormally(game, why)))
      }
    } catch (err) {
      log.warn(`PeerParty Offline: ${game.title}: ${errorText(err)}`)
      return finish(normal(startsNormally(game, errorText(err))))
    }
  }

  async function onExit(
    game: Game,
    launchLog: string,
    code: number | null,
    ranMs: number,
    started: { mode: PeerPartySessionMode; optionId: string }
  ): Promise<void> {
    if (code === 0 || code === null || ranMs > EARLY_EXIT_MS) {
      log.info(`PeerParty: ${game.title} ended (exit code ${code})`)
      return
    }
    const text = await fs.readFile(launchLog, 'utf8').catch(() => '')
    const said = peerPartyFailure(text)
    if (!said) {
      log.info(`PeerParty: ${game.title} ended early (exit code ${code})`)
      return
    }
    // Offline Mode: PeerParty refused the game (its own anti-cheat check) or could not start it, so it starts normally.
    if (started.mode === 'offline' && deps.launcher.launch && !disposed) {
      log.warn(`PeerParty Offline: ${game.title} starts normally: PeerParty said ${said}`)
      const launchOptionId = started.optionId
      try {
        const result = await deps.launcher.launch(game, { launchOptionId })
        if (disposed) return
        if (result.ok)
          events.emit('peerparty:offline-notice', {
            gameId: game.id,
            title: game.title,
            message: startsNormally(game, said)
          })
        else if (result.error)
          events.emit('launch:error', { gameId: game.id, error: result.error, launchOptionId })
      } catch (err) {
        log.warn(
          `PeerParty Offline: ${game.title} could not be started normally: ${errorText(err)}`
        )
        if (!disposed)
          events.emit('launch:error', {
            gameId: game.id,
            error: { kind: 'failed', message: errorText(err) },
            launchOptionId
          })
      }
      return
    }
    const message = tMain('mainPeerParty.couldNotStart', { title: game.title, error: said })
    log.warn(message)
    if (!disposed)
      events.emit('launch:error', { gameId: game.id, error: { kind: 'failed', message } })
  }

  /**
   * The processes of `before` still running now: the same pid and, where known, the same start time (a pid can be
   * given to a new process once the old one is gone).
   */
  async function stillRunning(before: ProcessInfo[]): Promise<ProcessInfo[]> {
    if (!before.length) return []
    const now = await deps.processes().catch(() => [] as ProcessInfo[])
    return before.filter((p) =>
      now.some(
        (q) =>
          q.pid === p.pid &&
          (p.createdAt === undefined || p.createdAt === null || q.createdAt === p.createdAt)
      )
    )
  }

  /**
   * Split-screen's Close game. Windows: PeerParty's window closes first (each copy saves), then the launcher ends what
   * is left. Linux: PeerParty treats SIGTERM as a crash and dies at once, leaving its copies (each in a process group
   * of its own) running, so it is not signalled; its copies get SIGTERM instead (a Linux game can save on it, a
   * Wine/Proton copy closes) and PeerParty ends by itself once the last one is gone. Whatever of the session is still
   * there after SPLIT_CLOSE_MS (the copies, then PeerParty) gets SIGKILL before the launcher's stop.
   */
  function stop(gameId: string): Promise<boolean> | null {
    const running = current
    if (!running || running.session.gameId !== gameId || running.session.mode !== 'split')
      return null
    const { child } = running
    const linux = platform !== 'win32'
    return (async () => {
      const exited = new Promise<void>((resolve) => {
        if (typeof child.exitCode === 'number' || child.signalCode) resolve()
        else child.once('exit', () => resolve())
      })
      let copies: ProcessInfo[] = []
      if (child.pid !== undefined) {
        log.info(`PeerParty: closing the split-screen session of ${running.game.title}`)
        if (linux) {
          // Read before anything ends: a copy whose PeerParty is gone has a new parent and is no longer found.
          copies = descendantsOf(await deps.processes().catch(() => [] as ProcessInfo[]), child.pid)
          log.info(`PeerParty: asking ${copies.length} process(es) of the session to close`)
          for (const p of copies) signal(p.pid, 'SIGTERM')
        } else {
          await closeGently(child.pid).catch((err) =>
            log.warn(`PeerParty: close request: ${errorText(err)}`)
          )
        }
      }
      const closed = await Promise.race([
        exited.then(() => true),
        sleep(SPLIT_CLOSE_MS).then(() => false)
      ])
      let left = linux ? await stillRunning(copies) : []
      // PeerParty gone before its copies: they still get the same time to close before they are ended.
      if (closed && left.length) {
        await sleep(SPLIT_CLOSE_MS)
        left = await stillRunning(left)
      }
      if (left.length) {
        log.warn(`PeerParty: ending ${left.length} process(es) of the session that did not close`)
        for (const p of left) signal(p.pid, 'SIGKILL')
      }
      if (closed) return true
      log.warn('PeerParty: the split-screen session did not close in time; ending it')
      if (linux && child.pid !== undefined) signal(child.pid, 'SIGKILL')
      return deps.launcher.stop ? deps.launcher.stop(gameId) : false
    })()
  }

  return {
    status: (gameId) => status(gameId),
    play,
    stop,
    compatible,
    session: () => current?.session ?? null,
    playOffline,
    offlineStatus,
    refreshOffline,
    dispose() {
      disposed = true
      if (saveTimer) {
        clearTimeout(saveTimer)
        saveTimer = null
        try {
          mkdirSync(root, { recursive: true })
          writeFileSync(cacheFile, cacheText())
        } catch (err) {
          log.warn(`PeerParty: scan cache not saved: ${errorText(err)}`)
        }
      }
    }
  }
}
