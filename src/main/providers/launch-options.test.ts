// Launch options from the stores and the folder scan: GOG `.info` tasks, Xbox applications with MicrosoftGame.config,
// a PC game's other programs (shared/launch-options.ts; ARCHITECTURE.md §4.3).
import { promises as fs, readFileSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

vi.mock('../logger', () => {
  const log = {
    debug: () => undefined,
    info: () => undefined,
    warn: () => undefined,
    error: () => undefined
  }
  return { createLogger: () => log }
})

import type { Logger } from '../logger'
import type { RegistryKey } from '../system/registry'
import { gogGamesFromRegistry, gogLaunchOptions, parseGogInfo, readGogInfo } from './gog'
import {
  createManualProvider,
  MAX_SCAN_OPTIONS,
  scanLaunchOptions,
  tooBroadToSearch,
  type ExeCandidate
} from './manual'
import {
  buildScannedGame,
  buildScannedGameWithOptions,
  parseMicrosoftGameConfig,
  xboxLaunchOptions,
  type AppxPackageRecord
} from './xbox'

const FIXTURES = join(__dirname, '__fixtures__', 'launch-options')
const NV_INFO = readFileSync(join(FIXTURES, 'goggame-1454587428.info'), 'utf8')
const MCC_CONFIG = readFileSync(join(FIXTURES, 'MicrosoftGame.mcc.config'), 'utf8')
const NV_DIR = 'C:\\GOG Games\\Fallout New Vegas'
const quiet: Logger = { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} }

describe('GOG .info tasks', () => {
  it('reads play and support tasks; bad JSON is null', () => {
    const info = parseGogInfo(NV_INFO)!
    expect(info.playTasks).toHaveLength(5)
    expect(info.playTasks[0]).toMatchObject({
      isPrimary: true,
      category: 'launcher',
      path: 'FalloutNVLauncher.exe'
    })
    expect(info.supportTasks[0]).toMatchObject({ name: 'G.E.C.K.', arguments: '-editor' })
    expect(parseGogInfo('{ nope')).toBeNull()
    expect(parseGogInfo('[]')).toBeNull()
  })

  it('with Galaxy: the default stays Galaxy (named by the primary task), the game exe is a play option', () => {
    const galaxyLaunch = {
      kind: 'exec' as const,
      file: 'C:\\GOG Galaxy\\GalaxyClient.exe',
      args: ['/command=runGame'],
      cwd: 'C:\\GOG Galaxy'
    }
    const found = gogLaunchOptions(parseGogInfo(NV_INFO)!, NV_DIR, {
      galaxy: true,
      registryLaunch: galaxyLaunch,
      arch64: true
    })
    expect(found.launchName).toBe('Fallout: New Vegas')
    expect(found.options.map((o) => [o.name, o.isPlay])).toEqual([
      ['Fallout: New Vegas (game only)', true],
      ['G.E.C.K.', false]
    ])
    expect(found.options[0]).toMatchObject({
      source: 'store',
      spec: { kind: 'exec', file: join(NV_DIR, 'FalloutNV.exe'), args: [], cwd: NV_DIR },
      exePath: join(NV_DIR, 'FalloutNV.exe')
    })
    expect(found.options[1]!.spec).toMatchObject({ args: ['-editor'] })
    // No document, no link, no path leaving the folder.
    expect(found.options.some((o) => /manual|evil|support/i.test(o.name))).toBe(false)
    for (const o of found.options) expect(o.id).toMatch(/^gog:[0-9a-f]{10}$/)
    // The ids do not change from one scan to the next.
    const again = gogLaunchOptions(parseGogInfo(NV_INFO)!, NV_DIR, {
      galaxy: true,
      registryLaunch: galaxyLaunch,
      arch64: true
    })
    expect(again.options.map((o) => o.id)).toEqual(found.options.map((o) => o.id))
  })

  it('without Galaxy: the registry exe (the launcher) is not listed twice; the game exe remains', () => {
    const found = gogLaunchOptions(parseGogInfo(NV_INFO)!, NV_DIR, {
      galaxy: false,
      registryLaunch: {
        kind: 'exec',
        file: join(NV_DIR, 'FalloutNVLauncher.exe'),
        args: [],
        cwd: NV_DIR
      },
      arch64: true
    })
    expect(found.options.map((o) => o.name)).toEqual(['Fallout: New Vegas (game only)', 'G.E.C.K.'])
  })

  it('drops a 32-bit task when a 64-bit one of the same kind exists', () => {
    const info = parseGogInfo(
      JSON.stringify({
        playTasks: [
          {
            isPrimary: true,
            category: 'game',
            name: 'Game',
            path: 'x64\\game.exe',
            type: 'FileTask',
            osBitness: ['64']
          },
          {
            category: 'game',
            name: 'Game 32',
            path: 'x86\\game.exe',
            type: 'FileTask',
            osBitness: ['32']
          },
          { category: 'tool', name: 'Settings', path: 'settings.exe', type: 'FileTask' }
        ]
      })
    )!
    const found = gogLaunchOptions(info, NV_DIR, {
      galaxy: true,
      registryLaunch: { kind: 'uri', uri: 'x' },
      arch64: true
    })
    expect(found.options.map((o) => o.name)).toEqual(['Settings'])
  })

  describe('scan with the .info file', () => {
    let dir: string
    beforeEach(async () => {
      dir = await fs.mkdtemp(join(tmpdir(), 'playout-gog-options-'))
      for (const f of ['FalloutNVLauncher.exe', 'FalloutNV.exe', 'GECK.exe'])
        await fs.writeFile(join(dir, f), 'x')
      await fs.writeFile(join(dir, 'goggame-1454587428.info'), NV_INFO)
    })
    afterEach(async () => {
      await fs.rm(dir, { recursive: true, force: true })
    })

    it('fills launchOptions and launchName on the scanned game, and reads the file again only when it changed', async () => {
      const games: RegistryKey = {
        name: 'HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\GOG.com\\Games',
        leaf: 'Games',
        values: {},
        subkeys: [
          {
            name: 'HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\GOG.com\\Games\\1454587428',
            leaf: '1454587428',
            values: {
              gameName: 'Fallout: New Vegas',
              path: dir,
              exe: join(dir, 'FalloutNVLauncher.exe')
            },
            subkeys: []
          }
        ]
      }
      const [game] = await gogGamesFromRegistry(games, null, { log: quiet })
      expect(game!.launchName).toBe('Fallout: New Vegas')
      expect(game!.launchOptions!.map((o) => o.name)).toEqual([
        'Fallout: New Vegas (game only)',
        'G.E.C.K.'
      ])
      const path = join(dir, 'goggame-1454587428.info')
      const first = await readGogInfo(path)
      expect(await readGogInfo(path)).toBe(first)
      await fs.writeFile(path, NV_INFO + ' ')
      const later = new Date(Date.now() + 5000)
      await fs.utimes(path, later, later)
      expect(await readGogInfo(path)).not.toBe(first)
    })
  })
})

