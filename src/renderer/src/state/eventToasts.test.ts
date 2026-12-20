import { readdirSync, readFileSync, statSync } from 'node:fs'
import { join } from 'node:path'
import { PARKED_NOTICE_CHANNELS, type ParkedNotice } from '@shared/parked-notices'
import { describe, expect, it, vi } from 'vitest'

const { api } = vi.hoisted(() => ({
  api: new Proxy(
    { on: () => () => {} },
    {
      get: (target, key) => (key in target ? target[key as 'on'] : () => Promise.resolve(undefined))
    }
  )
}))
vi.mock('../api/client', () => ({ api, isMock: true }))

const { NOTICE_TOASTS, parkedNoticeToasts, replayParkedNotices } = await import('./eventToasts')
const { useUiStore } = await import('./ui')

const ended = (gameId: string): ParkedNotice => ({
  channel: 'session:ended',
  payload: { gameId, startedAt: '', endedAt: '', minutes: 5 }
})

describe('parked notice toasts', () => {
  it('has a formatter for every notice event', () => {
    expect(Object.keys(NOTICE_TOASTS).sort()).toEqual([...PARKED_NOTICE_CHANNELS].sort())
  })

  it('shows the newest three, oldest first, and skips notices that make no toast', () => {
    const toasts = parkedNoticeToasts([
      ended('a'),
      ended('b'),
      { channel: 'install:progress', payload: { gameId: 'c', state: 'done' } as never },
      { channel: 'upgrades:progress', payload: { gameId: 'd', state: 'running' } as never },
      { channel: 'overlay:ingame-notice', payload: { gameId: 'e', title: 'E', message: 'off' } },
      {
        channel: 'launch:error',
        payload: { gameId: 'f', error: { kind: 'x', message: 'boom' } } as never
      }
    ])
    expect(toasts).toHaveLength(3)
    expect(toasts[1]).toEqual({ text: 'off', kind: 'error', durationMs: 10000 })
    // A launch that failed while away is a toast, never the dialog.
    expect(toasts[2]!.kind).toBe('error')
    expect(toasts[2]!.text).toContain('boom')
  })

  it("an Offline Mode notice is an info toast with main's message", () => {
    expect(
      parkedNoticeToasts([
        {
          channel: 'peerparty:offline-notice',
          payload: { gameId: 'g', title: 'G', message: 'G started normally, without Offline Mode.' }
        }
      ])
    ).toEqual([
      { text: 'G started normally, without Offline Mode.', kind: 'info', durationMs: 8000 }
    ])
  })

  it('a malformed or unknown notice is skipped, never thrown', () => {
    expect(
      parkedNoticeToasts([
        { channel: 'nope', payload: {} } as unknown as ParkedNotice,
        { channel: 'streaming:logins', payload: null } as unknown as ParkedNotice
      ])
    ).toEqual([])
  })

  it('replays as toasts only (no store but the toasts changes)', () => {
    useUiStore.setState({ toasts: [] })
    replayParkedNotices([
      { channel: 'steam-dlc:applied', payload: { gameId: 'g', title: 'Game', ok: true } }
    ])
    expect(useUiStore.getState().toasts).toHaveLength(1)
    expect(useUiStore.getState().toasts[0]!.kind).toBe('success')
  })
})

// Every main-window listener that toasts must have its event kept while the page is parked
// (shared/parked-notices.ts), or a reason here why it need not be.
const EXEMPT: Record<string, string> = {
  'session:started': 'stale once the window is back: the game is running or over',
  'streaming:status':
    'the "paired" toast follows a PIN shown on this page, so the user is looking at it',
  'convert:progress':
    'only for conversions started from this page, which holds the page until the run ends',
  'igdb:login': 'its state is fetched when the page loads, and the toast shown then'
}

function sources(dir: string, out: string[] = []): string[] {
  for (const name of readdirSync(dir)) {
    const path = join(dir, name)
    if (statSync(path).isDirectory()) {
      // The overlay pages are never parked; the mock is not the app.
      if (name !== 'overlay' && name !== 'mock') sources(path, out)
    } else if (/\.tsx?$/.test(name) && !/\.test\./.test(name)) out.push(path)
  }
  return out
}

/** Events whose main-window listener shows a toast (its callback calls a toast function or a note listener). */
function toastingChannels(): Set<string> {
  const found = new Set<string>()
  for (const file of sources(join(__dirname, '..'))) {
    const text = readFileSync(file, 'utf8')
    const re = /api\.on\(\s*'([^']+)'/g
    let m: RegExpExecArray | null
    while ((m = re.exec(text))) {
      let depth = 0
      let end = text.indexOf('(', m.index)
      for (; end < text.length; end++) {
        if (text[end] === '(') depth++
        else if (text[end] === ')' && --depth === 0) break
      }
      const body = text.slice(m.index, end)
      if (/toast\(|Toast\(|fn\(note\)|announce\(/.test(body)) found.add(m[1]!)
    }
  }
  return found
}

describe('the toasting events and the parked notices', () => {
  it('finds the toasting listeners at all (the scan works)', () => {
    expect(toastingChannels().has('session:ended')).toBe(true)
  })

  it('every main-window event that toasts is kept as a notice while parked, or exempt', () => {
    const kept = new Set<string>(PARKED_NOTICE_CHANNELS)
    const missing = [...toastingChannels()].filter((c) => !kept.has(c) && !(c in EXEMPT))
    expect(missing).toEqual([])
  })
})
