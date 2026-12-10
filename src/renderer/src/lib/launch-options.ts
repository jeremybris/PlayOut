// How the screens name and describe a game's launch options (shared/launch-options.ts): the chooser at Play, the Play
// menu's "Play: <option>" entries and the Edit sheet's Launch options section.
import {
  DEFAULT_OPTION_ID,
  fileName,
  fileStem,
  type ResolvedLaunchOption
} from '@shared/launch-options'
import type { Game, GameLaunchUserData, LaunchOption } from '@shared/types'
import type { Translate } from '../i18n'
import { isAndroid } from './host'
import { displayTitle } from './library'
import { storeNameOf } from './platforms'

const GALAXY = /(^|[\\/])galaxyclient\.exe$/i

function isGalaxy(option: Pick<ResolvedLaunchOption, 'spec'>): boolean {
  return option.spec.kind === 'exec' && GALAXY.test(option.spec.file)
}

/** The option's name as shown: the user's or the store's, else one made from how it starts. */
export function optionLabel(game: Game, option: ResolvedLaunchOption, t: Translate): string {
  if (option.id === DEFAULT_OPTION_ID && isGalaxy(option))
    return option.name
      ? t('gameDetail.launchChooser.galaxyName', { name: option.name })
      : 'GOG Galaxy'
  if (option.name?.trim()) return option.name
  switch (option.spec.kind) {
    case 'exec':
      return fileStem(option.spec.file)
    case 'uwp':
      return displayTitle(game)
    case 'uri':
      return storeNameOf(game.source) ?? displayTitle(game)
    default:
      return displayTitle(game)
  }
}

/** One line under the option: the program it runs, or how it starts (through a store client, a Store app). */
export function optionDescription(game: Game, option: ResolvedLaunchOption, t: Translate): string {
  if (isGalaxy(option)) return t('gameDetail.launchChooser.viaStore', { store: 'GOG Galaxy' })
  switch (option.spec.kind) {
    case 'exec':
      return fileName(option.spec.file)
    case 'uwp':
      return option.exePath ? fileName(option.exePath) : t('gameDetail.launchChooser.app')
    case 'uri': {
      const store = storeNameOf(game.source)
      return store ? t('gameDetail.launchChooser.viaStore', { store }) : ''
    }
    default:
      return ''
  }
}

/** The source chip of the Edit sheet ("From GOG", "Found in the game folder", "Added by you"). */
export function optionSourceLabel(game: Game, option: ResolvedLaunchOption, t: Translate): string {
  if (option.source === 'user') return t('gameDetail.edit.launch.source.user')
  if (option.source === 'scan') return t('gameDetail.edit.launch.source.scan')
  return t('gameDetail.edit.launch.source.store', { store: storeNameOf(game.source) ?? 'PC' })
}

/** The section is shown for PC games of this PC (not ROMs, emulator games, a host's game, or on Android). */
export function showsLaunchOptions(game: Game): boolean {
  return !isAndroid && !game.remote && game.source !== 'rom' && game.launch.kind !== 'emulator'
}

/** What a save accepts (main's userLaunchSchema): a name, at most 50 arguments of 500 characters, 2000 for a line. */
const MAX_NAME = 80
const MAX_ARGS = 50
const MAX_ARG = 500
const MAX_ARGS_TEXT = 2000

/**
 * A program the user added, made savable: a blank name (the field may be emptied while typing) becomes the exe's
 * name, and arguments past the limits are cut, so one field never makes the whole Edit sheet fail to save.
 */
function tidyAdded(option: LaunchOption): LaunchOption {
  const file = option.spec.kind === 'exec' ? option.spec.file : ''
  const name =
    option.name.trim().slice(0, MAX_NAME) || fileStem(file).slice(0, MAX_NAME) || 'Program'
  const spec =
    option.spec.kind === 'exec'
      ? {
          ...option.spec,
          args: option.spec.args.slice(0, MAX_ARGS).map((a) => a.slice(0, MAX_ARG))
        }
      : option.spec
  return { ...option, name, spec }
}

/** The draft with empty lists and maps dropped and every value made savable (what is saved). */
export function tidyLaunchDraft(draft: GameLaunchUserData): GameLaunchUserData {
  const out: GameLaunchUserData = {}
  if (draft.added?.length) out.added = draft.added.map(tidyAdded)
  if (draft.hidden?.length) out.hidden = draft.hidden
  if (draft.offered?.length) out.offered = draft.offered
  if (draft.order?.length) out.order = draft.order
  const names = Object.fromEntries(Object.entries(draft.names ?? {}).filter(([, v]) => v.trim()))
  if (Object.keys(names).length) out.names = names
  const args = Object.fromEntries(
    Object.entries(draft.args ?? {})
      .filter(([, v]) => v.trim())
      .map(([k, v]) => [k, v.slice(0, MAX_ARGS_TEXT)])
  )
  if (Object.keys(args).length) out.args = args
  if (draft.defaultId) out.defaultId = draft.defaultId
  if (draft.alwaysAsk) out.alwaysAsk = true
  if (draft.steamDialog) out.steamDialog = true
  return out
}
