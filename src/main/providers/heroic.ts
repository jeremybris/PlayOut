// Epic Games and GOG on Linux. Neither store has a Linux client; Heroic Games Launcher is the client people use for
// both (it wraps `legendary` for Epic and `gogdl` for GOG and runs the games through Wine/Proton). Installed games
// are read from Heroic's own files, without sign-in, and launched through its `heroic://` protocol so Heroic applies
// the Wine prefix, the cloud saves and the game's settings.
//   Epic   <heroic>/legendaryConfig/legendary/installed.json        { [appName]: { title, install_path, executable, install_size, is_dlc } }
//          <heroic>/legendaryConfig/legendary/metadata/<app>.json   { metadata: { namespace, id } }   (for artwork)
//   GOG    <heroic>/gog_store/installed.json                        { installed: [{ appName, install_path, is_dlc, install_size }] }
//          <heroic>/store_cache/gog_library.json                    { games: [{ app_name, title }] }  (titles)
// <heroic> is ~/.config/heroic, or ~/.var/app/com.heroicgameslauncher.hgl/config/heroic for the Flatpak.
import { homedir } from 'os'
import { basename, isAbsolute, join } from 'path'
import { STORE_PLATFORMS } from '../../shared/platforms'
import type { ClientInfo, ScannedGame } from '../../shared/types'
import { isDirectory, isFile, readJson } from '../util/fs'
import type { GameProvider } from './types'

export type HeroicRunner = 'legendary' | 'gog'

export function heroicConfigCandidates(home: string = homedir()): string[] {
  const xdg = process.env.XDG_CONFIG_HOME
  return [
    ...(xdg ? [join(xdg, 'heroic')] : []),
    join(home, '.config', 'heroic'),
    join(home, '.var', 'app', 'com.heroicgameslauncher.hgl', 'config', 'heroic')
  ]
}

/** Every Heroic config folder that exists (a native install and a Flatpak can live side by side). */
export async function findHeroicDirs(home: string = homedir()): Promise<string[]> {
  const found: string[] = []
  for (const dir of heroicConfigCandidates(home))
    if (!found.includes(dir) && (await isDirectory(dir))) found.push(dir)
  return found
}

export function heroicLaunchUri(runner: HeroicRunner, appName: string): string {
  return `heroic://launch?appName=${encodeURIComponent(appName)}&runner=${runner}`
}

/** Heroic's GOG sizes are text ("1.21 GiB"); legendary's are bytes. 0 when unknown. */
export function parseHeroicSize(value: unknown): number {
  if (typeof value === 'number' && Number.isFinite(value) && value > 0) return Math.round(value)
  if (typeof value !== 'string') return 0
  const m = /^\s*([0-9]+(?:[.,][0-9]+)?)\s*([KMGT]?)i?B?\s*$/i.exec(value)
  if (!m) return 0
  const scale = { '': 1, K: 1024, M: 1024 ** 2, G: 1024 ** 3, T: 1024 ** 4 }[
    m[2].toUpperCase() as '' | 'K' | 'M' | 'G' | 'T'
  ]
  return Math.round(Number(m[1].replace(',', '.')) * scale)
}

interface LegendaryInstalled {
  app_name?: unknown
  title?: unknown
  install_path?: unknown
  executable?: unknown
  install_size?: unknown
  is_dlc?: unknown
}

const text = (v: unknown): string => (typeof v === 'string' ? v.trim() : '')

