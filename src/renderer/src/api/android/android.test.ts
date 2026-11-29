import { createHash } from 'crypto'
import { describe, expect, it } from 'vitest'
import type { Game } from '@shared/types'
import { thumbnailNames, thumbnailUrls } from './art'
import type { AndroidApp, AndroidFileEntry } from './bridge'
import {
  ANDROID_SYSTEMS,
  buildLaunchIntent,
  chooseCommand,
  emulatorStatuses,
  findSystem,
  findSystemForFolder,
  parseComponent,
  resolveEmulator,
  safDocumentUri,
  systemInfos,
  tokenizeCommand,
  type LaunchContext
} from './emulators'
import { androidGameId, mergeAndroidApps, mergeRoms, romGameId } from './library'
import { cleanRomTitle, hashShort, resolvePath, sortTitle } from './paths'
import { scanRomListing } from './roms'

const ROOT = '/storage/emulated/0/ROMs'

function entries(files: Record<string, number>): AndroidFileEntry[] {
  const out = new Map<string, AndroidFileEntry>()
  for (const [relative, size] of Object.entries(files)) {
    const parts = relative.split('/')
    for (let i = 1; i <= parts.length; i++) {
      const path = `${ROOT}/${parts.slice(0, i).join('/')}`
      if (out.has(path)) continue
      const dir = i < parts.length || relative.endsWith('/')
      out.set(path, { path, name: parts[i - 1], dir, size: dir ? 0 : size, modified: 0 })
    }
  }
  return [...out.values()]
}

function context(installed: string[], romPath = `${ROOT}/snes/Game (USA).sfc`): LaunchContext {
  return {
    romPath,
    romsRoot: ROOT,
    externalRoot: '/storage/emulated/0',
    installed: new Set(installed),
    readText: async () => null
  }
}

describe('paths', () => {
  it('hashes like the desktop (base64url SHA-1, 16 characters)', () => {
    for (const text of [
      'snes/Super Mario World (USA).sfc',
      '',
      'ünïcödé/ゲーム.iso',
      'a'.repeat(200)
    ]) {
      const expected = createHash('sha1').update(text).digest('base64url').slice(0, 16)
      expect(hashShort(text)).toBe(expected)
    }
  })

  it('cleans ROM titles as the desktop does', () => {
    expect(cleanRomTitle('Super Mario World (USA) [!].sfc')).toEqual({
      title: 'Super Mario World',
      tags: ['USA', '!']
    })
    expect(cleanRomTitle('Legend of Zelda, The (USA).sfc').title).toBe('The Legend of Zelda')
    expect(sortTitle('The Legend of Zelda: A Link')).toBe('legend of zelda a link')
  })

  it('resolves playlist entries against their folder', () => {
    expect(resolvePath('/a/b', 'c.chd')).toBe('/a/b/c.chd')
    expect(resolvePath('/a/b', '../d/e.bin')).toBe('/a/d/e.bin')
    expect(resolvePath('/a/b', 'sub\\f.bin')).toBe('/a/b/sub/f.bin')
  })
})

