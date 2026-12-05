import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { defaultSettings } from '../../shared/defaults'
import type { OverlayExtrasStatus } from '../../shared/overlay-extras'
import type { DisplayStatus, OverlayState, PerformanceStatus } from '../../shared/overlay'
import type { Settings, SettingsPatch } from '../../shared/types'
import { EventBus } from '../events'
import type { RtssHelper, RtssService } from '../rtss/service'
import type { RtssStatus } from '../../shared/overlay-extras'
import { deepMerge } from '../util/object'
import type { AutoHdrRecord, GameExtras, GameExtrasStore } from './game-extras-store'
import {
  autoHdrNote,
  clashText,
  createOverlayExtras,
  HOOK_RETRY_MS,
  HOOK_WAIT_MS,
  HOOK_WATCH_MS,
  LEFTOVER_RETRY_MS,
  notOnThisPc,
  notVerified,
  OSD_RELEASE_RETRY_MS,
  OSD_TICK_MS,
  playoutGamesOnly,
  rtssTilesOffered,
  winhancedRunning,
  type OverlayExtras
} from './extras'

const quiet = { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} }
const flush = (): Promise<void> => new Promise((r) => setImmediate(r))
async function settle(): Promise<void> {
  for (let i = 0; i < 30; i++) await flush()
}

interface World {
  settings: Settings
  listeners: ((s: Settings) => void)[]
  running: { gameId: string; pid?: number } | null
  procs: { pid: number; name?: string }[]
  overlay: OverlayState
  perf: PerformanceStatus
  helper: RtssHelper | null
  refreshes: number
  rtss: RtssStatus
  hooked: string | null
  gameFps: { fps: number; frameTimeMs?: number; pid: number; exe: string } | null
  limits: [string, number][]
  limitFails: boolean
  selfExcluded: string[]
  osd: string[]
  osdReleases: number
  /** What osdRelease answers (false: the slot is still held). */
  osdReleaseOk: boolean
  restores: number
  synced: Map<string, string>
  on: Map<string, string>
  autoHdrRecord: AutoHdrRecord
  hz: number
  hdr: { supported: boolean; enabled: boolean } | null
  autoHdr: boolean | null
  autoHdrWrites: boolean[]
  store: Map<string, GameExtras>
  tasklist: string
  timers: Map<number, { fn: () => void; ms: number }>
  now: number
  emitted: OverlayExtrasStatus[]
}

let w: World
let events: EventBus
let extras: OverlayExtras

function perfStatus(p: Partial<PerformanceStatus> = {}): PerformanceStatus {
  return {
    active: 'balanced',
    source: 'default',
    watts: { state: 'ready', method: 'intel-msr', currentWatts: 14.6, helperVersion: 3 },
    helper: 'ready',
    ...p
  }
}

function makeWorld(): World {
  return {
    settings: defaultSettings(),
    listeners: [],
    running: null,
    procs: [],
    overlay: { open: false },
    perf: perfStatus(),
    helper: {
      rtssLimit: async () => ({ exe: '', fps: 0, created: false }),
      rtssSelf: async () => ({ changed: true }),
      rtssRestore: async () => ({ restored: 0 })
    },
    refreshes: 0,
    rtss: { state: 'running', version: '7.3.7' },
    hooked: null,
    gameFps: null,
    limits: [],
    limitFails: false,
    selfExcluded: [],
    osd: [],
    osdReleases: 0,
    osdReleaseOk: true,
    restores: 0,
    synced: new Map(),
    on: new Map(),
    autoHdrRecord: { want: null },
    hz: 120,
    hdr: { supported: true, enabled: true },
    autoHdr: true,
    autoHdrWrites: [],
    store: new Map(),
    tasklist: '"explorer.exe","1234","Console","1","100 K"\r\n',
    timers: new Map(),
    now: 1_000_000,
    emitted: []
  }
}

function fakeRtss(): RtssService {
  return {
    status: async () => ({ ...w.rtss }),
    gameFps: async () => w.gameFps,
    hookedExe: async () => w.hooked,
    async setFrameLimit(exe, fps) {
      if (w.limitFails) throw new Error('helper said no')
      w.limits.push([exe, fps])
    },
    async excludeSelf(exe) {
      w.selfExcluded.push(exe)
    },
    async osdWrite(text) {
      w.osd.push(text)
      return w.rtss.state === 'running'
    },
    async osdRelease() {
      w.osdReleases++
      return w.osdReleaseOk
    },
    async restoreAll() {
      if (w.limitFails) throw new Error('helper said no')
      w.restores++
      return 2
    },
    dispose: async () => undefined
  }
}

function fakeStore(): GameExtrasStore {
  return {
    get: (k) => (w.store.has(k) ? { ...w.store.get(k)! } : null),
    async set(k, v) {
      if (v) w.store.set(k, { ...v })
      else w.store.delete(k)
    },
    getSynced: (k) => w.synced.get(k) ?? null,
    async setSynced(k, exe) {
      if (exe) w.synced.set(k, exe)
      else w.synced.delete(k)
    },
    allSynced: () => [...w.synced],
    getOn: (k) => w.on.get(k) ?? null,
    async setOn(k, exe) {
      if (exe) w.on.set(k, exe)
      else w.on.delete(k)
    },
    allOn: () => [...w.on],
    autoHdr: () => ({ ...w.autoHdrRecord }),
    async setAutoHdr(r) {
      w.autoHdrRecord = { ...r }
    },
    async clear() {
      w.store.clear()
      w.synced.clear()
      w.on.clear()
    }
  }
}

