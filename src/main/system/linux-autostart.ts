// "Start with the system" on Linux: an XDG autostart entry, ~/.config/autostart/playout.desktop, which every
// desktop environment runs at login. (Electron's setLoginItemSettings only exists on Windows and macOS.)
import { promises as fs } from 'fs'
import { homedir } from 'os'
import { dirname, join } from 'path'

export function autostartFile(
  home: string = homedir(),
  env: NodeJS.ProcessEnv = process.env
): string {
  return join(env.XDG_CONFIG_HOME || join(home, '.config'), 'autostart', 'playout.desktop')
}

/** The program a login should start: the AppImage file itself (not its temporary mount), else this executable. */
export function autostartProgram(env: NodeJS.ProcessEnv = process.env): string {
  return env.APPIMAGE || process.execPath
}

/** Quote one argument for a desktop entry's Exec key (Desktop Entry Specification, "The Exec key"). */
export function quoteExecArg(arg: string): string {
  if (/^[A-Za-z0-9_\-./:@%+=,]+$/.test(arg)) return arg
  return `"${arg.replace(/(["`$\\])/g, '\\$1')}"`
}

export function autostartEntry(program: string): string {
  return [
    '[Desktop Entry]',
    'Type=Application',
    'Name=PlayOut',
    'Comment=Game launcher',
    `Exec=${quoteExecArg(program)} --autostart`,
    'Terminal=false',
    'X-GNOME-Autostart-enabled=true',
    ''
  ].join('\n')
}

export async function isAutostartEnabled(file: string = autostartFile()): Promise<boolean> {
  try {
    const text = await fs.readFile(file, 'utf8')
    return !/^Hidden\s*=\s*true/im.test(text)
  } catch {
    return false
  }
}

export async function setAutostart(
  enabled: boolean,
  file: string = autostartFile(),
  program: string = autostartProgram()
): Promise<void> {
  if (!enabled) {
    await fs.rm(file, { force: true })
    return
  }
  await fs.mkdir(dirname(file), { recursive: true })
  await fs.writeFile(file, autostartEntry(program), 'utf8')
}
