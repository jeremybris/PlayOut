import { EventEmitter } from 'events'
import { beforeEach, describe, expect, it, vi } from 'vitest'

/** A stand-in BrowserWindow: an EventEmitter with the calls createMainWindow makes. */
class FakeWindow extends EventEmitter {
  static last: FakeWindow | null = null
  show = vi.fn()
  webContents = Object.assign(new EventEmitter(), {
    setWindowOpenHandler: vi.fn(),
    loadURL: vi.fn(() => Promise.resolve())
  })
  loadFile = vi.fn(() => Promise.resolve())
  loadURL = vi.fn(() => Promise.resolve())
  isDestroyed = (): boolean => false
  constructor() {
    super()
    FakeWindow.last = this
  }
}

vi.mock('electron', () => ({
  BrowserWindow: FakeWindow,
  screen: { getPrimaryDisplay: () => ({ workAreaSize: { width: 1920, height: 1080 } }) },
  shell: { openExternal: vi.fn() }
}))
vi.mock('@electron-toolkit/utils', () => ({ is: { dev: false } }))
vi.mock('./logger', () => ({
  createLogger: () => ({ info: () => {}, warn: () => {}, error: () => {}, debug: () => {} })
}))
vi.mock('./native-host/native-ops', () => ({ hwndOf: () => '0' }))

describe('createMainWindow', () => {
  beforeEach(() => {
    FakeWindow.last = null
  })

  it('shows the window for the first load only, never for a later (resumed) page', async () => {
    const { createMainWindow } = await import('./window')
    createMainWindow({ startFullscreen: false, query: {} })
    const win = FakeWindow.last!
    win.emit('ready-to-show')
    expect(win.show).toHaveBeenCalledTimes(1)
    // A park reloads the page while the window is minimised or in the tray: it must stay where it is.
    win.emit('ready-to-show')
    expect(win.show).toHaveBeenCalledTimes(1)
  })
})
