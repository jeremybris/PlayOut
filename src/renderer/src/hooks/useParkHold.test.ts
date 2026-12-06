import { describe, expect, it, vi } from 'vitest'

const { api } = vi.hoisted(() => ({
  api: { on: () => () => {}, setParkHold: vi.fn(() => Promise.resolve()) }
}))
vi.mock('../api/client', () => ({ api, isMock: true }))

const { parkHoldCount, setParkHoldFor } = await import('./useParkHold')

describe('park holds', () => {
  it('tells main when the first hold starts and the last one ends, once each', async () => {
    const settle = (): Promise<void> => new Promise((r) => setTimeout(r, 0))
    setParkHoldFor('conversion', true)
    setParkHoldFor('conversion', true)
    setParkHoldFor('other', true)
    await settle()
    expect(api.setParkHold.mock.calls).toEqual([[true]])
    expect(parkHoldCount()).toBe(2)
    setParkHoldFor('conversion', false)
    await settle()
    expect(api.setParkHold.mock.calls).toEqual([[true]])
    setParkHoldFor('other', false)
    await settle()
    expect(api.setParkHold.mock.calls).toEqual([[true], [false]])
    expect(parkHoldCount()).toBe(0)
  })
})
