import { describe, expect, it, vi } from 'vitest'

vi.mock('electron', () => ({
  app: {},
  BrowserWindow: class {},
  dialog: {},
  shell: {}
}))

import type { Game, LaunchOption } from '../../shared/types'
import { createHandlers, userPatchSchema, type AppServices } from './handlers'

const GAME_ONLY: LaunchOption = {
  id: 'gog:aaaaaaaaaa',
  name: 'Game only',
  spec: { kind: 'exec', file: 'C:\\G\\FalloutNV.exe', args: [] },
  isPlay: true,
  source: 'store'
}
const GECK: LaunchOption = { ...GAME_ONLY, id: 'gog:bbbbbbbbbb', name: 'GECK', isPlay: false }

function game(overrides: Partial<Game> = {}): Game {
  return {
    id: 'gog:1454587428',
    source: 'gog',
    externalId: '1454587428',
    platformId: 'gog',
    title: 'Fallout: New Vegas',
    sortTitle: 'fallout: new vegas',
    installed: true,
    installDir: 'C:\\G',
    launch: { kind: 'exec', file: 'C:\\G\\FalloutNVLauncher.exe', args: [] },
    tracking: { mode: 'installDir', installDir: 'C:\\G' },
    launchOptions: [GAME_ONLY, GECK],
    hidden: false,
    favorite: false,
    playtimeMinutes: 0,
    playCount: 0,
    addedAt: '2026-01-01T00:00:00.000Z',
    metadata: {},
    media: {},
    metadataStatus: 'done',
    user: {},
    ...overrides
  }
}

// The handlers plus what they called, for the assertions.
// eslint-disable-next-line @typescript-eslint/explicit-function-return-type
function setup(start: Game = game()) {
  let current = start
  const launches: unknown[][] = []
  const events: unknown[][] = []
  const recomps: unknown[][] = []
  const updates: unknown[][] = []
  const library = {
    requireGame: () => current,
    getGame: () => current,
    view: (g: Game) => g,
    updateGame: (id: string, patch: { user?: Record<string, unknown> }) => {
      updates.push([id, patch])
      current = { ...current, user: { ...current.user, ...(patch.user as Game['user']) } }
      return current
    }
  }
  const handlers = createHandlers({
    library,
    launcher: {
      launch: async (...args: unknown[]) => {
        launches.push(args)
        return { ok: false, error: { kind: 'save-conflict', message: 'saves' } }
      }
    },
    recomp: {
      launchRecomp: async (...args: unknown[]) => {
        recomps.push(args)
        return { ok: true }
      }
    },
    events: { emit: (...args: unknown[]) => events.push(args) },
    log: { error: vi.fn(), warn: vi.fn(), info: vi.fn() },
    window: { get: () => null }
  } as unknown as AppServices)
  return { handlers, launches, events, recomps, updates, current: () => current }
}

describe('user.launch patch', () => {
  const user = {
    id: 'user:0123abcd-0000-4000-8000-000000000000',
    name: 'Mod Organizer',
    spec: { kind: 'exec', file: 'D:\\MO2\\ModOrganizer.exe', args: ['-p', 'NV'], cwd: 'D:\\MO2' },
    isPlay: true,
    source: 'user'
  }

  it('accepts a full launch state and null', () => {
    const launch = {
      added: [user],
      hidden: ['gog:aaaaaaaaaa'],
      names: { default: 'Launcher', 'xbox:NoAntiCheat': 'No AC' },
      args: { 'scan:0123456789': '-windowed' },
      order: ['default', user.id],
      offered: ['scan:0123456789'],
      defaultId: user.id,
      alwaysAsk: true,
      steamDialog: true
    }
    expect(userPatchSchema.parse({ user: { launch } }).user?.launch).toEqual(launch)
    expect(userPatchSchema.parse({ user: { launch: null } }).user?.launch).toBeNull()
  })

  it('refuses relative programs, unknown id formats, too many programs and extra keys', () => {
    const bad = [
      { added: [{ ...user, spec: { ...user.spec, file: 'ModOrganizer.exe' } }] },
      { added: [{ ...user, id: 'store:1' }] },
      { added: [{ ...user, source: 'store' }] },
      { added: [{ ...user, spec: { kind: 'uri', uri: 'steam://x' } }] },
      { hidden: ['steam:620'] },
      { defaultId: 'DEFAULT' },
      { added: Array.from({ length: 21 }, () => user) },
      { surprise: true },
      { alwaysAsk: false }
    ]
    for (const launch of bad) expect(() => userPatchSchema.parse({ user: { launch } })).toThrow()
  })
})

