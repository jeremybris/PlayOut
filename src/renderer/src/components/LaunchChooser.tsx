// "How do you want to start <game>?": the launch chooser Play opens for a game with more than one way to start and no
// remembered choice (state/launch.ts pressPlay; shared/launch-options.ts). A starts the focused option, B cancels,
// Y starts it and remembers it ("Always use this"). Ordinary PlayOut UI shown before the launch: nothing is
// injected into the game, so it is safe for games with anti-cheat.
import { playChoices, rememberedChoice } from '@shared/launch-options'
import { Play } from 'lucide-react'
import { useState, type ReactElement } from 'react'
import { api } from '../api/client'
import { useActionHandlers } from '../hooks/useActionHandlers'
import { getCurrentFocusKey } from '../input/focus'
import { useT } from '../i18n'
import { optionDescription, optionLabel } from '../lib/launch-options'
import { displayTitle } from '../lib/library'
import { createLog } from '../lib/log'
import { startLaunch } from '../state/launch'
import { useGame, useLibraryStore } from '../state/library'
import { useUiStore } from '../state/ui'
import { ButtonHints } from './ButtonHints'
import { Chip } from './Chip'
import { Menu, MenuItem } from './MenuItem'
import { Modal } from './Modal'
import { Toggle } from './Toggle'

const log = createLog('launch-chooser')
/** A fresh focus key per opening, so the rows open on the remembered option, never on the row used last time. */
let openings = 0

export function LaunchChooser({
  gameId,
  onClose
}: {
  gameId: string
  onClose: () => void
}): ReactElement | null {
  const t = useT()
  const [focusKey] = useState(() => `launchchooser-${++openings}`)
  const game = useGame(gameId)
  const applyGame = useLibraryStore((s) => s.applyGame)
  const toast = useUiStore((s) => s.toast)
  const choices = game ? playChoices(game) : []
  const remembered = game ? rememberedChoice(game) : null
  const initialId = remembered?.id ?? choices[0]?.id ?? null
  const [always, setAlways] = useState(false)
  const [busy, setBusy] = useState(false)

  const start = (optionId: string, remember: boolean): void => {
    if (!game || busy) return
    setBusy(true)
    const remembering = remember
      ? api
          .setLaunchDefault(game.id, optionId)
          .then((updated) => applyGame(updated))
          .catch((err) => {
            log.warn('setLaunchDefault failed', err)
            toast(t('gameDetail.launchChooser.rememberFailed'), 'error')
          })
      : Promise.resolve()
    void remembering.then(() => {
      onClose()
      void startLaunch(game, { launchOptionId: optionId })
    })
  }

  if (!game) return null
  const title = displayTitle(game)

  return (
    <Modal
      size="dialog"
      narrow
      hideClose
      focusKey={focusKey}
      preferredChildFocusKey={`${focusKey}:opt:${initialId ?? ''}`}
      title={t('gameDetail.launchChooser.title', { title })}
      onClose={onClose}
      footer={
        <ButtonHints
          hints={[
            { button: 'a', label: t('gameDetail.launchChooser.hints.launch') },
            { button: 'b', label: t('gameDetail.launchChooser.hints.cancel') },
            { button: 'y', label: t('gameDetail.launchChooser.hints.always') }
          ]}
        />
      }
    >
      <ChooserActions
        onY={() => {
          // The row the controller is on (Y on the "Always use this" switch: the first, or remembered, option).
          const key = getCurrentFocusKey() ?? ''
          const prefix = `${focusKey}:opt:`
          const id = key.startsWith(prefix) ? key.slice(prefix.length) : initialId
          if (id && choices.some((c) => c.id === id)) start(id, true)
        }}
      />
      <div className="u-stack u-gap-3">
        <Menu aria-label={t('gameDetail.launchChooser.title', { title })}>
          {choices.map((option) => {
            const description = optionDescription(game, option, t)
            return (
              <MenuItem
                key={option.id}
                focusKey={`${focusKey}:opt:${option.id}`}
                icon={<Play />}
                label={optionLabel(game, option, t)}
                trailing={
                  <>
                    {description ? (
                      <span className="u-caption u-secondary u-truncate">{description}</span>
                    ) : null}
                    {option.id === remembered?.id ? (
                      <Chip>{t('gameDetail.launchChooser.remembered')}</Chip>
                    ) : null}
                  </>
                }
                disabled={busy}
                onPress={() => start(option.id, always)}
              />
            )
          })}
        </Menu>
        <Toggle
          focusKey={`${focusKey}:always`}
          label={t('gameDetail.launchChooser.always')}
          checked={always}
          onChange={setAlways}
        />
        <p className="u-caption u-secondary">{t('gameDetail.launchChooser.resetNote')}</p>
      </div>
    </Modal>
  )
}

/** Y on the chooser's own layer (inside the Modal): start the focused option and remember it. */
function ChooserActions({ onY }: { onY: () => void }): null {
  useActionHandlers({ y: () => onY() })
  return null
}