describe('Android systems', () => {
  it('keeps the desktop systems and gives them Android commands', () => {
    const snes = findSystem('snes')!
    expect(snes.extensions).toContain('.sfc')
    expect(snes.emulators[0].command).toContain('%EMULATOR_RETROARCH%')
    expect(snes.emulators[0].label).toMatch(/\(RetroArch\)$/)
    expect(snes.emulators.some((e) => e.label === 'Snes9x EX+')).toBe(true)
    expect(findSystemForFolder('SuperNintendo')?.id).toBe('snes')
    // The Android app "systems" are not ROM folders here.
    expect(ANDROID_SYSTEMS.some((s) => s.id === 'androidgames')).toBe(false)
    // No Windows command leaks through.
    for (const s of ANDROID_SYSTEMS)
      for (const e of s.emulators) expect(e.command).not.toMatch(/\.exe|\.dll/i)
  })

  it('finds an emulator by the packages of its find rules', () => {
    expect(parseComponent('com.armsx2/.MainActivity')).toEqual({
      packageName: 'com.armsx2',
      activity: 'com.armsx2.MainActivity'
    })
    expect(resolveEmulator('RETROARCH', new Set(['com.retroarch']))?.packageName).toBe(
      'com.retroarch'
    )
    // The 64-bit build wins when both are installed (the rule order).
    expect(
      resolveEmulator('RETROARCH', new Set(['com.retroarch', 'com.retroarch.aarch64']))?.packageName
    ).toBe('com.retroarch.aarch64')
    expect(resolveEmulator('RETROARCH', new Set())).toBeNull()
    expect(
      resolveEmulator('RETROARCH', new Set(['com.retroarch', 'com.retroarch.aarch64']), {
        RETROARCH: 'com.retroarch'
      })
    ).toMatchObject({ packageName: 'com.retroarch', foundBy: 'override' })
  })

  it('reports statuses and the commands that can run', () => {
    const installed = new Set(['org.ppsspp.ppsspp'])
    const statuses = emulatorStatuses(installed)
    expect(statuses[0].id).toBe('RETROARCH')
    expect(statuses[0].path).toBeNull()
    expect(statuses.find((s) => s.id === 'PPSSPP')).toMatchObject({
      name: 'PPSSPP',
      path: 'org.ppsspp.ppsspp',
      foundBy: 'rule'
    })
    const psp = systemInfos({ psp: 3 }, installed).find((s) => s.id === 'psp')!
    expect(psp.gameCount).toBe(3)
    expect(psp.availableEmulators).toEqual(['ppsspp-standalone'])
  })

  it('prefers an installed emulator when nothing was chosen', () => {
    const psp = findSystem('psp')!
    const game = {
      user: {},
      launch: { kind: 'emulator', systemId: 'psp', romPath: '/x.iso' }
    } as Pick<Game, 'user' | 'launch'>
    expect(chooseCommand(psp, game, {}, new Set(['org.ppsspp.ppsspp']))?.id).toBe(
      'ppsspp-standalone'
    )
    // Nothing installed: the system's first command (its failure names what to install).
    expect(chooseCommand(psp, game, {}, new Set())?.id).toBe(psp.emulators[0].id)
    // The user's choice for the system wins over what is installed.
    expect(
      chooseCommand(psp, game, { psp: psp.emulators[0].id }, new Set(['org.ppsspp.ppsspp']))?.id
    ).toBe(psp.emulators[0].id)
  })
})

