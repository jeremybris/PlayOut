// Node's `child_process` for the Android build. Nothing can be spawned from a WebView: every call fails the way a
// missing program fails on Windows (ENOENT), which the reused code already handles (no Steam, no registry...).
type Listener = (...args: unknown[]) => void

function notFound(file: string): Error & { code: string } {
  const err = new Error(`spawn ${file} ENOENT`) as Error & { code: string }
  err.code = 'ENOENT'
  return err
}

class DeadProcess {
  pid = undefined
  stdout = { on: (): void => {}, setEncoding: (): void => {} }
  stderr = { on: (): void => {}, setEncoding: (): void => {} }
  stdin = { write: (): void => {}, end: (): void => {}, on: (): void => {} }
  private readonly handlers = new Map<string, Listener[]>()
  constructor(file: string) {
    setTimeout(() => {
      for (const h of this.handlers.get('error') ?? []) h(notFound(file))
      for (const h of this.handlers.get('close') ?? []) h(-2, null)
      for (const h of this.handlers.get('exit') ?? []) h(-2, null)
    }, 0)
  }
  on(event: string, handler: Listener): this {
    this.handlers.set(event, [...(this.handlers.get(event) ?? []), handler])
    return this
  }
  once(event: string, handler: Listener): this {
    return this.on(event, handler)
  }
  kill(): boolean {
    return false
  }
  unref(): void {}
  ref(): void {}
}

export function spawn(file: string): DeadProcess {
  return new DeadProcess(file)
}

export function execFile(file: string, ...rest: unknown[]): DeadProcess {
  const cb = rest.find((a) => typeof a === 'function') as Listener | undefined
  if (cb) setTimeout(() => cb(notFound(file), '', ''), 0)
  return new DeadProcess(file)
}

export const exec = execFile
export const fork = spawn

export function execFileSync(file: string): never {
  throw notFound(file)
}
export const execSync = execFileSync
export const spawnSync = (
  file: string
): { status: number; error: Error; stdout: string; stderr: string } => ({
  status: -2,
  error: notFound(file),
  stdout: '',
  stderr: ''
})

export default { spawn, execFile, exec, fork, execFileSync, execSync, spawnSync }
