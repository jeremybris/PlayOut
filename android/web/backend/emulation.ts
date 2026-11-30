// The emulation service for Android: the same interface as main/emulation (system catalog, ROM scanner, ES-DE
// import), with Android's notion of an emulator. On Windows an emulator is a program found on disk and a command is
// a command line; on Android an emulator is an installed package (resources/systems/android/find-rules.json) and a
// command is an intent (ES-DE's Android command syntax, expanded by intentFor below).
import { basename, dirname, extname } from 'path'
import { effectiveEmulatorCommand } from '../../../src/shared/emulators'
import type {
  EmulatorCommand,
  EmulatorStatus,
  Game,
  LaunchError,
  SystemDefinition,
  SystemInfo
} from '../../../src/shared/types'
import { importFromEsde } from '../../../src/main/emulation/esde-import'
import { loadMameAssets, scanRomRoot } from '../../../src/main/emulation/rom-scanner'
import { emulatorIdsInCommand, parseSystemCatalog } from '../../../src/main/emulation/systems'
import type { EmulationService } from '../../../src/main/emulation/types'
import type { Logger } from '../../../src/main/logger'
import type { SettingsStore } from '../../../src/main/store/settings-store'
import findRulesJson from '../../../resources/systems/android/find-rules.json'
import systemsText from '../../../resources/systems/android/systems.json?raw'
import { native, type NativeInfo, type NativeIntent } from './native'

interface FindRule {
  id: string
  name: string
  entries: string[]
}

const FIND_RULES = (findRulesJson as { emulators: FindRule[] }).emulators

/** Where each emulator can be had, for Settings › Emulators (the store page of its first known package). */
const downloadUrlOf = (rule: FindRule): string | undefined => {
  const pkg = rule.entries[0]?.split('/')[0]
  return pkg
    ? `https://play.google.com/store/apps/details?id=${encodeURIComponent(pkg)}`
    : undefined
}

export interface AndroidEmulationService extends EmulationService {
  invalidateEmulators(): void
  /** The intent that starts `game` (a ROM) in the emulator chosen for it, or why it cannot be started. */
  intentFor(
    game: Game,
    emulatorId?: string
  ): Promise<
    { ok: true; intent: NativeIntent; emulatorId: string } | { ok: false; error: LaunchError }
  >
}

