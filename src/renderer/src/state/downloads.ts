import type { InstallProgress, InstallQueueEntry, RomDownloadProgress } from '@shared/types'
import { useMemo } from 'react'
import { installPercent, useInstallProgress, useInstallsStore } from './installs'
import { useInstallQueueStore, useQueueEntry } from './installQueue'
import { recompSourceRemoteId, useRomDownload, useStreamingStore } from './streaming'

/**
 * One definition of "this game is being downloaded" for the Library: the cover's progress bar (GameCard) and the
 * playable-first order's Downloads part at the top (libraryView.playableFirstOrder, librarySections) read it from the
 * three stores that already exist (store installs, the install queue, host ROM downloads). No IPC of its own, so it
 * behaves the same on Windows, Linux (store installs only) and Android (every store empty: nothing moves).
 */

export type CardDownloadState = 'starting' | 'downloading' | 'installing' | 'paused' | 'done'

export interface CardDownload {
  /** The id the progress is keyed by (a store game id, or a host game's `remote:` id). */
  gameId: string
  kind: 'store' | 'host-rom'
  state: CardDownloadState
  /** 0-100; null = indeterminate. */
  percent: number | null
  bytesDone?: number
  bytesTotal?: number
  /** A store install's own text (InstallProgress.message). */
  message?: string
  stalled?: boolean
}

function clampPercent(value: number): number {
  return Number.isFinite(value) ? Math.max(0, Math.min(100, value)) : 0
}

/**
 * A game's download for its cover bar, or null (no bar). In order: a game installed here has none; a host ROM that
 * downloads (or paused part-way, or done while the queue still holds it); a tracked store install that has not failed
 * (starting / queued / unknown read as starting, done stays until the library shows it installed); else the active
 * queue entry with no live progress yet (starting, or paused). A waiting queue entry that never started has no bar:
 * its card keeps the queue marker.
 */
export function cardDownloadOf(
  gameId: string,
  installedHere: boolean,
  install: InstallProgress | undefined,
  rom: RomDownloadProgress | null | undefined,
  entry: InstallQueueEntry | undefined
): CardDownload | null {
  if (installedHere) return null
  if (rom) {
    const percent = rom.bytesTotal > 0 ? clampPercent(rom.percent) : null
    const bytes = { bytesDone: rom.bytesDone, bytesTotal: rom.bytesTotal }
    if (rom.state === 'downloading')
      return { gameId, kind: 'host-rom', state: 'downloading', percent, ...bytes }
    if (rom.state === 'paused' && rom.bytesDone > 0) {
      // Resumed: its turn came again and it waits for the host's first bytes (queueStarting).
      const resumed = entry?.state === 'active' && !entry.paused
      return { gameId, kind: 'host-rom', state: resumed ? 'starting' : 'paused', percent, ...bytes }
    }
    if (rom.state === 'done' && entry)
      return { gameId, kind: 'host-rom', state: 'done', percent: 100, ...bytes }
  }
  if (install && install.state !== 'failed') {
    const state: CardDownloadState =
      install.state === 'done' || install.state === 'downloading' || install.state === 'installing'
        ? install.state
        : 'starting'
    const download: CardDownload = {
      gameId,
      kind: 'store',
      state,
      percent: state === 'done' ? (installPercent(install) ?? 100) : installPercent(install)
    }
    if (install.bytesDone !== undefined) download.bytesDone = install.bytesDone
    if (install.bytesTotal !== undefined) download.bytesTotal = install.bytesTotal
    if (install.message) download.message = install.message
    if (install.stalled) download.stalled = true
    return download
  }
  if (entry?.state === 'active')
    return { gameId, kind: entry.kind, state: entry.paused ? 'paused' : 'starting', percent: null }
  return null
}

/**
 * The ids of the Library's Downloads part, in the order it shows them: first every game cardDownloadOf gives a bar
 * (the active download, a paused one part-way, a tracked store install) in queue order, those the queue does not list
 * after them by id; then the waiting queue entries in queue order (they keep their "Queued · Nth" marker, no bar).
 * `installedHere`: ids to leave out (a game installed on this PC). Empty stores give [] (Android).
 */
export function downloadingIds(
  installs: ReadonlyMap<string, InstallProgress>,
  entries: readonly InstallQueueEntry[],
  roms: Readonly<Record<string, RomDownloadProgress>>,
  installedHere: (gameId: string) => boolean = () => false
): string[] {
  const entryOf = new Map<string, InstallQueueEntry>()
  for (const entry of entries) if (!entryOf.has(entry.gameId)) entryOf.set(entry.gameId, entry)
  const live = (id: string): boolean =>
    !installedHere(id) &&
    cardDownloadOf(id, false, installs.get(id), roms[id], entryOf.get(id)) !== null
  const seen = new Set<string>()
  const first: string[] = []
  for (const entry of entries) {
    if (seen.has(entry.gameId) || !live(entry.gameId)) continue
    seen.add(entry.gameId)
    first.push(entry.gameId)
  }
  const others = [...new Set([...installs.keys(), ...Object.keys(roms)])]
    .filter((id) => !seen.has(id) && live(id))
    .sort()
  for (const id of others) seen.add(id)
  const waiting: string[] = []
  for (const entry of entries) {
    if (seen.has(entry.gameId) || entry.state !== 'waiting' || installedHere(entry.gameId)) continue
    seen.add(entry.gameId)
    waiting.push(entry.gameId)
  }
  return [...first, ...others, ...waiting]
}