describe('setLaunchDefault', () => {
  it('remembers a play choice and clears "ask every time"; null asks every time', async () => {
    const s = setup(game({ user: { launch: { alwaysAsk: true, names: { default: 'L' } } } }))
    await s.handlers.setLaunchDefault('gog:1454587428', 'gog:aaaaaaaaaa')
    expect(s.current().user.launch).toEqual({
      names: { default: 'L' },
      defaultId: 'gog:aaaaaaaaaa'
    })
    await s.handlers.setLaunchDefault('gog:1454587428', null)
    expect(s.current().user.launch).toEqual({ names: { default: 'L' }, alwaysAsk: true })
  })

  it('refuses a tool, an unknown option and a bad id', async () => {
    const s = setup()
    await expect(s.handlers.setLaunchDefault('gog:1454587428', 'gog:bbbbbbbbbb')).rejects.toThrow()
    await expect(s.handlers.setLaunchDefault('gog:1454587428', 'gog:cccccccccc')).rejects.toThrow()
    await expect(s.handlers.setLaunchDefault('gog:1454587428', 'nope' as never)).rejects.toThrow()
    expect(s.updates).toEqual([])
  })
})

describe('launchGame with a launch option', () => {
  it('passes the option on, and on the error event (the saves question starts the same one)', async () => {
    const s = setup()
    await s.handlers.launchGame('gog:1454587428', { launchOptionId: 'gog:aaaaaaaaaa' })
    expect(s.launches[0]![1]).toEqual({ launchOptionId: 'gog:aaaaaaaaaa' })
    expect(s.events[0]).toEqual([
      'launch:error',
      {
        gameId: 'gog:1454587428',
        error: { kind: 'save-conflict', message: 'saves' },
        launchOptionId: 'gog:aaaaaaaaaa'
      }
    ])
    await expect(
      s.handlers.launchGame('gog:1454587428', { launchOptionId: '../x' } as never)
    ).rejects.toThrow()
  })

  it('ignores it for a picked emulator, an emulator game and a recompilation', async () => {
    const s = setup(
      game({
        source: 'rom',
        launch: { kind: 'emulator', systemId: 'snes', romPath: 'C:\\roms\\a.sfc' },
        launchOptions: undefined
      })
    )
    await s.handlers.launchGame('gog:1454587428', {
      emulatorId: 'snes9x',
      launchOptionId: 'gog:aaaaaaaaaa'
    })
    await s.handlers.launchGame('gog:1454587428', { launchOptionId: 'gog:aaaaaaaaaa' })
    expect(s.launches.map((l) => l[1])).toEqual([{ emulatorId: 'snes9x' }, {}])

    const r = setup(
      game({
        source: 'rom',
        launch: { kind: 'emulator', systemId: 'n64', romPath: 'C:\\roms\\z.z64' },
        metadata: { recomp: { installed: ['r1'], preferred: 'r1' } } as Game['metadata']
      })
    )
    await r.handlers.launchGame('gog:1454587428', { launchOptionId: 'gog:aaaaaaaaaa' })
    expect(r.recomps).toHaveLength(1)
    expect(r.launches).toEqual([])
  })
})