export function createAndroidEmulation(deps: {
  settings: SettingsStore
  resourcesDir: string
  info: NativeInfo
  log: Logger
}): AndroidEmulationService {
  const { settings, log, info } = deps
  const catalog = parseSystemCatalog(systemsText, 'android/systems.json')
  const arcadeAssets = loadMameAssets(`${deps.resourcesDir}/mame-assets.json`)
  const rules = new Map(FIND_RULES.map((r) => [r.id, r]))
  log.info(`${catalog.systems.length} systems, ${FIND_RULES.length} Android emulators`)

  /** Emulator id -> its installed 'package/activity' (null: not installed). Cleared when packages change. */
  let resolved: Map<string, { component: string | null; override: boolean }> | null = null

  async function resolveAll(): Promise<
    Map<string, { component: string | null; override: boolean }>
  > {
    if (resolved) return resolved
    const overrides = settings.get().emulators.overrides
    const out = new Map<string, { component: string | null; override: boolean }>()
    await Promise.all(
      FIND_RULES.map(async (rule) => {
        // A user's choice (Settings › Emulators): 'package' or 'package/activity' of another build of the emulator.
        const override = overrides[rule.id]?.replace(/^android-app:\/\//, '').trim()
        if (override) {
          const activity = rule.entries[0]?.split('/')[1]
          const candidate =
            override.includes('/') || !activity ? override : `${override}/${activity}`
          const found = await native.call<string | null>('intent.resolve', [candidate])
          if (found) {
            out.set(rule.id, { component: found, override: true })
            return
          }
        }
        const found = await native
          .call<string | null>('intent.resolve', rule.entries)
          .catch(() => null)
        out.set(rule.id, { component: found, override: false })
      })
    )
    return (resolved = out)
  }
  settings.onChange(() => (resolved = null))

  function statusOf(
    rule: FindRule,
    found: { component: string | null; override: boolean } | undefined
  ): EmulatorStatus {
    return {
      id: rule.id,
      name: rule.name,
      path: found?.component ?? null,
      foundBy: found?.component ? (found.override ? 'override' : 'rule') : null,
      searchedPaths: rule.entries.map((e) => e.split('/')[0]),
      downloadUrl: downloadUrlOf(rule)
    }
  }

  const commandAvailable = (
    command: EmulatorCommand,
    found: Map<string, { component: string | null }>
  ): boolean => emulatorIdsInCommand(command.command).every((id) => !!found.get(id)?.component)

  /**
   * The command to run: the user's or the game's choice when there is one; otherwise the system's first command
   * whose emulator is installed (ES-DE's order puts RetroArch first; a phone with only a standalone emulator should
   * still start the game without a visit to Settings).
   */
  function pickCommand(
    system: SystemDefinition,
    game: Game,
    requested: string | undefined,
    found: Map<string, { component: string | null }>
  ): EmulatorCommand | undefined {
    const preferred = settings.get().emulators.preferred
    const chosen =
      requested || game.user.emulatorId || preferred[system.id]
        ? effectiveEmulatorCommand(system, game, preferred, { requested })
        : undefined
    if (chosen) return chosen
    return (
      system.emulators.find((c) => commandAvailable(c, found)) ??
      effectiveEmulatorCommand(system, game, preferred, { requested })
    )
  }

  return {
    systems: () => catalog.systems,
    findSystem: (id) => catalog.findSystem(id),
    findSystemForFolder: (name) => catalog.findSystemForFolder(name),
    platformsForSystems: (ids) => catalog.platformsForSystems(ids),

    async systemInfos(gameCounts) {
      const found = await resolveAll()
      return catalog.systems.map((system): SystemInfo => ({
        ...system,
        gameCount: gameCounts[system.id] ?? 0,
        availableEmulators: system.emulators
          .filter((c) => commandAvailable(c, found))
          .map((c) => c.id)
      }))
    },

    async emulators() {
      const found = await resolveAll()
      return FIND_RULES.map((rule) => statusOf(rule, found.get(rule.id)))
    },

    invalidateEmulators: () => (resolved = null),

    async scanRoms(ctx) {
      const romsRoot = ctx.settings.library.romsRoot
      if (!romsRoot) return { games: [], unknownFolders: [] }
      const result = await scanRomRoot({
        romsRoot,
        findSystemForFolder: (name) => catalog.findSystemForFolder(name),
        log: ctx.log,
        progress: ctx.progress,
        arcadeAssets
      })
      return { games: result.games, unknownFolders: result.unknownFolders }
    },

    // The Windows launcher's command line; Android starts intents (intentFor).
    async resolveLaunch() {
      return {
        ok: false,
        error: { kind: 'failed', message: 'Command lines are not used on Android.' }
      }
    },

    importEsde(games) {
      const s = settings.get()
      return importFromEsde({
        games,
        systems: catalog.systems,
        esdeHome: s.library.esdeHome,
        romsRoot: s.library.romsRoot,
        log
      })
    },

    async intentFor(game, requested) {
      const fail = (
        kind: LaunchError['kind'],
        message: string,
        emulatorId?: string
      ): { ok: false; error: LaunchError } => ({
        ok: false as const,
        error: { kind, message, ...(emulatorId ? { emulatorId } : {}) }
      })
      const systemId = game.launch.kind === 'emulator' ? game.launch.systemId : game.platformId
      const romPath = game.launch.kind === 'emulator' ? game.launch.romPath : game.romPath
      const system = catalog.findSystem(systemId)
      if (!system) return fail('failed', `PlayOut for Android has no emulator for ${systemId}.`)
      if (!romPath) return fail('file-missing', `${game.title} has no ROM file.`)
      const exists = await native.call('fs.stat', romPath).then(
        () => true,
        () => false
      )
      if (!exists) return fail('file-missing', `The ROM file is missing: ${romPath}`)

      const found = await resolveAll()
      const command = pickCommand(system, game, requested, found)
      if (!command) return fail('failed', `No emulator is set up for ${system.name}.`)
      const emulatorIds = emulatorIdsInCommand(command.command)
      const missing = emulatorIds.find((id) => !found.get(id)?.component)
      if (missing) {
        const name = rules.get(missing)?.name ?? missing
        return fail(
          'emulator-missing',
          `${name} is not installed. Install it, or choose another emulator for ${system.name} in Settings › Emulators.`,
          missing
        )
      }
      const component = found.get(emulatorIds[0])!.component!
      const pkg = component.split('/')[0]
      const romsRoot = settings.get().library.romsRoot ?? dirname(dirname(romPath))

      // The values ES-DE's Android commands may name. %ROMSAF% and %ROMPROVIDER% are content:// addresses: the first
      // a Storage Access Framework document (for emulators that were given the ROM folder themselves), the second
      // PlayOut's own file provider (read access is granted with the intent).
      const needs = (token: string): boolean => command.command.includes(token)
      const saf = needs('%ROMSAF%')
        ? await native.call<string>('fs.documentUri', romPath, romsRoot).catch(() => romPath)
        : ''
      const provider = needs('%ROMPROVIDER%')
        ? await native.call<string>('fs.providerUri', romPath).catch(() => romPath)
        : ''
      const values: Record<string, string> = {
        ROM: romPath,
        ROMRAW: romPath,
        ROMSAF: saf,
        ROMPROVIDER: provider,
        ROMPATH: romsRoot,
        ROMPATHRAW: romsRoot,
        GAMEDIR: dirname(romPath),
        GAMEDIRRAW: dirname(romPath),
        BASENAME: basename(romPath, extname(romPath)),
        FILENAME: basename(romPath),
        ANDROIDPACKAGE: pkg,
        EXTERNALDATA: info.externalDir,
        INTERNALDATA: '/data/data'
      }
      const expand = (text: string): string =>
        text.replace(/%([A-Z]+)%/g, (whole, name: string) => values[name] ?? whole)

      const intent: NativeIntent = { component, extras: [], flags: [], categories: [] }
      // '%NAME%' or '%NAME%=value' (the value may be quoted and hold spaces); '%INJECT%=file' values are the text of
      // a file beside the ROM.
      const TOKEN = /%([A-Za-z0-9_.+-]+)%(?:=("([^"]*)"|\S+))?/g
      for (const m of command.command.matchAll(TOKEN)) {
        const name = m[1]
        if (name.startsWith('EMULATOR_')) continue
        let value = expand(m[3] ?? m[2] ?? '')
        const inject = /^%INJECT%=(.+)$/.exec(value)
        if (inject) {
          const file = inject[1].startsWith('/') ? inject[1] : `${dirname(romPath)}/${inject[1]}`
          value = await native
            .call<string>('fs.readFile', file, 'utf8')
            .then((t) => t.trim().split(/\r?\n/)[0] ?? '')
            .catch(() => '')
          if (!value)
            return fail(
              'file-missing',
              `${command.label} needs the file ${file}, which is missing.`
            )
        }
        if (name === 'ACTION') intent.action = value
        else if (name === 'DATA') {
          intent.data = value
          if (value.startsWith('content://')) intent.grantRead = true
        } else if (name === 'MIMETYPE') intent.mimeType = value
        else if (name === 'CATEGORY') intent.categories!.push(value)
        else if (name.startsWith('ACTIVITY_')) intent.flags!.push(name)
        else if (name.startsWith('EXTRABOOL_'))
          intent.extras!.push({ name: name.slice(10), type: 'boolean', value: value === 'true' })
        else if (name.startsWith('EXTRAINTEGER_'))
          intent.extras!.push({ name: name.slice(13), type: 'int', value: Number(value) || 0 })
        else if (name.startsWith('EXTRAARRAY_'))
          intent.extras!.push({
            name: name.slice(11),
            type: 'stringArray',
            value: value.split(',')
          })
        else if (name.startsWith('EXTRA_')) {
          intent.extras!.push({ name: name.slice(6), type: 'string', value })
          if (value.startsWith('content://')) intent.grantRead = true
        }
      }
      const extra = game.user.extraArgs?.trim()
      if (extra) log.info(`${game.title}: extra arguments are not passed to Android emulators`)
      return { ok: true, intent, emulatorId: emulatorIds[0] }
    }
  }
}