const MCC: AppxPackageRecord = {
  name: 'Microsoft.Chelan',
  packageFamilyName: 'Microsoft.Chelan_8wekyb3d8bbwe',
  packageFullName: 'Microsoft.Chelan_1.3528.0.0_x64__8wekyb3d8bbwe',
  publisher: 'CN=Microsoft Corporation',
  installLocation: 'C:\\Program Files\\WindowsApps\\Microsoft.Chelan_1.3528.0.0_x64__8wekyb3d8bbwe',
  realInstallLocation: 'C:\\XboxGames\\Halo- The Master Chief Collection\\Content',
  signatureKind: 'Store',
  hasGameConfig: true,
  displayName: 'Halo: The Master Chief Collection',
  appId: 'Game',
  protocols: ['ms-xbl-5a3f2b7c'],
  apps: [
    { id: 'Game', displayName: null, executable: 'mcclauncher.exe' },
    {
      id: 'NoAntiCheat',
      displayName: 'Halo: MCC (Anti-Cheat Disabled)',
      executable: 'MCC\\Binaries\\Win64\\MCC-Win64-Shipping.exe'
    }
  ]
}

describe('Xbox applications', () => {
  it('reads every executable of MicrosoftGame.config', () => {
    const config = parseMicrosoftGameConfig(MCC_CONFIG)!
    expect(config.executables.map((e) => e.id)).toEqual(['Game', 'NoAntiCheat', 'Unlisted'])
    expect(config.executables[1]).toMatchObject({
      name: 'MCC\\Binaries\\Win64\\MCC-Win64-Shipping.exe',
      overrideDisplayName: 'Halo: MCC (Anti-Cheat Disabled)'
    })
    expect(config.displayName).toBe('Halo: The Master Chief Collection')
    expect(parseMicrosoftGameConfig('<nope')).toBeNull()
  })

  it('makes every further application a launch option; config executables without one are left out', () => {
    const found = xboxLaunchOptions(MCC, parseMicrosoftGameConfig(MCC_CONFIG))
    expect(found.launchName).toBe('Halo: The Master Chief Collection')
    expect(found.options).toEqual([
      {
        id: 'xbox:NoAntiCheat',
        name: 'Halo: MCC (Anti-Cheat Disabled)',
        spec: { kind: 'uwp', aumid: 'Microsoft.Chelan_8wekyb3d8bbwe!NoAntiCheat' },
        isPlay: true,
        source: 'store',
        exePath:
          'C:\\XboxGames\\Halo- The Master Chief Collection\\Content\\MCC\\Binaries\\Win64\\MCC-Win64-Shipping.exe'
      }
    ])
    const game = buildScannedGameWithOptions(
      { ...MCC },
      undefined,
      parseMicrosoftGameConfig(MCC_CONFIG)
    )
    expect(game.launch).toEqual({ kind: 'uwp', aumid: 'Microsoft.Chelan_8wekyb3d8bbwe!Game' })
    expect(game.launchOptions).toHaveLength(1)
  })

  it('keeps the default (record.appId) out of the options when the first Application is unlisted', () => {
    // Manifest: Helper (AppListEntry none), Game, GameNoAC: Play starts Helper; Game and GameNoAC are options.
    const record = {
      ...MCC,
      appId: 'Helper',
      appDisplayName: 'Helper',
      apps: [
        { id: 'Game', displayName: 'Game', executable: 'game.exe' },
        { id: 'GameNoAC', displayName: 'GameNoAC', executable: 'game-noac.exe' }
      ]
    }
    const found = xboxLaunchOptions(record, null)
    expect(found.launchName).toBe('Helper')
    expect(found.options.map((o) => o.id)).toEqual(['xbox:Game', 'xbox:GameNoAC'])
    // The listed default is still left out.
    const listed = xboxLaunchOptions({ ...record, appId: 'Game' }, null)
    expect(listed.launchName).toBe('Game')
    expect(listed.options.map((o) => o.id)).toEqual(['xbox:GameNoAC'])
  })

  it('gives a one-application package no options (and a record without apps no fields at all)', () => {
    const single = { ...MCC, apps: [MCC.apps![0]!] }
    const game = buildScannedGameWithOptions(single, undefined, null)
    expect(game.launchOptions).toEqual([])
    expect(game.launchName).toBe('')
    const { apps: _apps, ...old } = MCC
    void _apps
    expect(buildScannedGameWithOptions(old, undefined, null)).toEqual(buildScannedGame(old))
  })
})