function create(
  selfExe: string | null = 'PlayOut.exe',
  rtssTiles = true,
  osdTile = rtssTiles
): OverlayExtras {
  let nextTimer = 1
  return createOverlayExtras({
    settings: {
      get: () => w.settings,
      update(patch: SettingsPatch) {
        w.settings = deepMerge(structuredClone(w.settings), patch)
        for (const l of w.listeners) l(w.settings)
        return w.settings
      },
      mutate(fn) {
        const next = structuredClone(w.settings)
        fn(next)
        w.settings = next
        for (const l of w.listeners) l(w.settings)
        return w.settings
      },
      onChange(l) {
        w.listeners.push(l)
        return () => (w.listeners = w.listeners.filter((x) => x !== l))
      }
    },
    events,
    log: quiet,
    launcher: { running: () => w.running, gameProcesses: async () => w.procs },
    overlay: { state: () => w.overlay },
    performance: {
      status: () => w.perf,
      rtssHelper: async () => w.helper,
      async refresh() {
        w.refreshes++
        return w.perf
      }
    },
    rtss: fakeRtss(),
    display: async (): Promise<DisplayStatus> => ({
      name: '\\\\.\\DISPLAY1',
      current: { width: 1920, height: 1200, hz: w.hz },
      modes: []
    }),
    hdrState: async () => w.hdr,
    autoHdr: {
      read: async () => w.autoHdr,
      async write(on) {
        w.autoHdrWrites.push(on)
        w.autoHdr = on
      }
    },
    store: fakeStore(),
    system: {
      perf: async () => ({
        cpuPercent: 35,
        gpuPercent: 80,
        memoryUsedMb: 6200,
        memoryTotalMb: 10000,
        updatedAt: ''
      }),
      status: async () => ({
        battery: { present: true, percent: 80, charging: false },
        network: { connected: true, kind: 'wifi' },
        bluetooth: { available: true, on: true },
        volume: null,
        brightness: null,
        powerMode: null,
        updatedAt: ''
      })
    },
    selfExe,
    rtssTiles,
    osdTile,
    run: async () => ({ code: 0, stdout: w.tasklist, stderr: '' }),
    setInterval: (fn, ms) => {
      const id = nextTimer++
      w.timers.set(id, { fn, ms })
      return id
    },
    clearInterval: (h) => void w.timers.delete(h as number),
    now: () => w.now
  })
}

/** Runs the timers of one interval `n` times (the clock moves on by it each time). */
async function fire(ms: number, n = 1): Promise<void> {
  for (let i = 0; i < n; i++) {
    w.now += ms
    for (const t of [...w.timers.values()]) if (t.ms === ms) t.fn()
    await settle()
  }
}

function startGame(gameId = 'g1', pid = 4242, name = 'Game.exe'): void {
  w.running = { gameId, pid }
  w.procs = [{ pid, name }]
  events.emit('session:started', { gameId, startedAt: '2026-11-14T10:00:00Z' })
}
function endGame(gameId = 'g1'): void {
  w.running = null
  w.procs = []
  events.emit('session:ended', {
    gameId,
    startedAt: '2026-11-14T10:00:00Z',
    endedAt: '2026-11-14T11:00:00Z',
    minutes: 60
  })
}

beforeEach(() => {
  w = makeWorld()
  events = new EventBus()
  events.on('overlay:extras', (s) => w.emitted.push(s))
})
afterEach(async () => {
  await extras?.dispose()
})

