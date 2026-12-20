import type { ChildProcess, SpawnOptions } from 'child_process'
import { createHash } from 'crypto'
import { EventEmitter } from 'events'
import { mkdtempSync, readFileSync, rmSync, writeSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { PlayOutEvents, Game } from '../../shared/types'
import type { EventBus } from '../events'
import type { PeerPartyProbe } from './eligibility'
import type { ProcessInfo } from '../launcher/process-monitor'
import type { ExeIo } from './exe'
import { OFFLINE_RELEASE_URL } from './offline-release'
import { RELEASES_URL } from './release'
import { createPeerPartyService, type PeerPartyServiceDeps } from './service'

const log = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }
const exeBytes = Buffer.concat([Buffer.from('MZ'), Buffer.alloc(300, 1)])
const sha = createHash('sha256').update(exeBytes).digest('hex')

function makeGame(overrides: Partial<Game> = {}): Game {
  return {
    id: 'epic:thing',
    source: 'epic',
    externalId: 'thing',
    platformId: 'windows',
    title: 'Thing',
    sortTitle: 'thing',
    installed: true,
    installDir: 'D:\\Games\\Thing',
    launch: { kind: 'uri', uri: 'com.epicgames.launcher://apps/thing' },
    tracking: { mode: 'installDir', installDir: 'D:\\Games\\Thing' },
    hidden: false,
    favorite: false,
    playtimeMinutes: 0,
    playCount: 0,
    addedAt: '2026-01-01T00:00:00.000Z',
    metadata: { steamTags: { tags: ['Online Co-Op'] } } as Game['metadata'],
    media: {},
    metadataStatus: 'done',
    user: {},
    ...overrides
  }
}

const github = (async (url: string) => {
  if (url === RELEASES_URL)
    return new Response(
      JSON.stringify([
        {
          tag_name: 'v2.0.0-beta.1',
          assets: [
            {
              name: 'peerparty.exe',
              browser_download_url: 'https://dl/x.exe',
              size: exeBytes.length
            },
            { name: 'peerparty.exe.sha256', browser_download_url: 'https://dl/x.sha256', size: 80 }
          ]
        }
      ])
    )
  if (url.endsWith('.sha256')) return new Response(`${sha}  peerparty.exe`)
  return new Response(exeBytes)
}) as unknown as typeof fetch

interface FakeChild extends ChildProcess {
  exitWith(code: number): void
}

// eslint-disable-next-line @typescript-eslint/explicit-function-return-type -- the fixture's shape is its return value
function setup(
  options: {
    probe?: PeerPartyProbe
    stderr?: string
    processes?: PeerPartyServiceDeps['processes']
    probeAntiCheat?: PeerPartyServiceDeps['probeAntiCheat']
    fetch?: typeof fetch
    exeIo?: ExeIo
    platform?: NodeJS.Platform
    closeGently?: PeerPartyServiceDeps['closeGently']
    signal?: PeerPartyServiceDeps['signal']
    /** The spawn fails with this error code. */
    spawnError?: string
  } = {}
) {
  const userData = mkdtempSync(join(tmpdir(), 'playout-pp-service-'))
  dirs.push(userData)
  const emitted: Array<[keyof PlayOutEvents, unknown]> = []
  const events = {
    emit: (e: keyof PlayOutEvents, p: unknown) => emitted.push([e, p]),
    on: vi.fn()
  } as unknown as EventBus
  const spawned: Array<{ file: string; args: string[]; options: SpawnOptions; child: FakeChild }> =
    []
  const spawn = (file: string, args: string[], opts: SpawnOptions): ChildProcess => {
    const child = new EventEmitter() as FakeChild
    if (options.spawnError) {
      setImmediate(() =>
        child.emit('error', Object.assign(new Error('spawn failed'), { code: options.spawnError }))
      )
      return child
    }
    Object.assign(child, {
      pid: 5000 + spawned.length,
      unref: vi.fn(),
      kill: vi.fn(),
      exitWith: (code: number) => child.emit('exit', code)
    })
    const fd = Array.isArray(opts.stdio) ? opts.stdio[2] : undefined
    if (typeof fd === 'number' && options.stderr) writeSync(fd, options.stderr)
    spawned.push({ file, args, options: opts, child })
    setImmediate(() => child.emit('spawn'))
    return child
  }
  const game = makeGame()
  const other = makeGame({ id: 'epic:other', title: 'Other', installDir: 'D:\\Games\\Other' })
  const deps: PeerPartyServiceDeps = {
    library: {
      getGame: (id) => [game, other].find((g) => g.id === id),
      games: () => [game, other]
    },
    launcher: { running: () => null, track: vi.fn(), stop: vi.fn(async () => true) },
    platform: options.platform ?? 'win32',
    ...(options.closeGently ? { closeGently: options.closeGently } : {}),
    ...(options.signal ? { signal: options.signal } : {}),
    events,
    log,
    userData,
    processes:
      options.processes ??
      (async () => [{ pid: 1, parentPid: null, name: 'steam.exe', path: null, sessionId: 1 }]),
    openExternal: vi.fn(async () => {}),
    fetch: options.fetch ?? github,
    spawn,
    sleep: async () => {},
    ...(options.probeAntiCheat ? { probeAntiCheat: options.probeAntiCheat } : {}),
    ...(options.exeIo ? { io: { exe: options.exeIo } } : {}),
    probe: async () =>
      options.probe ?? {
        antiCheat: [],
        antiCheatComplete: true,
        exe: 'D:\\Games\\Thing\\Thing.exe',
        services: ['eos']
      }
  }
  const service = createPeerPartyService(deps)
  return { service, deps, emitted, spawned, userData, game, other }
}

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
})

