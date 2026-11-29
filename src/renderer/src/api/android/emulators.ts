// Android emulators: which packages an emulator ships as (ES-DE's Android find rules) and how a ROM is handed to it
// (ES-DE's Android launch commands, turned into an explicit activity start). Pure: the shell only lists packages and
// starts the intent this builds.
import { displayEmulatorLabel, findEmulatorCommand, withDisplayLabel } from '@shared/emulators'
import type {
  EmulatorCommand,
  EmulatorStatus,
  Game,
  SystemDefinition,
  SystemInfo
} from '@shared/types'
import desktopSystems from '../../../../../resources/systems/systems.json'
import type { AndroidIntentExtra, AndroidIntentSpec } from './bridge'
import findRules from './data/find-rules.json'
import androidCommands from './data/systems.json'
import { basenameOf, dirnameOf, resolvePath, stemOf } from './paths'

const RULES = findRules.emulators as Record<string, string[]>
const COMMANDS = androidCommands.systems as Record<string, EmulatorCommand[]>

/** ROM-folder systems that are Android apps, not ROMs: PlayOut lists installed apps itself. */
const APP_SYSTEMS = new Set(['android', 'androidapps', 'androidgames', 'emulators'])

/**
 * The systems of the Android build: the desktop list (names, folders, extensions) with each system's commands
 * replaced by the ones that start an Android emulator. A system no Android emulator runs keeps an empty list.
 */
export const ANDROID_SYSTEMS: SystemDefinition[] = (
  desktopSystems.systems as unknown as SystemDefinition[]
)
  .filter((s) => !APP_SYSTEMS.has(s.id))
  .map((s) => ({ ...s, emulators: (COMMANDS[s.id] ?? []).map((c) => withDisplayLabel({ ...c })) }))

const SYSTEM_BY_ID = new Map(ANDROID_SYSTEMS.map((s) => [s.id, s]))
const SYSTEM_INDEX = new Map(ANDROID_SYSTEMS.map((s, i) => [s.id, i]))
const SYSTEM_BY_FOLDER = new Map<string, SystemDefinition>()
for (const s of ANDROID_SYSTEMS) SYSTEM_BY_FOLDER.set(s.id.toLowerCase(), s)
for (const s of ANDROID_SYSTEMS)
  for (const alias of s.aliases ?? [])
    if (!SYSTEM_BY_FOLDER.has(alias.toLowerCase())) SYSTEM_BY_FOLDER.set(alias.toLowerCase(), s)

export function findSystem(id: string): SystemDefinition | undefined {
  return SYSTEM_BY_ID.get(id) ?? SYSTEM_BY_ID.get(id.toLowerCase())
}

export function findSystemForFolder(folderName: string): SystemDefinition | undefined {
  return SYSTEM_BY_FOLDER.get(folderName.trim().toLowerCase())
}

/** Position of a system in the list (its platform row sorts by it). */
export function systemIndex(id: string): number {
  return SYSTEM_INDEX.get(id) ?? ANDROID_SYSTEMS.length
}

const EMULATOR_PLACEHOLDER = /%EMULATOR_([^%\s]+)%/g

/** Which %EMULATOR_X% names a command needs. */
export function emulatorsReferenced(command: string): string[] {
  const ids: string[] = []
  for (const m of command.matchAll(EMULATOR_PLACEHOLDER)) if (!ids.includes(m[1])) ids.push(m[1])
  return ids
}

/** Every emulator some system's command names, in first-use order, RetroArch first. */
export const EMULATOR_IDS: string[] = (() => {
  const ids: string[] = ['RETROARCH']
  for (const s of ANDROID_SYSTEMS)
    for (const c of s.emulators)
      for (const id of emulatorsReferenced(c.command)) if (!ids.includes(id)) ids.push(id)
  return ids
})()

