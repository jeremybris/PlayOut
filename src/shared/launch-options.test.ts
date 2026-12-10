import { describe, expect, it } from 'vitest'
import {
  rememberedRun,
  chosenOption,
  DEFAULT_OPTION_ID,
  gameWithOption,
  isEmptyLaunchState,
  isInsideDir,
  joinArgs,
  needsChooser,
  playChoices,
  resolveLaunchOptions,
  steamDialogUri,
  tokenizeArgs,
  type ResolvedLaunchOption
} from './launch-options'
import type { Game, LaunchOption } from './types'

const DIR = 'C:\\Games\\Fallout New Vegas'

const GAME_ONLY: LaunchOption = {
  id: 'gog:aaaaaaaaaa',
  name: 'Fallout: New Vegas (game only)',
  spec: { kind: 'exec', file: `${DIR}\\FalloutNV.exe`, args: [], cwd: DIR },
  isPlay: true,
  source: 'store',
  exePath: `${DIR}\\FalloutNV.exe`
}
const GECK: LaunchOption = {
  id: 'gog:bbbbbbbbbb',
  name: 'G.E.C.K.',
  spec: { kind: 'exec', file: `${DIR}\\GECK.exe`, args: ['-editor'], cwd: DIR },
  isPlay: false,
  source: 'store'
}
const SCAN: LaunchOption = {
  id: 'scan:cccccccccc',
  name: 'Config',
  spec: { kind: 'exec', file: `${DIR}\\Config.exe`, args: [], cwd: DIR },
  isPlay: true,
  source: 'scan',
  suggested: true
}
const USER: LaunchOption = {
  id: 'user:0123abcd-0000-4000-8000-000000000000',
  name: 'Mod Organizer',
  spec: { kind: 'exec', file: 'D:\\Tools\\MO2\\ModOrganizer.exe', args: ['-p', 'NV'] },
  isPlay: true,
  source: 'user'
}

