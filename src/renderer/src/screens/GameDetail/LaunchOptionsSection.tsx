// The Edit sheet's "Launch options" section (shared/launch-options.ts): which way Play starts the game (ask every
// time, or a remembered option), the game's options (the store's, the folder's and the user's own) with their names,
// arguments, order and visibility, programs the user adds, and for Steam games Steam's own launch menu. Everything is
// a draft of `user.launch` saved with the sheet; "Find programs in the game folder" applies at once. Store and folder
// entries are never edited destructively: they can be renamed, given arguments, hidden or reordered, not changed.
import {
  DEFAULT_OPTION_ID,
  dirOf,
  fileStem,
  joinArgs,
  playChoices,
  resolveLaunchOptions,
  tokenizeArgs,
  type ResolvedLaunchOption
} from '@shared/launch-options'
import type { Game, GameLaunchUserData, LaunchOption } from '@shared/types'
import { ArrowDown, ArrowUp, FolderOpen, Play, Plus, Search, Trash2, Wrench } from 'lucide-react'
import { useEffect, useRef, useState, type ReactElement } from 'react'
import { api } from '../../api/client'
import { Button } from '../../components/Button'
import { Chip } from '../../components/Chip'
import { Menu, MenuItem } from '../../components/MenuItem'
import { SelectField } from '../../components/SelectField'
import { TextField } from '../../components/TextField'
import { Toggle } from '../../components/Toggle'
import { useT } from '../../i18n'
import { setFocus } from '../../input/focus'
import { optionLabel, optionSourceLabel } from '../../lib/launch-options'
import { createLog } from '../../lib/log'
import { useUiStore } from '../../state/ui'

const log = createLog('launch-options')

function without<T>(list: T[] | undefined, item: T): T[] {
  return (list ?? []).filter((x) => x !== item)
}

function withoutKey<V>(map: Record<string, V> | undefined, key: string): Record<string, V> {
  const next = { ...(map ?? {}) }
  delete next[key]
  return next
}

