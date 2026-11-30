// The process list on Linux, read from /proc (the Windows side asks CIM through PowerShell: process-monitor.ts).
// A game started through Wine or Proton runs as `wine64-preloader` (or the `wine` loader) whatever the game is, so
// for those processes the name and path come from the command line instead: Wine puts the Windows path of the
// program first (`Z:\home\me\Games\Foo\Foo.exe`), and drive Z: is the Linux root, so the path maps back to the
// game's real folder and "is a process running from the install folder" works for Proton games too.
import { promises as fs } from 'fs'
import type { ProcessMonitorIo, RawCimProcess } from './process-monitor'

const WINE_LOADER = /^(wine(64)?(-preloader)?|wine-preloader|wine64-preloader)$/

/** `Z:\home\me\Game\Game.exe` -> `/home/me/Game/Game.exe`; null for other drives (inside the prefix: no real path). */
export function winePathToLinux(windowsPath: string): string | null {
  const m = /^[zZ]:[\\/](.*)$/.exec(windowsPath)
  if (!m) return null
  return '/' + m[1].replace(/\\/g, '/')
}

/** The fields of /proc/<pid>/stat that are needed; the command name is in parentheses and may contain anything. */
export function parseProcStat(text: string): { ppid: number; startTicks: number } | null {
  const close = text.lastIndexOf(')')
  if (close < 0) return null
  const rest = text
    .slice(close + 1)
    .trim()
    .split(/\s+/)
  // After the name: state(0) ppid(1) ... starttime is field 22 of the line, index 19 here.
  const ppid = Number(rest[1])
  const startTicks = Number(rest[19])
  if (!Number.isInteger(ppid)) return null
  return { ppid, startTicks: Number.isFinite(startTicks) ? startTicks : 0 }
}

export interface LinuxProcSource {
  readDir(path: string): Promise<string[]>
  readText(path: string): Promise<string | null>
  readLink(path: string): Promise<string | null>
}

const defaultSource: LinuxProcSource = {
  readDir: (path) => fs.readdir(path).catch(() => []),
  readText: (path) => fs.readFile(path, 'utf8').catch(() => null),
  readLink: (path) => fs.readlink(path).catch(() => null)
}

/** Kernel clock ticks per second (USER_HZ); 100 on every Linux architecture Electron ships for. */
const TICKS_PER_SECOND = 100

async function bootTimeMs(source: LinuxProcSource): Promise<number | null> {
  const stat = await source.readText('/proc/stat')
  const m = stat ? /^btime\s+(\d+)/m.exec(stat) : null
  return m ? Number(m[1]) * 1000 : null
}

async function readProcess(
  source: LinuxProcSource,
  pid: number,
  bootMs: number | null
): Promise<RawCimProcess | null> {
  const stat = parseProcStat((await source.readText(`/proc/${pid}/stat`)) ?? '')
  if (!stat) return null
  const comm = ((await source.readText(`/proc/${pid}/comm`)) ?? '').trim()
  // Unreadable for other users' processes and gone for kernel threads: those keep a name and no path.
  let path = await source.readLink(`/proc/${pid}/exe`)
  if (path) path = path.replace(/ \(deleted\)$/, '')
  let name = path ? path.slice(path.lastIndexOf('/') + 1) : comm
  if (WINE_LOADER.test(name) || /\.exe$/i.test(comm)) {
    const cmdline = (await source.readText(`/proc/${pid}/cmdline`)) ?? ''
    const first = cmdline.split('\0')[0] ?? ''
    if (/\.exe$/i.test(first) || /^[a-zA-Z]:[\\/]/.test(first)) {
      const real = winePathToLinux(first)
      name = first.slice(Math.max(first.lastIndexOf('\\'), first.lastIndexOf('/')) + 1) || name
      // A program inside the prefix (C:\…) has no path of its own on Linux: only its name is known.
      path = real
    }
  }
  return {
    ProcessId: pid,
    ParentProcessId: stat.ppid,
    Name: name,
    ExecutablePath: path,
    // Windows' session 0 holds services, which never count as a game; Linux has no such split.
    SessionId: 1,
    Created:
      bootMs !== null && stat.startTicks > 0
        ? Math.round(bootMs + (stat.startTicks / TICKS_PER_SECOND) * 1000)
        : null
  }
}

/** Every process of /proc as the rows the process monitor parses (parseCimRows). */
export async function listLinuxProcesses(
  source: LinuxProcSource = defaultSource
): Promise<RawCimProcess[]> {
  const bootMs = await bootTimeMs(source)
  const pids = (await source.readDir('/proc')).filter((n) => /^\d+$/.test(n)).map(Number)
  const rows = await Promise.all(pids.map((pid) => readProcess(source, pid, bootMs)))
  return rows.filter((r): r is RawCimProcess => r !== null)
}

/** The process monitor's IO on Linux: /proc for both the full list and the names-only fallback. */
export function createLinuxProcessIo(source: LinuxProcSource = defaultSource): ProcessMonitorIo {
  return {
    queryProcesses: () => listLinuxProcesses(source),
    async runTasklist() {
      // The names-only fallback of Windows (tasklist's CSV): the same rows in that format.
      const rows = await listLinuxProcesses(source)
      return rows.map((r) => `"${r.Name ?? ''}","${r.ProcessId}","Console","1","0 K"`).join('\n')
    }
  }
}
