// Node's `util` for the Android build: the helpers PlayOut's main-process code uses.

export function isDeepStrictEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true
  if (typeof a !== 'object' || typeof b !== 'object' || a === null || b === null) return false
  if (Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return false
  if (a instanceof Date && b instanceof Date) return a.getTime() === b.getTime()
  if (Array.isArray(a)) {
    const other = b as unknown[]
    return a.length === other.length && a.every((v, i) => isDeepStrictEqual(v, other[i]))
  }
  if (a instanceof Map && b instanceof Map) {
    if (a.size !== b.size) return false
    for (const [k, v] of a) if (!b.has(k) || !isDeepStrictEqual(v, b.get(k))) return false
    return true
  }
  if (a instanceof Set && b instanceof Set) {
    if (a.size !== b.size) return false
    for (const v of a) if (!b.has(v)) return false
    return true
  }
  const ka = Object.keys(a)
  const kb = Object.keys(b)
  if (ka.length !== kb.length) return false
  return ka.every(
    (k) =>
      Object.prototype.hasOwnProperty.call(b, k) &&
      isDeepStrictEqual((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k])
  )
}

type NodeCallback<T> = (err: Error | null, value?: T) => void

export function promisify<T>(
  fn: (...args: [...unknown[], NodeCallback<T>]) => void
): (...args: unknown[]) => Promise<T> {
  return (...args) =>
    new Promise<T>((resolve, reject) =>
      fn(...args, (err: Error | null, value?: T) => (err ? reject(err) : resolve(value as T)))
    )
}

export function inspect(value: unknown): string {
  try {
    return typeof value === 'string' ? value : (JSON.stringify(value) ?? String(value))
  } catch {
    return String(value)
  }
}

export function format(...args: unknown[]): string {
  return args.map(inspect).join(' ')
}

export const types = {
  isDate: (v: unknown): v is Date => v instanceof Date,
  isRegExp: (v: unknown): v is RegExp => v instanceof RegExp,
  isPromise: (v: unknown): v is Promise<unknown> => v instanceof Promise
}

export const TextEncoder = globalThis.TextEncoder
export const TextDecoder = globalThis.TextDecoder

export default { isDeepStrictEqual, promisify, inspect, format, types, TextEncoder, TextDecoder }
