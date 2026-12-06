import { describe, expect, it } from 'vitest'
import { PARKED_NOTICE_CHANNELS, parkedNoticesOf } from './parked-notices'
import type { AccountStatus, PlayOutEvents } from './types'

describe('parkedNoticesOf', () => {
  it('keeps only the events the main window would toast', () => {
    const install = (state: string): PlayOutEvents['install:progress'] =>
      ({ gameId: 'g', state }) as PlayOutEvents['install:progress']
    expect(parkedNoticesOf('install:progress', install('downloading'))).toEqual([])
    expect(parkedNoticesOf('install:progress', install('done'))).toHaveLength(1)
    expect(parkedNoticesOf('install:progress', install('failed'))).toHaveLength(1)
    expect(
      parkedNoticesOf('streaming:session', {
        state: 'streaming'
      } as PlayOutEvents['streaming:session'])
    ).toEqual([])
    expect(
      parkedNoticesOf('streaming:session', { state: 'error' } as PlayOutEvents['streaming:session'])
    ).toHaveLength(1)
    expect(
      parkedNoticesOf('coop:session', { state: 'error' } as PlayOutEvents['coop:session'])
    ).toEqual([])
    expect(
      parkedNoticesOf('ps3-update:progress', {
        phase: 'done',
        version: '1.02',
        manual: true
      } as PlayOutEvents['ps3-update:progress'])
    ).toEqual([])
    expect(parkedNoticesOf('recomp:held-images', { items: [] })).toEqual([])
    expect(
      parkedNoticesOf('recomp:held-images', { items: [], note: { ok: true, message: 'm' } })
    ).toHaveLength(1)
    expect(
      parkedNoticesOf('session:ended', { gameId: 'g', startedAt: '', endedAt: '', minutes: 3 })
    ).toEqual([
      {
        channel: 'session:ended',
        payload: { gameId: 'g', startedAt: '', endedAt: '', minutes: 3 }
      }
    ])
  })

  it('makes one notice per account whose import just ended with an error', () => {
    const a = (source: string, importing: boolean, error?: string): AccountStatus =>
      ({ source, importing, ...(error ? { error } : {}) }) as AccountStatus
    const before = [a('epic', true), a('gog', true), a('steam', false, 'old')]
    const now = [a('epic', false, 'down'), a('gog', false), a('steam', false, 'old')]
    expect(parkedNoticesOf('accounts:changed', now, before)).toEqual([
      { channel: 'accounts:changed', payload: a('epic', false, 'down') }
    ])
    expect(parkedNoticesOf('accounts:changed', now)).toEqual([])
  })

  it('never lists session:started (stale by the time the window is back)', () => {
    expect(PARKED_NOTICE_CHANNELS as readonly string[]).not.toContain('session:started')
  })
})
