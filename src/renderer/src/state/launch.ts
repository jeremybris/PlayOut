// Starting a game from the renderer. `pressPlay` is the one entry point every Play goes through (the game page's
// Play button, A on it, Start / UP, the Play menu): a game with more than one way to start and no remembered choice
// first shows the launch chooser (components/LaunchChooser). Any future place that starts games (a library quick
// play, the Home overlay) must call pressPlay too. See ARCHITECTURE.md §4.5 "Launch options".
import { DEFAULT_OPTION_ID, needsChooser, resolveLaunchOptions } from '@shared/launch-options'
import type { Game } from '@shared/types'
import { api } from '../api/client'
import { t } from '../i18n'
import { displayTitle } from '../lib/library'
import { optionLabel } from '../lib/launch-options'
import { createLog } from '../lib/log'
import { useUiStore } from './ui'

const log = createLog('launch')

export interface LaunchChoice {
  emulatorId?: string
  launchOptionId?: string
}

/** Start the game now (no chooser): the toast, the launch, and a toast when the call itself fails. */
export function startLaunch(game: Game, choice: LaunchChoice = {}): Promise<void> {
  const toast = useUiStore.getState().toast
  const title = displayTitle(game)
  const option =
    choice.launchOptionId && choice.launchOptionId !== DEFAULT_OPTION_ID
      ? resolveLaunchOptions(game).find((o) => o.id === choice.launchOptionId)
      : undefined
  toast(
    option
      ? t('gameDetail.toasts.launchingOption', { title, option: optionLabel(game, option, t) })
      : t('gameDetail.toasts.launching', { title })
  )
  const options = {
    ...(choice.emulatorId ? { emulatorId: choice.emulatorId } : {}),
    ...(choice.launchOptionId ? { launchOptionId: choice.launchOptionId } : {})
  }
  return api
    .launchGame(game.id, Object.keys(options).length ? options : undefined)
    .then((result) => {
      // A failed launch also arrives as a 'launch:error' event, which App turns into the dialog.
      if (!result.ok) log.warn(`launch of ${game.id} failed`, result.error)
    })
    .catch((err) => {
      log.error('launchGame failed', err)
      toast(t('gameDetail.toasts.launchFailed', { title }), 'error')
    })
}

/** Play: the launch chooser when the game asks which way to start it, else the launch itself. */
export function pressPlay(game: Game, choice: LaunchChoice = {}): void {
  if (!choice.emulatorId && !choice.launchOptionId && needsChooser(game)) {
    useUiStore.getState().openModal({ type: 'launch-chooser', gameId: game.id })
    return
  }
  void startLaunch(game, choice)
}