describe('overlay extras: availability', () => {
  it('says why the frame limit cannot be set, in order', async () => {
    extras = create()
    w.rtss = { state: 'missing' }
    expect((await extras.status()).frameLimit).toMatchObject({
      available: false,
      reason: 'Needs RivaTuner Statistics Server'
    })
    w.rtss = { state: 'stopped' }
    expect((await extras.status()).frameLimit.reason).toBe(
      'RivaTuner Statistics Server is not running'
    )
    w.rtss = { state: 'running' }
    w.helper = null
    // Outside games: nothing to limit, and the power helper is not asked.
    expect((await extras.status()).frameLimit.reason).toBe('Start a game first')
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'launcher' }]
    w.perf = perfStatus({ helper: 'outdated', watts: { state: 'not-installed' } })
    expect((await extras.status()).frameLimit.reason).toBe(
      'Update the power helper in Settings › System'
    )
    w.perf = perfStatus({ helper: 'missing', watts: { state: 'not-installed' } })
    expect((await extras.status()).frameLimit.reason).toBe(
      'Needs the power helper (Settings › System)'
    )
    // No helper method, or ASUS firmware watts: Settings offers no helper to install.
    w.perf = perfStatus({ helper: 'none', watts: { state: 'unsupported' } })
    expect((await extras.status()).frameLimit.reason).toBe(notOnThisPc())
    w.perf = perfStatus({ helper: 'none', watts: { state: 'ready', method: 'asus-wmi' } })
    expect((await extras.status()).sync.reason).toBe(notOnThisPc())
    w.perf = perfStatus()
    w.helper = makeWorld().helper
    // A game whose exe is not known yet.
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'launcher' }]
    expect((await extras.status()).frameLimit.reason).toBe('Waiting for the game to start')
    w.procs = [{ pid: 10, name: 'Game.exe' }]
    w.now += 5_000 // the processes are listed again after 5 s
    const s = await extras.status()
    expect(s.frameLimit).toMatchObject({ available: true, exe: 'Game.exe', gameId: 'g1', fps: 0 })
    expect(s.frameLimit.options).toEqual([0, 30, 40, 45, 60, 72, 90, 120])
    expect(s.rtss).toEqual({ state: 'running' })
  })

  it('lets sync be turned on before a game runs (it applies in the next one), and the overlay needs RTSS only', async () => {
    extras = create()
    const s = await extras.status()
    expect(s.sync).toMatchObject({ enabled: false, available: false, reason: 'Start a game first' })
    expect(s.perfOverlay).toEqual({ level: 0, available: true, drawing: false })
    expect((await extras.setSync(true)).sync.enabled).toBe(true)
    expect(w.limits).toEqual([])
    w.rtss = { state: 'stopped' }
    expect((await extras.status()).perfOverlay).toMatchObject({
      available: false,
      reason: 'RivaTuner Statistics Server is not running'
    })
  })

  it('notes Winhanced', async () => {
    expect(winhancedRunning('"Winhanced.exe","1","Console","1","1 K"\r\n')).toBe(true)
    expect(winhancedRunning('"WHService.exe","1","Services","0","1 K"\r\n')).toBe(true)
    expect(winhancedRunning('"explorer.exe","1","Console","1","1 K"\r\n')).toBe(false)
    w.tasklist += '"WHService.exe","77","Services","0","9 K"\r\n'
    extras = create()
    expect((await extras.status()).clash).toBe(clashText())
  })
})

describe('overlay extras: frame limit', () => {
  it('writes the hooked exe’s profile and remembers the pick for the game', async () => {
    extras = create()
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [
      { pid: 10, name: 'Launcher.exe' },
      { pid: 11, name: 'Game-Win64.exe' }
    ]
    w.hooked = 'Game-Win64.exe'
    const s = await extras.setFrameLimit(60)
    expect(w.limits).toEqual([['Game-Win64.exe', 60]])
    expect(w.store.get('g1')).toEqual({ frameLimit: 60, exe: 'Game-Win64.exe' })
    expect(s.frameLimit).toMatchObject({ fps: 60, chosen: 60, exe: 'Game-Win64.exe' })
    expect(w.emitted.at(-1)?.frameLimit.fps).toBe(60)
    // ∞ puts back what was there and forgets the pick.
    await extras.setFrameLimit(0)
    expect(w.limits.at(-1)).toEqual(['Game-Win64.exe', 0])
    expect(w.store.has('g1')).toBe(false)
  })

  it('uses the stored exe before the hook and the process name last; nothing without a game', async () => {
    extras = create()
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'Game.exe' }]
    w.store.set('g1', { frameLimit: 45, exe: 'Real.exe' })
    expect((await extras.status()).frameLimit).toMatchObject({ exe: 'Real.exe', fps: 45 })
    w.store.clear()
    expect((await extras.status()).frameLimit.exe).toBe('Game.exe')
    // A program the overlay was over without a PlayOut game (it no longer opens then) is never limited.
    w.running = null
    w.overlay = { open: true, program: 'Other.exe' }
    await expect(extras.setFrameLimit(30)).rejects.toThrow('Start a game first')
    expect(w.limits).toEqual([])
    expect(w.store.size).toBe(0)
  })

  it('takes the limit off the old exe when the game’s exe changed', async () => {
    extras = create()
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'Game.exe' }]
    w.store.set('g1', { frameLimit: 45, exe: 'Old.exe' })
    w.hooked = 'New.exe'
    await extras.setFrameLimit(72)
    expect(w.limits).toEqual([
      ['Old.exe', 0],
      ['New.exe', 72]
    ])
    expect(w.store.get('g1')).toEqual({ frameLimit: 72, exe: 'New.exe' })
  })

  it('rejects bad values and an unavailable limit without writing', async () => {
    extras = create()
    await expect(extras.setFrameLimit(60.5)).rejects.toThrow()
    await expect(extras.setFrameLimit(1001)).rejects.toThrow()
    await expect(extras.setFrameLimit(60)).rejects.toThrow('Start a game first')
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'Game.exe' }]
    w.rtss = { state: 'stopped' }
    await expect(extras.setFrameLimit(60)).rejects.toThrow('not running')
    expect(w.limits).toEqual([])
    w.rtss = { state: 'running' }
    w.limitFails = true
    await expect(extras.setFrameLimit(60)).rejects.toThrow('helper said no')
    expect(w.store.has('g1')).toBe(false)
  })
})

