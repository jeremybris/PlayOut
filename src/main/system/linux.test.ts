import { describe, expect, it } from 'vitest'
import {
  createLinuxSystemService,
  parseAmixerVolume,
  parseNmcli,
  parsePactlVolume,
  parsePowerProfile,
  parseProcWireless,
  parseWpctlVolume,
  readLinuxBattery,
  readLinuxBluetooth,
  readLinuxBrightness,
  setLinuxBrightness,
  splitNmcli,
  type CommandResult,
  type LinuxSystemIo
} from './linux'

const quiet = (): void => undefined
const log = { debug: quiet, info: quiet, warn: quiet, error: quiet } as never

/** A fake sysfs: files by path; a directory is every path below it. */
function fakeIo(
  files: Record<string, string>,
  run: (file: string, args: string[]) => CommandResult = () => ({ ok: false, stdout: '' })
): LinuxSystemIo & { calls: string[] } {
  const calls: string[] = []
  return {
    calls,
    async run(file, args) {
      calls.push([file, ...args].join(' '))
      return run(file, args)
    },
    async readText(path) {
      return path in files ? files[path].trim() : null
    },
    async readDir(path) {
      const prefix = path.endsWith('/') ? path : `${path}/`
      const names = new Set<string>()
      for (const file of Object.keys(files))
        if (file.startsWith(prefix)) names.add(file.slice(prefix.length).split('/')[0])
      return [...names]
    }
  }
}

describe('battery', () => {
  it('reads the system battery and skips a device battery', async () => {
    const io = fakeIo({
      '/sys/class/power_supply/AC/type': 'Mains',
      '/sys/class/power_supply/hidpp_battery_0/type': 'Battery',
      '/sys/class/power_supply/hidpp_battery_0/scope': 'Device',
      '/sys/class/power_supply/hidpp_battery_0/capacity': '12',
      '/sys/class/power_supply/BAT0/type': 'Battery',
      '/sys/class/power_supply/BAT0/capacity': '76',
      '/sys/class/power_supply/BAT0/status': 'Discharging'
    })
    expect(await readLinuxBattery(io)).toEqual({ present: true, percent: 76, charging: false })
  })

  it('is null on a desktop PC', async () => {
    expect(
      await readLinuxBattery(fakeIo({ '/sys/class/power_supply/AC/type': 'Mains' }))
    ).toBeNull()
  })
})

describe('network', () => {
  it('splits nmcli terse fields with escaped colons', () => {
    expect(splitNmcli('*:My\\:Net:71')).toEqual(['*', 'My:Net', '71'])
  })

  it('prefers a wired connection', () => {
    expect(
      parseNmcli('wifi:connected\nethernet:connected\nloopback:connected (externally)', '')
    ).toEqual({ connected: true, kind: 'ethernet' })
  })

  it('reports the Wi-Fi network in use', () => {
    expect(parseNmcli('wifi:connected\nethernet:unavailable', ' :Other:40\n*:Home:82')).toEqual({
      connected: true,
      kind: 'wifi',
      ssid: 'Home',
      signal: 82
    })
  })

  it('is offline when only loopback is up', () => {
    expect(parseNmcli('loopback:connected (externally)\nwifi:disconnected', '')).toEqual({
      connected: false,
      kind: 'none'
    })
  })

  it('reads the link quality of /proc/net/wireless', () => {
    const text =
      'Inter-| sta-|   Quality        |\n face | tus | link level noise |\n wlan0: 0000   56.  -54.  -256        0'
    expect(parseProcWireless(text).get('wlan0')).toBe(80)
  })
})