/** "DUCKSTATION" -> "DuckStation": the name of the first command that uses the emulator. */
const EMULATOR_NAMES: Record<string, string> = (() => {
  const names: Record<string, string> = { RETROARCH: 'RetroArch' }
  for (const s of ANDROID_SYSTEMS)
    for (const c of s.emulators) {
      const [id] = emulatorsReferenced(c.command)
      if (!id || names[id]) continue
      // "MAME4droid Current [Tape]" is one emulator: the bracketed part names the command, not the program.
      names[id] = displayEmulatorLabel(c.esdeLabel ?? c.label, c.command)
        .replace(/\s*\[[^\]]*\]/g, '')
        .trim()
    }
  return names
})()

export function emulatorName(id: string): string {
  return EMULATOR_NAMES[id] ?? id
}

export interface InstalledEmulator {
  packageName: string
  /** Fully qualified activity class. */
  activity: string
}

/** "pkg/.Main" or "pkg/full.Class" -> package and full class name. */
export function parseComponent(entry: string): InstalledEmulator | null {
  const at = entry.indexOf('/')
  if (at <= 0) return null
  const packageName = entry.slice(0, at).trim()
  let activity = entry.slice(at + 1).trim()
  if (!packageName || !activity) return null
  if (activity.startsWith('.')) activity = packageName + activity
  return { packageName, activity }
}

/**
 * The installed build of an emulator: the user's choice (settings.emulators.overrides: a package name, or
 * "package/activity") when that package is installed, else the first find rule whose package is.
 */
export function resolveEmulator(
  id: string,
  installed: ReadonlySet<string>,
  overrides: Record<string, string> = {}
): (InstalledEmulator & { foundBy: 'override' | 'rule' }) | null {
  const rules = (RULES[id] ?? []).map(parseComponent).filter((c) => c !== null)
  const override = overrides[id]?.trim()
  if (override) {
    const own = parseComponent(override)
    if (own && installed.has(own.packageName)) return { ...own, foundBy: 'override' }
    const rule = rules.find((r) => r.packageName === override)
    if (rule && installed.has(rule.packageName)) return { ...rule, foundBy: 'override' }
  }
  const found = rules.find((r) => installed.has(r.packageName))
  return found ? { ...found, foundBy: 'rule' } : null
}

/** Where to get an emulator: its Play Store search (most are there; the others are found by name from it). */
function downloadUrlOf(id: string): string {
  if (id === 'RETROARCH') return 'https://www.retroarch.com/?page=platforms'
  return `https://play.google.com/store/search?c=apps&q=${encodeURIComponent(emulatorName(id) + ' emulator')}`
}

/** getEmulators(): every emulator with the package it was found as (`path`) and the packages looked for. */
export function emulatorStatuses(
  installed: ReadonlySet<string>,
  overrides: Record<string, string> = {}
): EmulatorStatus[] {
  return EMULATOR_IDS.map((id) => {
    const found = resolveEmulator(id, installed, overrides)
    const packages = [...new Set((RULES[id] ?? []).map((e) => e.split('/')[0]))]
    const status: EmulatorStatus = {
      id,
      name: emulatorName(id),
      path: found ? found.packageName : null,
      foundBy: found ? found.foundBy : null,
      searchedPaths: packages,
      downloadUrl: downloadUrlOf(id),
      installable: false
    }
    if (id === 'RETROARCH') status.coresDir = found ? `/data/data/${found.packageName}/cores` : null
    return status
  })
}

/** Whether every emulator a command names is installed. */
export function commandAvailable(
  command: EmulatorCommand,
  installed: ReadonlySet<string>,
  overrides: Record<string, string> = {}
): boolean {
  const ids = emulatorsReferenced(command.command)
  return ids.length > 0 && ids.every((id) => resolveEmulator(id, installed, overrides) !== null)
}