describe('overlay extras: sync FPS + refresh', () => {
  it('follows the display, turns off on an explicit pick, and puts the game’s choice back when off', async () => {
    extras = create()
    extras.start()
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'Game.exe' }]
    w.hooked = 'Game.exe'
    w.store.set('g1', { frameLimit: 45, exe: 'Game.exe' })
    let s = await extras.setSync(true)
    expect(w.settings.performance.syncFpsToRefresh).toBe(true)
    expect(w.limits).toEqual([['Game.exe', 120]])
    expect(s.frameLimit).toMatchObject({ fps: 120, chosen: 45 })
    expect(s.sync).toMatchObject({ enabled: true, hz: 120 })
    // The refresh rate changed from the overlay.
    w.hz = 60
    await extras.displayChanged()
    expect(w.limits.at(-1)).toEqual(['Game.exe', 60])
    // The game's own choice was never overwritten; turning sync off puts it back.
    expect(w.store.get('g1')?.frameLimit).toBe(45)
    expect((await extras.setSync(false)).sync.enabled).toBe(false)
    expect(w.limits.at(-1)).toEqual(['Game.exe', 45])
    // An explicit pick turns sync off and sticks.
    await extras.setSync(true)
    s = await extras.setFrameLimit(90)
    expect(w.settings.performance.syncFpsToRefresh).toBe(false)
    expect(w.limits.at(-1)).toEqual(['Game.exe', 90])
    await settle()
    expect(w.limits.at(-1)).toEqual(['Game.exe', 90])
    expect(s.frameLimit).toMatchObject({ fps: 90, chosen: 90 })
  })

  it('does not re-apply after a display change while off', async () => {
    extras = create()
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'Game.exe' }]
    await extras.displayChanged()
    expect(w.limits).toEqual([])
  })
})

describe('overlay extras: sync records', () => {
  it('never limits a program PlayOut did not start, nor the desktop or a launcher', async () => {
    extras = create()
    extras.start()
    await settle()
    w.overlay = { open: true, program: 'chrome.exe' }
    await extras.setSync(true)
    w.hz = 60
    await extras.displayChanged()
    expect(w.limits).toEqual([])
    expect(w.synced.size).toBe(0)
    for (const program of ['chrome.exe', 'explorer.exe', 'steamwebhelper.exe', 'PlayOut.exe']) {
      w.overlay = { open: true, program }
      const st = await extras.status()
      expect(st.frameLimit).toMatchObject({ available: false, reason: 'Start a game first' })
      await expect(extras.setFrameLimit(60)).rejects.toThrow('Start a game first')
    }
    expect(w.limits).toEqual([])
  })

  it('takes the limits off when the game ends, and what a crash left on at the next start', async () => {
    extras = create()
    extras.start()
    await settle()
    w.hooked = 'Game.exe'
    startGame()
    await settle()
    w.limits = []
    await extras.setSync(true)
    expect(w.limits).toEqual([['Game.exe', 120]])
    expect(w.synced.get('g1')).toBe('Game.exe')
    expect(w.on.get('g1')).toBe('Game.exe')
    // The game exits: its limit comes off, so the game started outside PlayOut runs without it.
    endGame()
    await settle()
    expect(w.limits.at(-1)).toEqual(['Game.exe', 0])
    expect(w.synced.size).toBe(0)
    expect(w.on.size).toBe(0)
    // Sync turned off from Settings with nothing running writes nothing.
    w.limits = []
    w.settings = deepMerge(structuredClone(w.settings), {
      performance: { syncFpsToRefresh: false }
    })
    for (const l of w.listeners) l(w.settings)
    await settle()
    expect(w.limits).toEqual([])

    // A restart after a crash: game-extras.json still knows what was on (here a launcher's sync limit, with the
    // game's own choice on another exe), and the start takes it off; the games' own choices stay remembered.
    await extras.dispose()
    w.store.set('g2', { frameLimit: 45, exe: 'Game2.exe' })
    w.synced.set('g2', 'Launcher.exe')
    w.on.set('g3', 'Game3.exe')
    w.store.set('g3', { frameLimit: 30, exe: 'Game3.exe' })
    extras = create()
    extras.start()
    await settle()
    expect(w.limits).toEqual([
      ['Game3.exe', 0],
      ['Launcher.exe', 0]
    ])
    expect(w.synced.size).toBe(0)
    expect(w.on.size).toBe(0)
    expect(w.store.get('g3')).toEqual({ frameLimit: 30, exe: 'Game3.exe' })
  })

  it('keeps a record when it could not be taken off, and retries in the next game', async () => {
    w.on.set('g1', 'Game.exe')
    w.limitFails = true
    extras = create()
    extras.start()
    await settle()
    expect(w.limits).toEqual([])
    expect(w.on.get('g1')).toBe('Game.exe')
    w.limitFails = false
    startGame('g2', 20, 'Other.exe')
    await settle()
    expect(w.limits).toContainEqual(['Game.exe', 0])
    expect(w.on.has('g1')).toBe(false)
  })

  it('retries limits it could not take off outside games until they are gone, then stops', async () => {
    w.on.set('g1', 'Game.exe')
    w.limitFails = true
    extras = create()
    extras.start()
    await settle()
    expect(w.on.get('g1')).toBe('Game.exe')
    const retry = [...w.timers.values()].filter((t) => t.ms === LEFTOVER_RETRY_MS)
    expect(retry).toHaveLength(1)
    // Still not answering: backs off (the next try is two ticks away).
    await fire(LEFTOVER_RETRY_MS)
    expect(w.on.get('g1')).toBe('Game.exe')
    w.limitFails = false
    await fire(LEFTOVER_RETRY_MS)
    expect(w.limits).toEqual([])
    await fire(LEFTOVER_RETRY_MS)
    expect(w.limits).toEqual([['Game.exe', 0]])
    expect(w.on.size).toBe(0)
    expect([...w.timers.values()].some((t) => t.ms === LEFTOVER_RETRY_MS)).toBe(false)
  })

  it('stops retrying leftovers when RivaTuner is not installed; a performance change tries again', async () => {
    w.on.set('g1', 'Game.exe')
    w.limitFails = true
    w.rtss = { state: 'missing' }
    extras = create()
    extras.start()
    await settle()
    expect([...w.timers.values()].some((t) => t.ms === LEFTOVER_RETRY_MS)).toBe(true)
    await fire(LEFTOVER_RETRY_MS)
    // Nothing can work: the timer stops, the record stays.
    expect([...w.timers.values()].some((t) => t.ms === LEFTOVER_RETRY_MS)).toBe(false)
    expect(w.on.get('g1')).toBe('Game.exe')
    w.rtss = { state: 'running' }
    w.limitFails = false
    events.emit('performance:status', perfStatus({ active: null, helper: 'none' }))
    await settle()
    expect(w.limits).toEqual([['Game.exe', 0]])
    expect(w.on.size).toBe(0)
  })

  it('stops retrying leftovers when no power helper is installed', async () => {
    w.on.set('g1', 'Game.exe')
    w.limitFails = true
    w.perf = perfStatus({ active: null, helper: 'missing', watts: { state: 'not-installed' } })
    extras = create()
    extras.start()
    await settle()
    await fire(LEFTOVER_RETRY_MS)
    expect([...w.timers.values()].some((t) => t.ms === LEFTOVER_RETRY_MS)).toBe(false)
    expect(w.on.get('g1')).toBe('Game.exe')
  })

  it('takes leftovers off outside games as soon as the helper answers again', async () => {
    w.on.set('g1', 'Game.exe')
    w.limitFails = true
    extras = create()
    extras.start()
    await settle()
    w.limitFails = false
    events.emit('performance:status', perfStatus({ active: null, watts: { state: 'error' } }))
    await settle()
    events.emit('performance:status', perfStatus({ active: null }))
    await settle()
    expect(w.limits).toEqual([['Game.exe', 0]])
    expect(w.on.size).toBe(0)
    expect([...w.timers.values()].some((t) => t.ms === LEFTOVER_RETRY_MS)).toBe(false)
  })

  it('retries limits a session end could not take off, and no timer runs with nothing left', async () => {
    extras = create()
    extras.start()
    await settle()
    expect(w.timers.size).toBe(0)
    w.hooked = 'Game.exe'
    startGame()
    await settle()
    await extras.setFrameLimit(40)
    w.limitFails = true
    endGame()
    await settle()
    expect(w.on.get('g1')).toBe('Game.exe')
    w.limitFails = false
    await fire(LEFTOVER_RETRY_MS)
    expect(w.limits.at(-1)).toEqual(['Game.exe', 0])
    expect(w.timers.size).toBe(0)
  })

  it('an explicit pick also takes sync limits off other games', async () => {
    w.settings.performance.syncFpsToRefresh = true
    w.synced.set('g9', 'Other.exe')
    extras = create()
    w.running = { gameId: 'g1', pid: 10 }
    w.procs = [{ pid: 10, name: 'Game.exe' }]
    w.hooked = 'Game.exe'
    await extras.setFrameLimit(50)
    expect(w.limits).toEqual([
      ['Other.exe', 0],
      ['Game.exe', 50]
    ])
    expect(w.synced.size).toBe(0)
  })
})