export function LaunchOptionsSection({
  game,
  draft,
  onDraft,
  args,
  onArgs,
  focusKey,
  onGame
}: {
  game: Game
  draft: GameLaunchUserData
  onDraft: (next: GameLaunchUserData) => void
  /** The default entry's arguments (user.extraArgs, the sheet's own field). */
  args: string
  onArgs: (value: string) => void
  focusKey: (name: string) => string
  /** The game after "Find programs in the game folder" (applied at once). */
  onGame: (game: Game) => void
}): ReactElement {
  const t = useT()
  const toast = useUiStore((s) => s.toast)
  const [editingId, setEditingId] = useState<string | null>(null)
  const [argText, setArgText] = useState('')
  const [busy, setBusy] = useState(false)
  const fk = (name: string): string => focusKey(`launch:${name}`)

  const draftGame: Game = { ...game, user: { ...game.user, launch: draft } }
  const options = resolveLaunchOptions(draftGame)
  const choices = playChoices(draftGame)
  const editing = editingId ? options.find((o) => o.id === editingId) : undefined

  // Focus follows the switch between the list and an option's editor.
  const focusNext = useRef<string | null>(null)
  const setFocusNext = (key: string): void => {
    focusNext.current = key
  }
  useEffect(() => {
    if (!focusNext.current) return
    setFocus(focusNext.current)
    focusNext.current = null
  })

  const open = (option: ResolvedLaunchOption): void => {
    setEditingId(option.id)
    setArgText(
      option.id === DEFAULT_OPTION_ID
        ? args
        : option.source === 'user' && option.spec.kind === 'exec'
          ? joinArgs(option.spec.args)
          : (draft.args?.[option.id] ?? '')
    )
    setFocusNext(fk('edit:name'))
  }
  const close = (): void => {
    const id = editingId
    setEditingId(null)
    if (id) setFocusNext(fk(`opt:${id}`))
  }

  const updateAdded = (id: string, change: (o: LaunchOption) => LaunchOption): void =>
    onDraft({ ...draft, added: (draft.added ?? []).map((o) => (o.id === id ? change(o) : o)) })

  const move = (id: string, by: -1 | 1): void => {
    const ids = options.map((o) => o.id)
    const i = ids.indexOf(id)
    const j = i + by
    if (i < 0 || j < 0 || j >= ids.length) return
    ;[ids[i], ids[j]] = [ids[j]!, ids[i]!]
    onDraft({ ...draft, order: ids })
  }

  const remove = (id: string): void => {
    const next: GameLaunchUserData = {
      ...draft,
      added: (draft.added ?? []).filter((o) => o.id !== id),
      order: without(draft.order, id),
      names: withoutKey(draft.names, id),
      args: withoutKey(draft.args, id)
    }
    if (next.defaultId === id) delete next.defaultId
    onDraft(next)
    setEditingId(null)
    setFocusNext(fk('add'))
  }

  const addProgram = (): void => {
    setBusy(true)
    api
      .chooseFile({
        title: t('gameDetail.edit.launch.chooseProgram'),
        filters: [{ name: t('gameDetail.edit.launch.programsFilter'), extensions: ['exe'] }],
        ...(game.installDir ? { defaultPath: game.installDir } : {})
      })
      .then((file) => {
        if (!file) return
        const option: LaunchOption = {
          id: `user:${crypto.randomUUID()}`,
          name: fileStem(file).slice(0, 80) || file,
          spec: { kind: 'exec', file, args: [], cwd: dirOf(file) },
          isPlay: true,
          source: 'user'
        }
        onDraft({ ...draft, added: [...(draft.added ?? []), option] })
        setEditingId(option.id)
        setArgText('')
        setFocusNext(fk('edit:name'))
      })
      .catch((err) => log.error('chooseFile failed', err))
      .finally(() => setBusy(false))
  }

  const findPrograms = (): void => {
    setBusy(true)
    api
      .findLaunchPrograms(game.id)
      .then((updated) => {
        onGame(updated)
        const count = (updated.launchOptions ?? []).filter((o) => o.source === 'scan').length
        toast(t('gameDetail.edit.launch.found', { count }), 'success')
      })
      .catch((err) => {
        log.error('findLaunchPrograms failed', err)
        toast(t('gameDetail.edit.launch.findFailed'), 'error')
      })
      .finally(() => setBusy(false))
  }

  const steamToggle =
    game.source === 'steam' ? (
      <Toggle
        focusKey={fk('steamDialog')}
        label={t('gameDetail.edit.launch.steamDialog')}
        description={t('gameDetail.edit.launch.steamDialogDescription')}
        checked={!!draft.steamDialog}
        onChange={(on) => {
          const next = { ...draft }
          if (on) next.steamDialog = true
          else delete next.steamDialog
          onDraft(next)
        }}
      />
    ) : null

  if (editing) {
    const isDefault = editing.id === DEFAULT_OPTION_ID
    const isUser = editing.source === 'user'
    const position = options.findIndex((o) => o.id === editing.id)
    const userEntry = isUser ? draft.added?.find((o) => o.id === editing.id) : undefined
    return (
      <div className="gsheet__section">
        <div className="gsheet__title">
          {t('gameDetail.edit.sections.launch')}: {optionLabel(draftGame, editing, t)}
        </div>
        <TextField
          focusKey={fk('edit:name')}
          label={t('gameDetail.edit.launch.name')}
          value={isUser ? (userEntry?.name ?? '') : (draft.names?.[editing.id] ?? '')}
          placeholder={
            isUser ? undefined : (editing.name ?? optionLabel(game, { ...editing, name: null }, t))
          }
          onChange={(value) => {
            if (isUser)
              // May be emptied while typing: a blank name is saved as the exe's name (tidyLaunchDraft).
              updateAdded(editing.id, (o) => ({ ...o, name: value.slice(0, 80) }))
            else
              onDraft({
                ...draft,
                names: { ...(draft.names ?? {}), [editing.id]: value.slice(0, 80) }
              })
          }}
          clearable={!isUser}
          className="gsheet__field"
        />
        {editing.spec.kind === 'exec' ? (
          <TextField
            focusKey={fk('edit:args')}
            label={t('gameDetail.edit.launch.args')}
            value={argText}
            placeholder={t('gameDetail.edit.settings.argsPlaceholder')}
            onChange={(value) => {
              setArgText(value)
              if (isDefault) onArgs(value)
              else if (isUser)
                updateAdded(editing.id, (o) =>
                  o.spec.kind === 'exec'
                    ? { ...o, spec: { ...o.spec, args: tokenizeArgs(value) } }
                    : o
                )
              else onDraft({ ...draft, args: { ...(draft.args ?? {}), [editing.id]: value } })
            }}
            clearable
            className="gsheet__field"
          />
        ) : null}
        <div className="gsheet__media-actions">
          <Button
            focusKey={fk('edit:up')}
            icon={<ArrowUp />}
            disabled={position <= 0}
            onPress={() => move(editing.id, -1)}
          >
            {t('gameDetail.edit.launch.moveUp')}
          </Button>
          <Button
            focusKey={fk('edit:down')}
            icon={<ArrowDown />}
            disabled={position < 0 || position >= options.length - 1}
            onPress={() => move(editing.id, 1)}
          >
            {t('gameDetail.edit.launch.moveDown')}
          </Button>
          {editing.offered ? (
            <Button
              focusKey={fk('edit:default')}
              icon={<Play />}
              disabled={draft.defaultId === editing.id && !draft.alwaysAsk}
              onPress={() => {
                const next = { ...draft, defaultId: editing.id }
                delete next.alwaysAsk
                onDraft(next)
              }}
            >
              {t('gameDetail.edit.launch.setDefault')}
            </Button>
          ) : null}
        </div>
        {!isDefault && !isUser ? (
          <Toggle
            focusKey={fk('edit:hidden')}
            label={t('gameDetail.edit.launch.hide')}
            checked={editing.hidden}
            onChange={(hide) => {
              const next = {
                ...draft,
                hidden: hide
                  ? [...without(draft.hidden, editing.id), editing.id]
                  : without(draft.hidden, editing.id)
              }
              if (hide && next.defaultId === editing.id) delete next.defaultId
              onDraft(next)
            }}
          />
        ) : null}
        {editing.suggested && editing.isPlay ? (
          <Toggle
            focusKey={fk('edit:offer')}
            label={t('gameDetail.edit.launch.offer')}
            checked={(draft.offered ?? []).includes(editing.id)}
            onChange={(on) =>
              onDraft({
                ...draft,
                offered: on
                  ? [...without(draft.offered, editing.id), editing.id]
                  : without(draft.offered, editing.id)
              })
            }
          />
        ) : null}
        {isUser && userEntry && userEntry.spec.kind === 'exec' ? (
          <>
            <div className="gsheet__media-actions">
              <Button
                focusKey={fk('edit:program')}
                icon={<FolderOpen />}
                disabled={busy}
                onPress={() => {
                  setBusy(true)
                  api
                    .chooseFile({
                      title: t('gameDetail.edit.launch.chooseProgram'),
                      filters: [
                        { name: t('gameDetail.edit.launch.programsFilter'), extensions: ['exe'] }
                      ],
                      defaultPath: dirOf(userEntry.spec.kind === 'exec' ? userEntry.spec.file : '')
                    })
                    .then((file) => {
                      if (file)
                        updateAdded(editing.id, (o) =>
                          o.spec.kind === 'exec'
                            ? { ...o, spec: { ...o.spec, file, cwd: dirOf(file) } }
                            : o
                        )
                    })
                    .catch((err) => log.error('chooseFile failed', err))
                    .finally(() => setBusy(false))
                }}
              >
                {t('gameDetail.edit.launch.changeProgram')}
              </Button>
              <Button
                focusKey={fk('edit:cwd')}
                icon={<FolderOpen />}
                disabled={busy}
                onPress={() => {
                  setBusy(true)
                  api
                    .chooseFolder(t('gameDetail.edit.launch.startIn'))
                    .then((dir) => {
                      if (dir)
                        updateAdded(editing.id, (o) =>
                          o.spec.kind === 'exec' ? { ...o, spec: { ...o.spec, cwd: dir } } : o
                        )
                    })
                    .catch((err) => log.error('chooseFolder failed', err))
                    .finally(() => setBusy(false))
                }}
              >
                {t('gameDetail.edit.launch.startIn')}
              </Button>
            </div>
            <p className="gsheet__note">
              {userEntry.spec.file}
              {userEntry.spec.cwd ? ` (${userEntry.spec.cwd})` : ''}
            </p>
            <Toggle
              focusKey={fk('edit:tool')}
              label={t('gameDetail.edit.launch.isTool')}
              checked={!userEntry.isPlay}
              onChange={(tool) => {
                const next: GameLaunchUserData = {
                  ...draft,
                  added: (draft.added ?? []).map((o) =>
                    o.id === editing.id ? { ...o, isPlay: !tool } : o
                  )
                }
                // A tool is never Play's choice.
                if (tool && next.defaultId === editing.id) delete next.defaultId
                onDraft(next)
              }}
            />
          </>
        ) : null}
        <div className="gsheet__media-actions">
          {isUser ? (
            <Button
              focusKey={fk('edit:remove')}
              variant="danger"
              icon={<Trash2 />}
              onPress={() => remove(editing.id)}
            >
              {t('gameDetail.edit.launch.remove')}
            </Button>
          ) : null}
          <Button focusKey={fk('edit:done')} variant="primary" onPress={close}>
            {t('gameDetail.edit.launch.done')}
          </Button>
        </div>
      </div>
    )
  }

  const askValue =
    draft.defaultId && !draft.alwaysAsk && choices.some((c) => c.id === draft.defaultId)
      ? draft.defaultId
      : 'ask'

  return (
    <div className="gsheet__section">
      <div className="gsheet__title">{t('gameDetail.edit.sections.launch')}</div>
      {steamToggle}
      {choices.length >= 2 ? (
        <SelectField
          focusKey={fk('onPlay')}
          label={t('gameDetail.edit.launch.onPlay')}
          value={askValue}
          options={[
            { value: 'ask', label: t('gameDetail.edit.launch.askEveryTime') },
            ...choices.map((c) => ({
              value: c.id,
              label: t('gameDetail.edit.launch.startOption', {
                option: optionLabel(draftGame, c, t)
              })
            }))
          ]}
          onChange={(value) => {
            const next = { ...draft }
            if (value === 'ask') {
              delete next.defaultId
              next.alwaysAsk = true
            } else {
              next.defaultId = value
              delete next.alwaysAsk
            }
            onDraft(next)
          }}
        />
      ) : null}
      <Menu aria-label={t('gameDetail.edit.sections.launch')}>
        {options.map((option) => (
          <MenuItem
            key={option.id}
            focusKey={fk(`opt:${option.id}`)}
            icon={option.isPlay ? <Play /> : <Wrench />}
            label={optionLabel(draftGame, option, t)}
            className={option.hidden ? 'control--disabled' : undefined}
            trailing={
              <>
                <Chip>{optionSourceLabel(draftGame, option, t)}</Chip>
                {!option.isPlay ? <Chip>{t('gameDetail.edit.launch.tool')}</Chip> : null}
                {option.hidden ? <Chip>{t('gameDetail.edit.launch.hidden')}</Chip> : null}
              </>
            }
            onPress={() => open(option)}
          />
        ))}
      </Menu>
      <div className="gsheet__media-actions">
        <Button focusKey={fk('add')} icon={<Plus />} disabled={busy} onPress={addProgram}>
          {t('gameDetail.edit.launch.add')}
        </Button>
        {game.source === 'manual' && game.installed ? (
          <Button focusKey={fk('find')} icon={<Search />} disabled={busy} onPress={findPrograms}>
            {t('gameDetail.edit.launch.find')}
          </Button>
        ) : null}
      </div>
    </div>
  )
}