/** getSystems(): the definitions with game counts and the ids of the commands whose emulator is installed. */
export function systemInfos(
  gameCounts: Record<string, number>,
  installed: ReadonlySet<string>,
  overrides: Record<string, string> = {}
): SystemInfo[] {
  return ANDROID_SYSTEMS.map((s) => ({
    ...s,
    gameCount: gameCounts[s.id] ?? 0,
    availableEmulators: s.emulators
      .filter((c) => commandAvailable(c, installed, overrides))
      .map((c) => c.id)
  }))
}

/**
 * The command a launch runs: the requested emulator, the game's own choice, the system's choice in Settings, then
 * the first command whose emulator is installed, then the system's first command (which then fails with the name of
 * the emulator to install).
 */
export function chooseCommand(
  system: SystemDefinition,
  game: Pick<Game, 'user' | 'launch'>,
  preferred: Record<string, string> | undefined,
  installed: ReadonlySet<string>,
  overrides: Record<string, string> = {},
  requested?: string
): EmulatorCommand | undefined {
  const names = [
    requested,
    game.user.emulatorId,
    game.launch.kind === 'emulator' ? game.launch.emulatorId : undefined,
    preferred?.[system.id]
  ]
  for (const name of names) {
    const found = findEmulatorCommand(system, name ?? undefined)
    if (found) return found
  }
  return (
    system.emulators.find((c) => commandAvailable(c, installed, overrides)) ?? system.emulators[0]
  )
}

// ---------------------------------------------------------------------------
// Launch commands
// ---------------------------------------------------------------------------

export interface CommandToken {
  /** The %NAME% without the percent signs ("EXTRA_ROM", "ACTION", "EMULATOR_RETROARCH"). */
  name: string
  /** The text after `=`, quotes removed; undefined for a bare token. */
  value?: string
}

const TOKEN = /%([^%\s=]+)%(?:=(?:"((?:[^"\\]|\\.)*)"|(\S*)))?/g