describe('bluetooth', () => {
  it('is on when the radio is not blocked', async () => {
    const io = fakeIo({
      '/sys/class/rfkill/rfkill0/type': 'wlan',
      '/sys/class/rfkill/rfkill1/type': 'bluetooth',
      '/sys/class/rfkill/rfkill1/soft': '0',
      '/sys/class/rfkill/rfkill1/hard': '0'
    })
    expect(await readLinuxBluetooth(io)).toEqual({ available: true, on: true })
  })

  it('is off when soft-blocked, unavailable without a radio', async () => {
    const blocked = fakeIo({
      '/sys/class/rfkill/rfkill1/type': 'bluetooth',
      '/sys/class/rfkill/rfkill1/soft': '1'
    })
    expect(await readLinuxBluetooth(blocked)).toEqual({ available: true, on: false })
    expect(await readLinuxBluetooth(fakeIo({}))).toEqual({ available: false, on: false })
  })
})

describe('volume parsers', () => {
  it('wpctl', () => {
    expect(parseWpctlVolume('Volume: 0.45')).toEqual({ level: 45, muted: false })
    expect(parseWpctlVolume('Volume: 1.00 [MUTED]')).toEqual({ level: 100, muted: true })
    expect(parseWpctlVolume('')).toBeNull()
  })

  it('pactl', () => {
    expect(parsePactlVolume('Volume: front-left: 29491 /  45% / -20.81 dB', 'Mute: yes')).toEqual({
      level: 45,
      muted: true
    })
  })

  it('amixer', () => {
    expect(parseAmixerVolume('  Front Left: Playback 40 [61%] [-9.00dB] [off]')).toEqual({
      level: 61,
      muted: true
    })
  })
})

describe('brightness', () => {
  const files = {
    '/sys/class/backlight/intel_backlight/max_brightness': '400',
    '/sys/class/backlight/intel_backlight/brightness': '100'
  }

  it('reads the backlight as a percentage', async () => {
    expect(await readLinuxBrightness(fakeIo(files))).toBe(25)
    expect(await readLinuxBrightness(fakeIo({}))).toBeNull()
  })

  it('sets it through logind, never fully black', async () => {
    const io = fakeIo(files, () => ({ ok: true, stdout: '' }))
    await setLinuxBrightness(io, 0)
    expect(io.calls).toHaveLength(1)
    expect(io.calls[0]).toMatch(
      /^busctl call org\.freedesktop\.login1 .* backlight intel_backlight 4$/
    )
  })

  it('falls back to brightnessctl, and says so when both refuse', async () => {
    const io = fakeIo(files, (file) => ({ ok: file === 'brightnessctl', stdout: '' }))
    await setLinuxBrightness(io, 50)
    expect(io.calls[1]).toBe('brightnessctl -d intel_backlight set 200')
    await expect(setLinuxBrightness(fakeIo(files), 50)).rejects.toThrow(/could not be changed/)
  })
})

describe('power', () => {
  it('maps power-profiles-daemon profiles', () => {
    expect(parsePowerProfile('power-saver\n')).toBe('efficiency')
    expect(parsePowerProfile('balanced')).toBe('balanced')
    expect(parsePowerProfile('performance')).toBe('performance')
    expect(parsePowerProfile('')).toBeNull()
  })

  it('runs systemctl for power actions and powerprofilesctl for the mode', async () => {
    const io = fakeIo({}, (file, args) => ({
      ok: file === 'systemctl' || file === 'powerprofilesctl',
      stdout: args[0] === 'get' ? 'performance' : ''
    }))
    const service = createLinuxSystemService({ log, io })
    await service.powerAction('sleep')
    await service.powerAction('restart')
    await service.setPowerMode('efficiency')
    expect(io.calls).toContain('systemctl suspend')
    expect(io.calls).toContain('systemctl reboot')
    expect(io.calls).toContain('powerprofilesctl set power-saver')
    expect((await service.status()).powerMode).toBe('performance')
  })

  it('keeps every field of a status when no tool exists', async () => {
    const status = await createLinuxSystemService({ log, io: fakeIo({}) }).status()
    expect(status).toMatchObject({
      battery: null,
      network: { connected: false, kind: 'none' },
      bluetooth: { available: false, on: false },
      volume: null,
      brightness: null,
      powerMode: null
    })
  })
})
