import { describe, expect, it, vi } from 'vitest'

const { play } = vi.hoisted(() => ({
  play: vi.fn(async () => ({ ok: true, startedAt: '2026-12-19T00:00:00.000Z' }))
}))
vi.mock('../api/client', () => ({
  api: { on: () => () => undefined, peerPartySession: async () => null, playWithPeerParty: play },
  isMock: false
}))

const { peerPartyBusy, peerPartyProgressText, peerPartyTitle, sessionMode, startPeerParty } =
  await import('./peerparty')

describe('PeerParty square text', () => {
  it('says how far a download or start got', () => {
    expect(peerPartyProgressText({ gameId: 'g', phase: 'downloading', percent: 41.6 })).toBe(
      'Downloading PeerParty… 42%'
    )
    expect(peerPartyProgressText({ gameId: 'g', phase: 'downloading' })).toBe(
      'Downloading PeerParty…'
    )
    expect(peerPartyProgressText({ gameId: 'g', phase: 'checking' })).toBe('Checking PeerParty…')
    expect(peerPartyProgressText({ gameId: 'g', phase: 'verifying' })).toBe('Checking PeerParty…')
    expect(peerPartyProgressText({ gameId: 'g', phase: 'starting' })).toBe(
      'Starting with PeerParty…'
    )
  })

  it('names the services found in its tooltip', () => {
    expect(peerPartyTitle({ services: ['steamworks', 'eos'] })).toBe(
      'PeerParty: LAN play (Steamworks, Epic Online Services)'
    )
    expect(peerPartyTitle({ services: [] })).toBe('PeerParty: LAN play')
  })

  it('counts only an unfinished progress as busy', () => {
    expect(peerPartyBusy(null)).toBe(false)
    expect(peerPartyBusy({ gameId: 'g', phase: 'done' })).toBe(false)
    expect(peerPartyBusy({ gameId: 'g', phase: 'failed' })).toBe(false)
    expect(peerPartyBusy({ gameId: null, phase: 'downloading' })).toBe(true)
  })
})

describe('startPeerParty', () => {
  const game = {
    id: 'steam:620',
    title: 'Portal 2',
    user: {},
    metadata: {}
  } as unknown as Parameters<typeof startPeerParty>[0]

  it('asks for LAN play, or split-screen with the controllers counted once each', () => {
    play.mockClear()
    startPeerParty(game)
    expect(play).toHaveBeenLastCalledWith('steam:620', { mode: 'lan' })
    vi.stubGlobal('navigator', {
      getGamepads: () => [
        {
          id: 'DualSense Wireless Controller (STANDARD GAMEPAD Vendor: 054c Product: 0ce6)',
          connected: true
        },
        { id: 'Xbox 360 Controller (XInput STANDARD GAMEPAD)', connected: true },
        { id: 'Xbox 360 Controller (XInput STANDARD GAMEPAD)', connected: true },
        null
      ]
    })
    try {
      startPeerParty(game, 'split')
      expect(play).toHaveBeenLastCalledWith('steam:620', { mode: 'split', pads: 2 })
    } finally {
      vi.unstubAllGlobals()
    }
  })

  it('waits for a controller press when the window shows no pad yet, then counts them', async () => {
    vi.useFakeTimers()
    play.mockClear()
    let pads: Array<{ id: string; connected: boolean } | null> = [null, null]
    vi.stubGlobal('navigator', { getGamepads: () => pads })
    try {
      startPeerParty(game, 'split')
      startPeerParty(game, 'split')
      await vi.advanceTimersByTimeAsync(1000)
      expect(play).not.toHaveBeenCalled()
      // One press shows every pad (Chromium hides them all until then).
      pads = [
        { id: 'Xbox 360 Controller (XInput STANDARD GAMEPAD)', connected: true },
        { id: 'Xbox 360 Controller (XInput STANDARD GAMEPAD)', connected: true },
        { id: 'Xbox 360 Controller (XInput STANDARD GAMEPAD)', connected: true },
        { id: 'Xbox 360 Controller (XInput STANDARD GAMEPAD)', connected: true }
      ]
      await vi.advanceTimersByTimeAsync(1000)
      expect(play).toHaveBeenCalledTimes(1)
      expect(play).toHaveBeenLastCalledWith('steam:620', { mode: 'split', pads: 4 })
    } finally {
      vi.unstubAllGlobals()
      vi.useRealTimers()
    }
  })

  it('starts with no controller after the wait when none is pressed', async () => {
    vi.useFakeTimers()
    play.mockClear()
    vi.stubGlobal('navigator', { getGamepads: () => [] })
    try {
      startPeerParty(game, 'split')
      await vi.advanceTimersByTimeAsync(5000)
      expect(play).not.toHaveBeenCalled()
      await vi.advanceTimersByTimeAsync(2000)
      expect(play).toHaveBeenLastCalledWith('steam:620', { mode: 'split', pads: 0 })
    } finally {
      vi.unstubAllGlobals()
      vi.useRealTimers()
    }
  })

  it('reads a session from before split-screen as LAN play', () => {
    expect(sessionMode(null)).toBe('lan')
    expect(sessionMode({})).toBe('lan')
    expect(sessionMode({ mode: 'split' })).toBe('split')
  })
})
