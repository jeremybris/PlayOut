import { describe, expect, it } from 'vitest'
import { connectedPadIds, countControllers, waitForPads } from './padCount'

const XINPUT = 'Xbox 360 Controller (XInput STANDARD GAMEPAD)'
const DUALSENSE = 'DualSense Wireless Controller (STANDARD GAMEPAD Vendor: 054c Product: 0ce6)'
const SWITCH_PRO = 'Pro Controller (STANDARD GAMEPAD Vendor: 057e Product: 2009)'
const STEAM_VIRTUAL_LINUX = 'Steam Virtual Gamepad (STANDARD GAMEPAD Vendor: 28de Product: 11ff)'
const STEAM_DECK = 'Steam Deck (STANDARD GAMEPAD Vendor: 28de Product: 1205)'
const XBOX_LINUX = 'Microsoft X-Box 360 pad (STANDARD GAMEPAD Vendor: 045e Product: 028e)'

describe('countControllers', () => {
  it('counts each pad once', () => {
    expect(countControllers([])).toBe(0)
    expect(countControllers([XINPUT])).toBe(1)
    expect(countControllers([XINPUT, XINPUT, XINPUT])).toBe(3)
    expect(countControllers([DUALSENSE, SWITCH_PRO])).toBe(2)
  })

  it("counts a pad and Steam Input's virtual pad for it once", () => {
    // Windows: the DualSense read directly, and Steam's virtual Xbox pad for it.
    expect(countControllers([DUALSENSE, XINPUT])).toBe(1)
    // A real Xbox pad, plus a DualSense mirrored by Steam: two controllers.
    expect(countControllers([XINPUT, DUALSENSE, XINPUT])).toBe(2)
    // Linux: two pads, each mirrored by a Steam virtual gamepad.
    expect(
      countControllers([XBOX_LINUX, DUALSENSE, STEAM_VIRTUAL_LINUX, STEAM_VIRTUAL_LINUX])
    ).toBe(2)
    // Steam hides the real pads: its virtual pads are the controllers.
    expect(countControllers([STEAM_VIRTUAL_LINUX, STEAM_VIRTUAL_LINUX])).toBe(2)
  })

  it("counts a Steam Deck's own controls, which are not Steam's virtual pad", () => {
    expect(countControllers([STEAM_DECK, DUALSENSE])).toBe(2)
  })

  it('reads only the connected pads', () => {
    expect(
      connectedPadIds([{ id: XINPUT, connected: true }, null, { id: DUALSENSE, connected: false }])
    ).toEqual([XINPUT])
    expect(connectedPadIds([])).toEqual([])
  })
})

describe('waitForPads', () => {
  const sleep = async (): Promise<void> => {}

  it('waits for the press that shows the pads, then lets the rest show too', async () => {
    const reads = [[], [], ['a'], ['a', 'b', 'c']]
    let n = 0
    const read = (): string[] => reads[Math.min(n++, reads.length - 1)]!
    expect(await waitForPads({ read, sleep })).toEqual(['a', 'b', 'c'])
  })

  it('answers at once with pads already shown, and gives up with none', async () => {
    expect(await waitForPads({ read: () => ['x'], sleep })).toEqual(['x'])
    let reads = 0
    expect(
      await waitForPads({
        read: () => {
          reads++
          return []
        },
        sleep,
        timeoutMs: 500
      })
    ).toEqual([])
    expect(reads).toBe(6)
  })
})
