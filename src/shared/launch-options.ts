// Launch options: more than one way to start a game (Halo MCC with or without anti-cheat, Fallout: New Vegas's
// launcher or the game itself). The game's own `launch` stays the "default" entry; scans add store and folder entries
// (`Game.launchOptions`) and the user adds programs, renames, hides, orders and remembers a choice
// (`GameUserData.launch`). Pure functions shared by main, the renderer and the Android backend: no node imports here.
// See ARCHITECTURE.md §4.5 "Launch options".
import { recompToPlay } from './recomp-play'
import type { Game, LaunchOption, LaunchOptionSource, LaunchSpec, TrackingSpec } from './types'

/** The id of the game's own `launch` entry. */
export const DEFAULT_OPTION_ID = 'default'

/** The id formats an option may have (IPC validation checks the same). */
export const OPTION_ID_PATTERN =
  /^(default|gog:[0-9a-f]{10}|xbox:[\w.-]{1,64}|scan:[0-9a-f]{10}|user:[0-9a-f-]{8,40})$/

/** One launch option as shown and started: the default entry, a scan's entry or a user's, with the user's edits laid over. */
export interface ResolvedLaunchOption {
  id: string
  /** The user's or store's name; null = an unnamed default entry (the screens label it). */
  name: string | null
  spec: LaunchSpec
  isPlay: boolean
  source: LaunchOptionSource
  exePath?: string
  /** The user hid it (store/scan entries only). */
  hidden: boolean
  /** It counts toward the chooser at Play (a play option, not hidden, and not a suggestion the user left off). */
  offered: boolean
  /** A program found in the game folder, listed in the Play menu, offered at Play only once the user turns it on. */
  suggested: boolean
}

type GameLike = Pick<
  Game,
  | 'launch'
  | 'launchOptions'
  | 'launchName'
  | 'user'
  | 'installed'
  | 'source'
  | 'installDir'
  | 'romRemoved'
  | 'metadata'
> & { remote?: unknown }

/** Every option of the game in the user's order (the default entry, then the store's and folder's, then the user's). */
export function resolveLaunchOptions(game: GameLike): ResolvedLaunchOption[] {
  const user = game.user.launch ?? {}
  const names = user.names ?? {}
  const hidden = new Set(user.hidden ?? [])
  const offered = new Set(user.offered ?? [])
  const out: ResolvedLaunchOption[] = [
    {
      id: DEFAULT_OPTION_ID,
      name: nonEmpty(names[DEFAULT_OPTION_ID]) ?? nonEmpty(game.launchName) ?? null,
      spec: game.launch,
      isPlay: true,
      source: 'store',
      hidden: false,
      offered: true,
      suggested: false
    }
  ]
  // Emulator games keep Play with <emulator>; their launch options would make no sense.
  if (game.launch.kind === 'emulator') return out
  const seen = new Set<string>([DEFAULT_OPTION_ID])
  const add = (option: LaunchOption, canHide: boolean): void => {
    if (seen.has(option.id) || option.id === DEFAULT_OPTION_ID) return
    seen.add(option.id)
    const isHidden = canHide && hidden.has(option.id)
    const suggested = option.suggested === true
    out.push({
      id: option.id,
      name: nonEmpty(names[option.id]) ?? option.name,
      spec: option.spec,
      isPlay: option.isPlay,
      source: option.source,
      ...(option.exePath ? { exePath: option.exePath } : {}),
      hidden: isHidden,
      offered: option.isPlay && !isHidden && (!suggested || offered.has(option.id)),
      suggested
    })
  }
  for (const option of game.launchOptions ?? []) if (option.source !== 'user') add(option, true)
  for (const option of user.added ?? []) if (option.source === 'user') add(option, false)
  const order = user.order ?? []
  if (!order.length) return out
  const rank = new Map<string, number>()
  order.forEach((id, i) => {
    if (!rank.has(id)) rank.set(id, i)
  })
  const natural = new Map(out.map((o, i) => [o.id, i]))
  return [...out].sort((a, b) => {
    const ra = rank.get(a.id)
    const rb = rank.get(b.id)
    if (ra !== undefined && rb !== undefined) return ra - rb
    if (ra !== undefined) return -1
    if (rb !== undefined) return 1
    return natural.get(a.id)! - natural.get(b.id)!
  })
}

