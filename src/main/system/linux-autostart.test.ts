import { mkdtemp, readFile, rm } from 'fs/promises'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import {
  autostartEntry,
  autostartFile,
  autostartProgram,
  isAutostartEnabled,
  quoteExecArg,
  setAutostart
} from './linux-autostart'

let dir: string

beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), 'playout-autostart-'))
})

afterEach(async () => {
  await rm(dir, { recursive: true, force: true })
})

describe('linux autostart', () => {
  it('lives in the XDG config folder', () => {
    expect(autostartFile('/home/me', {})).toBe(
      join('/home/me', '.config', 'autostart', 'playout.desktop')
    )
    expect(autostartFile('/home/me', { XDG_CONFIG_HOME: '/cfg' })).toBe(
      join('/cfg', 'autostart', 'playout.desktop')
    )
  })

  it('starts the AppImage file, not its temporary mount', () => {
    expect(autostartProgram({ APPIMAGE: '/home/me/Apps/PlayOut.AppImage' })).toBe(
      '/home/me/Apps/PlayOut.AppImage'
    )
    expect(autostartProgram({})).toBe(process.execPath)
  })

  it('quotes a path with spaces for the Exec key', () => {
    expect(quoteExecArg('/opt/PlayOut/playout')).toBe('/opt/PlayOut/playout')
    expect(quoteExecArg('/home/me/My Apps/Play$Out')).toBe('"/home/me/My Apps/Play\\$Out"')
    expect(autostartEntry('/home/me/My Apps/PlayOut.AppImage')).toContain(
      'Exec="/home/me/My Apps/PlayOut.AppImage" --autostart'
    )
  })

  it('writes the entry, reports it, and removes it', async () => {
    const file = join(dir, 'autostart', 'playout.desktop')
    expect(await isAutostartEnabled(file)).toBe(false)
    await setAutostart(true, file, '/opt/PlayOut/playout')
    expect(await isAutostartEnabled(file)).toBe(true)
    expect(await readFile(file, 'utf8')).toContain('Exec=/opt/PlayOut/playout --autostart')
    await setAutostart(false, file)
    expect(await isAutostartEnabled(file)).toBe(false)
  })
})
