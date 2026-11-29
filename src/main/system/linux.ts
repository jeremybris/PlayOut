// The system bar and quick panel on Linux (the Windows side is status.ts, through PowerShell). Everything is read
// from sysfs/procfs where the kernel has it and from the desktop's own command line tools otherwise; each tool is
// optional, so a field whose tool is missing stays null/unavailable instead of failing the whole status.
//   battery     /sys/class/power_supply/BAT*
//   network     nmcli (NetworkManager), else /sys/class/net + /proc/net/wireless
//   Bluetooth   /sys/class/rfkill (type bluetooth)
//   volume      wpctl (PipeWire), else pactl (PulseAudio), else amixer (ALSA)
//   brightness  /sys/class/backlight, set through logind (no root needed), else brightnessctl
//   power mode  powerprofilesctl (power-profiles-daemon)
//   power       systemctl suspend / hibernate / reboot / poweroff
import { execFile } from 'child_process'
import { promises as fs } from 'fs'
import { freemem, totalmem } from 'os'
import { posix } from 'path'
import type { PerfSample, PowerAction, PowerMode, SystemStatus } from '../../shared/types'
import { cpuPercentBetween, sampleCpuTimes, type CpuTimes } from './perf'
import type { SystemDeps, SystemService } from './types'
import { clampPercent } from './volume'

/** Always POSIX paths (sysfs, procfs), also when the unit tests run on Windows. */
const join = posix.join

export interface CommandResult {
  ok: boolean
  stdout: string
}

/** Run a tool and resolve (never reject) with its output; `ok` is false when it is missing or failed. */
export type RunCommand = (
  file: string,
  args: string[],
  timeoutMs?: number
) => Promise<CommandResult>

export interface LinuxSystemIo {
  run: RunCommand
  readText(path: string): Promise<string | null>
  readDir(path: string): Promise<string[]>
}

const defaultRun: RunCommand = (file, args, timeoutMs = 4_000) =>
  new Promise((resolve) => {
    execFile(file, args, { timeout: timeoutMs, encoding: 'utf8' }, (error, stdout) => {
      resolve({ ok: !error, stdout: String(stdout ?? '') })
    })
  })

const defaultIo: LinuxSystemIo = {
  run: defaultRun,
  async readText(path) {
    try {
      return (await fs.readFile(path, 'utf8')).trim()
    } catch {
      return null
    }
  },
  async readDir(path) {
    try {
      return await fs.readdir(path)
    } catch {
      return []
    }
  }
}

// ---------------------------------------------------------------------------
// Battery
// ---------------------------------------------------------------------------