/** The options the chooser offers at Play. */
export function playChoices(game: GameLike): ResolvedLaunchOption[] {
  return resolveLaunchOptions(game).filter((o) => o.offered)
}

/** The remembered choice, when it is still one of the play choices. */
export function rememberedChoice(game: GameLike): ResolvedLaunchOption | null {
  const id = game.user.launch?.defaultId
  if (!id) return null
  return playChoices(game).find((o) => o.id === id) ?? null
}

/** Play must ask which way to start the game (the launch chooser). */
export function needsChooser(game: GameLike): boolean {
  if (game.remote || !game.installed) return false
  if (game.launch.kind === 'emulator') return false
  if (recompToPlay(game)) return false
  if (playChoices(game).length < 2) return false
  if (game.user.launch?.alwaysAsk) return true
  return rememberedChoice(game) === null
}

/**
 * The option a launch starts: the one asked for (it may be hidden or a tool; unknown = gone), else the remembered
 * choice, else the default entry. Launches with no id (a stream for a paired PC, a relaunch) never ask.
 */
export function chosenOption(
  game: GameLike,
  ask: { launchOptionId?: string }
): ResolvedLaunchOption | { error: 'gone' } {
  const all = resolveLaunchOptions(game)
  if (ask.launchOptionId) {
    return all.find((o) => o.id === ask.launchOptionId) ?? { error: 'gone' }
  }
  // The default entry, never the first in the user's order (a tool, a hidden entry or a suggestion may be first).
  return rememberedChoice(game) ?? all.find((o) => o.id === DEFAULT_OPTION_ID)!
}

/**
 * The game as a launch that cannot ask starts it outside the launcher (Co-Op, PeerParty): with the remembered choice
 * when there is one, else the game itself. Steam's launch menu never applies (these start the game's exe).
 */
export function rememberedRun<G extends GameLike & Pick<Game, 'exePath' | 'tracking'>>(
  game: G
): { run: G; optionId: string } {
  if (game.launch.kind === 'emulator') return { run: game, optionId: DEFAULT_OPTION_ID }
  const remembered = rememberedChoice(game)
  if (!remembered || remembered.id === DEFAULT_OPTION_ID)
    return { run: game, optionId: DEFAULT_OPTION_ID }
  return { run: gameWithOption(game, remembered, { streamed: true }), optionId: remembered.id }
}

/**
 * The game as the launcher starts it with this option: its `launch`, arguments, exe and tracking. The default entry
 * keeps the game's own; the Steam launch menu (user.launch.steamDialog) applies to it outside streams only.
 */
export function gameWithOption<G extends GameLike & Pick<Game, 'exePath' | 'tracking'>>(
  game: G,
  option: ResolvedLaunchOption,
  context: { streamed: boolean }
): G {
  if (option.id === DEFAULT_OPTION_ID) {
    const dialog = steamDialogUri(game, context)
    return dialog ? { ...game, launch: { kind: 'uri', uri: dialog } } : game
  }
  const spec = option.spec
  const user = { ...game.user }
  const args = option.source === 'user' ? undefined : game.user.launch?.args?.[option.id]
  if (args && args.trim()) user.extraArgs = args
  else delete user.extraArgs
  const exePath = spec.kind === 'exec' ? spec.file : option.exePath
  const run: G = { ...game, launch: spec, user, tracking: optionTracking(game, spec) }
  if (exePath) run.exePath = exePath
  else delete run.exePath
  return run
}

/** The tracking of an option: the game's own when it starts in the same place, else the started program itself. */
function optionTracking(
  game: Pick<Game, 'tracking' | 'installDir'>,
  spec: LaunchSpec
): TrackingSpec {
  if (spec.kind === 'uri') return game.tracking
  if (spec.kind === 'uwp') {
    const family = spec.aumid.split('!')[0] ?? ''
    if (
      game.tracking.mode === 'uwp' &&
      game.tracking.packageFamilyName.toLowerCase() === family.toLowerCase()
    )
      return game.tracking
    return family ? { mode: 'uwp', packageFamilyName: family } : { mode: 'none' }
  }
  if (spec.kind === 'exec' && game.installDir && isInsideDir(game.installDir, spec.file))
    return game.tracking
  return { mode: 'spawned' }
}