function candidate(relativePath: string, size = 1000): ExeCandidate {
  const name = relativePath.split('\\').pop()!
  return {
    path: `C:\\Games\\Fallout New Vegas\\${relativePath}`,
    relativePath,
    name,
    size,
    depth: relativePath.split('\\').length - 1
  }
}

describe('PC game folder programs', () => {
  it('keeps the other ranked programs as suggestions, never anti-cheat ones', () => {
    const all = [
      candidate('FalloutNV.exe', 15_000_000),
      candidate('FalloutNVLauncher.exe', 4_000_000),
      candidate('EasyAntiCheat_Setup.exe', 900_000)
    ]
    const options = scanLaunchOptions('Fallout New Vegas', all, all[0]!.path)
    expect(options).toEqual([
      {
        id: expect.stringMatching(/^scan:[0-9a-f]{10}$/),
        name: 'FalloutNVLauncher',
        spec: {
          kind: 'exec',
          file: 'C:\\Games\\Fallout New Vegas\\FalloutNVLauncher.exe',
          args: [],
          cwd: 'C:\\Games\\Fallout New Vegas'
        },
        isPlay: true,
        source: 'scan',
        suggested: true
      }
    ])
    expect(scanLaunchOptions('Fallout New Vegas', all, all[0]!.path)[0]!.id).toBe(options[0]!.id)
  })

  it('keeps at most a few', () => {
    const many = Array.from({ length: 12 }, (_, i) => candidate(`tool${i}.exe`))
    expect(scanLaunchOptions('X', many, many[0]!.path)).toHaveLength(MAX_SCAN_OPTIONS)
  })

  it('refuses to search a drive root or the profile', async () => {
    expect(tooBroadToSearch('C:\\')).toBe(true)
    expect(tooBroadToSearch(process.env['USERPROFILE'] ?? process.env['HOME'] ?? '/')).toBe(true)
    expect(tooBroadToSearch('C:\\Games\\Fallout New Vegas')).toBe(false)
    const provider = createManualProvider({ library: { games: () => [] }, log: quiet })
    const root = process.platform === 'win32' ? 'C:\\' : '/'
    await expect(
      provider.findPrograms({
        installDir: root,
        launch: { kind: 'exec', file: join(root, 'a.exe'), args: [] }
      })
    ).rejects.toThrow()
  })
})