describe('overlay extras: before the power helper is removed', () => {
  it('puts every profile back and forgets the limits; keeps them when that failed', async () => {
    w.store.set('g1', { frameLimit: 60, exe: 'Game.exe' })
    w.synced.set('g2', 'B.exe')
    extras = create()
    w.limitFails = true
    await extras.beforeHelperRemoved()
    expect(w.store.size).toBe(1)
    w.limitFails = false
    await extras.beforeHelperRemoved()
    expect(w.restores).toBe(1)
    expect(w.store.size).toBe(0)
    expect(w.synced.size).toBe(0)
    w.helper = null
    await extras.beforeHelperRemoved()
    expect(w.restores).toBe(1)
  })
})

describe('overlay extras: before the in-game check', () => {
  it('hides the RivaTuner tiles and never limits or draws', async () => {
    // Checked in a game (RTSS_TILES_VERIFIED): offered without the check's switch too.
    expect(rtssTilesOffered({})).toBe(true)
    expect(rtssTilesOffered({ PLAYOUT_RTSS_TILES: '1' })).toBe(true)
    w.store.set('g1', { frameLimit: 60, exe: 'Game.exe' })
    w.settings.performance.perfOverlay = 2
    w.settings.performance.syncFpsToRefresh = true
    extras = create('PlayOut.exe', false)
    extras.start()
    w.hooked = 'Game.exe'
    startGame()
    await settle()
    await fire(HOOK_RETRY_MS, 2)
    await fire(OSD_TICK_MS, 2)
    expect(w.limits).toEqual([])
    expect(w.osd).toEqual([])
    const st = await extras.status()
    expect(st.rtssTiles).toBe(false)
    expect(st.frameLimit).toMatchObject({ available: false, reason: notVerified(), fps: 60 })
    expect(st.sync).toMatchObject({ enabled: false, available: false, reason: notVerified() })
    expect(st.perfOverlay).toMatchObject({ available: false, reason: notVerified() })
    await expect(extras.setFrameLimit(30)).rejects.toThrow(notVerified())
    await expect(extras.setSync(true)).rejects.toThrow(notVerified())
    await expect(extras.setPerfOverlay(1)).rejects.toThrow(notVerified())
    // Turning them off still works (and Auto HDR, CPU boost and the chips are unaffected).
    await extras.setPerfOverlay(0)
    expect(st.autoHdr.available).toBe(true)
  })
})

