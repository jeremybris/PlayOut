// Installed Android games as a PlayOut source. It takes the place of the Windows store scanners and the "manual"
// source (a user-added .exe): a scan lists the apps Android itself marks as games, plus any app the user added by
// hand (Add games), each launched through its own launcher activity. Records use the 'manual' source id, so every
// part of PlayOut that already handles user-added games (editing, art, hiding, removing) handles them unchanged.
import type { Game, Platform, ScannedGame } from '../../../src/shared/types'
import type { Logger } from '../../../src/main/logger'
import type { ManualProvider } from '../../../src/main/providers/types'
import type { LibraryService } from '../../../src/main/services/library-service'
import { native, type NativeApp } from './native'

export const ANDROID_PLATFORM: Platform = {
  id: 'android',
  name: 'Android',
  kind: 'pc',
  icon: 'android',
  sortOrder: 5
}

export const APP_URI = 'android-app://'

/** The package a game record starts, or null when it is not an Android app's record. */
export function packageOf(game: Pick<Game, 'launch' | 'source'>): string | null {
  if (game.source !== 'manual' || game.launch.kind !== 'uri') return null
  return game.launch.uri.startsWith(APP_URI) ? game.launch.uri.slice(APP_URI.length) : null
}

/** Emulators and front ends Android marks as games: they are tools, not games to show in the library. */
const NOT_GAMES = [
  /^com\.retroarch(\.|$)/,
  /^org\.dolphinemu\./,
  /^org\.ppsspp\./,
  /^com\.github\.stenzek\.duckstation$/,
  /^xyz\.aethersx2\./,
  /^org\.citra\./,
  /^io\.github\.lime3ds\./,
  /^org\.azahar_emu\./,
  /^org\.yuzu\./,
  /^org\.es_de\./,
  /^com\.playout\.app$/,
  /^com\.google\.android\.play\.games$/
]

/** Whether an installed app belongs in the library as it is (a game), or starts out hidden (anything else). */
export function showsAsGame(app: Pick<NativeApp, 'isGame' | 'packageName'>): boolean {
  return app.isGame && !NOT_GAMES.some((re) => re.test(app.packageName))
}

export interface AndroidAppsProvider extends ManualProvider {
  /** Forget the cached app list (a package was installed or removed). */
  invalidate(): void
  apps(): Promise<NativeApp[]>
}

export function createAndroidAppsProvider(deps: {
  library: LibraryService
  mediaTempDir: string
  log: Logger
}): AndroidAppsProvider {
  const { library, log } = deps
  let cache: Promise<NativeApp[]> | null = null
  const apps = (): Promise<NativeApp[]> => (cache ??= native.call<NativeApp[]>('apps.list'))

  /** The app's icon and a cover drawn from it, written as PNGs for the media cache to copy. */
  async function artOf(app: NativeApp): Promise<ScannedGame['localMedia']> {
    const dir = `${deps.mediaTempDir}/${app.packageName}`
    try {
      const made = await native.call<{ icon?: string; cover?: string; hero?: string }>(
        'apps.art',
        app.packageName,
        dir
      )
      return made && (made.icon || made.cover) ? made : undefined
    } catch (err) {
      log.warn(`no icon for ${app.packageName}`, err)
      return undefined
    }
  }

  async function scannedOf(app: NativeApp, withArt: boolean): Promise<ScannedGame> {
    return {
      source: 'manual',
      externalId: app.packageName,
      platformId: ANDROID_PLATFORM.id,
      title: app.label,
      launch: { kind: 'uri', uri: `${APP_URI}${app.packageName}` },
      tracking: { mode: 'none' },
      ...(withArt ? { localMedia: await artOf(app) } : {}),
      extra: { androidPackage: app.packageName, androidVersion: app.versionName }
    }
  }

  return {
    id: 'manual',
    name: 'Android games',
    platforms: () => [ANDROID_PLATFORM],
    async detectClient() {
      return { installed: true }
    },
    invalidate: () => (cache = null),
    apps,

    async scanInstalled(ctx) {
      cache = null
      const installed = await apps()
      const byPackage = new Map(installed.map((a) => [a.packageName, a]))
      // The games already in the library: art is made only for apps seen for the first time.
      const known = new Map(
        library
          .games()
          .filter((g) => g.source === 'manual')
          .map((g) => [g.externalId, g])
      )
      // Games, and every other app the user installed (a streaming app, an emulator): those arrive hidden
      // (backend/index.ts), so Show hidden games and Unhide bring the wanted ones into the library.
      const wanted = new Map<string, NativeApp>()
      for (const app of installed) if (app.isGame || !app.system) wanted.set(app.packageName, app)
      // Apps the user added stay for as long as they are installed.
      for (const id of known.keys()) {
        const app = byPackage.get(id)
        if (app) wanted.set(id, app)
      }
      const result: ScannedGame[] = []
      for (const app of wanted.values()) {
        const before = known.get(app.packageName)
        result.push(await scannedOf(app, !before || !before.media.cover))
        ctx.progress(result.length, app.label)
      }
      return result
    },

    /** Add games: `exePath` is the picked app ('android-app://<package>' from the app picker, or a package name). */
    async addGame(input) {
      const pkg = input.exePath.replace(APP_URI, '').trim()
      const app = (await apps()).find((a) => a.packageName === pkg)
      if (!app) throw new Error(`${pkg} is not an installed app.`)
      const scanned = await scannedOf(app, true)
      return input.title ? { ...scanned, title: input.title } : scanned
    },

    // Windows: look for games in a folder of programs. Android apps are not files in folders.
    async scanFolder() {
      return []
    },

    // Launch options: an app has no other programs to start.
    async findPrograms() {
      return []
    }
  }
}