/** Waits until an event was sent (the scan and the exit check read files, which takes a few turns). */
const sentEvent = (emitted: Array<[string, unknown]>, name: string): Promise<unknown> =>
  vi.waitFor(() => {
    const found = emitted.find(([e]) => e === name)
    if (!found) throw new Error(`no ${name} yet`)
    return found[1]
  })

describe('createPeerPartyService', () => {
  it('answers checking first, then sends the scanned status', async () => {
    const { service, emitted, game } = setup()
    const first = await service.status(game.id)
    expect(first).toMatchObject({ checking: true, supported: false })
    const sent = await sentEvent(emitted, 'peerparty:status')
    expect(sent).toMatchObject({
      gameId: game.id,
      supported: true,
      services: ['eos'],
      checking: false
    })
    expect(await service.status(game.id)).toMatchObject({ supported: true })
    service.dispose()
  })

  it('lists the games L.A.N. Party shows, scanning unscanned folders in the background', async () => {
    const { service, emitted, game, other } = setup()
    expect(await service.compatible()).toEqual({ ids: [], scanning: true })
    expect(await sentEvent(emitted, 'peerparty:compatible')).toEqual({
      ids: [game.id, other.id],
      scanning: false
    })
    expect(emitted.filter(([e]) => e === 'peerparty:status')).toHaveLength(2)
    // Cached now: answered at once, with no new sweep.
    expect(await service.compatible()).toEqual({ ids: [game.id, other.id], scanning: false })
    service.dispose()
  })

  it('scans a game installed while a sweep runs once that sweep ends', async () => {
    const { service, emitted, deps, game, other } = setup()
    const third = makeGame({ id: 'epic:third', title: 'Third', installDir: 'D:\\Games\\Third' })
    expect((await service.compatible()).scanning).toBe(true)
    // Installed during the sweep: the Library asks again (the installed count changed).
    const all = [game, other, third]
    deps.library.games = () => all
    deps.library.getGame = (id) => all.find((g) => g.id === id)
    expect((await service.compatible()).scanning).toBe(true)
    expect(await sentEvent(emitted, 'peerparty:compatible')).toEqual({
      ids: [game.id, other.id, third.id],
      scanning: false
    })
    expect(emitted.filter(([e]) => e === 'peerparty:compatible')).toHaveLength(1)
    service.dispose()
  })

  it('blocks a game whose folder has anti-cheat', async () => {
    const { service, emitted, game } = setup({
      probe: { antiCheat: ['BattlEye'], antiCheatComplete: true, exe: 'x.exe', services: ['eos'] }
    })
    await service.status(game.id)
    await sentEvent(emitted, 'peerparty:status')
    expect(await service.status(game.id)).toMatchObject({ supported: false, blocked: 'anti-cheat' })
    expect((await service.play(game.id)).ok).toBe(false)
    service.dispose()
  })

  it('downloads PeerParty, writes its portable settings, starts the game through it and tracks the session', async () => {
    const { service, deps, emitted, spawned, userData, game } = setup()
    const result = await service.play(game.id)
    expect(result.ok).toBe(true)
    const root = join(userData, 'PeerParty')
    expect(readFileSync(join(root, 'peerparty.exe'))).toEqual(exeBytes)
    expect(JSON.parse(readFileSync(join(root, 'peerparty-data', 'ui.json'), 'utf8'))).toEqual({
      prefs: { hotkeys: { guide: false } }
    })
    expect(spawned[0]!.file).toBe(join(root, 'peerparty.exe'))
    expect(spawned[0]!.args).toEqual([
      '--log-dir',
      join(root, 'logs'),
      'D:\\Games\\Thing\\Thing.exe'
    ])
    expect(deps.launcher.track).toHaveBeenCalledWith(game, spawned[0]!.child, {
      handoffDir: 'D:\\Games\\Thing',
      reason: 'PeerParty',
      launched: { optionId: 'default' }
    })
    expect(service.session()).toMatchObject({ gameId: game.id, title: 'Thing', pid: 5000 })
    expect(
      emitted
        .filter(([e]) => e === 'peerparty:progress')
        .map(([, p]) => (p as { phase: string }).phase)
    ).toEqual([
      'checking',
      'checking',
      'downloading',
      'verifying',
      'installing',
      'starting',
      'done'
    ])
    expect((await service.play(game.id)).error?.message).toMatch(/already running/)
    spawned[0]!.child.exitWith(0)
    expect(service.session()).toBeNull()
    expect(emitted.at(-1)).toEqual(['peerparty:session', { session: null }])
    service.dispose()
  })

  it("starts the remembered launch option's program (with its arguments) and records it", async () => {
    const loader = 'D:\\Games\\Thing\\ThingLoader.exe'
    const { service, deps, spawned, game } = setup({
      exeIo: {
        readdir: async () => [],
        isFile: async (p: string) => p.toLowerCase() === loader.toLowerCase(),
        readText: async () => null,
        rankedExes: async () => []
      }
    })
    Object.assign(game, {
      launchOptions: [
        {
          id: 'scan:aaaaaaaaaa',
          name: 'Loader',
          spec: { kind: 'exec', file: loader, args: ['-mods'], cwd: 'D:\\Games\\Thing' },
          isPlay: true,
          source: 'scan'
        }
      ],
      user: { launch: { defaultId: 'scan:aaaaaaaaaa' } }
    })
    const result = await service.play(game.id)
    expect(result.ok).toBe(true)
    expect(spawned[0]!.args.slice(2)).toEqual([loader, '-mods'])
    expect(deps.launcher.track).toHaveBeenCalledWith(game, spawned[0]!.child, {
      handoffDir: 'D:\\Games\\Thing',
      reason: 'PeerParty',
      launched: { optionId: 'scan:aaaaaaaaaa', exe: loader }
    })
    spawned[0]!.child.exitWith(0)
    service.dispose()
  })

  it("shows PeerParty's own error when it ends right away", async () => {
    const { service, emitted, spawned, game } = setup({
      stderr: 'peerparty: Steam is not running\n'
    })
    expect((await service.play(game.id)).ok).toBe(true)
    spawned[0]!.child.exitWith(1)
    expect(await sentEvent(emitted, 'launch:error')).toEqual({
      gameId: game.id,
      error: { kind: 'failed', message: 'PeerParty could not start Thing: Steam is not running' }
    })
    service.dispose()
  })

  it('starts one game at a time, so a second start cannot download PeerParty beside the first', async () => {
    let release: () => void = () => {}
    const held = new Promise<void>((r) => (release = r))
    let asked = false
    const slow = (async (url: string, init?: RequestInit) => {
      if (url === RELEASES_URL) {
        asked = true
        await held
      }
      return github(url, init)
    }) as unknown as typeof fetch
    const { service, spawned, game, other } = setup({ fetch: slow })
    const first = service.play(game.id)
    await vi.waitFor(() => {
      if (!asked) throw new Error('not asking GitHub yet')
    })
    const second = await service.play(other.id)
    expect(second.ok).toBe(false)
    expect(second.error?.message).toBe('Thing is already being started with PeerParty.')
    release()
    expect((await first).ok).toBe(true)
    expect(spawned).toHaveLength(1)
    service.dispose()
  })

  it('answers a start with the real scan even when the scan takes long', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      let finish: () => void = () => {}
      const scanned = new Promise<void>((r) => (finish = r))
      const { service, deps, game } = setup()
      deps.probe = async () => {
        await scanned
        return {
          antiCheat: [],
          antiCheatComplete: true,
          exe: 'D:\\Games\\Thing\\Thing.exe',
          services: ['eos']
        }
      }
      const started = service.play(game.id)
      await vi.advanceTimersByTimeAsync(45_000)
      finish()
      await vi.advanceTimersByTimeAsync(0)
      expect((await started).ok).toBe(true)
      service.dispose()
    } finally {
      vi.useRealTimers()
    }
  })

  it('treats a peerparty.exe with no path as ours: no second start', async () => {
    const { service, spawned, game } = setup({
      processes: async () => [
        { pid: 1, parentPid: null, name: 'steam.exe', path: null, sessionId: 1 },
        { pid: 2, parentPid: null, name: 'PeerParty.exe', path: null, sessionId: 1 }
      ]
    })
    const result = await service.play(game.id)
    expect(result.error?.message).toMatch(/already running a game/)
    expect(spawned).toHaveLength(0)
    service.dispose()
  })

  it('checks the folder for anti-cheat again before every start', async () => {
    let antiCheat: string[] = []
    const { service, emitted, spawned, game } = setup({
      probeAntiCheat: async () => ({ antiCheat, antiCheatComplete: true })
    })
    await service.status(game.id)
    await sentEvent(emitted, 'peerparty:status')
    expect(await service.status(game.id)).toMatchObject({ supported: true })
    // A game update added anti-cheat in a subfolder; the folder's cache key did not change.
    antiCheat = ['Easy Anti-Cheat']
    const result = await service.play(game.id)
    expect(result.ok).toBe(false)
    expect(result.error?.message).toContain('Easy Anti-Cheat')
    expect(spawned).toHaveLength(0)
    service.dispose()
  })

  it('starts split-screen with one player per controller, before the game, and tracks it as split-screen', async () => {
    const { service, deps, emitted, spawned, userData, game } = setup()
    const result = await service.play(game.id, { mode: 'split', pads: 3 })
    expect(result.ok).toBe(true)
    const root = join(userData, 'PeerParty')
    expect(spawned[0]!.args).toEqual([
      '--log-dir',
      join(root, 'logs'),
      '--copy-saves',
      '--split-screen',
      '--instances',
      '3',
      '--inputs',
      'auto',
      '--no-kbm',
      '--stagger',
      'smart',
      'D:\\Games\\Thing\\Thing.exe'
    ])
    expect(spawned[0]!.args).not.toContain('--player')
    expect(deps.launcher.track).toHaveBeenCalledWith(game, spawned[0]!.child, {
      handoffDir: 'D:\\Games\\Thing',
      reason: 'PeerParty split-screen',
      launched: { optionId: 'default' }
    })
    expect(service.session()).toMatchObject({ gameId: game.id, mode: 'split', players: 3 })
    const progress = emitted
      .filter(([e]) => e === 'peerparty:progress')
      .map(([, p]) => p as { mode?: string })
    expect(progress.every((p) => p.mode === 'split')).toBe(true)
    // One session at a time: LAN play waits for split-screen to end.
    expect((await service.play(game.id, { mode: 'lan' })).error?.message).toMatch(/already running/)
    spawned[0]!.child.exitWith(0)
    service.dispose()
  })

  it('starts 2 players at least, keeping the keyboard and mouse for player 1 without a pad each', async () => {
    const { service, spawned, game } = setup()
    expect((await service.play(game.id, { mode: 'split', pads: 0 })).ok).toBe(true)
    const args = spawned[0]!.args
    expect(args[args.indexOf('--instances') + 1]).toBe('2')
    expect(args).not.toContain('--no-kbm')
    expect(service.session()).toMatchObject({ mode: 'split', players: 2 })
    spawned[0]!.child.exitWith(0)
    service.dispose()
  })

  it("caps the players at the game's local maximum and at 16", async () => {
    const { service, spawned, game } = setup()
    game.metadata = { ...game.metadata, localPlayers: { max: 4 } } as Game['metadata']
    expect((await service.play(game.id, { mode: 'split', pads: 6 })).ok).toBe(true)
    let args = spawned[0]!.args
    expect(args[args.indexOf('--instances') + 1]).toBe('4')
    expect(args).toContain('--no-kbm')
    spawned[0]!.child.exitWith(0)
    game.metadata = { ...game.metadata, localPlayers: { max: 1 } } as Game['metadata']
    expect((await service.play(game.id, { mode: 'split', pads: 20 })).ok).toBe(true)
    args = spawned[1]!.args
    expect(args[args.indexOf('--instances') + 1]).toBe('16')
    spawned[1]!.child.exitWith(0)
    service.dispose()
  })

  it('refuses split-screen for a game with anti-cheat, like LAN play', async () => {
    const { service, spawned, game } = setup({
      probe: {
        antiCheat: ['EasyAntiCheat'],
        antiCheatComplete: true,
        exe: 'x.exe',
        services: ['eos']
      }
    })
    expect((await service.play(game.id, { mode: 'split', pads: 2 })).ok).toBe(false)
    expect(spawned).toHaveLength(0)
    service.dispose()
  })

  it('refuses split-screen while a PeerParty this PlayOut did not start runs', async () => {
    const { service, spawned, game, userData } = setup({
      processes: async () => [
        { pid: 1, parentPid: null, name: 'steam.exe', path: null, sessionId: 1 },
        {
          pid: 77,
          parentPid: null,
          name: 'peerparty.exe',
          path: join(userData, 'PeerParty', 'peerparty.exe'),
          sessionId: 1
        }
      ]
    })
    const result = await service.play(game.id, { mode: 'split', pads: 2 })
    expect(result.error?.message).toMatch(/already running a game/)
    expect(spawned).toHaveLength(0)
    service.dispose()
  })

  it("closes a split-screen session gently first, and leaves LAN play to the launcher's stop", async () => {
    const closed: number[] = []
    const { service, deps, spawned, game } = setup({
      closeGently: async (pid) => {
        closed.push(pid)
        spawned.at(-1)!.child.exitWith(0)
      }
    })
    expect(service.stop(game.id)).toBeNull()
    await service.play(game.id, { mode: 'split', pads: 2 })
    expect(await service.stop(game.id)).toBe(true)
    expect(closed).toEqual([5000])
    expect(deps.launcher.stop).not.toHaveBeenCalled()
    await service.play(game.id)
    expect(service.stop(game.id)).toBeNull()
    spawned.at(-1)!.child.exitWith(0)
    service.dispose()
  })

  it('ends a split-screen session that does not close by itself through the launcher', async () => {
    const { service, deps, spawned, game } = setup({ closeGently: async () => {} })
    await service.play(game.id, { mode: 'split', pads: 2 })
    expect(await service.stop(game.id)).toBe(true)
    expect(deps.launcher.stop).toHaveBeenCalledWith(game.id)
    spawned[0]!.child.exitWith(0)
    service.dispose()
  })

  describe('Close game on Linux', () => {
    const elf = Buffer.concat([Buffer.from([0x7f, 0x45, 0x4c, 0x46]), Buffer.alloc(64, 1)])
    const linuxRelease = (async (url: string) => {
      if (url === RELEASES_URL)
        return new Response(
          JSON.stringify([
            {
              tag_name: 'v2.0.0-beta.1',
              assets: [
                {
                  name: 'PeerParty-Linux-SteamOS.AppImage',
                  browser_download_url: 'https://dl/PeerParty-Linux-SteamOS.AppImage',
                  size: elf.length,
                  digest: `sha256:${createHash('sha256').update(elf).digest('hex')}`
                }
              ]
            }
          ])
        )
      return new Response(new Uint8Array(elf))
    }) as unknown as typeof fetch
    const proc = (pid: number, parentPid: number | null, name: string): ProcessInfo => ({
      pid,
      parentPid,
      name,
      path: null,
      sessionId: 1,
      createdAt: pid * 10
    })
    // PeerParty is pid 5000 (the first spawn); each copy runs in a process group of its own, below it.
    const session = (): ProcessInfo[] => [
      proc(1, null, 'steam'),
      proc(5000, 1, 'PeerParty-Linux-SteamOS.AppImage'),
      proc(6001, 5000, 'wine64-preloader'),
      proc(6002, 6001, 'Game.exe'),
      proc(6003, 5000, 'wine64-preloader'),
      proc(7000, 1, 'other')
    ]

    it('never sends PeerParty SIGTERM: its copies are asked to close and PeerParty ends by itself', async () => {
      let list = [proc(1, null, 'steam')]
      const signals: Array<[number, string]> = []
      const { service, deps, spawned, game } = setup({
        platform: 'linux',
        fetch: linuxRelease,
        processes: async () => list,
        signal: (pid, sig) => {
          signals.push([pid, sig])
          list = list.filter((p) => p.pid !== pid)
          if (!list.some((p) => p.pid > 6000 && p.pid < 7000)) spawned[0]!.child.exitWith(0)
        }
      })
      expect((await service.play(game.id, { mode: 'split', pads: 2 })).ok).toBe(true)
      list = session()
      expect(await service.stop(game.id)).toBe(true)
      expect(signals).toEqual([
        [6001, 'SIGTERM'],
        [6003, 'SIGTERM'],
        [6002, 'SIGTERM']
      ])
      expect(deps.launcher.stop).not.toHaveBeenCalled()
      service.dispose()
    })

    it('ends copies left behind, then PeerParty, when the session does not close in time', async () => {
      let list = [proc(1, null, 'steam')]
      const signals: Array<[number, string]> = []
      const { service, deps, game } = setup({
        platform: 'linux',
        fetch: linuxRelease,
        processes: async () => list,
        signal: (pid, sig) => signals.push([pid, sig])
      })
      expect((await service.play(game.id, { mode: 'split', pads: 2 })).ok).toBe(true)
      list = session()
      expect(await service.stop(game.id)).toBe(true)
      expect(signals.filter(([, s]) => s === 'SIGKILL').map(([pid]) => pid)).toEqual([
        6001, 6003, 6002, 5000
      ])
      expect(signals.some(([pid, s]) => pid === 5000 && s === 'SIGTERM')).toBe(false)
      expect(signals.some(([pid]) => pid === 7000 || pid === 1)).toBe(false)
      expect(deps.launcher.stop).toHaveBeenCalledWith(game.id)
      service.dispose()
    })

    it('still ends the copies when PeerParty exits before them', async () => {
      let list = [proc(1, null, 'steam')]
      const signals: Array<[number, string]> = []
      const { service, spawned, game } = setup({
        platform: 'linux',
        fetch: linuxRelease,
        processes: async () => list,
        signal: (pid, sig) => {
          signals.push([pid, sig])
          if (sig === 'SIGTERM' && pid === 6001) {
            list = list.filter((p) => p.pid !== 5000)
            spawned[0]!.child.exitWith(0)
          }
        }
      })
      expect((await service.play(game.id, { mode: 'split', pads: 2 })).ok).toBe(true)
      list = session()
      expect(await service.stop(game.id)).toBe(true)
      expect(signals.filter(([, s]) => s === 'SIGKILL').map(([pid]) => pid)).toEqual([
        6001, 6003, 6002
      ])
      service.dispose()
    })
  })

  it('downloads the AppImage on Linux and counts a PeerParty running from its mount as busy', async () => {
    const elf = Buffer.concat([Buffer.from([0x7f, 0x45, 0x4c, 0x46]), Buffer.alloc(64, 1)])
    const digest = createHash('sha256').update(elf).digest('hex')
    const linuxRelease = (async (url: string) => {
      if (url === RELEASES_URL)
        return new Response(
          JSON.stringify([
            {
              tag_name: 'v2.0.0-beta.1',
              assets: [
                {
                  name: 'PeerParty-Linux-SteamOS.AppImage',
                  browser_download_url: 'https://dl/PeerParty-Linux-SteamOS.AppImage',
                  size: elf.length,
                  digest: `sha256:${digest}`
                }
              ]
            }
          ])
        )
      return new Response(new Uint8Array(elf))
    }) as unknown as typeof fetch
    let list: ProcessInfo[] = [{ pid: 1, parentPid: null, name: 'steam', path: null, sessionId: 1 }]
    const { service, spawned, game, userData } = setup({
      platform: 'linux',
      fetch: linuxRelease,
      processes: async () => list
    })
    expect((await service.play(game.id, { mode: 'split', pads: 2 })).ok).toBe(true)
    expect(spawned[0]!.file).toBe(join(userData, 'PeerParty', 'PeerParty-Linux-SteamOS.AppImage'))
    spawned[0]!.child.exitWith(0)
    list = [
      ...list,
      {
        pid: 90,
        parentPid: null,
        name: 'peerparty',
        path: '/tmp/.mount_PeerPaX/usr/bin/peerparty',
        sessionId: 1
      }
    ]
    expect((await service.play(game.id, { mode: 'split', pads: 2 })).error?.message).toMatch(
      /already running a game/
    )
    service.dispose()
  })
})

