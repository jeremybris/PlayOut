import type { InstallProgress, InstallQueueEntry, RomDownloadProgress } from '@shared/types'
import { describe, expect, it, vi } from 'vitest'

vi.mock('../api/client', () => ({
  api: { on: () => () => undefined },
  isMock: false
}))

const { cardDownloadOf, downloadingIds, downloadRanks, downloadingKeyIds } =
  await import('./downloads')

function install(gameId: string, patch: Partial<InstallProgress> = {}): InstallProgress {
  return {
    gameId,
    source: 'steam',
    state: 'downloading',
    percent: 40,
    startedAt: '2026-12-01T00:00:00.000Z',
    updatedAt: '2026-12-01T00:00:00.000Z',
    ...patch
  }
}

function rom(gameId: string, patch: Partial<RomDownloadProgress> = {}): RomDownloadProgress {
  return {
    gameId,
    hostId: 'host',
    state: 'downloading',
    bytesDone: 50,
    bytesTotal: 100,
    percent: 50,
    ...patch
  }
}

function entry(
  gameId: string,
  state: InstallQueueEntry['state'],
  patch: Partial<InstallQueueEntry> = {}
): InstallQueueEntry {
  return {
    gameId,
    title: gameId,
    kind: 'store',
    source: 'steam',
    from: 'Steam',
    state,
    addedAt: '2026-12-01T00:00:00.000Z',
    ...patch
  }
}

describe('cardDownloadOf', () => {
  it('reads a store install, starting states as starting, failed as none', () => {
    expect(cardDownloadOf('g', false, install('g'), null, undefined)).toMatchObject({
      kind: 'store',
      state: 'downloading',
      percent: 40
    })
    expect(
      cardDownloadOf('g', false, install('g', { state: 'queued' }), null, undefined)?.state
    ).toBe('starting')
    expect(
      cardDownloadOf('g', false, install('g', { percent: undefined }), null, undefined)?.percent
    ).toBeNull()
    expect(
      cardDownloadOf('g', false, install('g', { state: 'failed' }), null, undefined)
    ).toBeNull()
    expect(
      cardDownloadOf('g', false, install('g', { state: 'done', percent: 100 }), null, undefined)
        ?.state
    ).toBe('done')
  })

  it('has none for a game installed here', () => {
    expect(cardDownloadOf('g', true, install('g'), null, entry('g', 'active'))).toBeNull()
  })

  it('reads a host ROM download, paused part-way, and done only while queued', () => {
    expect(cardDownloadOf('r', false, undefined, rom('r'), undefined)).toMatchObject({
      kind: 'host-rom',
      state: 'downloading',
      percent: 50
    })
    expect(
      cardDownloadOf('r', false, undefined, rom('r', { bytesTotal: 0 }), undefined)?.percent
    ).toBeNull()
    const paused = rom('r', { state: 'paused' })
    expect(
      cardDownloadOf('r', false, undefined, paused, entry('r', 'waiting', { paused: true }))
    ).toMatchObject({ state: 'paused', percent: 50 })
    // Resumed: its turn came again before the host's first bytes.
    expect(cardDownloadOf('r', false, undefined, paused, entry('r', 'active'))?.state).toBe(
      'starting'
    )
    expect(
      cardDownloadOf('r', false, undefined, rom('r', { state: 'paused', bytesDone: 0 }), undefined)
    ).toBeNull()
    expect(
      cardDownloadOf('r', false, undefined, rom('r', { state: 'done' }), entry('r', 'active'))
        ?.state
    ).toBe('done')
    expect(cardDownloadOf('r', false, undefined, rom('r', { state: 'done' }), undefined)).toBeNull()
    expect(
      cardDownloadOf('r', false, undefined, rom('r', { state: 'cancelled' }), undefined)
    ).toBeNull()
  })

  it('shows the active queue entry with no progress as starting (or paused), never a waiting one', () => {
    expect(cardDownloadOf('g', false, undefined, null, entry('g', 'active'))).toMatchObject({
      state: 'starting',
      percent: null
    })
    expect(
      cardDownloadOf('g', false, undefined, null, entry('g', 'active', { paused: true }))?.state
    ).toBe('paused')
    expect(cardDownloadOf('g', false, undefined, null, entry('g', 'waiting'))).toBeNull()
    // A failed attempt the queue started again reads as starting.
    expect(
      cardDownloadOf('g', false, install('g', { state: 'failed' }), null, entry('g', 'active'))
        ?.state
    ).toBe('starting')
  })
})

describe('downloadingIds', () => {
  it('is empty with empty stores (Android)', () => {
    expect(downloadingIds(new Map(), [], {})).toEqual([])
    expect(downloadingKeyIds('')).toEqual([])
  })

  it('lists the downloads first, then the waiting queue in its order', () => {
    const installs = new Map([
      ['active', install('active')],
      ['tracked', install('tracked', { state: 'installing' })],
      ['failed', install('failed', { state: 'failed' })]
    ])
    const entries = [
      entry('active', 'active'),
      entry('w2', 'waiting'),
      entry('paused-rom', 'waiting', { kind: 'host-rom', paused: true }),
      entry('w1', 'waiting')
    ]
    const roms = {
      'paused-rom': rom('paused-rom', { state: 'paused' }),
      gone: rom('gone', { state: 'cancelled' })
    }
    const ids = downloadingIds(installs, entries, roms)
    expect(ids).toEqual(['active', 'paused-rom', 'tracked', 'w2', 'w1'])
    expect(downloadRanks(ids).get('w1')).toBe(4)
    // A game installed here is left out.
    expect(downloadingIds(installs, entries, roms, (id) => id === 'w2')).toEqual([
      'active',
      'paused-rom',
      'tracked',
      'w1'
    ])
  })

  it('keeps a done store install until the library shows it installed', () => {
    const installs = new Map([['done', install('done', { state: 'done', percent: 100 })]])
    expect(downloadingIds(installs, [], {})).toEqual(['done'])
  })
})