function game(overrides: Partial<Game> = {}): Game {
  return {
    id: 'gog:1454587428',
    source: 'gog',
    externalId: '1454587428',
    platformId: 'gog',
    title: 'Fallout: New Vegas',
    sortTitle: 'fallout: new vegas',
    installed: true,
    installDir: DIR,
    exePath: `${DIR}\\FalloutNVLauncher.exe`,
    launch: { kind: 'exec', file: `${DIR}\\FalloutNVLauncher.exe`, args: [], cwd: DIR },
    tracking: { mode: 'installDir', installDir: DIR },
    launchOptions: [GAME_ONLY, GECK, SCAN],
    launchName: 'Fallout: New Vegas',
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

describe('resolveLaunchOptions', () => {
  it("lists the default, the store and folder entries, then the user's, with names and flags", () => {
    const all = resolveLaunchOptions(game({ user: { launch: { added: [USER] } } }))
    expect(all.map((o) => o.id)).toEqual([
      DEFAULT_OPTION_ID,
      GAME_ONLY.id,
      GECK.id,
      SCAN.id,
      USER.id
    ])
    expect(all[0]).toMatchObject({ name: 'Fallout: New Vegas', isPlay: true, offered: true })
    expect(all.find((o) => o.id === GECK.id)).toMatchObject({ isPlay: false, offered: false })
    // A folder suggestion is listed but not offered at Play until the user turns it on.
    expect(all.find((o) => o.id === SCAN.id)).toMatchObject({ suggested: true, offered: false })
    expect(all.find((o) => o.id === USER.id)).toMatchObject({ source: 'user', offered: true })
  })

  it('applies renames, hiding (store/scan only), offered suggestions and the user order', () => {
    const all = resolveLaunchOptions(
      game({
        user: {
          launch: {
            added: [USER],
            names: { default: 'Launcher', [GAME_ONLY.id]: 'Game' },
            hidden: [GAME_ONLY.id, DEFAULT_OPTION_ID, USER.id],
            offered: [SCAN.id],
            order: [SCAN.id, 'gog:0000000000', DEFAULT_OPTION_ID]
          }
        }
      })
    )
    expect(all.map((o) => o.id)).toEqual([
      SCAN.id,
      DEFAULT_OPTION_ID,
      GAME_ONLY.id,
      GECK.id,
      USER.id
    ])
    expect(all.find((o) => o.id === DEFAULT_OPTION_ID)).toMatchObject({
      name: 'Launcher',
      hidden: false
    })
    expect(all.find((o) => o.id === GAME_ONLY.id)).toMatchObject({
      name: 'Game',
      hidden: true,
      offered: false
    })
    expect(all.find((o) => o.id === USER.id)).toMatchObject({ hidden: false, offered: true })
    expect(all.find((o) => o.id === SCAN.id)).toMatchObject({ offered: true })
  })

  it('gives emulator games only their default entry', () => {
    const rom = game({
      source: 'rom',
      launch: { kind: 'emulator', systemId: 'snes', romPath: 'C:\\roms\\a.sfc' }
    })
    expect(resolveLaunchOptions(rom).map((o) => o.id)).toEqual([DEFAULT_OPTION_ID])
  })
})

describe('needsChooser', () => {
  it('asks for two or more play choices without a remembered one', () => {
    expect(playChoices(game()).map((o) => o.id)).toEqual([DEFAULT_OPTION_ID, GAME_ONLY.id])
    expect(needsChooser(game())).toBe(true)
  })

  it('does not ask with a valid remembered choice, asks again when it is stale or alwaysAsk is on', () => {
    expect(needsChooser(game({ user: { launch: { defaultId: GAME_ONLY.id } } }))).toBe(false)
    expect(needsChooser(game({ user: { launch: { defaultId: 'gog:0000000000' } } }))).toBe(true)
    expect(
      needsChooser(game({ user: { launch: { defaultId: GAME_ONLY.id, alwaysAsk: true } } }))
    ).toBe(true)
    // A hidden option is no choice any more.
    expect(
      needsChooser(game({ user: { launch: { defaultId: GAME_ONLY.id, hidden: [GAME_ONLY.id] } } }))
    ).toBe(false)
  })

  it('never asks for a host game, an uninstalled one, an emulator game, a recompilation or one choice', () => {
    expect(
      needsChooser(
        game({ remote: { hostId: 'h', hostName: 'H', hostGameId: 'x' } as Game['remote'] })
      )
    ).toBe(false)
    expect(needsChooser(game({ installed: false }))).toBe(false)
    expect(
      needsChooser(
        game({ launch: { kind: 'emulator', systemId: 'snes', romPath: 'C:\\roms\\a.sfc' } })
      )
    ).toBe(false)
    expect(
      needsChooser(
        game({
          source: 'rom',
          metadata: { recomp: { installed: ['r1'], preferred: 'r1' } } as Game['metadata']
        })
      )
    ).toBe(false)
    expect(needsChooser(game({ launchOptions: [GECK, SCAN] }))).toBe(false)
  })
})

describe('chosenOption', () => {
  it('takes the option asked for (even a hidden one or a tool), and refuses an unknown id', () => {
    const g = game({ user: { launch: { hidden: [GAME_ONLY.id] } } })
    expect(chosenOption(g, { launchOptionId: GAME_ONLY.id })).toMatchObject({ id: GAME_ONLY.id })
    expect(chosenOption(g, { launchOptionId: GECK.id })).toMatchObject({
      id: GECK.id,
      isPlay: false
    })
    expect(chosenOption(g, { launchOptionId: 'user:ffffffff' })).toEqual({ error: 'gone' })
  })

  it('without an id: the remembered choice (alwaysAsk too: a stream never asks), else the default', () => {
    expect(chosenOption(game(), {})).toMatchObject({ id: DEFAULT_OPTION_ID })
    expect(
      chosenOption(game({ user: { launch: { defaultId: GAME_ONLY.id, alwaysAsk: true } } }), {})
    ).toMatchObject({ id: GAME_ONLY.id })
    expect(
      chosenOption(game({ user: { launch: { defaultId: 'gog:0000000000' } } }), {})
    ).toMatchObject({
      id: DEFAULT_OPTION_ID
    })
  })
})

describe('chosenOption without an id and a user order', () => {
  it('falls back to the default entry, never to a tool, hidden entry or unoffered suggestion moved first', () => {
    for (const first of [GECK.id, SCAN.id, GAME_ONLY.id]) {
      const g = game({
        user: {
          launch: {
            order: [first, DEFAULT_OPTION_ID, GAME_ONLY.id, GECK.id, SCAN.id],
            hidden: [GAME_ONLY.id],
            alwaysAsk: true
          }
        }
      })
      expect(chosenOption(g, {})).toMatchObject({ id: DEFAULT_OPTION_ID, isPlay: true })
    }
  })
})

describe('rememberedRun', () => {
  it('is the game itself with no remembered choice, else the game with that option', () => {
    expect(rememberedRun(game())).toMatchObject({ optionId: DEFAULT_OPTION_ID })
    expect(rememberedRun(game()).run.exePath).toBe(`${DIR}\\FalloutNVLauncher.exe`)
    const picked = rememberedRun(game({ user: { launch: { defaultId: GAME_ONLY.id } } }))
    expect(picked.optionId).toBe(GAME_ONLY.id)
    expect(picked.run.exePath).toBe(`${DIR}\\FalloutNV.exe`)
    expect(picked.run.launch).toEqual(GAME_ONLY.spec)
  })
})

describe('gameWithOption', () => {
  const pick = (g: Game, id: string): ResolvedLaunchOption => {
    const o = chosenOption(g, { launchOptionId: id })
    if ('error' in o) throw new Error('gone')
    return o
  }

  it('keeps the game for the default entry (its extraArgs too)', () => {
    const g = game({ user: { extraArgs: '-windowed' } })
    expect(gameWithOption(g, pick(g, DEFAULT_OPTION_ID), { streamed: false })).toBe(g)
  })

  it('starts an option with its own arguments, exe and the game tracking inside the folder', () => {
    const g = game({
      user: { extraArgs: '-windowed', launch: { args: { [GAME_ONLY.id]: '-nolauncher' } } }
    })
    const run = gameWithOption(g, pick(g, GAME_ONLY.id), { streamed: false })
    expect(run.launch).toEqual(GAME_ONLY.spec)
    expect(run.user.extraArgs).toBe('-nolauncher')
    expect(run.exePath).toBe(GAME_ONLY.spec.kind === 'exec' ? GAME_ONLY.spec.file : '')
    expect(run.tracking).toEqual(g.tracking)
    const geck = gameWithOption(g, pick(g, GECK.id), { streamed: false })
    expect(geck.user.extraArgs).toBeUndefined()
  })

  it('tracks a program outside the install folder by its own process; user args stay in its spec', () => {
    const g = game({
      user: { extraArgs: '-x', launch: { added: [USER], args: { [USER.id]: '-ignored' } } }
    })
    const run = gameWithOption(g, pick(g, USER.id), { streamed: false })
    expect(run.tracking).toEqual({ mode: 'spawned' })
    expect(run.user.extraArgs).toBeUndefined()
    expect(run.launch).toEqual(USER.spec)
  })

  it('keeps uwp tracking for another app of the same package', () => {
    const pfn = 'Microsoft.Chelan_8wekyb3d8bbwe'
    const g = game({
      source: 'xbox',
      launch: { kind: 'uwp', aumid: `${pfn}!Game` },
      tracking: { mode: 'uwp', packageFamilyName: pfn },
      launchOptions: [
        {
          id: 'xbox:NoAntiCheat',
          name: 'No AC',
          spec: { kind: 'uwp', aumid: `${pfn}!NoAntiCheat` },
          isPlay: true,
          source: 'store',
          exePath: 'C:\\XboxGames\\Halo\\Content\\MCC\\MCC-Win64-Shipping.exe'
        }
      ]
    })
    const run = gameWithOption(g, pick(g, 'xbox:NoAntiCheat'), { streamed: false })
    expect(run.tracking).toEqual(g.tracking)
    expect(run.exePath).toBe('C:\\XboxGames\\Halo\\Content\\MCC\\MCC-Win64-Shipping.exe')
  })

  it("Steam's launch menu: only for Steam games with the toggle, never in a stream", () => {
    const steam = game({
      id: 'steam:976730',
      source: 'steam',
      launch: { kind: 'uri', uri: 'steam://rungameid/976730' },
      launchOptions: undefined,
      user: { launch: { steamDialog: true } }
    })
    const def = pick(steam, DEFAULT_OPTION_ID)
    expect(gameWithOption(steam, def, { streamed: false }).launch).toEqual({
      kind: 'uri',
      uri: 'steam://launch/976730/Dialog'
    })
    expect(gameWithOption(steam, def, { streamed: true }).launch).toEqual(steam.launch)
    const off = { ...steam, user: {} }
    expect(gameWithOption(off, pick(off, DEFAULT_OPTION_ID), { streamed: false }).launch).toEqual(
      steam.launch
    )
    expect(
      steamDialogUri(
        {
          source: 'epic',
          launch: { kind: 'uri', uri: 'steam://rungameid/1' },
          user: { launch: { steamDialog: true } }
        },
        { streamed: false }
      )
    ).toBeNull()
  })
})

describe('helpers', () => {
  it('tokenizes and joins arguments', () => {
    expect(tokenizeArgs('-a "b c" \\"q')).toEqual(['-a', 'b c', '"q'])
    expect(tokenizeArgs(joinArgs(['-p', 'My Profile', '']))).toEqual(['-p', 'My Profile', ''])
  })

  it('compares paths case-insensitively on Windows', () => {
    expect(isInsideDir('C:\\Games\\X', 'c:/games/x/bin/a.exe')).toBe(true)
    expect(isInsideDir('C:\\Games\\X', 'C:\\Games\\XY\\a.exe')).toBe(false)
    expect(isInsideDir('/home/u/games/x', '/home/u/games/x/run.sh')).toBe(true)
  })

  it('knows an empty launch state', () => {
    expect(isEmptyLaunchState({})).toBe(true)
    expect(isEmptyLaunchState({ added: [], names: {} })).toBe(true)
    expect(isEmptyLaunchState({ steamDialog: true })).toBe(false)
  })
})