describe('overlay extras: performance overlay checked, frame limit not yet', () => {
  it('offers and draws the performance overlay while the limit and sync stay hidden', async () => {
    w.store.set('g1', { frameLimit: 60, exe: 'Game.exe' })
    w.settings.performance.perfOverlay = 1
    w.settings.performance.syncFpsToRefresh = true
    extras = create('PlayOut.exe', false, true)
    extras.start()
    w.hooked = 'Game.exe'
    startGame()
    await settle()
    await fire(HOOK_RETRY_MS, 2)
    await fire(OSD_TICK_MS, 2)
    expect(w.limits).toEqual([])
    expect(w.osd.length).toBeGreaterThan(0)
    const st = await extras.status()
    expect(st).toMatchObject({ rtssTiles: false, osdTile: true })
    expect(st.frameLimit).toMatchObject({ available: false, reason: notVerified() })
    expect(st.sync).toMatchObject({ enabled: false, available: false, reason: notVerified() })
    expect(st.perfOverlay.available).toBe(true)
    await expect(extras.setFrameLimit(30)).rejects.toThrow(notVerified())
    await extras.setPerfOverlay(2)
  })
})

describe('overlay extras: game start', () => {
  it('keeps watching after it settled: a game hooked after its launcher gets the limit', async () => {
    w.store.set('g1', { frameLimit: 60, exe: 'Launcher.exe' })
    extras = create()
    extras.start()
    w.hooked = 'Launcher.exe'
    startGame('g1', 10, 'Launcher.exe')
    await settle()
    expect(w.limits).toEqual([['Launcher.exe', 60]])
    // Settled on the launcher: the fast retries stop, the slow watch goes on.
    await fire(HOOK_RETRY_MS, 2)
    expect(w.limits.length).toBe(1)
    w.hooked = 'Game-Win64.exe'
    await fire(HOOK_WATCH_MS)
    expect(w.limits.slice(1)).toEqual([
      ['Launcher.exe', 0],
      ['Game-Win64.exe', 60]
    ])
    expect(w.store.get('g1')).toEqual({ frameLimit: 60, exe: 'Game-Win64.exe' })
    // The hook gone (the game's entry left): never back to a fallback.
    w.hooked = null
    await fire(HOOK_WATCH_MS, 2)
    expect(w.limits.length).toBe(3)
    // The session ends: the limit comes off and the watch stops.
    endGame()
    await settle()
    expect(w.limits.at(-1)).toEqual(['Game-Win64.exe', 0])
    expect(w.store.get('g1')).toEqual({ frameLimit: 60, exe: 'Game-Win64.exe' })
    const n = w.limits.length
    w.hooked = 'Other.exe'
    await fire(HOOK_WATCH_MS)
    expect(w.limits.length).toBe(n)
  })

  it('after the 60 s fallback, a game hooked later still gets the limit', async () => {
    w.settings.performance.syncFpsToRefresh = true
    extras = create()
    extras.start()
    startGame('g2', 20, 'Game2Launcher.exe')
    await settle()
    await fire(HOOK_RETRY_MS, HOOK_WAIT_MS / HOOK_RETRY_MS)
    expect(w.limits).toEqual([['Game2Launcher.exe', 120]])
    w.hooked = 'Game2.exe'
    await fire(HOOK_WATCH_MS)
    expect(w.limits.slice(1)).toEqual([
      ['Game2Launcher.exe', 0],
      ['Game2.exe', 120]
    ])
    expect(w.synced.get('g2')).toBe('Game2.exe')
  })

  it('puts the stored choice on again at once, and moves it to the exe RTSS hooks', async () => {
    w.store.set('g1', { frameLimit: 60, exe: 'Game.exe' })
    extras = create()
    extras.start()
    await settle()
    startGame('g1', 10, 'Launcher.exe')
    await settle()
    expect(w.limits).toEqual([['Game.exe', 60]])
    w.hooked = 'Game-Shipping.exe'
    await fire(HOOK_RETRY_MS)
    expect(w.limits.slice(1)).toEqual([
      ['Game.exe', 0],
      ['Game-Shipping.exe', 60]
    ])
    expect(w.store.get('g1')).toEqual({ frameLimit: 60, exe: 'Game-Shipping.exe' })
    // Done: the wait stops.
    const n = w.limits.length
    await fire(HOOK_RETRY_MS, 3)
    expect(w.limits.length).toBe(n)
  })

  it('with sync on waits for the hook, then falls back to the process name', async () => {
    w.settings.performance.syncFpsToRefresh = true
    extras = create()
    extras.start()
    startGame('g2', 20, 'Game2.exe')
    await settle()
    expect(w.limits).toEqual([])
    await fire(HOOK_RETRY_MS, HOOK_WAIT_MS / HOOK_RETRY_MS)
    expect(w.limits).toEqual([['Game2.exe', 120]])
  })

  it('puts back an earlier limit for a game without a choice once hooked (repairs drift)', async () => {
    extras = create()
    extras.start()
    w.hooked = 'Game.exe'
    startGame()
    await settle()
    expect(w.limits).toEqual([['Game.exe', 0]])
  })

  it('excludes PlayOut itself once, in a game only, and writes nothing at the end of a game without a limit', async () => {
    extras = create()
    extras.start()
    await settle()
    events.emit('performance:status', perfStatus({ active: 'silent' }))
    await settle()
    // Outside games the power helper is not asked for anything.
    expect(w.selfExcluded).toEqual([])
    startGame()
    await settle()
    expect(w.selfExcluded).toEqual(['PlayOut.exe'])
    events.emit('performance:status', perfStatus({ active: 'balanced' }))
    await settle()
    expect(w.selfExcluded).toEqual(['PlayOut.exe'])
    const n = w.limits.length
    endGame()
    await settle()
    expect(w.limits.length).toBe(n)
  })

  it("takes a game's limit off at its end and puts it on again at its next start", async () => {
    w.store.set('g1', { frameLimit: 60, exe: 'Game.exe' })
    extras = create()
    extras.start()
    await settle()
    expect(w.limits).toEqual([])
    w.hooked = 'Game.exe'
    startGame()
    await settle()
    expect(w.limits).toEqual([['Game.exe', 60]])
    expect(w.on.get('g1')).toBe('Game.exe')
    endGame()
    await settle()
    expect(w.limits).toEqual([
      ['Game.exe', 60],
      ['Game.exe', 0]
    ])
    expect(w.on.size).toBe(0)
    expect(w.store.get('g1')).toEqual({ frameLimit: 60, exe: 'Game.exe' })
    startGame()
    await settle()
    expect(w.limits.at(-1)).toEqual(['Game.exe', 60])
  })

  it('does not exclude itself in development or without the helper', async () => {
    extras = create(null)
    extras.start()
    startGame()
    await settle()
    expect(w.selfExcluded).toEqual([])
    await extras.dispose()
    w.helper = null
    extras = create()
    extras.start()
    startGame()
    await settle()
    expect(w.selfExcluded).toEqual([])
  })
})

