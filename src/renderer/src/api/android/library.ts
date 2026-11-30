// The Android library: how installed apps and scanned ROMs become Game records and how a rescan is merged into the
// stored library (what the desktop's LibraryService.mergeScan does). Pure.
import { systemIconSlug } from '@shared/platform-icons'
import { SYSTEM_SORT_BASE } from '@shared/platforms'
import type { Game, Platform, ScannedGame, SystemDefinition } from '@shared/types'
import type { AndroidApp } from './bridge'
import { hashShort, sortTitle } from './paths'

/** Platform row of installed Android games and apps: after the stores' place, before the emulated systems. */
export const ANDROID_PLATFORM: Platform = {
  id: 'android',
  name: 'Android',
  kind: 'system',
  icon: systemIconSlug('android', 'Google'),
  sortOrder: 90,
  manufacturer: 'Google'
}

const ANDROID_ID_PREFIX = 'manual:android:'

export function androidGameId(packageName: string): string {
  return ANDROID_ID_PREFIX + packageName
}

/** The package of an Android game record, or null for any other game. */
export function androidPackageOf(game: Pick<Game, 'id' | 'extra'>): string | null {
  if (typeof game.extra?.androidPackage === 'string') return game.extra.androidPackage
  return game.id.startsWith(ANDROID_ID_PREFIX) ? game.id.slice(ANDROID_ID_PREFIX.length) : null
}

/** The art the shell draws for an app from its launcher icon (MainActivity's /appicon, /appcover, /apphero paths). */
export function appMedia(packageName: string, version = 0): Game['media'] {
  const name = `${encodeURIComponent(packageName)}.png${version ? `?v=${version}` : ''}`
  return { icon: `/appicon/${name}`, cover: `/appcover/${name}`, hero: `/apphero/${name}` }
}

export function platformForSystem(system: SystemDefinition, index: number): Platform {
  const platform: Platform = {
    id: system.id,
    name: system.name,
    kind: 'system',
    icon: systemIconSlug(system.id, system.manufacturer),
    sortOrder: SYSTEM_SORT_BASE + index
  }
  if (system.manufacturer) platform.manufacturer = system.manufacturer
  if (system.releaseYear) platform.releaseYear = system.releaseYear
  return platform
}

/** Whether the user did anything with a record that a rescan must not throw away. */
export function hasUserState(game: Game): boolean {
  return (
    game.favorite ||
    !!game.completed ||
    game.playCount > 0 ||
    game.playtimeMinutes > 0 ||
    !!game.lastPlayed ||
    Object.keys(game.user ?? {}).length > 0
  )
}

export interface MergeResult {
  added: string[]
  updated: string[]
  removed: string[]
}

function blankGame(
  now: string
): Pick<
  Game,
  | 'hidden'
  | 'favorite'
  | 'playtimeMinutes'
  | 'playCount'
  | 'addedAt'
  | 'metadata'
  | 'media'
  | 'metadataStatus'
  | 'user'
> {
  return {
    hidden: false,
    favorite: false,
    playtimeMinutes: 0,
    playCount: 0,
    addedAt: now,
    metadata: {},
    media: {},
    metadataStatus: 'none',
    user: {}
  }
}

/**
 * Merge the installed apps into the library. Games (the system's own "this is a game" flag) are shown; other apps
 * the user installed are added hidden, so Show hidden games plus Unhide brings in an emulator front end, a streaming
 * app or a game its developer did not flag. Preinstalled system apps are left out unless flagged as games. A record
 * whose app is gone is removed, or kept greyed out when it was played or marked.
 */