describe('launch intents', () => {
  it('tokenizes ES-DE commands, quoted values included', () => {
    expect(
      tokenizeCommand(
        `%EMULATOR_MAME4DROID-CURRENT% %ACTION%=android.intent.action.VIEW %EXTRA_cli_params%="-rompath '%GAMEDIRRAW%' -cart '%ROMRAW%'" %DATA%=a7800`
      )
    ).toEqual([
      { name: 'EMULATOR_MAME4DROID-CURRENT' },
      { name: 'ACTION', value: 'android.intent.action.VIEW' },
      { name: 'EXTRA_cli_params', value: "-rompath '%GAMEDIRRAW%' -cart '%ROMRAW%'" },
      { name: 'DATA', value: 'a7800' }
    ])
  })

  it('builds the SAF document URI of a ROM', () => {
    expect(safDocumentUri('/storage/emulated/0/ROMs/snes/Game (USA).sfc')).toBe(
      'content://com.android.externalstorage.documents/document/primary%3AROMs%2Fsnes%2FGame%20(USA).sfc'
    )
    expect(safDocumentUri('/storage/1A2B-3C4D/roms/gba/x.gba')).toBe(
      'content://com.android.externalstorage.documents/document/1A2B-3C4D%3Aroms%2Fgba%2Fx.gba'
    )
  })

  it('starts a RetroArch core with the ROM, core and config extras', async () => {
    const command = findSystem('snes')!.emulators[0].command
    const plan = await buildLaunchIntent(command, context(['com.retroarch.aarch64']))
    expect(plan).toEqual({
      ok: true,
      spec: {
        packageName: 'com.retroarch.aarch64',
        activity: 'com.retroarch.browser.retroactivity.RetroActivityFuture',
        flags: [],
        extras: [
          {
            type: 'string',
            key: 'CONFIGFILE',
            value: '/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg'
          },
          {
            type: 'string',
            key: 'LIBRETRO',
            value: '/data/data/com.retroarch.aarch64/cores/snes9x_libretro_android.so'
          },
          { type: 'string', key: 'ROM', value: `${ROOT}/snes/Game (USA).sfc` }
        ]
      }
    })
  })

  it('starts a standalone emulator with action, data and activity flags', async () => {
    const drastic = findSystem('nds')!.emulators.find((e) => e.id === 'drastic-standalone')!
    const plan = await buildLaunchIntent(
      drastic.command,
      context(['com.dsemu.drastic'], `${ROOT}/nds/Game.nds`)
    )
    expect(plan.ok).toBe(true)
    if (!plan.ok) return
    expect(plan.spec.packageName).toBe('com.dsemu.drastic')
    expect(plan.spec.flags).toEqual(['clearTask', 'clearTop'])
    expect(plan.spec.data).toBe(
      'content://com.android.externalstorage.documents/document/primary%3AROMs%2Fnds%2FGame.nds'
    )
  })

  it('hands a provider URI to emulators that ask for one', async () => {
    const system = ANDROID_SYSTEMS.find((s) =>
      s.emulators.some((e) => /%DATA%=%ROMPROVIDER%/.test(e.command))
    )!
    const command = system.emulators.find((e) => /%DATA%=%ROMPROVIDER%/.test(e.command))!
    const emulator = /%EMULATOR_([^%]+)%/.exec(command.command)![1]
    const status = emulatorStatuses(new Set()).find((s) => s.id === emulator)!
    const romPath = `${ROOT}/${system.id}/Game.bin`
    const plan = await buildLaunchIntent(
      command.command,
      context([status.searchedPaths[0]], romPath)
    )
    expect(plan.ok).toBe(true)
    if (plan.ok) {
      expect(plan.spec.dataFile).toBe(romPath)
      expect(plan.spec.data).toBeUndefined()
    }
  })

  it('names the emulator to install when it is missing', async () => {
    const command = findSystem('psp')!.emulators.find((e) => e.id === 'ppsspp-standalone')!.command
    const plan = await buildLaunchIntent(command, context([]))
    expect(plan).toMatchObject({ ok: false, kind: 'emulator-missing', emulatorId: 'PPSSPP' })
    if (!plan.ok) expect(plan.message).toContain('PPSSPP is not installed')
  })

  it('injects a game id from the file beside the ROM', async () => {
    const command =
      '%EMULATOR_ARMSX3% %ACTION%=android.intent.action.VIEW %EXTRA_title_id%=%INJECT%=%BASENAME%.ps3'
    const ctx = context(['com.armsx3'], `${ROOT}/ps3/Game.ps3`)
    const missing = await buildLaunchIntent(command, ctx)
    expect(missing).toMatchObject({ ok: false, kind: 'file-missing' })
    const plan = await buildLaunchIntent(command, {
      ...ctx,
      readText: async (path) => (path === `${ROOT}/ps3/Game.ps3` ? ' BLUS12345\n' : null)
    })
    expect(plan.ok && plan.spec.extras).toEqual([
      { type: 'string', key: 'title_id', value: 'BLUS12345' }
    ])
  })

  it('builds an intent for every command of every system', async () => {
    const everything = new Set(emulatorStatuses(new Set()).flatMap((s) => s.searchedPaths))
    let count = 0
    for (const system of ANDROID_SYSTEMS)
      for (const e of system.emulators) {
        const plan = await buildLaunchIntent(e.command, {
          ...context([...everything], `${ROOT}/${system.id}/Game.bin`),
          readText: async () => 'ID'
        })
        expect(plan.ok, `${system.id} ${e.id}`).toBe(true)
        if (plan.ok) {
          expect(plan.spec.activity).toMatch(/\./)
          for (const extra of plan.spec.extras)
            expect(String(extra.value), `${system.id} ${e.id} ${extra.key}`).not.toMatch(
              /%[A-Z_]+%/
            )
          if (plan.spec.data) expect(plan.spec.data).not.toMatch(/%[A-Z_]+%/)
        }
        count++
      }
    expect(count).toBeGreaterThan(500)
  })
})