describe('overlay extras: performance overlay', () => {
  it('draws once a second while a game runs and releases the slot at Off, game end and dispose', async () => {
    extras = create()
    extras.start()
    await settle()
    // At start: a slot a crashed PlayOut left behind is released.
    expect(w.osdReleases).toBe(1)
    let s = await extras.setPerfOverlay(2)
    expect(w.settings.performance.perfOverlay).toBe(2)
    expect(w.osd).toEqual([]) // no game
    expect(s.perfOverlay).toMatchObject({ level: 2, drawing: false })
    w.gameFps = { fps: 119.6, frameTimeMs: 8.4, pid: 4242, exe: 'Game.exe' }
    startGame()
    await settle()
    expect(w.osd.length).toBe(1)
    expect(w.osd[0]).toContain('120 FPS')
    expect(w.osd[0]).toContain('CPU 35%')
    expect(w.osd[0]).toContain('15 W')
    await fire(OSD_TICK_MS, 2)
    expect(w.osd.length).toBe(3)
    expect((await extras.status()).perfOverlay.drawing).toBe(true)
    await extras.setPerfOverlay(3)
    await fire(OSD_TICK_MS)
    expect(w.osd.at(-1)).toContain('RAM 62%')
    expect(w.osd.at(-1)).toContain('80%')
    s = await extras.setPerfOverlay(0)
    expect(w.osdReleases).toBe(2)
    expect(s.perfOverlay).toMatchObject({ level: 0, drawing: false })
    const n = w.osd.length
    await fire(OSD_TICK_MS, 2)
    expect(w.osd.length).toBe(n)
    await extras.setPerfOverlay(1)
    expect(w.osd.at(-1)).toMatch(/^120 FPS/)
    endGame()
    await settle()
    expect(w.osdReleases).toBe(3)
    await extras.dispose()
    expect(w.osdReleases).toBe(4)
  })

  it('tries a release that did not go through again, and stops once it went through', async () => {
    w.osdReleaseOk = false
    extras = create()
    extras.start()
    await settle()
    expect(w.osdReleases).toBe(1)
    await fire(OSD_RELEASE_RETRY_MS, 2)
    expect(w.osdReleases).toBe(3)
    w.osdReleaseOk = true
    await fire(OSD_RELEASE_RETRY_MS)
    expect(w.osdReleases).toBe(4)
    await fire(OSD_RELEASE_RETRY_MS, 3)
    expect(w.osdReleases).toBe(4)
  })

  it('says it draws only for PlayOut games over a game started elsewhere', async () => {
    extras = create()
    w.overlay = { open: true, program: 'SteamGame.exe' }
    expect((await extras.status()).perfOverlay).toMatchObject({
      available: false,
      reason: playoutGamesOnly()
    })
    // Over the desktop it can be set ahead of a game.
    w.overlay = { open: true, program: 'explorer.exe' }
    expect((await extras.status()).perfOverlay.available).toBe(true)
  })

  it('falls back to Dynamic TDP’s frame rate', async () => {
    w.settings.performance.perfOverlay = 1
    w.perf = perfStatus({
      active: 'dynamic',
      dynamic: { targetFps: 60, state: 'holding', fps: 58.7, watts: 12 }
    })
    w.running = { gameId: 'g1', pid: 1 }
    extras = create()
    extras.start()
    await settle()
    expect(w.osd[0]).toMatch(/^59 FPS/)
  })
})

