import { mkdtemp, mkdir, rm, writeFile } from 'fs/promises'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import {
  findHeroicDirs,
  heroicLaunchUri,
  parseHeroicSize,
  scanHeroicEpic,
  scanHeroicGog
} from './heroic'

let root: string
let heroic: string

beforeEach(async () => {
  root = await mkdtemp(join(tmpdir(), 'playout-heroic-'))
  heroic = join(root, '.config', 'heroic')
  await mkdir(join(heroic, 'legendaryConfig', 'legendary', 'metadata'), { recursive: true })
  await mkdir(join(heroic, 'gog_store'), { recursive: true })
  await mkdir(join(heroic, 'store_cache'), { recursive: true })
})

afterEach(async () => {
  await rm(root, { recursive: true, force: true })
})

describe('parseHeroicSize', () => {
  it('reads bytes and the text sizes of gogdl', () => {
    expect(parseHeroicSize(1234)).toBe(1234)
    expect(parseHeroicSize('1.5 GiB')).toBe(Math.round(1.5 * 1024 ** 3))
    expect(parseHeroicSize('512 MiB')).toBe(512 * 1024 ** 2)
    expect(parseHeroicSize('?')).toBe(0)
    expect(parseHeroicSize(undefined)).toBe(0)
  })
})

describe('heroicLaunchUri', () => {
  it('names the runner and encodes the app name', () => {
    expect(heroicLaunchUri('legendary', 'Fortnite')).toBe(
      'heroic://launch?appName=Fortnite&runner=legendary'
    )
    expect(heroicLaunchUri('gog', 'a b')).toBe('heroic://launch?appName=a%20b&runner=gog')
  })
})

describe('findHeroicDirs', () => {
  it('finds the native config folder', async () => {
    const saved = process.env.XDG_CONFIG_HOME
    delete process.env.XDG_CONFIG_HOME
    try {
      expect(await findHeroicDirs(root)).toEqual([heroic])
      expect(await findHeroicDirs(join(root, 'nobody'))).toEqual([])
    } finally {
      if (saved !== undefined) process.env.XDG_CONFIG_HOME = saved
    }
  })
})

describe('scanHeroicEpic', () => {
  it('lists installed games with the ids the artwork sources need, without DLC or missing folders', async () => {
    const game = join(root, 'Games', 'Fortnite')
    await mkdir(game, { recursive: true })
    await writeFile(join(game, 'Launcher.exe'), '')
    await writeFile(
      join(heroic, 'legendaryConfig', 'legendary', 'installed.json'),
      JSON.stringify({
        Fortnite: {
          app_name: 'Fortnite',
          title: 'Fortnite',
          install_path: game,
          executable: 'Launcher.exe',
          install_size: 5000,
          is_dlc: false
        },
        Dlc: { app_name: 'Dlc', title: 'A DLC', install_path: game, is_dlc: true },
        Gone: { app_name: 'Gone', title: 'Gone', install_path: join(root, 'nowhere') }
      })
    )
    await writeFile(
      join(heroic, 'legendaryConfig', 'legendary', 'metadata', 'Fortnite.json'),
      JSON.stringify({ metadata: { namespace: 'fn', id: 'abc123' } })
    )
    const games = await scanHeroicEpic(heroic)
    expect(games).toHaveLength(1)
    expect(games[0]).toMatchObject({
      source: 'epic',
      externalId: 'Fortnite',
      platformId: 'epic',
      title: 'Fortnite',
      installDir: game,
      exePath: join(game, 'Launcher.exe'),
      launch: { kind: 'uri', uri: 'heroic://launch?appName=Fortnite&runner=legendary' },
      tracking: { mode: 'installDir', installDir: game },
      extra: { epicAppName: 'Fortnite', epicNamespace: 'fn', epicCatalogItemId: 'abc123' }
    })
  })

  it('is empty without an installed.json', async () => {
    expect(await scanHeroicEpic(heroic)).toEqual([])
  })
})

describe('scanHeroicGog', () => {
  it('takes titles from the library cache and falls back to the folder name', async () => {
    const witcher = join(root, 'Games', 'The Witcher 3')
    const other = join(root, 'Games', 'Some Game')
    await mkdir(witcher, { recursive: true })
    await mkdir(other, { recursive: true })
    await writeFile(
      join(heroic, 'gog_store', 'installed.json'),
      JSON.stringify({
        installed: [
          { appName: '1495134320', install_path: witcher, install_size: '35.2 GiB' },
          { appName: '42', install_path: other },
          { appName: '43', install_path: other, is_dlc: true }
        ]
      })
    )
    await writeFile(
      join(heroic, 'store_cache', 'gog_library.json'),
      JSON.stringify({ games: [{ app_name: '1495134320', title: 'The Witcher 3: Wild Hunt' }] })
    )
    const games = await scanHeroicGog(heroic)
    expect(games.map((g) => [g.externalId, g.title])).toEqual([
      ['1495134320', 'The Witcher 3: Wild Hunt'],
      ['42', 'Some Game']
    ])
    expect(games[0].launch).toEqual({
      kind: 'uri',
      uri: 'heroic://launch?appName=1495134320&runner=gog'
    })
    expect(games[0].extra).toMatchObject({ gogProductId: '1495134320' })
  })
})
