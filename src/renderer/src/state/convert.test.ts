import type { ConvertStatus } from '@shared/convert'
import type { PlayOutEvents } from '@shared/types'
import { describe, expect, it, vi } from 'vitest'

// The module subscribes at import time: capture its listeners so the tests can play main's events.
const { listeners, api } = vi.hoisted(() => {
  const listeners = new Map<string, (payload: unknown) => void>()
  const api = {
    on: vi.fn((event: string, listener: (payload: unknown) => void) => {
      listeners.set(event, listener)
      return () => listeners.delete(event)
    }),
    getConvertStatus: vi.fn(),
    startConvert: vi.fn()
  }
  return { listeners, api }
})
vi.mock('../api/client', () => ({ api }))
const { holds } = vi.hoisted(() => ({ holds: new Set<string>() }))
vi.mock('../hooks/useParkHold', () => ({
  setParkHoldFor: (key: string, on: boolean) => (on ? holds.add(key) : holds.delete(key))
}))

const { startWatchedConversion, trimStartedText, trimSkippedText } = await import('./convert')
const { useUiStore } = await import('./ui')

function emit<E extends keyof PlayOutEvents>(event: E, payload: PlayOutEvents[E]): void {
  listeners.get(event)!(payload)
}

const toasts = (): string[] => useUiStore.getState().toasts.map((t) => `${t.kind}:${t.text}`)

describe('Trim Games toasts', () => {
  it('names one game, counts several, and toasts a skip as an error', () => {
    expect(trimStartedText(1, ['Halo'])).toBe('Trimming Halo… (Settings › Convert shows progress)')
    emit('trim:started', { count: 3, titles: ['A', 'B', 'C'] })
    emit('trim:skipped', { title: 'Zelda', reason: 'no Wii key' })
    expect(toasts()).toEqual([
      'info:Trimming 3 new games… (Settings › Convert shows progress)',
      'error:Trim Games left Zelda as it is: no Wii key'
    ])
  })

  it('says "games" (not new) for the switch-on look, and counts a summarised skip', () => {
    expect(trimStartedText(4, ['A', 'B', 'C', 'D'], true)).toBe(
      'Trimming 4 games… (Settings › Convert shows progress)'
    )
    expect(trimStartedText(1, ['Halo'], true)).toBe(
      'Trimming Halo… (Settings › Convert shows progress)'
    )
    expect(trimSkippedText('A, B, C', 'no Wii key', 3)).toBe(
      'Trim Games left 3 games as they are: no Wii key'
    )
    expect(trimSkippedText('A', 'no Wii key')).toBe('Trim Games left A as it is: no Wii key')
  })
})

describe('a conversion started from the Play menu', () => {
  const request = { platformId: 'ps2', pairId: 'iso-chd', reversed: false, paths: ['C:/g.iso'] }
  const status = (running: boolean, state: string): ConvertStatus =>
    ({
      tool: null,
      downloading: null,
      running,
      items: [{ path: 'C:/g.iso', state }]
    }) as unknown as ConvertStatus

  it('holds the page from before the start, and lets it go when the run ended before main answered', async () => {
    holds.clear()
    useUiStore.setState({ toasts: [] })
    api.startConvert.mockImplementationOnce(async () => {
      // Held while main checks the paths; the run's end is reported before the answer.
      expect(holds.has('conversion')).toBe(true)
      emit('convert:progress', status(false, 'stopped'))
      return status(false, 'stopped')
    })
    await startWatchedConversion(request, 'C:/g.iso', 'Game', 'CHD')
    expect(holds.has('conversion')).toBe(false)
    expect(toasts()).toEqual(['info:Converting Game was stopped'])
  })

  it('keeps the hold for a running conversion until its end, and lets it go when the start fails', async () => {
    holds.clear()
    useUiStore.setState({ toasts: [] })
    api.startConvert.mockResolvedValueOnce(status(true, 'running'))
    await startWatchedConversion(request, 'C:/g.iso', 'Game', 'CHD')
    expect(holds.has('conversion')).toBe(true)
    emit('convert:progress', status(false, 'done'))
    expect(holds.has('conversion')).toBe(false)
    expect(toasts()).toHaveLength(1)

    api.startConvert.mockRejectedValueOnce(new Error('no'))
    await expect(startWatchedConversion(request, 'C:/g.iso', 'Game', 'CHD')).rejects.toThrow('no')
    expect(holds.has('conversion')).toBe(false)
  })
})