describe('overlay extras: live stats', () => {
  it('reads RTSS first, then PresentMon, and asks for watts at most every 5 s', async () => {
    extras = create()
    w.gameFps = { fps: 87.4, frameTimeMs: 11.4, pid: 1, exe: 'Game.exe' }
    expect(await extras.liveStats()).toEqual({
      fps: 87,
      frameTimeMs: 11.4,
      fpsSource: 'rtss',
      watts: 15
    })
    expect(w.refreshes).toBe(1)
    await extras.liveStats()
    expect(w.refreshes).toBe(1)
    w.now += 5_000
    w.gameFps = null
    w.perf = perfStatus({
      active: 'dynamic',
      dynamic: { targetFps: 60, state: 'holding', fps: 59.6, frameTimeMs: 16.8, watts: 11 }
    })
    expect(await extras.liveStats()).toEqual({
      fps: 60,
      frameTimeMs: 16.8,
      fpsSource: 'presentmon',
      watts: 11
    })
    expect(w.refreshes).toBe(2)
    w.perf = perfStatus({ watts: { state: 'not-installed' } })
    expect(await extras.liveStats()).toEqual({ fps: null, fpsSource: null, watts: null })
  })
})

describe('overlay extras: CPU boost', () => {
  it('edits Custom’s own boost', async () => {
    w.perf = perfStatus({ active: 'custom' })
    extras = create()
    const s = await extras.setCpuBoost(false)
    expect(w.settings.performance.profiles.custom.cpuBoost).toBe(false)
    expect(s.cpuBoost).toEqual({
      enabled: false,
      available: true,
      profile: 'custom',
      overridden: false
    })
  })

  it('overrides a preset, and removes the override when set back to its own value', async () => {
    w.perf = perfStatus({ active: 'balanced' })
    extras = create()
    let s = await extras.setCpuBoost(false)
    expect(w.settings.performance.boostOverrides).toEqual({ balanced: false })
    expect(w.settings.performance.profiles.balanced.cpuBoost).toBe(true)
    expect(s.cpuBoost).toEqual({
      enabled: false,
      available: true,
      profile: 'balanced',
      overridden: true
    })
    s = await extras.setCpuBoost(true)
    expect(w.settings.performance.boostOverrides).toEqual({})
    expect(s.cpuBoost).toMatchObject({ enabled: true, overridden: false })
  })

  it('is managed by Dynamic TDP, and needs a profile', async () => {
    w.perf = perfStatus({ active: 'dynamic' })
    extras = create()
    expect((await extras.status()).cpuBoost).toMatchObject({
      available: false,
      reason: 'Managed by Dynamic TDP'
    })
    await expect(extras.setCpuBoost(false)).rejects.toThrow('Managed by Dynamic TDP')
    w.perf = perfStatus({ active: null })
    expect((await extras.status()).cpuBoost).toMatchObject({
      available: false,
      reason: 'Choose a power profile first'
    })
    expect(w.settings.performance.boostOverrides).toEqual({})
  })
})

describe('overlay extras: Auto HDR', () => {
  it('writes the switch while Windows HDR is on, for the session only', async () => {
    extras = create()
    extras.start()
    await settle()
    let s = await extras.status()
    expect(s.autoHdr).toEqual({ enabled: true, hdrOn: true, available: true, note: autoHdrNote() })
    // Outside games it is not changed.
    await expect(extras.setAutoHdr(false)).rejects.toThrow('Start a game first')
    expect(w.autoHdrWrites).toEqual([])
    startGame()
    await settle()
    s = await extras.setAutoHdr(false)
    expect(w.autoHdrWrites).toEqual([false])
    expect(s.autoHdr.enabled).toBe(false)
    expect(w.autoHdrRecord).toEqual({ want: false, before: true })
    // The game ends: Windows' own value comes back; the choice is kept for the next game.
    endGame()
    await settle()
    expect(w.autoHdrWrites).toEqual([false, true])
    expect(w.autoHdrRecord).toEqual({ want: false })
    startGame()
    await settle()
    expect(w.autoHdrWrites).toEqual([false, true, false])
    expect(w.autoHdrRecord).toEqual({ want: false, before: true })
  })

  it('puts back at start what a crash left on', async () => {
    w.autoHdr = false
    w.autoHdrRecord = { want: false, before: true }
    extras = create()
    extras.start()
    await settle()
    expect(w.autoHdrWrites).toEqual([true])
    expect(w.autoHdrRecord).toEqual({ want: false })
  })

  it('is unavailable while Windows HDR is off', async () => {
    w.hdr = { supported: true, enabled: false }
    w.running = { gameId: 'g1', pid: 10 }
    extras = create()
    expect((await extras.status()).autoHdr).toMatchObject({
      available: false,
      hdrOn: false,
      reason: 'Turn on HDR in Windows display settings first'
    })
    await expect(extras.setAutoHdr(true)).rejects.toThrow('Turn on HDR')
    expect(w.autoHdrWrites).toEqual([])
  })

  it('stays available when the HDR state cannot be read', async () => {
    w.hdr = null
    extras = create()
    expect((await extras.status()).autoHdr).toMatchObject({ available: true, hdrOn: null })
  })
})