export async function scanHeroicEpic(heroicDir: string): Promise<ScannedGame[]> {
  const legendary = join(heroicDir, 'legendaryConfig', 'legendary')
  const installed = await readJson<Record<string, LegendaryInstalled>>(
    join(legendary, 'installed.json')
  )
  if (!installed || typeof installed !== 'object') return []
  const games: ScannedGame[] = []
  for (const [key, entry] of Object.entries(installed)) {
    if (!entry || typeof entry !== 'object' || entry.is_dlc === true) continue
    const appName = text(entry.app_name) || key
    const installDir = text(entry.install_path)
    if (!appName || !installDir || !(await isDirectory(installDir))) continue
    const extra: Record<string, string | number> = {
      epicAppName: appName,
      epicInstallSize: parseHeroicSize(entry.install_size),
      heroicRunner: 'legendary'
    }
    const meta = await readJson<{ metadata?: { namespace?: unknown; id?: unknown } }>(
      join(legendary, 'metadata', `${appName}.json`)
    )
    if (text(meta?.metadata?.namespace)) extra.epicNamespace = text(meta?.metadata?.namespace)
    if (text(meta?.metadata?.id)) extra.epicCatalogItemId = text(meta?.metadata?.id)
    const executable = text(entry.executable)
    const exePath = executable
      ? isAbsolute(executable)
        ? executable
        : join(installDir, executable)
      : undefined
    games.push({
      source: 'epic',
      externalId: appName,
      platformId: STORE_PLATFORMS.epic.id,
      title: text(entry.title) || basename(installDir),
      installDir,
      exePath: exePath && (await isFile(exePath)) ? exePath : undefined,
      launch: { kind: 'uri', uri: heroicLaunchUri('legendary', appName) },
      tracking: { mode: 'installDir', installDir },
      extra
    })
  }
  return games
}

interface GogInstalled {
  appName?: unknown
  install_path?: unknown
  install_size?: unknown
  is_dlc?: unknown
}

export async function scanHeroicGog(heroicDir: string): Promise<ScannedGame[]> {
  const file = await readJson<{ installed?: GogInstalled[] }>(
    join(heroicDir, 'gog_store', 'installed.json')
  )
  const installed = Array.isArray(file?.installed) ? file.installed : []
  if (!installed.length) return []
  const titles = new Map<string, string>()
  const library = await readJson<{ games?: { app_name?: unknown; title?: unknown }[] }>(
    join(heroicDir, 'store_cache', 'gog_library.json')
  )
  for (const g of Array.isArray(library?.games) ? library.games : [])
    if (text(g?.app_name) && text(g?.title)) titles.set(text(g.app_name), text(g.title))
  const games: ScannedGame[] = []
  for (const entry of installed) {
    if (!entry || typeof entry !== 'object' || entry.is_dlc === true) continue
    const id = text(entry.appName)
    const installDir = text(entry.install_path)
    if (!id || !installDir || !(await isDirectory(installDir))) continue
    games.push({
      source: 'gog',
      externalId: id,
      platformId: STORE_PLATFORMS.gog.id,
      title: titles.get(id) ?? basename(installDir),
      installDir,
      launch: { kind: 'uri', uri: heroicLaunchUri('gog', id) },
      tracking: { mode: 'installDir', installDir },
      extra: {
        gogProductId: id,
        gogInstallSize: parseHeroicSize(entry.install_size),
        heroicRunner: 'gog'
      }
    })
  }
  return games
}

function createHeroicProvider(
  id: 'epic' | 'gog',
  scan: (heroicDir: string) => Promise<ScannedGame[]>
): GameProvider {
  return {
    id,
    name: STORE_PLATFORMS[id].name,
    platforms: () => [STORE_PLATFORMS[id]],
    async detectClient(): Promise<ClientInfo> {
      const [dir] = await findHeroicDirs()
      return dir ? { installed: true, path: dir } : { installed: false }
    },
    async scanInstalled(ctx) {
      const seen = new Set<string>()
      const games: ScannedGame[] = []
      for (const dir of await findHeroicDirs()) {
        for (const game of await scan(dir)) {
          if (seen.has(game.externalId)) continue
          seen.add(game.externalId)
          games.push(game)
        }
      }
      ctx.log.info(`${id} (Heroic): ${games.length} installed games`)
      ctx.progress(games.length)
      return games
    }
  }
}

/** Linux: the Epic Games source, read from Heroic Games Launcher. */
export const heroicEpicProvider = createHeroicProvider('epic', scanHeroicEpic)
/** Linux: the GOG source, read from Heroic Games Launcher. */
export const heroicGogProvider = createHeroicProvider('gog', scanHeroicGog)