/** Each id's place in a downloadingIds list (0 = first), for the sort. */
export function downloadRanks(ids: readonly string[]): Map<string, number> {
  const ranks = new Map<string, number>()
  ids.forEach((id, index) => {
    if (!ranks.has(id)) ranks.set(id, index)
  })
  return ranks
}

/** Separates the ids of a useDownloadingKey string (no game id holds a line break). */
export const DOWNLOADING_KEY_SEPARATOR = '\n'

/** The ids of a useDownloadingKey string, in order ([] for ''). */
export function downloadingKeyIds(key: string): string[] {
  return key ? key.split(DOWNLOADING_KEY_SEPARATOR) : []
}

/** downloadingIds over the stores as they are now (App's start screens read it once). */
export function currentDownloadingIds(): string[] {
  return downloadingIds(
    useInstallsStore.getState().installs,
    useInstallQueueStore.getState().entries,
    useStreamingStore.getState().downloads
  )
}

/**
 * React hook: downloadingIds as one string (ids joined by DOWNLOADING_KEY_SEPARATOR). Each store is read through a
 * selector that only names which games download and in what state, never their percent, so a progress tick leaves the
 * string (compared by value) as it was: the Library re-sorts only when a download starts, ends, pauses, fails, or the
 * queue's order changes.
 */
export function useDownloadingKey(): string {
  const installsKey = useInstallsStore((s) => {
    const ids: string[] = []
    for (const [id, progress] of s.installs) if (progress.state !== 'failed') ids.push(id)
    return ids.sort().join(DOWNLOADING_KEY_SEPARATOR)
  })
  const romsKey = useStreamingStore((s) =>
    Object.entries(s.downloads)
      .filter(
        ([, p]) =>
          p.state === 'downloading' ||
          p.state === 'done' ||
          (p.state === 'paused' && p.bytesDone > 0)
      )
      .map(([id, p]) => `${id} ${p.state}`)
      .sort()
      .join(DOWNLOADING_KEY_SEPARATOR)
  )
  const queueKey = useInstallQueueStore((s) =>
    s.entries
      .map((e) => `${e.gameId} ${e.state} ${e.paused ? 'p' : ''}`)
      .join(DOWNLOADING_KEY_SEPARATOR)
  )
  return useMemo(
    () => currentDownloadingIds().join(DOWNLOADING_KEY_SEPARATOR),
    // The three keys say when the stores' membership changed; the list is read from the stores themselves.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [installsKey, romsKey, queueKey]
  )
}

function useSlotDownload(
  gameId: string | null | undefined,
  installedHere: boolean
): CardDownload | null {
  const install = useInstallProgress(gameId)
  const rom = useRomDownload(gameId)
  const entry = useQueueEntry(gameId)
  return useMemo(
    () => (gameId ? cardDownloadOf(gameId, installedHere, install, rom, entry) : null),
    [gameId, installedHere, install, rom, entry]
  )
}

/**
 * React hook: a card's download (its cover bar), or null. Looked up by the card's own id, then `copyId` (another copy of
 * the game the card stands for, which is the one downloading), then `sourceId` (the host copy a recompilation-only
 * card downloads its original from). Each store is read by those ids only, so the card re-renders when its own
 * entries change, not on every other game's progress.
 */
export function useCardDownload(
  gameId: string,
  installedHere: boolean,
  copyId?: string | null,
  sourceId?: string | null
): CardDownload | null {
  const own = useSlotDownload(gameId, installedHere)
  const copy = useSlotDownload(copyId && copyId !== gameId ? copyId : null, false)
  const source = useSlotDownload(sourceId, false)
  return own ?? copy ?? source
}

const NO_SOURCES: readonly string[] = []

/**
 * React hook: for a recompilation-only card (`gameId`; null for any other card), the `remote:` id of the host copy it
 * downloads its original from, when one has a ROM download or a queue place (the pick GameDetail makes); else null.
 * Such a card is already playable (its recompilation), so it shows the bar without moving to the Downloads part.
 */
export function useBusyRecompSourceId(gameId: string | null): string | null {
  const sources = useStreamingStore((s) => (gameId ? s.remote?.recompSources?.[gameId] : undefined))
  const ids = useMemo(() => (sources ? sources.map(recompSourceRemoteId) : NO_SOURCES), [sources])
  const downloading = useStreamingStore((s) => ids.find((id) => !!s.downloads[id]) ?? null)
  const queued = useInstallQueueStore(
    (s) => ids.find((id) => s.entries.some((e) => e.gameId === id)) ?? null
  )
  if (downloading === null) return queued
  if (queued === null) return downloading
  return ids.indexOf(downloading) <= ids.indexOf(queued) ? downloading : queued
}
