// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

/** Exit PlayOut and Minimize act at once; Sleep, Restart and Shut down ask first (they affect the whole PC). */

const powerAction = vi.fn(async () => undefined)

vi.mock('../../api/client', () => {
  const known: Record<string, unknown> = { on: () => () => undefined, powerAction }
  const api = new Proxy(known, {
    get: (target, name: string) => target[name] ?? (() => new Promise(() => undefined))
  })
  return { api, isMock: false }
})

const { initFocus } = await import('../../input/focus')
const { PowerMenu } = await import('./PowerMenu')
const { useUiStore } = await import('../../state/ui')

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let host: HTMLDivElement
let root: Root
const openModal = vi.fn()

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  initFocus()
})

beforeEach(() => {
  host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
  powerAction.mockClear()
  openModal.mockClear()
  useUiStore.setState({ openModal } as never)
})

afterEach(() => {
  act(() => root.unmount())
  host.remove()
})

function press(label: string): void {
  const item = [...host.querySelectorAll<HTMLElement>('[role="menuitem"]')].find(
    (el) => el.textContent?.trim() === label
  )
  expect(item, label).toBeDefined()
  act(() => item!.click())
}

describe('PowerMenu', () => {
  it('exits and minimizes without asking', () => {
    const onAction = vi.fn()
    act(() => root.render(<PowerMenu focusKey="power" onAction={onAction} />))
    press('Exit PlayOut')
    press('Minimize')
    expect(openModal).not.toHaveBeenCalled()
    expect(powerAction).toHaveBeenNthCalledWith(1, 'exit')
    expect(powerAction).toHaveBeenNthCalledWith(2, 'minimize')
    expect(onAction).toHaveBeenCalledTimes(2)
  })

  it('still asks before sleeping, restarting or shutting down', () => {
    act(() => root.render(<PowerMenu focusKey="power" />))
    press('Sleep')
    press('Restart')
    press('Shut down')
    expect(powerAction).not.toHaveBeenCalled()
    expect(openModal).toHaveBeenCalledTimes(3)
    expect(openModal.mock.calls.map(([m]) => m.title)).toEqual(['Sleep', 'Restart', 'Shut down'])
  })
})
