// Node's globals for PlayOut's main-process code inside the Android WebView. Imported first by boot.ts, before any
// module that was written for Node is evaluated.
import { Buffer } from 'buffer'
import { native, type NativeHttpResponse } from '../backend/native'
import { nativeInfo } from './electron'

const g = globalThis as unknown as Record<string, unknown>

// 'base64url' (Node 16+) is not in the buffer package: ids and cache keys are made with it.
const bufferToString = Buffer.prototype.toString
Buffer.prototype.toString = function (this: Buffer, encoding?: string, ...rest: number[]): string {
  if (encoding === 'base64url')
    return bufferToString
      .call(this, 'base64', ...rest)
      .replace(/\+/g, '-')
      .replace(/\//g, '_')
      .replace(/=+$/, '')
  return bufferToString.call(this, encoding as BufferEncoding, ...rest)
} as typeof Buffer.prototype.toString
const bufferFrom = Buffer.from.bind(Buffer) as (...args: unknown[]) => Buffer
Buffer.from = ((value: unknown, encoding?: unknown, length?: unknown): Buffer =>
  typeof value === 'string' && encoding === 'base64url'
    ? bufferFrom(value.replace(/-/g, '+').replace(/_/g, '/'), 'base64')
    : bufferFrom(value, encoding, length)) as typeof Buffer.from
const isEncoding = Buffer.isEncoding.bind(Buffer)
Buffer.isEncoding = ((e: string): boolean =>
  e === 'base64url' || isEncoding(e)) as typeof Buffer.isEncoding

g['Buffer'] = Buffer
g['global'] = globalThis
g['setImmediate'] = (fn: (...a: unknown[]) => void, ...args: unknown[]) =>
  setTimeout(fn, 0, ...args)
g['clearImmediate'] = (id: number) => clearTimeout(id)

const listeners: Record<string, unknown[]> = {}
g['process'] = {
  platform: 'android',
  arch: 'arm64',
  env: { NODE_ENV: 'production' },
  argv: [],
  execPath: '/system/bin/app_process',
  resourcesPath: '/__resources__',
  versions: { node: '22.0.0', electron: '0.0.0', chrome: '0' },
  version: 'v22.0.0',
  pid: 1,
  cwd: () => nativeInfo().filesDir,
  uptime: () => performance.now() / 1000,
  hrtime: Object.assign(
    () => {
      const t = performance.now()
      return [Math.floor(t / 1000), Math.floor((t % 1000) * 1e6)]
    },
    { bigint: () => BigInt(Math.floor(performance.now() * 1e6)) }
  ),
  memoryUsage: () => ({ rss: 0, heapUsed: 0, heapTotal: 0, external: 0 }),
  nextTick: (fn: (...a: unknown[]) => void, ...args: unknown[]) =>
    queueMicrotask(() => fn(...args)),
  on: (event: string, fn: unknown) => void (listeners[event] ??= []).push(fn),
  once: (event: string, fn: unknown) => void (listeners[event] ??= []).push(fn),
  off: () => {},
  removeListener: () => {},
  emitWarning: (w: unknown) => console.warn(w),
  exit: () => void native.call('sys.exit'),
  stdout: { write: () => true },
  stderr: { write: () => true }
}

// A timer's unref()/ref() (Node) on the browser's numeric timer ids: the reused code calls them freely.
for (const name of ['unref', 'ref', 'hasRef', 'refresh'] as const) {
  if (!(name in Number.prototype))
    Object.defineProperty(Number.prototype, name, {
      value(this: number) {
        return name === 'hasRef' ? true : this
      },
      enumerable: false,
      configurable: true
    })
}

// --- fetch ------------------------------------------------------------------------------------------------------
// The scrapers talk to services that send no CORS headers (they were written for Node). A request to another origin
// therefore goes through the shell's HTTP client; the page's own files keep the WebView's fetch.
const pageFetch = window.fetch.bind(window)
const FORBIDDEN_STATUS = new Set([101, 204, 205, 304])

function base64OfBytes(bytes: Uint8Array): string {
  return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString('base64')
}

async function nativeFetch(input: RequestInfo | URL, init: RequestInit = {}): Promise<Response> {
  const request = input instanceof Request ? input : null
  const url = request ? request.url : String(input)
  const headers: Record<string, string> = {}
  new Headers(init.headers ?? request?.headers).forEach((v, k) => (headers[k] = v))
  // A caller may ask for a longer time than the default minute (a large download): PlayOut's own header, not sent.
  const askedTimeout = Number.parseInt(headers['x-playout-timeout'] ?? '', 10)
  delete headers['x-playout-timeout']
  const timeoutMs =
    Number.isFinite(askedTimeout) && askedTimeout > 0 ? Math.min(askedTimeout, 600_000) : 60_000
  let body: string | undefined
  const rawBody = init.body ?? (request ? await request.arrayBuffer().catch(() => null) : null)
  if (rawBody != null) {
    if (typeof rawBody === 'string') body = Buffer.from(rawBody, 'utf8').toString('base64')
    else if (rawBody instanceof URLSearchParams) {
      body = Buffer.from(rawBody.toString(), 'utf8').toString('base64')
      headers['content-type'] ??= 'application/x-www-form-urlencoded;charset=UTF-8'
    } else if (rawBody instanceof ArrayBuffer) {
      if (rawBody.byteLength) body = base64OfBytes(new Uint8Array(rawBody))
    } else if (ArrayBuffer.isView(rawBody))
      body = base64OfBytes(new Uint8Array(rawBody.buffer, rawBody.byteOffset, rawBody.byteLength))
    else body = base64OfBytes(new Uint8Array(await new Response(rawBody as BodyInit).arrayBuffer()))
  }
  const signal = init.signal ?? request?.signal
  if (signal?.aborted) throw new DOMException('The operation was aborted.', 'AbortError')
  const call = native.call<NativeHttpResponse>('http.fetch', {
    url,
    method: (init.method ?? request?.method ?? 'GET').toUpperCase(),
    headers,
    body,
    redirect: init.redirect ?? 'follow',
    timeoutMs
  })
  const answer = await (
    signal
      ? Promise.race([
          call,
          new Promise<never>((_, reject) =>
            signal.addEventListener(
              'abort',
              () => reject(new DOMException('The operation was aborted.', 'AbortError')),
              { once: true }
            )
          )
        ])
      : call
  ).catch((err: unknown) => {
    if (err instanceof DOMException) throw err
    throw new TypeError(`fetch failed: ${(err as Error).message}`)
  })
  const bytes = Buffer.from(answer.body, 'base64')
  const response = new Response(FORBIDDEN_STATUS.has(answer.status) ? null : bytes, {
    status: answer.status >= 200 && answer.status <= 599 ? answer.status : 502,
    statusText: answer.statusText,
    headers: answer.headers
  })
  Object.defineProperty(response, 'url', { value: answer.url || url })
  return response
}

// Always a plain function: Node code keeps `fetch` in a variable and calls it without `window`, which the
// browser's own fetch refuses ("Illegal invocation").
window.fetch = (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
  if (!native.real) return pageFetch(input, init)
  const url = input instanceof Request ? input.url : String(input)
  let sameOrigin = true
  try {
    sameOrigin = new URL(url, window.location.href).origin === window.location.origin
  } catch {
    /* a relative address: the page's own */
  }
  return sameOrigin ? pageFetch(input, init) : nativeFetch(input, init)
}
