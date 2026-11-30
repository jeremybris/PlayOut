// main/logger.ts for the Android build: the same createLogger(scope) interface, written to the WebView console
// (which the shell forwards to logcat under the PlayOut tag) instead of electron-log's file.
export interface Logger {
  debug(...args: unknown[]): void
  info(...args: unknown[]): void
  warn(...args: unknown[]): void
  error(...args: unknown[]): void
}

export function initLogger(): void {}
export function mirrorLogTo(): void {}
export function logFilePath(): string | null {
  return null
}

const text = (args: unknown[]): string =>
  args
    .map((a) => (a instanceof Error ? `${a.message}` : typeof a === 'string' ? a : safeJson(a)))
    .join(' ')

function safeJson(value: unknown): string {
  try {
    return JSON.stringify(value) ?? String(value)
  } catch {
    return String(value)
  }
}

export function createLogger(scope: string): Logger {
  const tag = `[${scope}]`
  return {
    debug: () => {},
    info: (...args) => console.info(tag, text(args)),
    warn: (...args) => console.warn(tag, text(args)),
    error: (...args) => console.error(tag, text(args))
  }
}

export const log = createLogger('main')