export async function readLinuxBattery(io: LinuxSystemIo): Promise<SystemStatus['battery']> {
  const base = '/sys/class/power_supply'
  for (const name of await io.readDir(base)) {
    if ((await io.readText(join(base, name, 'type'))) !== 'Battery') continue
    // A wireless mouse or controller also reports a battery: only the system's own counts.
    const scope = await io.readText(join(base, name, 'scope'))
    if (scope && scope.toLowerCase() === 'device') continue
    const capacity = Number(await io.readText(join(base, name, 'capacity')))
    if (!Number.isFinite(capacity)) continue
    const status = (await io.readText(join(base, name, 'status')))?.toLowerCase() ?? ''
    return {
      present: true,
      percent: clampPercent(capacity),
      charging: status === 'charging' || status === 'full' || status === 'not charging'
    }
  }
  return null
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

const OFFLINE: SystemStatus['network'] = { connected: false, kind: 'none' }

/** nmcli's terse output escapes ':' and '\' inside a field with a backslash. */
export function splitNmcli(line: string): string[] {
  const fields: string[] = []
  let current = ''
  for (let i = 0; i < line.length; i++) {
    const ch = line[i]
    if (ch === '\\' && i + 1 < line.length) current += line[++i]
    else if (ch === ':') {
      fields.push(current)
      current = ''
    } else current += ch
  }
  fields.push(current)
  return fields
}

/** `nmcli -t -f TYPE,STATE device` plus `nmcli -t -f IN-USE,SSID,SIGNAL device wifi`. */
export function parseNmcli(devices: string, wifi: string): SystemStatus['network'] {
  const connected = devices
    .split(/\r?\n/)
    .map(splitNmcli)
    .filter((f) => f.length >= 2 && f[1] === 'connected')
    .map((f) => f[0])
  if (connected.includes('ethernet')) return { connected: true, kind: 'ethernet' }
  if (connected.includes('wifi')) {
    const inUse = wifi
      .split(/\r?\n/)
      .map(splitNmcli)
      .find((f) => f[0] === '*')
    const signal = inUse ? Number(inUse[2]) : NaN
    return {
      connected: true,
      kind: 'wifi',
      ...(inUse?.[1] ? { ssid: inUse[1] } : {}),
      ...(Number.isFinite(signal) ? { signal: clampPercent(signal) } : {})
    }
  }
  // A VPN, a bridge or a phone tether still means "online".
  if (connected.some((t) => t !== 'loopback')) return { connected: true, kind: 'ethernet' }
  return OFFLINE
}

/** /proc/net/wireless: the link quality (out of 70) of each wireless interface. */
export function parseProcWireless(text: string): Map<string, number> {
  const out = new Map<string, number>()
  for (const line of text.split(/\r?\n/)) {
    const m = /^\s*([^\s:]+):\s+\S+\s+(\d+(?:\.\d*)?)/.exec(line)
    if (m) out.set(m[1], clampPercent((Number(m[2]) / 70) * 100))
  }
  return out
}

async function readNetworkFromSysfs(io: LinuxSystemIo): Promise<SystemStatus['network']> {
  const base = '/sys/class/net'
  let wired = false
  let wifi: string | null = null
  for (const name of await io.readDir(base)) {
    if (name === 'lo') continue
    if ((await io.readText(join(base, name, 'operstate'))) !== 'up') continue
    // Virtual interfaces (docker0, veth…) have no backing device.
    if (!(await io.readDir(join(base, name, 'device'))).length) continue
    if ((await io.readDir(join(base, name, 'wireless'))).length || name.startsWith('wl'))
      wifi = name
    else wired = true
  }
  if (wired) return { connected: true, kind: 'ethernet' }
  if (wifi) {
    const quality = parseProcWireless((await io.readText('/proc/net/wireless')) ?? '').get(wifi)
    return { connected: true, kind: 'wifi', ...(quality !== undefined ? { signal: quality } : {}) }
  }
  return OFFLINE
}

export async function readLinuxNetwork(io: LinuxSystemIo): Promise<SystemStatus['network']> {
  const devices = await io.run('nmcli', ['-t', '-f', 'TYPE,STATE', 'device'])
  if (!devices.ok) return readNetworkFromSysfs(io)
  const wifi = /(^|\n)wifi:connected/.test(devices.stdout)
    ? await io.run('nmcli', [
        '-t',
        '-f',
        'IN-USE,SSID,SIGNAL',
        'device',
        'wifi',
        'list',
        '--rescan',
        'no'
      ])
    : { ok: false, stdout: '' }
  return parseNmcli(devices.stdout, wifi.stdout)
}

// ---------------------------------------------------------------------------
// Bluetooth
// ---------------------------------------------------------------------------

export async function readLinuxBluetooth(io: LinuxSystemIo): Promise<SystemStatus['bluetooth']> {
  const base = '/sys/class/rfkill'
  let available = false
  let on = false
  for (const name of await io.readDir(base)) {
    if ((await io.readText(join(base, name, 'type'))) !== 'bluetooth') continue
    available = true
    const soft = await io.readText(join(base, name, 'soft'))
    const hard = await io.readText(join(base, name, 'hard'))
    if (soft === '0' && hard !== '1') on = true
  }
  return { available, on }
}

// ---------------------------------------------------------------------------
// Volume
// ---------------------------------------------------------------------------

type Volume = NonNullable<SystemStatus['volume']>

/** `wpctl get-volume @DEFAULT_AUDIO_SINK@` -> "Volume: 0.45 [MUTED]". */
export function parseWpctlVolume(text: string): Volume | null {
  const m = /Volume:\s*([0-9.]+)/.exec(text)
  if (!m) return null
  return { level: clampPercent(Number(m[1]) * 100), muted: /\[MUTED\]/i.test(text) }
}

/** `pactl get-sink-volume` -> "Volume: front-left: 29491 /  45% / ..."; `get-sink-mute` -> "Mute: yes". */
export function parsePactlVolume(volume: string, mute: string): Volume | null {
  const m = /(\d+)%/.exec(volume)
  if (!m) return null
  return { level: clampPercent(Number(m[1])), muted: /Mute:\s*yes/i.test(mute) }
}

/** `amixer get Master` -> "Front Left: Playback 40 [61%] [on]". */
export function parseAmixerVolume(text: string): Volume | null {
  const m = /\[(\d+)%\](?:.*\[(on|off)\])?/.exec(text)
  if (!m) return null
  return { level: clampPercent(Number(m[1])), muted: m[2] === 'off' }
}

type AudioBackend = 'wpctl' | 'pactl' | 'amixer' | 'none'

function createVolume(io: LinuxSystemIo): {
  read(): Promise<Volume | null>
  set(level: number): Promise<void>
  mute(muted: boolean): Promise<void>
} {
  let backend: AudioBackend | null = null

  async function read(): Promise<Volume | null> {
    if (backend === null || backend === 'wpctl') {
      const r = await io.run('wpctl', ['get-volume', '@DEFAULT_AUDIO_SINK@'])
      const v = r.ok ? parseWpctlVolume(r.stdout) : null
      if (v) {
        backend = 'wpctl'
        return v
      }
    }
    if (backend === null || backend === 'pactl') {
      const r = await io.run('pactl', ['get-sink-volume', '@DEFAULT_SINK@'])
      if (r.ok) {
        const m = await io.run('pactl', ['get-sink-mute', '@DEFAULT_SINK@'])
        const v = parsePactlVolume(r.stdout, m.stdout)
        if (v) {
          backend = 'pactl'
          return v
        }
      }
    }
    if (backend === null || backend === 'amixer') {
      const r = await io.run('amixer', ['get', 'Master'])
      const v = r.ok ? parseAmixerVolume(r.stdout) : null
      if (v) {
        backend = 'amixer'
        return v
      }
    }
    if (backend === null) backend = 'none'
    return null
  }

  async function ensureBackend(): Promise<AudioBackend> {
    if (backend === null) await read()
    return backend ?? 'none'
  }

  return {
    read,
    async set(level) {
      const percent = clampPercent(level)
      switch (await ensureBackend()) {
        case 'wpctl':
          await io.run('wpctl', ['set-volume', '@DEFAULT_AUDIO_SINK@', (percent / 100).toFixed(2)])
          break
        case 'pactl':
          await io.run('pactl', ['set-sink-volume', '@DEFAULT_SINK@', `${percent}%`])
          break
        case 'amixer':
          await io.run('amixer', ['set', 'Master', `${percent}%`])
          break
        default:
          throw new Error('No audio mixer found (wpctl, pactl or amixer)')
      }
    },
    async mute(muted) {
      switch (await ensureBackend()) {
        case 'wpctl':
          await io.run('wpctl', ['set-mute', '@DEFAULT_AUDIO_SINK@', muted ? '1' : '0'])
          break
        case 'pactl':
          await io.run('pactl', ['set-sink-mute', '@DEFAULT_SINK@', muted ? '1' : '0'])
          break
        case 'amixer':
          await io.run('amixer', ['set', 'Master', muted ? 'mute' : 'unmute'])
          break
        default:
          throw new Error('No audio mixer found (wpctl, pactl or amixer)')
      }
    }
  }
}

// ---------------------------------------------------------------------------
// Brightness
// ---------------------------------------------------------------------------

interface Backlight {
  name: string
  current: number
  max: number
}

async function readBacklight(io: LinuxSystemIo): Promise<Backlight | null> {
  const base = '/sys/class/backlight'
  for (const name of await io.readDir(base)) {
    const max = Number(await io.readText(join(base, name, 'max_brightness')))
    const current = Number(await io.readText(join(base, name, 'brightness')))
    if (Number.isFinite(max) && max > 0 && Number.isFinite(current)) return { name, current, max }
  }
  return null
}

export async function readLinuxBrightness(io: LinuxSystemIo): Promise<number | null> {
  const b = await readBacklight(io)
  return b ? clampPercent((b.current / b.max) * 100) : null
}

export async function setLinuxBrightness(io: LinuxSystemIo, percent: number): Promise<void> {
  const b = await readBacklight(io)
  if (!b) throw new Error('This display has no brightness control')
  // Never fully black: 1 % of the range at least.
  const value = Math.max(Math.ceil(b.max / 100), Math.round((clampPercent(percent) / 100) * b.max))
  // logind lets the active session set its own backlight without root.
  const logind = await io.run('busctl', [
    'call',
    'org.freedesktop.login1',
    '/org/freedesktop/login1/session/auto',
    'org.freedesktop.login1.Session',
    'SetBrightness',
    'ssu',
    'backlight',
    b.name,
    String(value)
  ])
  if (logind.ok) return
  const ctl = await io.run('brightnessctl', ['-d', b.name, 'set', String(value)])
  if (!ctl.ok)
    throw new Error('Brightness could not be changed (logind and brightnessctl both refused)')
}

// ---------------------------------------------------------------------------
// Power mode and power actions
// ---------------------------------------------------------------------------

const PROFILE_OF: Record<PowerMode, string> = {
  efficiency: 'power-saver',
  balanced: 'balanced',
  performance: 'performance'
}

export function parsePowerProfile(text: string): PowerMode | null {
  const value = text.trim()
  if (value === 'power-saver') return 'efficiency'
  if (value === 'balanced') return 'balanced'
  if (value === 'performance') return 'performance'
  return null
}

export async function readLinuxPowerMode(io: LinuxSystemIo): Promise<PowerMode | null> {
  const r = await io.run('powerprofilesctl', ['get'])
  return r.ok ? parsePowerProfile(r.stdout) : null
}

const SYSTEMCTL_VERB: Record<Exclude<PowerAction, 'exit' | 'minimize'>, string> = {
  sleep: 'suspend',
  hibernate: 'hibernate',
  restart: 'reboot',
  shutdown: 'poweroff'
}

// ---------------------------------------------------------------------------
// GPU load (AMD and Intel expose it in sysfs; NVIDIA through nvidia-smi)
// ---------------------------------------------------------------------------

async function readGpuPercent(io: LinuxSystemIo): Promise<number | null> {
  for (const card of await io.readDir('/sys/class/drm')) {
    if (!/^card\d+$/.test(card)) continue
    const busy = Number(await io.readText(`/sys/class/drm/${card}/device/gpu_busy_percent`))
    if (Number.isFinite(busy)) return clampPercent(busy)
  }
  return null
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

export interface LinuxSystemOptions extends SystemDeps {
  io?: Partial<LinuxSystemIo>
  cacheMs?: number
  slowIntervalMs?: number
}

const INITIAL: SystemStatus = {
  battery: null,
  network: OFFLINE,
  bluetooth: { available: false, on: false },
  volume: null,
  brightness: null,
  powerMode: null,
  updatedAt: new Date(0).toISOString()
}

export function createLinuxSystemService(options: LinuxSystemOptions): SystemService {
  const { log } = options
  const io: LinuxSystemIo = { ...defaultIo, ...options.io }
  const cacheMs = options.cacheMs ?? 5_000
  const slowIntervalMs = options.slowIntervalMs ?? 60_000
  const volume = createVolume(io)

  let current = INITIAL
  let lastFullAt = 0
  let lastSlowAt = 0
  let inFlight: Promise<SystemStatus> | null = null
  let timer: NodeJS.Timeout | null = null
  let listener: ((status: SystemStatus) => void) | null = null
  let lastCpu: CpuTimes = sampleCpuTimes()

  async function probe<K extends keyof SystemStatus>(
    name: K,
    run: () => Promise<SystemStatus[K]>
  ): Promise<SystemStatus[K]> {
    try {
      return await run()
    } catch (err) {
      log.warn(`${name} probe failed: ${(err as Error).message}`)
      return current[name]
    }
  }

  function publish(patch: Partial<SystemStatus>): SystemStatus {
    current = { ...current, ...patch, updatedAt: new Date().toISOString() }
    if (listener) {
      try {
        listener(current)
      } catch (err) {
        log.error(`system status listener failed: ${(err as Error).message}`)
      }
    }
    return current
  }

  function refresh(includeSlow: boolean): Promise<SystemStatus> {
    if (inFlight) return inFlight
    inFlight = (async () => {
      const [battery, network, vol] = await Promise.all([
        probe('battery', () => readLinuxBattery(io)),
        probe('network', () => readLinuxNetwork(io)),
        probe('volume', () => volume.read())
      ])
      const patch: Partial<SystemStatus> = { battery, network, volume: vol }
      if (includeSlow) {
        const [bluetooth, brightness, powerMode] = await Promise.all([
          probe('bluetooth', () => readLinuxBluetooth(io)),
          probe('brightness', () => readLinuxBrightness(io)),
          probe('powerMode', () => readLinuxPowerMode(io))
        ])
        Object.assign(patch, { bluetooth, brightness, powerMode })
        lastSlowAt = Date.now()
        lastFullAt = Date.now()
      }
      return publish(patch)
    })().finally(() => {
      inFlight = null
    })
    return inFlight
  }

  return {
    async status() {
      if (Date.now() - lastFullAt < cacheMs) return current
      try {
        return await refresh(true)
      } catch (err) {
        log.error(`system status failed: ${(err as Error).message}`)
        return current
      }
    },

    start(onStatus, intervalMs = 15_000) {
      if (timer) clearInterval(timer)
      listener = onStatus
      const tick = (): void => {
        refresh(Date.now() - lastSlowAt >= slowIntervalMs).catch((err) =>
          log.error(`system status poll failed: ${(err as Error).message}`)
        )
      }
      tick()
      timer = setInterval(tick, Math.max(1_000, intervalMs))
    },

    stop() {
      if (timer) clearInterval(timer)
      timer = null
      listener = null
    },

    async setVolume(level) {
      await volume.set(level)
      publish({ volume: await probe('volume', () => volume.read()) })
    },

    async setMuted(muted) {
      await volume.mute(muted)
      publish({ volume: await probe('volume', () => volume.read()) })
    },

    async setBrightness(percent) {
      await setLinuxBrightness(io, percent)
      publish({ brightness: await probe('brightness', () => readLinuxBrightness(io)) })
    },

    async setPowerMode(mode) {
      const r = await io.run('powerprofilesctl', ['set', PROFILE_OF[mode]])
      if (!r.ok) throw new Error('Power profiles are not available (power-profiles-daemon)')
      publish({ powerMode: await probe('powerMode', () => readLinuxPowerMode(io)) })
    },

    async powerAction(action) {
      log.info(`power action: ${action}`)
      const r = await io.run('systemctl', [SYSTEMCTL_VERB[action]], 15_000)
      if (!r.ok) throw new Error(`systemctl ${SYSTEMCTL_VERB[action]} failed`)
    },

    async openWindowsSettings() {
      // The Linux build shows no settings shortcuts (HostCaps.osSettings): desktops differ too much.
    },

    async perf(): Promise<PerfSample> {
      const now = sampleCpuTimes()
      const cpuPercent = cpuPercentBetween(lastCpu, now)
      lastCpu = now
      // MemAvailable, not MemFree: the page cache is given back on demand and is not "used" memory.
      const meminfo = (await io.readText('/proc/meminfo')) ?? ''
      const available = /MemAvailable:\s+(\d+)\s+kB/.exec(meminfo)
      const totalMb = Math.round(totalmem() / 1048576)
      const freeMb = available
        ? Math.round(Number(available[1]) / 1024)
        : Math.round(freemem() / 1048576)
      return {
        cpuPercent,
        memoryUsedMb: Math.max(0, totalMb - freeMb),
        memoryTotalMb: totalMb,
        gpuPercent: await readGpuPercent(io),
        updatedAt: new Date().toISOString()
      }
    }
  }
}