describe('ROM scan', () => {
  it('lists one game per ROM, hides playlist members and skips what is not a game', async () => {
    const texts: Record<string, string> = {
      [`${ROOT}/psx/Final Fantasy VII (USA).m3u`]:
        'Final Fantasy VII (USA) (Disc 1).chd\nFinal Fantasy VII (USA) (Disc 2).chd\n'
    }
    const result = await scanRomListing({
      romsRoot: ROOT,
      entries: entries({
        'snes/Super Mario World (USA).sfc': 100,
        'snes/Hacks/Kaizo (v1.2).smc': 50,
        'snes/media/covers/Super Mario World.png': 5,
        'snes/.hidden.sfc': 1,
        'snes/notes.txt': 1,
        'psx/Final Fantasy VII (USA).m3u': 70,
        'psx/Final Fantasy VII (USA) (Disc 1).chd': 10,
        'psx/Final Fantasy VII (USA) (Disc 2).chd': 10,
        'gba/noload.txt': 0,
        'gba/Skipped.gba': 1,
        'arcade/neogeo.zip': 1,
        'arcade/mslug.zip': 1,
        'bios/scph1001.bin': 1,
        'Photos/cat.jpg': 1
      }),
      findSystemForFolder,
      readText: async (path) => texts[path] ?? null
    })
    expect(result.games.map((g) => g.externalId).sort()).toEqual([
      'arcade/mslug.zip',
      'psx/Final Fantasy VII (USA).m3u',
      'snes/Hacks/Kaizo (v1.2).smc',
      'snes/Super Mario World (USA).sfc'
    ])
    expect(result.unknownFolders).toEqual(['Photos'])
    expect(result.systemsScanned.sort()).toEqual(['arcade', 'psx', 'snes'])
    const mario = result.games.find((g) => g.title === 'Super Mario World')!
    expect(mario).toMatchObject({
      source: 'rom',
      platformId: 'snes',
      romPath: `${ROOT}/snes/Super Mario World (USA).sfc`,
      launch: { kind: 'emulator', systemId: 'snes' },
      extra: { tags: 'USA', extension: '.sfc', fileSize: 100 }
    })
  })
})