/** Split an ES-DE Android command into its `%NAME%` / `%NAME%=value` tokens. */
export function tokenizeCommand(command: string): CommandToken[] {
  const tokens: CommandToken[] = []
  for (const m of command.matchAll(TOKEN)) {
    const quoted = m[2]
    const value = quoted !== undefined ? quoted.replace(/\\"/g, '"') : m[3]
    tokens.push(value === undefined ? { name: m[1] } : { name: m[1], value })
  }
  return tokens
}

/** /storage/emulated/0/ROMs/snes/Game.sfc -> the document URI the system's storage provider serves it as. */
export function safDocumentUri(path: string, externalRoot = '/storage/emulated/0'): string {
  const authority = 'content://com.android.externalstorage.documents/document/'
  const primary = externalRoot.replace(/\/+$/, '')
  if (path === primary || path.startsWith(primary + '/'))
    return authority + encodeURIComponent(`primary:${path.slice(primary.length + 1)}`)
  // A memory card or USB drive: /storage/<volume id>/...
  const m = path.match(/^\/storage\/([^/]+)\/?(.*)$/)
  if (m) return authority + encodeURIComponent(`${m[1]}:${m[2]}`)
  return authority + encodeURIComponent(`primary:${path.replace(/^\/+/, '')}`)
}

export interface LaunchContext {
  romPath: string
  romsRoot: string
  /** /storage/emulated/0 */
  externalRoot: string
  installed: ReadonlySet<string>
  overrides?: Record<string, string>
  /** Read a small text file (the %INJECT% files that hold a game's id); null when it does not exist. */
  readText(path: string): Promise<string | null>
}

export type LaunchPlan =
  | { ok: true; spec: AndroidIntentSpec }
  | {
      ok: false
      kind: 'emulator-missing' | 'file-missing' | 'failed'
      emulatorId?: string
      message: string
    }

const PROVIDER_MARK = '\u0000provider\u0000'

/**
 * Turn an ES-DE Android launch command into the activity start that runs `romPath`: the emulator's package and
 * activity from the find rules, then action, category, data, extras and activity flags from the command's tokens.
 */
export async function buildLaunchIntent(command: string, ctx: LaunchContext): Promise<LaunchPlan> {
  const [emulatorId] = emulatorsReferenced(command)
  if (!emulatorId)
    return { ok: false, kind: 'failed', message: 'This system has no Android emulator yet.' }
  const emulator = resolveEmulator(emulatorId, ctx.installed, ctx.overrides)
  if (!emulator)
    return {
      ok: false,
      kind: 'emulator-missing',
      emulatorId,
      message: `${emulatorName(emulatorId)} is not installed. Install it, then try again.`
    }

  const gameDir = dirnameOf(ctx.romPath)
  const variables: Record<string, string> = {
    ROM: ctx.romPath,
    ROMRAW: ctx.romPath,
    ROMPATH: ctx.romsRoot,
    ROMPATHRAW: ctx.romsRoot,
    GAMEDIR: gameDir,
    GAMEDIRRAW: gameDir,
    BASENAME: stemOf(basenameOf(ctx.romPath)),
    EXTERNALDATA: ctx.externalRoot,
    INTERNALDATA: '/data/data',
    ANDROIDPACKAGE: emulator.packageName,
    ROMSAF: safDocumentUri(ctx.romPath, ctx.externalRoot),
    ROMPROVIDER: PROVIDER_MARK
  }
  const expand = (text: string): string =>
    text.replace(/%([A-Z]+)%/g, (whole, name: string) => variables[name] ?? whole)

  /** A value, with `%INJECT%=<file>` replaced by that file's text (a game id kept beside the ROM, or in it). */
  const valueOf = async (raw: string): Promise<{ value: string } | { missing: string }> => {
    const inject = raw.match(/^(.*?)%INJECT%=(.*)$/s)
    if (!inject) return { value: expand(raw) }
    const file = resolvePath(gameDir, expand(inject[2]))
    const text = await ctx.readText(file)
    if (text === null) return { missing: file }
    return { value: expand(inject[1]) + text.trim() }
  }

  const spec: AndroidIntentSpec = {
    packageName: emulator.packageName,
    activity: emulator.activity,
    extras: [],
    flags: []
  }
  for (const token of tokenizeCommand(command)) {
    const { name } = token
    if (name.startsWith('EMULATOR_')) continue
    if (name === 'ACTIVITY_CLEAR_TASK') spec.flags.push('clearTask')
    else if (name === 'ACTIVITY_CLEAR_TOP') spec.flags.push('clearTop')
    else if (name === 'ACTIVITY_NO_HISTORY') spec.flags.push('noHistory')
    if (token.value === undefined) continue

    const resolved = await valueOf(token.value)
    if ('missing' in resolved)
      return {
        ok: false,
        kind: 'file-missing',
        message: `This emulator starts the game from the id in ${resolved.missing}, which does not exist.`
      }
    const { value } = resolved
    if (name === 'ACTION') spec.action = value
    else if (name === 'CATEGORY') spec.category = value
    else if (name === 'MIMETYPE') spec.mimeType = value
    else if (name === 'DATA') {
      if (value === PROVIDER_MARK) spec.dataFile = ctx.romPath
      else spec.data = value
    } else {
      const extra = extraOf(name, value)
      if (extra) spec.extras.push(extra)
    }
  }
  return { ok: true, spec }
}

function extraOf(name: string, value: string): AndroidIntentExtra | null {
  const m = name.match(/^(EXTRA|EXTRAINTEGER|EXTRABOOL|EXTRAARRAY)_(.+)$/)
  if (!m) return null
  const key = m[2]
  switch (m[1]) {
    case 'EXTRAINTEGER': {
      const n = Number.parseInt(value, 10)
      return Number.isFinite(n) ? { type: 'int', key, value: n } : null
    }
    case 'EXTRABOOL':
      return { type: 'bool', key, value: /^(true|1)$/i.test(value) }
    case 'EXTRAARRAY':
      return { type: 'stringArray', key, value: value.split(',') }
    default:
      return { type: 'string', key, value }
  }
}
