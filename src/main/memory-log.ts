// logs/memory.log: how much memory PlayOut's own processes use (main, GPU, the renderers, utility processes), every
// 5 minutes and when a game starts or ends. It saves nothing by itself; it is how a change that should lower PlayOut's
// RAM use is checked on a real PC, and how a regression shows up. Child processes PlayOut starts (PowerShell workers,
// emulators, games) are not Electron processes and are not in it.
import type { DiagLog } from './diag-log'

/** The part of Electron's `ProcessMetric` (app.getAppMetrics) logged here. Memory figures are in kilobytes. */
export interface ProcessMemoryMetric {
  pid: number
  /** Browser (the main process), Tab (a renderer), GPU, Utility, ... */
  type: string
  /** A utility process's name (Network Service, Audio Service ...). */
  name?: string
  memory: {
    /** KB. */
    workingSetSize: number
    /** KB; Windows only (undefined on Linux). */
    privateBytes?: number
  }
}

export interface MemoryLogDeps {
  log: DiagLog
  /** app.getAppMetrics(). */
  metrics: () => ProcessMemoryMetric[]
  /** process.memoryUsage() of the main process (bytes). */
  usage: () => Pick<NodeJS.MemoryUsage, 'rss' | 'heapUsed' | 'heapTotal' | 'external'>
  /** What each renderer pid shows ("main window", "overlay" ...), so the two app renderers can be told apart. */
  labels?: () => Map<number, string>
  intervalMs?: number
}

export interface MemoryLog {
  /** Write a line now (`reason`: "game started", ...). Never throws. */
  note(reason: string): void
  stop(): void
}

const DEFAULT_INTERVAL_MS = 5 * 60_000

const mbOfKb = (kb: number): string => (kb / 1024).toFixed(0)
const mbOfBytes = (bytes: number): string => (bytes / (1024 * 1024)).toFixed(0)

/**
 * One line: the total, the main process's JS heap, then every process largest first, e.g.
 * `memory (periodic): total 1180 MB working set, 950 MB private; main heap 120/160 MB, rss 280 MB, external 40 MB |
 * GPU 4412 502/610 MB | Tab 4410 "main window" 208/190 MB | ...` (working set / private).
 */
export function formatMemoryLine(
  reason: string,
  metrics: ProcessMemoryMetric[],
  usage: Pick<NodeJS.MemoryUsage, 'rss' | 'heapUsed' | 'heapTotal' | 'external'>,
  labels?: Map<number, string>
): string {
  const sorted = [...metrics].sort((a, b) => b.memory.workingSetSize - a.memory.workingSetSize)
  const totalWs = sorted.reduce((sum, m) => sum + m.memory.workingSetSize, 0)
  const hasPrivate = sorted.some((m) => typeof m.memory.privateBytes === 'number')
  const totalPrivate = sorted.reduce((sum, m) => sum + (m.memory.privateBytes ?? 0), 0)
  const total =
    `total ${mbOfKb(totalWs)} MB working set` +
    (hasPrivate ? `, ${mbOfKb(totalPrivate)} MB private` : '')
  const heap =
    `main heap ${mbOfBytes(usage.heapUsed)}/${mbOfBytes(usage.heapTotal)} MB, rss ${mbOfBytes(usage.rss)} MB, ` +
    `external ${mbOfBytes(usage.external)} MB`
  const processes = sorted.map((m) => {
    const what = labels?.get(m.pid) ?? m.name
    const mem =
      typeof m.memory.privateBytes === 'number'
        ? `${mbOfKb(m.memory.workingSetSize)}/${mbOfKb(m.memory.privateBytes)} MB`
        : `${mbOfKb(m.memory.workingSetSize)} MB`
    return `${m.type} ${m.pid}${what ? ` "${what}"` : ''} ${mem}`
  })
  return `memory (${reason}): ${total}; ${heap} | ${processes.join(' | ')}`
}

/** Log PlayOut's memory every `intervalMs` (5 minutes) and on `note()`. The timer does not keep the app alive. */
export function startMemoryLog(deps: MemoryLogDeps): MemoryLog {
  const note = (reason: string): void => {
    try {
      deps.log.line(formatMemoryLine(reason, deps.metrics(), deps.usage(), deps.labels?.()))
    } catch {
      /* a diagnostic must never break the app */
    }
  }
  const timer = setInterval(() => note('periodic'), deps.intervalMs ?? DEFAULT_INTERVAL_MS)
  timer.unref?.()
  return {
    note,
    stop: () => clearInterval(timer)
  }
}

/** A web contents as `rendererLabels` sees it: its renderer's pid, its URL and Electron's type ('window', 'webview' ...). */
export interface RendererInfo {
  pid: number
  url: string
  type: string
}

/**
 * Name each renderer pid by what it shows: PlayOut's own page is "main window", or "overlay" with the overlay query;
 * the parked main window's dark page is "parked main window"; anything else (the web viewer, a sign-in window) is "web page". Only these words are logged, never the URL.
 */
export function rendererLabels(
  contents: RendererInfo[],
  isApp: (url: string) => boolean
): Map<number, string> {
  const labels = new Map<number, string>()
  for (const c of contents) {
    if (!(c.pid > 0)) continue
    let what = 'web page'
    if (isApp(c.url)) {
      let overlay = false
      try {
        overlay = new URL(c.url).searchParams.get('overlay') === '1'
      } catch {
        /* not a URL: the main window */
      }
      what = overlay ? 'overlay' : 'main window'
    } else if (c.type === 'window' && c.url.startsWith('data:')) {
      // The main window's page unloaded to save memory (window-park.ts).
      what = 'parked main window'
    } else if (c.type !== 'window') {
      what = c.type
    }
    const before = labels.get(c.pid)
    labels.set(c.pid, before && before !== what ? `${before} + ${what}` : what)
  }
  return labels
}