describe('Offline Mode', () => {
  const offlineExe = (userData: string): string =>
    join(userData, 'PeerPartyOffline', 'peerparty.exe')
  /** GitHub with the fork's nightly release too (the same bytes, so the same checksum). */
  const withNightly = (base: typeof fetch = github, status?: number): typeof fetch =>
    (async (url: string, init?: RequestInit) => {
      if (url === OFFLINE_RELEASE_URL) {
        if (status) return new Response('{}', { status })
        return new Response(
          JSON.stringify({
            tag_name: 'nightly',
            name: 'PeerParty Nightly (111f72c)',
            assets: [
              {
                name: 'peerparty.exe',
                browser_download_url: 'https://dl/offline.exe',
                size: exeBytes.length
              },
              {
                name: 'peerparty.exe.sha256',
                browser_download_url: 'https://dl/offline.sha256',
                size: 80
              }
            ]
          })
        )
      }
      return base(url, init)
    }) as unknown as typeof fetch
  const solo = {
    id: 'epic:solo',
    title: 'Solo',
    installDir: 'D:\\Games\\Solo',
    metadata: { steamTags: { tags: ['Puzzle'] } } as Game['metadata']
  }

  // eslint-disable-next-line @typescript-eslint/explicit-function-return-type
  function offlineSetup(options: Parameters<typeof setup>[0] = {}, extra: Partial<Game> = solo) {
    const s = setup({ fetch: withNightly(), ...options })
    const game = makeGame(extra)
    const all = [s.game, s.other, game]
    s.deps.library.getGame = (id) => all.find((g) => g.id === id)
    s.deps.library.games = () => all
    s.deps.offlineMode = () => true
    return { ...s, solo: game }
  }
  const progressOf = (
    emitted: Array<[string, unknown]>,
    gameId: string
  ): Array<{ phase: string; mode?: string }> =>
    emitted
      .filter(([e, p]) => e === 'peerparty:progress' && (p as { gameId: string }).gameId === gameId)
      .map(([, p]) => p as { phase: string; mode?: string })

  it('does nothing while off: Play starts normally, and the status has no offline part', async () => {
    const { service, deps, spawned, game } = setup()
    expect(await service.playOffline(game.id)).toEqual({ kind: 'normal', notice: null })
    expect(spawned).toEqual([])
    expect((await service.status(game.id)).offline).toBeNull()
    deps.offlineMode = () => false
    expect((await service.status(game.id)).offline).toBeNull()
    service.dispose()
  })

  it("downloads the fork's build and starts a single-player game through it, tracked as a session", async () => {
    const { service, deps, emitted, spawned, userData, solo } = offlineSetup()
    const outcome = await service.playOffline(solo.id)
    expect(outcome.kind).toBe('started')
    expect(readFileSync(offlineExe(userData))).toEqual(exeBytes)
    expect(spawned[0]!.file).toBe(offlineExe(userData))
    expect(spawned[0]!.args).toEqual([
      '--log-dir',
      join(userData, 'PeerPartyOffline', 'logs'),
      '--room',
      'off',
      '--set',
      'internet=off',
      'D:\\Games\\Thing\\Thing.exe'
    ])
    expect(spawned[0]!.options.env?.['PEERPARTY_INTERNET']).toBe('0')
    expect(deps.launcher.track).toHaveBeenCalledWith(solo, spawned[0]!.child, {
      handoffDir: 'D:\\Games\\Solo',
      reason: 'PeerParty Offline Mode',
      launched: { optionId: 'default' }
    })
    expect(service.session()).toMatchObject({ gameId: solo.id, mode: 'offline' })
    const progress = progressOf(emitted, solo.id)
    expect(progress.every((p) => p.mode === 'offline')).toBe(true)
    expect(progress.map((p) => p.phase)).toContain('downloading')
    expect(progress.at(-1)?.phase).toBe('done')
    // Its own portable data folder, with the Home button left to PlayOut.
    expect(
      JSON.parse(
        readFileSync(join(userData, 'PeerPartyOffline', 'peerparty-data', 'ui.json'), 'utf8')
      )
    ).toEqual({ prefs: { hotkeys: { guide: false } } })
    // The LAN copy was never downloaded.
    expect(() => readFileSync(join(userData, 'PeerParty', 'peerparty.exe'))).toThrow()
    // Started twice: refused; a LAN start meanwhile too.
    expect(await service.playOffline(solo.id)).toMatchObject({ kind: 'failed' })
    expect((await service.play(solo.id)).error?.message).toMatch(/already running/)
    // Another game while it runs: that one starts normally, with a notice.
    const other = await service.playOffline('epic:other')
    expect(other).toMatchObject({ kind: 'normal' })
    expect((other as { notice: string }).notice).toMatch(/PeerParty is already running Solo/)
    spawned[0]!.child.exitWith(0)
    expect(service.session()).toBeNull()
    service.dispose()
  })

  it('starts Steam first when it is not running', async () => {
    let steamUp = false
    const {
      service,
      deps,
      solo: steamGame
    } = offlineSetup(
      {
        processes: async () =>
          steamUp ? [{ pid: 1, parentPid: null, name: 'steam.exe', path: null, sessionId: 1 }] : []
      },
      {
        ...solo,
        source: 'steam',
        externalId: '400',
        metadata: { steamTags: { tags: [], vac: false } } as Game['metadata']
      }
    )
    deps.openExternal = vi.fn(async () => {
      steamUp = true
    })
    expect((await service.playOffline(steamGame.id)).kind).toBe('started')
    expect(deps.openExternal).toHaveBeenCalledWith('steam://open/main')
    service.dispose()
  })

  it.each([
    [
      'anti-cheat in its folder',
      {
        probe: { antiCheat: ['EasyAntiCheat'], antiCheatComplete: true, exe: 'x.exe', services: [] }
      },
      solo,
      /EasyAntiCheat/
    ],
    [
      'an anti-cheat scan that did not finish',
      { probe: { antiCheat: [], antiCheatComplete: false, exe: 'x.exe', services: [] } },
      solo,
      /could not be fully checked/
    ],
    [
      'Steam not asked about Valve Anti-Cheat yet',
      {},
      { ...solo, source: 'steam' as const, externalId: '400' },
      /Valve Anti-Cheat/
    ],
    [
      'a competitive tag',
      {},
      { ...solo, metadata: { steamTags: { tags: ['Free to Play'] } } as Game['metadata'] },
      /free-to-play/
    ],
    [
      'no program',
      { probe: { antiCheat: [], antiCheatComplete: true, exe: null, services: [] } },
      solo,
      /could not find the game's program/
    ],
    [
      'a PeerParty PlayOut did not start',
      {
        processes: async () => [
          { pid: 9, parentPid: null, name: 'peerparty.exe', path: null, sessionId: 1 }
        ]
      },
      solo,
      /already running a game/
    ],
    [
      'a build that cannot be downloaded',
      { fetch: withNightly(github, 500) },
      solo,
      /could not be downloaded.*HTTP 500/
    ],
    ['Windows refusing to start it', { spawnError: 'EPERM' }, solo, /Windows security/]
  ])('starts normally with a notice for %s', async (_what, options, game, notice) => {
    const { service, spawned, emitted } = offlineSetup(options as Parameters<typeof setup>[0], game)
    const outcome = await service.playOffline('epic:solo')
    expect(outcome.kind).toBe('normal')
    const text = (outcome as { notice: string | null }).notice ?? ''
    expect(text).toMatch(/^Solo started normally, without Offline Mode\./)
    expect(text).toMatch(notice)
    if (!/EPERM|Windows/.test(String(notice))) expect(spawned).toEqual([])
    expect(service.session()).toBeNull()
    // The game page is not left "busy".
    expect(progressOf(emitted, 'epic:solo').at(-1)?.phase).toBe('done')
    service.dispose()
  })

  it('starts normally without a notice for a ROM, another PC game, a tool and a running game', async () => {
    const rom = offlineSetup({}, { ...solo, source: 'rom' })
    expect(await rom.service.playOffline('epic:solo')).toEqual({ kind: 'normal', notice: null })
    rom.service.dispose()
    const remote = offlineSetup({}, { ...solo, remote: {} as Game['remote'] })
    expect(await remote.service.playOffline('epic:solo')).toEqual({ kind: 'normal', notice: null })
    remote.service.dispose()
    const tool = offlineSetup(
      {},
      {
        ...solo,
        launchOptions: [
          {
            id: 'scan:bbbbbbbbbb',
            name: 'Editor',
            spec: { kind: 'exec', file: 'D:\\Games\\Solo\\Editor.exe', args: [] },
            isPlay: false,
            source: 'scan'
          }
        ]
      }
    )
    expect(
      await tool.service.playOffline('epic:solo', { launchOptionId: 'scan:bbbbbbbbbb' })
    ).toEqual({ kind: 'normal', notice: null })
    expect(tool.spawned).toEqual([])
    tool.service.dispose()
    const running = offlineSetup()
    running.deps.launcher.running = () => ({ gameId: 'epic:solo' }) as never
    expect(await running.service.playOffline('epic:solo')).toEqual({ kind: 'normal', notice: null })
    running.service.dispose()
  })

  it('refuses while an upgrade runs, and passes on the saves question with its kind', async () => {
    const blocked = offlineSetup()
    blocked.deps.launchBlocked = () => 'An upgrade is running.'
    expect(await blocked.service.playOffline('epic:solo')).toEqual({
      kind: 'failed',
      result: { ok: false, error: { kind: 'failed', message: 'An upgrade is running.' } }
    })
    blocked.service.dispose()
    const saves = offlineSetup()
    saves.deps.beforeGameLaunch = async (game, context) => {
      expect(context).toEqual({ streamed: false })
      expect(game.id).toBe('epic:solo')
      return { kind: 'save-conflict', message: 'Pick the saves.' }
    }
    expect(await saves.service.playOffline('epic:solo')).toEqual({
      kind: 'failed',
      result: { ok: false, error: { kind: 'save-conflict', message: 'Pick the saves.' } }
    })
    expect(saves.spawned).toEqual([])
    saves.service.dispose()
  })

  it("an option PeerParty cannot start starts normally, not the game's default program", async () => {
    const { service, spawned } = offlineSetup(
      {
        exeIo: {
          readdir: async () => [],
          isFile: async () => false,
          readText: async () => null,
          rankedExes: async () => []
        }
      },
      {
        ...solo,
        launchOptions: [
          {
            id: 'scan:cccccccccc',
            name: 'Elsewhere',
            spec: { kind: 'uri', uri: 'thing://run' },
            isPlay: true,
            source: 'scan'
          }
        ]
      }
    )
    const outcome = await service.playOffline('epic:solo', { launchOptionId: 'scan:cccccccccc' })
    expect(outcome.kind).toBe('normal')
    expect((outcome as { notice: string }).notice).toMatch(/program/)
    expect(spawned).toEqual([])
    service.dispose()
  })

  /** Every file exists; the folder's top-ranked program is Solo.exe (resolvePeerPartyExe's last fallback). */
  const anyFile: ExeIo = {
    readdir: async () => [],
    isFile: async () => true,
    readText: async () => null,
    rankedExes: async () => ['D:\\Games\\Solo\\Solo.exe']
  }
  const withOption = (file: string): Partial<Game> => ({
    ...solo,
    launchOptions: [
      {
        id: 'scan:dddddddddd',
        name: 'Mod loader',
        spec: { kind: 'exec', file, args: ['-mod'] },
        isPlay: true,
        source: 'scan'
      }
    ]
  })

  it("an option whose program is outside the game's folder starts normally, never the folder's main program", async () => {
    const { service, spawned } = offlineSetup(
      { exeIo: anyFile },
      withOption('E:\\Mods\\Loader.exe')
    )
    const outcome = await service.playOffline('epic:solo', { launchOptionId: 'scan:dddddddddd' })
    expect(outcome.kind).toBe('normal')
    expect((outcome as { notice: string }).notice).toMatch(/could not find the game's program/)
    expect(spawned).toEqual([])
    service.dispose()
  })

  it("an option's own program in the game folder starts through it with the option's arguments", async () => {
    const {
      service,
      deps,
      spawned,
      solo: game
    } = offlineSetup({ exeIo: anyFile }, withOption('D:\\Games\\Solo\\Alt.exe'))
    const outcome = await service.playOffline('epic:solo', { launchOptionId: 'scan:dddddddddd' })
    expect(outcome.kind).toBe('started')
    expect(spawned[0]!.args.slice(-2)).toEqual(['D:\\Games\\Solo\\Alt.exe', '-mod'])
    expect(deps.launcher.track).toHaveBeenCalledWith(game, spawned[0]!.child, {
      handoffDir: 'D:\\Games\\Solo',
      reason: 'PeerParty Offline Mode',
      launched: { optionId: 'scan:dddddddddd', exe: 'D:\\Games\\Solo\\Alt.exe' }
    })
    spawned[0]!.child.exitWith(0)
    service.dispose()
  })

  it('starts the game normally, with a notice, when PeerParty refuses it or fails early', async () => {
    const {
      service,
      deps,
      emitted,
      spawned,
      solo: game
    } = offlineSetup({
      stderr: 'peerparty: refusing to start: anti-cheat module EasyAntiCheat.dll found\n'
    })
    const launch = vi.fn(async () => ({ ok: true, startedAt: '2026-12-20T10:00:00.000Z' }))
    deps.launcher.launch = launch
    expect((await service.playOffline('epic:solo')).kind).toBe('started')
    spawned[0]!.child.exitWith(1)
    const notice = (await sentEvent(emitted, 'peerparty:offline-notice')) as { message: string }
    expect(notice.message).toMatch(/^Solo started normally, without Offline Mode\./)
    expect(notice.message).toMatch(/EasyAntiCheat/)
    expect(launch).toHaveBeenCalledWith(game, { launchOptionId: 'default' })
    expect(emitted.some(([e]) => e === 'launch:error')).toBe(false)
    service.dispose()
  })

  it("an early PeerParty failure that also fails the normal start reports the launcher's error", async () => {
    const { service, deps, emitted, spawned } = offlineSetup({ stderr: 'peerparty: no Proton\n' })
    deps.launcher.launch = vi.fn(async () => ({
      ok: false,
      error: { kind: 'failed' as const, message: 'Could not start Solo' }
    }))
    await service.playOffline('epic:solo')
    spawned[0]!.child.exitWith(1)
    expect(await sentEvent(emitted, 'launch:error')).toMatchObject({
      gameId: 'epic:solo',
      error: { message: 'Could not start Solo' }
    })
    expect(emitted.some(([e]) => e === 'peerparty:offline-notice')).toBe(false)
    service.dispose()
  })

  it('starts the game normally while another game is being started through PeerParty', async () => {
    let release: () => void = () => {}
    const held = new Promise<void>((r) => (release = r))
    const slowLan = (async (url: string, init?: RequestInit) => {
      if (url === RELEASES_URL) await held
      return github(url as never, init)
    }) as unknown as typeof fetch
    const { service, spawned, game } = offlineSetup({ fetch: withNightly(slowLan) })
    // The LAN start is under way (it waits for its download) when Play is pressed for another game.
    const lan = service.play(game.id)
    const outcome = await service.playOffline('epic:solo')
    expect(outcome.kind).toBe('normal')
    expect((outcome as { notice: string }).notice).toMatch(
      /^Solo started normally, without Offline Mode\. Thing is already being started/
    )
    // The same game twice is still refused.
    expect(await service.playOffline(game.id)).toMatchObject({ kind: 'failed' })
    release()
    expect((await lan).ok).toBe(true)
    spawned[0]!.child.exitWith(0)
    service.dispose()
  })

  it("the status says Play starts normally while another game's session runs, or for an option it can't start", async () => {
    const other = offlineSetup()
    await other.service.status('epic:solo')
    await sentEvent(other.emitted, 'peerparty:status')
    expect((await other.service.status('epic:solo')).offline?.through).toBe(true)
    expect((await other.service.play(other.game.id)).ok).toBe(true)
    expect((await other.service.status('epic:solo')).offline).toEqual({
      through: false,
      checking: false,
      reason: 'PeerParty is already running Thing.'
    })
    other.spawned[0]!.child.exitWith(0)
    expect((await other.service.status('epic:solo')).offline?.through).toBe(true)
    other.service.dispose()

    const outside = offlineSetup(
      { exeIo: anyFile },
      { ...withOption('E:\\Mods\\Loader.exe'), user: { launch: { defaultId: 'scan:dddddddddd' } } }
    )
    await outside.service.status('epic:solo')
    await sentEvent(outside.emitted, 'peerparty:status')
    expect((await outside.service.status('epic:solo')).offline).toMatchObject({
      through: false,
      reason: expect.stringMatching(/program/)
    })
    outside.service.dispose()
  })

  it('an explicit LAN start keeps the MaximumFreak build while Offline Mode is on', async () => {
    const { service, spawned, userData, game } = offlineSetup()
    expect((await service.play(game.id)).ok).toBe(true)
    expect(spawned[0]!.file).toBe(join(userData, 'PeerParty', 'peerparty.exe'))
    expect(spawned[0]!.args).not.toContain('--room')
    expect(service.session()?.mode).toBe('lan')
    // An Offline Mode start of another game meanwhile: normally, with a notice.
    expect(await service.playOffline('epic:solo')).toMatchObject({ kind: 'normal' })
    spawned[0]!.child.exitWith(0)
    service.dispose()
  })

  it('says in the status whether Play goes through Offline Mode, after scanning a single-player game', async () => {
    const { service, emitted, solo } = offlineSetup()
    const first = await service.status(solo.id)
    expect(first.offline).toEqual({ through: false, checking: true, reason: null })
    await sentEvent(emitted, 'peerparty:status')
    const scanned = await service.status(solo.id)
    expect(scanned.offline).toEqual({ through: true, checking: false, reason: null })
    // The LAN square is still not offered (no multiplayer).
    expect(scanned.supported).toBe(false)
    service.dispose()
    const ac = offlineSetup({
      probe: { antiCheat: ['BattlEye'], antiCheatComplete: true, exe: 'x.exe', services: [] }
    })
    await ac.service.status('epic:solo')
    await sentEvent(ac.emitted, 'peerparty:status')
    expect((await ac.service.status('epic:solo')).offline).toMatchObject({ through: false })
    ac.service.dispose()
    const rom = offlineSetup({}, { ...solo, source: 'rom' })
    expect((await rom.service.status('epic:solo')).offline).toBeNull()
    rom.service.dispose()
  })

  it('refreshOffline downloads the build and sends every step as peerparty:offline', async () => {
    const { service, emitted } = offlineSetup()
    expect((await service.offlineStatus()).installed).toBe(false)
    const status = await service.refreshOffline({ force: true })
    expect(status).toMatchObject({
      installed: true,
      name: 'PeerParty Nightly (111f72c)',
      commit: '111f72c',
      progress: null,
      error: null
    })
    const sent = emitted.filter(([e]) => e === 'peerparty:offline').map(([, p]) => p)
    expect(sent.length).toBeGreaterThan(1)
    expect(sent.at(-1)).toMatchObject({ installed: true, progress: null })
    // No LAN progress for a background download.
    expect(emitted.some(([e]) => e === 'peerparty:progress')).toBe(false)
    service.dispose()
    const failing = offlineSetup({ fetch: withNightly(github, 503) })
    const failed = await failing.service.refreshOffline({ force: true })
    expect(failed).toMatchObject({ installed: false, error: expect.stringMatching(/HTTP 503/) })
    failing.service.dispose()
  })
})
