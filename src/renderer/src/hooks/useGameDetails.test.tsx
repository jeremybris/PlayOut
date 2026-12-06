// @vitest-environment jsdom
import type { GameDetails } from '@shared/types'
import { act, useEffect, type ReactElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const { api, listeners } = vi.hoisted(() => {
  const listeners = new Map<string, Set<(payload: unknown) => void>>()
  const api = {
    getGameDetails: vi.fn<(id: string) => Promise<GameDetails | null>>(async () => null),
    on: vi.fn((event: string, listener: (payload: unknown) => void) => {
      let set = listeners.get(event)
      if (!set) listeners.set(event, (set = new Set()))
      set.add(listener)
      return () => set!.delete(listener)
    })
  }
  return { api, listeners }
})
vi.mock('../api/client', () => ({ api }))

import { GAME_DETAILS_WAIT_MS, useGameDetails, type GameDetailsState } from './useGameDetails'

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const probe: { state?: GameDetailsState } = {}
function Probe({ id }: { id: string | null }): ReactElement | null {
  const state = useGameDetails(id)
  useEffect(() => {
    probe.state = state
  })
  return null
}

const emit = (event: string, payload: unknown): void => {
  for (const l of listeners.get(event) ?? []) l(payload)
}
const flush = (): Promise<void> => act(async () => {})

describe('useGameDetails', () => {
  let root: Root
  beforeEach(() => {
    vi.useFakeTimers()
    api.getGameDetails.mockReset()
    listeners.clear()
    root = createRoot(document.createElement('div'))
  })
  afterEach(() => {
    act(() => root.unmount())
    vi.useRealTimers()
  })

  it("asks for the game's details, and is loaded once they are in", async () => {
    api.getGameDetails.mockResolvedValue({ description: 'First' })
    act(() => root.render(<Probe id="steam:1" />))
    expect(probe.state).toEqual({ details: null, loaded: false })
    await flush()
    expect(api.getGameDetails).toHaveBeenCalledWith('steam:1')
    expect(probe.state).toEqual({ details: { description: 'First' }, loaded: true })
  })

  it("asks again when 'library:changed' names the game (or none), not for another game", async () => {
    api.getGameDetails.mockResolvedValue({ description: 'First' })
    act(() => root.render(<Probe id="steam:1" />))
    await flush()
    api.getGameDetails.mockResolvedValue({ description: 'Scraped' })
    emit('library:changed', { reason: 'metadata', gameIds: ['steam:2'] })
    await flush()
    expect(api.getGameDetails).toHaveBeenCalledTimes(1)
    emit('library:changed', { reason: 'metadata', gameIds: ['steam:1'] })
    await flush()
    expect(probe.state?.details).toEqual({ description: 'Scraped' })
    emit('library:changed', { reason: 'scan' })
    await flush()
    expect(api.getGameDetails).toHaveBeenCalledTimes(3)
  })

  it("follows 'streaming:library' for a paired host's game only", async () => {
    api.getGameDetails.mockResolvedValue({})
    act(() => root.render(<Probe id="steam:1" />))
    await flush()
    emit('streaming:library', {})
    await flush()
    expect(api.getGameDetails).toHaveBeenCalledTimes(1)
    act(() => root.render(<Probe id="remote:h1:steam:2" />))
    await flush()
    emit('streaming:library', {})
    await flush()
    expect(api.getGameDetails).toHaveBeenLastCalledWith('remote:h1:steam:2')
    expect(api.getGameDetails).toHaveBeenCalledTimes(3)
  })

  it("never shows another game's details, and stops waiting after a moment", async () => {
    api.getGameDetails.mockResolvedValueOnce({ description: 'One' })
    act(() => root.render(<Probe id="steam:1" />))
    await flush()
    api.getGameDetails.mockReturnValue(new Promise(() => {}))
    act(() => root.render(<Probe id="steam:2" />))
    expect(probe.state).toEqual({ details: null, loaded: false })
    act(() => void vi.advanceTimersByTime(GAME_DETAILS_WAIT_MS))
    expect(probe.state).toEqual({ details: null, loaded: true })
  })

  it('keeps what it showed when asking again fails', async () => {
    api.getGameDetails.mockResolvedValueOnce({ description: 'Kept' })
    act(() => root.render(<Probe id="steam:1" />))
    await flush()
    api.getGameDetails.mockRejectedValueOnce(new Error('gone'))
    emit('library:changed', { reason: 'metadata', gameIds: ['steam:1'] })
    await flush()
    expect(probe.state?.details).toEqual({ description: 'Kept' })
  })
})
