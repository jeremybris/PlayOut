// Imported after install.ts (boot.ts): the renderer's modules it pulls in look for window.playout when they load.
import { setGamepadSource } from '@renderer/input/gamepad'
import { native } from './backend/native'

// Controllers: the shell reads them (PadReader.java) and sends their state; the renderer's gamepad loop reads it
// from here instead of navigator.getGamepads(), which a WebView feeds unreliably.
interface NativePad {
  id: string
  name: string
  /** W3C standard-mapping button bits. */
  buttons: number
  axes: number[]
  triggers: [number, number]
}

const padIndex = new Map<string, number>()
let padList: Array<Gamepad | null> = []
native.on('pads', (payload) => {
  const next: Array<Gamepad | null> = []
  const timestamp = performance.now()
  for (const pad of (payload as { pads: NativePad[] }).pads ?? []) {
    let index = padIndex.get(pad.id)
    if (index === undefined) {
      index = padIndex.size
      padIndex.set(pad.id, index)
    }
    while (next.length < index) next.push(null)
    const buttons = Array.from({ length: 17 }, (_, i) => {
      const held = (pad.buttons & (1 << i)) !== 0
      const trigger = i === 6 ? pad.triggers[0] : i === 7 ? pad.triggers[1] : undefined
      const value = Math.max(trigger ?? 0, held ? 1 : 0)
      const pressed = held || value > 0.5
      return { pressed, touched: pressed || value > 0, value } as GamepadButton
    })
    next[index] = {
      index,
      id: pad.name,
      mapping: 'standard',
      connected: true,
      timestamp,
      axes: [...pad.axes],
      buttons,
      vibrationActuator: null
    } as unknown as Gamepad
  }
  padList = next
})
if (native.real) setGamepadSource({ getGamepads: () => padList, epoch: () => 0 })