describe('library merge', () => {
  const app = (
    packageName: string,
    label: string,
    patch: Partial<AndroidApp> = {}
  ): AndroidApp => ({
    packageName,
    label,
    isGame: true,
    isSystem: false,
    firstInstallTime: Date.UTC(2026, 0, 2),
    lastUpdateTime: Date.UTC(2026, 5, 1),
    apkSize: 1000,
    ...patch
  })

  it('adds games shown, other apps hidden, and leaves system apps and itself out', () => {
    const games = new Map<string, Game>()
    const result = mergeAndroidApps(
      games,
      [
        app('com.game.one', 'Game One'),
        app('com.tool.files', 'Files', { isGame: false }),
        app('com.android.chrome', 'Chrome', { isGame: false, isSystem: true }),
        app('com.playout.app', 'PlayOut')
      ],
      'com.playout.app'
    )
    expect(result.added).toEqual([androidGameId('com.game.one'), androidGameId('com.tool.files')])
    const one = games.get('manual:android:com.game.one')!
    expect(one).toMatchObject({
      source: 'manual',
      platformId: 'android',
      title: 'Game One',
      installed: true,
      hidden: false,
      addedAt: '2026-01-02T00:00:00.000Z',
      extra: { androidPackage: 'com.game.one' },
      installSize: { bytes: 1000, how: 'store' }
    })
    expect(one.media.cover).toMatch(/^\/appcover\/com\.game\.one\.png/)
    expect(games.get('manual:android:com.tool.files')!.hidden).toBe(true)
  })

  it('keeps what the user did across rescans and drops uninstalled apps', () => {
    const games = new Map<string, Game>()
    mergeAndroidApps(
      games,
      [app('a.b', 'A'), app('c.d', 'C'), app('e.f', 'E', { isGame: false })],
      'x'
    )
    games.get('manual:android:a.b')!.favorite = true
    games.get('manual:android:e.f')!.hidden = false
    const again = mergeAndroidApps(games, [app('e.f', 'E renamed', { isGame: false })], 'x')
    // The favourite stays, greyed out; the untouched one goes.
    expect(games.get('manual:android:a.b')).toMatchObject({ installed: false, favorite: true })
    expect(games.has('manual:android:c.d')).toBe(false)
    expect(again.removed).toEqual(['manual:android:c.d'])
    // The app the user chose to show stays shown, and follows its new name.
    expect(games.get('manual:android:e.f')).toMatchObject({ hidden: false, title: 'E renamed' })
  })

  it('gives ROMs the desktop ids and keeps their art and play time', () => {
    const games = new Map<string, Game>()
    const scanned = {
      source: 'rom' as const,
      externalId: 'snes/Super Mario World (USA).sfc',
      platformId: 'snes',
      title: 'Super Mario World',
      romPath: `${ROOT}/snes/Super Mario World (USA).sfc`,
      launch: {
        kind: 'emulator' as const,
        systemId: 'snes',
        romPath: `${ROOT}/snes/Super Mario World (USA).sfc`
      },
      tracking: { mode: 'spawned' as const },
      extra: { fileSize: 100 }
    }
    const id = romGameId('snes', scanned.externalId)
    expect(id).toBe(
      `rom:snes:${createHash('sha1').update(scanned.externalId).digest('base64url').slice(0, 16)}`
    )
    expect(mergeRoms(games, [scanned]).added).toEqual([id])
    const game = games.get(id)!
    game.media.cover = '/media/x.png'
    game.playtimeMinutes = 30
    game.playCount = 1
    expect(mergeRoms(games, [scanned])).toEqual({ added: [], updated: [], removed: [] })
    expect(games.get(id)!.media.cover).toBe('/media/x.png')
    // The file is gone: a played game stays, greyed out.
    mergeRoms(games, [])
    expect(games.get(id)).toMatchObject({ installed: false, playtimeMinutes: 30 })
    // Found again.
    expect(mergeRoms(games, [scanned]).updated).toEqual([id])
    expect(games.get(id)!.installed).toBe(true)
  })
})

describe('box art', () => {
  it('tries the file name, then the name without its disc, then common regions', () => {
    expect(thumbnailNames('Final Fantasy VII (USA) (Disc 1).chd')).toEqual([
      'Final Fantasy VII (USA) (Disc 1)',
      'Final Fantasy VII (USA)'
    ])
    expect(thumbnailNames('Tetris.gb').slice(0, 3)).toEqual([
      'Tetris',
      'Tetris (USA)',
      'Tetris (World)'
    ])
  })

  it('builds libretro thumbnail URLs for known systems only', () => {
    expect(thumbnailUrls('snes', 'Super Mario World (USA).sfc')[0]).toBe(
      'https://raw.githubusercontent.com/libretro-thumbnails/Nintendo_-_Super_Nintendo_Entertainment_System/master/Named_Boxarts/Super%20Mario%20World%20(USA).png'
    )
    expect(thumbnailUrls('snes', 'Q&A: Quiz (USA).sfc')[0]).toContain('Q_A_%20Quiz%20(USA).png')
    expect(thumbnailUrls('arcade', 'mslug.zip')).toEqual([])
  })
})