export function mergeAndroidApps(
  games: Map<string, Game>,
  apps: AndroidApp[],
  ownPackage: string,
  now = new Date().toISOString()
): MergeResult {
  const result: MergeResult = { added: [], updated: [], removed: [] }
  const seen = new Set<string>()
  for (const app of apps) {
    if (app.packageName === ownPackage) continue
    if (app.isSystem && !app.isGame) continue
    const id = androidGameId(app.packageName)
    seen.add(id)
    const title = app.label.trim() || app.packageName
    const media = appMedia(app.packageName, app.lastUpdateTime)
    const installSize: Game['installSize'] =
      app.apkSize > 0 ? { bytes: app.apkSize, how: 'store', measuredAt: now } : undefined
    const existing = games.get(id)
    if (existing) {
      const custom = existing.user.customMedia ?? {}
      const nextMedia = { ...existing.media }
      for (const kind of ['icon', 'cover', 'hero'] as const)
        if (!custom[kind]) nextMedia[kind] = media[kind]
      const changed =
        existing.title !== title ||
        !existing.installed ||
        JSON.stringify(existing.media) !== JSON.stringify(nextMedia) ||
        existing.installSize?.bytes !== installSize?.bytes
      existing.title = title
      existing.sortTitle = sortTitle(title)
      existing.installed = true
      existing.media = nextMedia
      if (installSize) existing.installSize = installSize
      existing.extra = {
        ...existing.extra,
        androidPackage: app.packageName,
        androidGame: app.isGame
      }
      if (changed) result.updated.push(id)
      continue
    }
    const added = app.firstInstallTime > 0 ? new Date(app.firstInstallTime).toISOString() : now
    games.set(id, {
      ...blankGame(added),
      id,
      source: 'manual',
      externalId: `android:${app.packageName}`,
      platformId: ANDROID_PLATFORM.id,
      title,
      sortTitle: sortTitle(title),
      installed: true,
      launch: { kind: 'uri', uri: `android-app://${app.packageName}` },
      tracking: { mode: 'none' },
      hidden: !app.isGame,
      media,
      metadataStatus: 'done',
      extra: { androidPackage: app.packageName, androidGame: app.isGame },
      ...(installSize ? { installSize } : {})
    })
    result.added.push(id)
  }
  for (const game of [...games.values()]) {
    if (!game.id.startsWith(ANDROID_ID_PREFIX) || seen.has(game.id)) continue
    if (hasUserState(game)) {
      if (game.installed) {
        game.installed = false
        result.updated.push(game.id)
      }
    } else {
      games.delete(game.id)
      result.removed.push(game.id)
    }
  }
  return result
}

export function romGameId(systemId: string, externalId: string): string {
  return `rom:${systemId}:${hashShort(externalId.replace(/\\/g, '/'))}`
}

/**
 * Merge a ROM scan into the library. A ROM found again keeps everything the user and the art lookup added; a ROM
 * whose file is gone is removed, or kept greyed out when it was played or marked.
 */
export function mergeRoms(
  games: Map<string, Game>,
  scanned: ScannedGame[],
  now = new Date().toISOString()
): MergeResult {
  const result: MergeResult = { added: [], updated: [], removed: [] }
  const seen = new Set<string>()
  for (const rom of scanned) {
    const id = romGameId(rom.platformId, rom.externalId)
    seen.add(id)
    const existing = games.get(id)
    if (existing) {
      const changed = !existing.installed || existing.romPath !== rom.romPath
      existing.installed = true
      existing.romPath = rom.romPath
      existing.launch = rom.launch
      existing.extra = { ...existing.extra, ...rom.extra }
      if (changed) result.updated.push(id)
      continue
    }
    const fileSize = typeof rom.extra?.fileSize === 'number' ? rom.extra.fileSize : 0
    games.set(id, {
      ...blankGame(now),
      id,
      source: 'rom',
      externalId: rom.externalId,
      platformId: rom.platformId,
      title: rom.title,
      sortTitle: sortTitle(rom.title),
      installed: true,
      romPath: rom.romPath,
      launch: rom.launch,
      tracking: rom.tracking,
      extra: rom.extra,
      ...(fileSize > 0
        ? {
            installSize: {
              bytes: fileSize,
              how: 'file' as const,
              path: rom.romPath,
              measuredAt: now
            }
          }
        : {})
    })
    result.added.push(id)
  }
  for (const game of [...games.values()]) {
    if (game.source !== 'rom' || seen.has(game.id)) continue
    if (hasUserState(game)) {
      if (game.installed) {
        game.installed = false
        result.updated.push(game.id)
      }
    } else {
      games.delete(game.id)
      result.removed.push(game.id)
    }
  }
  return result
}
