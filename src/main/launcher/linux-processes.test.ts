import { describe, expect, it } from 'vitest'
import {
  createLinuxProcessIo,
  listLinuxProcesses,
  parseProcStat,
  winePathToLinux,
  type LinuxProcSource
} from './linux-processes'
import { findUnderDir, parseCimRows, parseTasklistCsv } from './process-monitor'

function source(
  procs: Record<number, { stat: string; comm: string; exe?: string; cmdline?: string }>
): LinuxProcSource {
  return {
    async readDir(path) {
      return path === '/proc' ? [...Object.keys(procs), 'cpuinfo', 'self'] : []
    },
    async readText(path) {
      if (path === '/proc/stat') return 'cpu 1 2 3\nbtime 1700000000\n'
      const m = /^\/proc\/(\d+)\/(stat|comm|cmdline)$/.exec(path)
      if (!m) return null
      const p = procs[Number(m[1])]
      if (!p) return null
      return m[2] === 'stat' ? p.stat : m[2] === 'comm' ? p.comm : (p.cmdline ?? '')
    },
    async readLink(path) {
      const m = /^\/proc\/(\d+)\/exe$/.exec(path)
      return m ? (procs[Number(m[1])]?.exe ?? null) : null
    }
  }
}

/** A stat line: pid (comm) state ppid … with starttime as the 22nd field. */
const stat = (pid: number, comm: string, ppid: number, start: number): string =>
  `${pid} (${comm}) S ${ppid} ` + Array(17).fill('0').join(' ') + ` ${start} 0 0`

describe('parseProcStat', () => {
  it('reads the parent and start time past a name with spaces and parentheses', () => {
    expect(parseProcStat(stat(42, 'Web Content (x)', 7, 12345))).toEqual({
      ppid: 7,
      startTicks: 12345
    })
    expect(parseProcStat('garbage')).toBeNull()
  })
})

describe('winePathToLinux', () => {
  it('maps drive Z: to the root and nothing else', () => {
    expect(winePathToLinux('Z:\\home\\me\\Games\\Foo\\Foo.exe')).toBe('/home/me/Games/Foo/Foo.exe')
    expect(winePathToLinux('C:\\windows\\system32\\services.exe')).toBeNull()
  })
})

describe('listLinuxProcesses', () => {
  const procs = {
    100: {
      stat: stat(100, 'retroarch', 1, 500),
      comm: 'retroarch',
      exe: '/usr/bin/retroarch'
    },
    200: {
      stat: stat(200, 'Foo.exe', 150, 600),
      comm: 'Foo.exe',
      exe: '/home/me/.steam/steam/steamapps/common/Proton 9.0/files/bin/wine64-preloader',
      cmdline: 'Z:\\home\\me\\Games\\Foo\\bin\\Foo.exe\0-fullscreen\0'
    },
    300: { stat: stat(300, 'kworker/0:1', 2, 5), comm: 'kworker/0:1' }
  }

  it('names a Wine process after its program and maps its path back to Linux', async () => {
    const rows = parseCimRows(await listLinuxProcesses(source(procs)))
    const game = rows.find((r) => r.pid === 200)!
    expect(game.name).toBe('Foo.exe')
    expect(game.path).toBe('/home/me/Games/Foo/bin/Foo.exe')
    expect(game.parentPid).toBe(150)
    expect(game.createdAt).toBe(1700000000000 + 6000)
    // "Is a process running from the install folder" therefore works for Proton games.
    expect(findUnderDir(rows, '/home/me/Games/Foo').map((p) => p.pid)).toEqual([200])
  })

  it('keeps native processes as they are and kernel threads without a path', async () => {
    const rows = parseCimRows(await listLinuxProcesses(source(procs)))
    expect(rows.find((r) => r.pid === 100)).toMatchObject({
      name: 'retroarch',
      path: '/usr/bin/retroarch',
      sessionId: 1
    })
    expect(rows.find((r) => r.pid === 300)).toMatchObject({ name: 'kworker/0:1', path: null })
  })

  it('answers the names-only fallback in the format its parser reads', async () => {
    const text = await createLinuxProcessIo(source(procs)).runTasklist()
    expect(
      parseTasklistCsv(text)
        .map((p) => p.name)
        .sort()
    ).toEqual(['Foo.exe', 'kworker/0:1', 'retroarch'])
  })
})