/** Steam's own launch-option menu: steam://launch/<appid>/Dialog in place of rungameid, when the user turned it on. */
export function steamDialogUri(
  game: Pick<Game, 'source' | 'launch' | 'user'>,
  context: { streamed: boolean }
): string | null {
  if (game.source !== 'steam' || context.streamed || !game.user.launch?.steamDialog) return null
  if (game.launch.kind !== 'uri') return null
  const m = /^steam:\/\/rungameid\/(\d+)$/i.exec(game.launch.uri)
  return m ? `steam://launch/${m[1]}/Dialog` : null
}

/** The program a resolved option runs, when known (the gate and the chooser's description read it). */
export function optionExe(
  option: Pick<ResolvedLaunchOption, 'spec' | 'exePath'>
): string | undefined {
  return option.spec.kind === 'exec' ? option.spec.file : option.exePath
}

/** The user's launch state with nothing left in it is no state: null clears it. */
export function isEmptyLaunchState(state: NonNullable<Game['user']['launch']>): boolean {
  return Object.values(state).every(
    (v) =>
      v === undefined ||
      (Array.isArray(v) && v.length === 0) ||
      (typeof v === 'object' && v !== null && !Array.isArray(v) && Object.keys(v).length === 0)
  )
}

/**
 * Split user-typed arguments like a Windows command line: whitespace separates arguments, double quotes group them
 * (quotes removed), `\"` is a literal quote. Other backslashes are kept as they are (paths).
 */
export function tokenizeArgs(input: string): string[] {
  const out: string[] = []
  let current = ''
  let inToken = false
  let quoted = false
  for (let i = 0; i < input.length; i++) {
    const ch = input[i]!
    if (ch === '\\' && input[i + 1] === '"') {
      current += '"'
      inToken = true
      i++
    } else if (ch === '"') {
      quoted = !quoted
      inToken = true
    } else if (!quoted && /\s/.test(ch)) {
      if (inToken) out.push(current)
      current = ''
      inToken = false
    } else {
      current += ch
      inToken = true
    }
  }
  if (inToken) out.push(current)
  return out
}

/** The arguments back as one editable line (the inverse of tokenizeArgs for ordinary arguments). */
export function joinArgs(args: readonly string[]): string {
  return args
    .map((a) => (a === '' || /[\s"]/.test(a) ? `"${a.replace(/"/g, '\\"')}"` : a))
    .join(' ')
}

/** A path for comparing: Windows paths case-insensitive with backslashes, no trailing separator. */
export function normalizeOptionPath(p: string): string {
  const windows = /^[a-z]:[\\/]/i.test(p) || p.startsWith('\\\\') || p.includes('\\')
  let out = windows ? p.replace(/\//g, '\\').toLowerCase() : p
  while (out.length > 1 && /[\\/]$/.test(out) && !/^[a-z]:\\$/i.test(out)) out = out.slice(0, -1)
  return out
}

/** `file` lies inside `dir` (or is it). */
export function isInsideDir(dir: string, file: string): boolean {
  const d = normalizeOptionPath(dir)
  const f = normalizeOptionPath(file)
  if (f === d) return true
  const sep = d.includes('\\') || /^[a-z]:/.test(d) ? '\\' : '/'
  return f.startsWith(d.endsWith(sep) ? d : d + sep)
}

/** The folder of a path (both separators). */
export function dirOf(p: string): string {
  const i = Math.max(p.lastIndexOf('\\'), p.lastIndexOf('/'))
  if (i <= 0) return p
  const dir = p.slice(0, i)
  return /^[a-z]:$/i.test(dir) ? dir + p[i] : dir
}

/** The file name of a path without its extension ("FalloutNV" for ...\FalloutNV.exe). */
export function fileStem(p: string): string {
  const base = p.slice(Math.max(p.lastIndexOf('\\'), p.lastIndexOf('/')) + 1)
  const dot = base.lastIndexOf('.')
  return dot > 0 ? base.slice(0, dot) : base
}

/** The file name of a path. */
export function fileName(p: string): string {
  return p.slice(Math.max(p.lastIndexOf('\\'), p.lastIndexOf('/')) + 1)
}

function nonEmpty(s: string | undefined | null): string | undefined {
  const t = s?.trim()
  return t ? t : undefined
}
