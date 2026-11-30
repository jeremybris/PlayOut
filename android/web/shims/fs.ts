// Node's `fs` for PlayOut's main-process code running inside the Android WebView: the part of the API that code uses,
// on top of the shell's file methods (android/web/backend/native.ts). Promise calls run on a native worker thread;
// *Sync calls block the page for the length of one file operation, as they block Node's loop on Windows.
import { Buffer } from 'buffer'
import { native, type NativeDirEntry, type NativeStat } from '../backend/native'

type Encoding = 'utf8' | 'utf-8' | 'base64' | 'hex' | 'latin1' | 'binary' | null | undefined
type ReadOptions = Encoding | { encoding?: Encoding; flag?: string }
type WriteOptions = Encoding | { encoding?: Encoding; flag?: string; mode?: number }
type PathLike = string | URL | { toString(): string }

/**
 * Read-only files that live in the bundle instead of on the device (resources/systems/*.json): the reused code reads
 * them by path from its resources folder, as it does from the installed app's on Windows.
 */
const virtualFiles = new Map<string, string>()
export function mountVirtualFile(path: string, text: string): void {
  virtualFiles.set(path, text)
}
const virtualStat = (path: string): NativeStat | null => {
  const text = virtualFiles.get(path)
  return text === undefined ? null : { type: 'file', size: text.length, mtimeMs: 0 }
}

const toPath = (p: PathLike): string => {
  if (typeof p === 'string') return p
  if (p instanceof URL) return decodeURIComponent(p.pathname)
  return String(p)
}
const encodingOf = (o: ReadOptions | WriteOptions): Encoding =>
  typeof o === 'object' && o ? o.encoding : o
const isUtf8 = (e: Encoding): boolean => e === 'utf8' || e === 'utf-8'

export class Stats {
  size: number
  mtimeMs: number
  atimeMs: number
  ctimeMs: number
  birthtimeMs: number
  mtime: Date
  atime: Date
  ctime: Date
  birthtime: Date
  mode: number
  dev = 0
  ino = 0
  nlink = 1
  constructor(private readonly s: NativeStat) {
    this.size = s.size
    this.mtimeMs = this.atimeMs = this.ctimeMs = this.birthtimeMs = s.mtimeMs
    this.mtime = this.atime = this.ctime = this.birthtime = new Date(s.mtimeMs)
    this.mode = s.type === 'dir' ? 0o40755 : 0o100644
  }
  isDirectory(): boolean {
    return this.s.type === 'dir'
  }
  isFile(): boolean {
    return this.s.type === 'file'
  }
  isSymbolicLink(): boolean {
    return false
  }
}

export class Dirent {
  parentPath: string
  path: string
  constructor(
    public name: string,
    private readonly type: 'file' | 'dir',
    parent: string
  ) {
    this.parentPath = this.path = parent
  }
  isDirectory(): boolean {
    return this.type === 'dir'
  }
  isFile(): boolean {
    return this.type === 'file'
  }
  isSymbolicLink(): boolean {
    return false
  }
}

type ReaddirOptions =
  { withFileTypes?: boolean; recursive?: boolean; encoding?: string } | string | null

function listing(
  dir: string,
  entries: NativeDirEntry[],
  options?: ReaddirOptions
): string[] | Dirent[] {
  const typed = typeof options === 'object' && options?.withFileTypes
  return typed ? entries.map((e) => new Dirent(e.name, e.type, dir)) : entries.map((e) => e.name)
}

function writePayload(data: unknown, options: WriteOptions): [string, 'utf8' | 'base64'] {
  if (typeof data === 'string') {
    const enc = encodingOf(options)
    if (!enc || isUtf8(enc)) return [data, 'utf8']
    return [Buffer.from(data, enc as BufferEncoding).toString('base64'), 'base64']
  }
  if (data instanceof ArrayBuffer) return [Buffer.from(data).toString('base64'), 'base64']
  const view = data as ArrayBufferView
  return [Buffer.from(view.buffer, view.byteOffset, view.byteLength).toString('base64'), 'base64']
}

function readResult(raw: string, options: ReadOptions): string | Buffer {
  const enc = encodingOf(options)
  if (isUtf8(enc)) return raw
  const buf = Buffer.from(raw, 'base64')
  return enc ? buf.toString(enc as BufferEncoding) : buf
}

const appendFlag = (o: WriteOptions): boolean => typeof o === 'object' && !!o && o.flag === 'a'

function exclusive(path: string, options: WriteOptions): void {
  if (typeof options === 'object' && options && options.flag === 'wx' && existsSync(path)) {
    const err = new Error(`EEXIST: file already exists, open '${path}'`) as Error & { code: string }
    err.code = 'EEXIST'
    throw err
  }
}

// --- promises ---------------------------------------------------------------------------------------------------

export const promises = {
  async stat(p: PathLike): Promise<Stats> {
    return new Stats(
      virtualStat(toPath(p)) ?? (await native.call<NativeStat>('fs.stat', toPath(p)))
    )
  },
  async lstat(p: PathLike): Promise<Stats> {
    return promises.stat(p)
  },
  async access(p: PathLike): Promise<void> {
    await promises.stat(p)
  },
  async readdir(p: PathLike, options?: ReaddirOptions): Promise<string[] | Dirent[]> {
    const dir = toPath(p)
    return listing(dir, await native.call<NativeDirEntry[]>('fs.readdir', dir), options)
  },
  async readFile(p: PathLike, options?: ReadOptions): Promise<string | Buffer> {
    const virtual = virtualFiles.get(toPath(p))
    if (virtual !== undefined)
      return isUtf8(encodingOf(options)) ? virtual : Buffer.from(virtual, 'utf8')
    const utf8 = isUtf8(encodingOf(options))
    return readResult(
      await native.call<string>('fs.readFile', toPath(p), utf8 ? 'utf8' : 'base64'),
      options
    )
  },
  async writeFile(p: PathLike, data: unknown, options?: WriteOptions): Promise<void> {
    exclusive(toPath(p), options)
    const [text, enc] = writePayload(data, options)
    await native.call('fs.writeFile', toPath(p), text, enc, appendFlag(options))
  },
  async appendFile(p: PathLike, data: unknown, options?: WriteOptions): Promise<void> {
    const [text, enc] = writePayload(data, options)
    await native.call('fs.writeFile', toPath(p), text, enc, true)
  },
  async mkdir(
    p: PathLike,
    options?: { recursive?: boolean } | number
  ): Promise<string | undefined> {
    const path = toPath(p)
    const recursive = typeof options === 'object' && !!options?.recursive
    if (!recursive && existsSync(path)) {
      const err = new Error(`EEXIST: file already exists, mkdir '${path}'`) as Error & {
        code: string
      }
      err.code = 'EEXIST'
      throw err
    }
    await native.call('fs.mkdir', path)
    return undefined
  },
  async mkdtemp(prefix: string): Promise<string> {
    const path = prefix + Math.random().toString(36).slice(2, 8)
    await native.call('fs.mkdir', path)
    return path
  },
  async rm(p: PathLike, options?: { recursive?: boolean; force?: boolean }): Promise<void> {
    const path = toPath(p)
    if (!options?.force) await native.call('fs.stat', path)
    await native.call('fs.rm', path)
  },
  async rmdir(p: PathLike): Promise<void> {
    await native.call('fs.rm', toPath(p))
  },
  async unlink(p: PathLike): Promise<void> {
    await native.call('fs.stat', toPath(p))
    await native.call('fs.rm', toPath(p))
  },
  async rename(from: PathLike, to: PathLike): Promise<void> {
    await native.call('fs.rename', toPath(from), toPath(to))
  },
  async copyFile(from: PathLike, to: PathLike): Promise<void> {
    await native.call('fs.copyFile', toPath(from), toPath(to))
  },
  async cp(from: PathLike, to: PathLike): Promise<void> {
    await native.call('fs.copyFile', toPath(from), toPath(to))
  },
  async utimes(p: PathLike, _atime: number | Date, mtime: number | Date): Promise<void> {
    const ms = mtime instanceof Date ? mtime.getTime() : mtime * 1000
    await native.call('fs.utimes', toPath(p), ms)
  },
  async realpath(p: PathLike): Promise<string> {
    await native.call('fs.stat', toPath(p))
    return toPath(p)
  },
  async chmod(): Promise<void> {},
  async truncate(p: PathLike): Promise<void> {
    await native.call('fs.writeFile', toPath(p), '', 'utf8', false)
  },
  /** A file handle good for the whole-file reads and positioned reads the scanners do. */
  async open(p: PathLike, flags = 'r'): Promise<FileHandle> {
    const path = toPath(p)
    if (flags.startsWith('r')) await native.call('fs.stat', path)
    else if (flags.startsWith('w')) await native.call('fs.writeFile', path, '', 'utf8', false)
    return new FileHandle(path)
  }
}

export class FileHandle {
  constructor(private readonly path: string) {}
  async stat(): Promise<Stats> {
    return promises.stat(this.path)
  }
  async read(
    buffer: Uint8Array,
    offset = 0,
    length = buffer.byteLength - offset,
    position: number | null = 0
  ): Promise<{ bytesRead: number; buffer: Uint8Array }> {
    const raw = await native.call<string>('fs.readFile', this.path, 'base64', position ?? 0, length)
    const chunk = Buffer.from(raw, 'base64')
    buffer.set(chunk.subarray(0, length), offset)
    return { bytesRead: Math.min(chunk.length, length), buffer }
  }
  async readFile(options?: ReadOptions): Promise<string | Buffer> {
    return promises.readFile(this.path, options)
  }
  async writeFile(data: unknown, options?: WriteOptions): Promise<void> {
    return promises.writeFile(this.path, data, options)
  }
  async appendFile(data: unknown): Promise<void> {
    return promises.appendFile(this.path, data)
  }
  async write(data: unknown): Promise<{ bytesWritten: number }> {
    await promises.appendFile(this.path, data)
    return {
      bytesWritten: typeof data === 'string' ? data.length : (data as Uint8Array).byteLength
    }
  }
  async sync(): Promise<void> {}
  async datasync(): Promise<void> {}
  async close(): Promise<void> {}
}

// --- sync -------------------------------------------------------------------------------------------------------

export function statSync(p: PathLike, options?: { throwIfNoEntry?: boolean }): Stats {
  try {
    return new Stats(virtualStat(toPath(p)) ?? native.callSync<NativeStat>('fs.stat', toPath(p)))
  } catch (err) {
    if (options?.throwIfNoEntry === false) return undefined as unknown as Stats
    throw err
  }
}
export const lstatSync = statSync
export function existsSync(p: PathLike): boolean {
  if (virtualFiles.has(toPath(p))) return true
  try {
    native.callSync('fs.stat', toPath(p))
    return true
  } catch {
    return false
  }
}
export function accessSync(p: PathLike): void {
  native.callSync('fs.stat', toPath(p))
}
export function readdirSync(p: PathLike, options?: ReaddirOptions): string[] | Dirent[] {
  const dir = toPath(p)
  return listing(dir, native.callSync<NativeDirEntry[]>('fs.readdir', dir), options)
}
export function readFileSync(p: PathLike, options?: ReadOptions): string | Buffer {
  const virtual = virtualFiles.get(toPath(p))
  if (virtual !== undefined)
    return isUtf8(encodingOf(options)) ? virtual : Buffer.from(virtual, 'utf8')
  const utf8 = isUtf8(encodingOf(options))
  return readResult(
    native.callSync<string>('fs.readFile', toPath(p), utf8 ? 'utf8' : 'base64'),
    options
  )
}
export function writeFileSync(p: PathLike, data: unknown, options?: WriteOptions): void {
  exclusive(toPath(p), options)
  const [text, enc] = writePayload(data, options)
  native.callSync('fs.writeFile', toPath(p), text, enc, appendFlag(options))
}
export function appendFileSync(p: PathLike, data: unknown, options?: WriteOptions): void {
  const [text, enc] = writePayload(data, options)
  native.callSync('fs.writeFile', toPath(p), text, enc, true)
}
export function mkdirSync(p: PathLike): string | undefined {
  native.callSync('fs.mkdir', toPath(p))
  return undefined
}
export function rmSync(p: PathLike, options?: { force?: boolean }): void {
  if (!options?.force) native.callSync('fs.stat', toPath(p))
  native.callSync('fs.rm', toPath(p))
}
export const unlinkSync = (p: PathLike): void => rmSync(p)
export const rmdirSync = (p: PathLike): void => rmSync(p)
export function renameSync(from: PathLike, to: PathLike): void {
  native.callSync('fs.rename', toPath(from), toPath(to))
}
export function copyFileSync(from: PathLike, to: PathLike): void {
  native.callSync('fs.copyFile', toPath(from), toPath(to))
}
export function realpathSync(p: PathLike): string {
  native.callSync('fs.stat', toPath(p))
  return toPath(p)
}
export function utimesSync(p: PathLike, _atime: number | Date, mtime: number | Date): void {
  native.callSync('fs.utimes', toPath(p), mtime instanceof Date ? mtime.getTime() : mtime * 1000)
}
export function mkdtempSync(prefix: string): string {
  const path = prefix + Math.random().toString(36).slice(2, 8)
  native.callSync('fs.mkdir', path)
  return path
}
export function openSync(p: PathLike): number {
  void p
  throw new Error('fs.openSync is not available on Android')
}
export function closeSync(): void {}
export function fsyncSync(): void {}

// --- callbacks and streams (the little that is used) -----------------------------------------------------------

type Callback<T> = (err: Error | null, value?: T) => void
const viaCallback =
  <A extends unknown[], T>(fn: (...args: A) => Promise<T>) =>
  (...args: [...A, Callback<T>]): void => {
    const cb = args.pop() as Callback<T>
    fn(...(args as unknown as A)).then(
      (v) => cb(null, v),
      (e) => cb(e as Error)
    )
  }
export const stat = viaCallback(promises.stat)
export const readFile = viaCallback(
  promises.readFile as (p: PathLike, o?: ReadOptions) => Promise<string | Buffer>
)
export const writeFile = viaCallback(promises.writeFile)
export const mkdir = viaCallback(promises.mkdir)
export const readdir = viaCallback(
  promises.readdir as (p: PathLike, o?: ReaddirOptions) => Promise<string[] | Dirent[]>
)
export const unlink = viaCallback(promises.unlink)
export const rename = viaCallback(promises.rename)
export const access = viaCallback(promises.access)
export const rm = viaCallback(promises.rm)

const CHUNK = 1024 * 1024

/** A read stream that hands the file over in 1 MB chunks: enough for the hashing and copying done with it. */
export function createReadStream(
  p: PathLike,
  options?: { start?: number; end?: number }
): ReadStream {
  return new ReadStream(toPath(p), options)
}

class ReadStream {
  private readonly handlers = new Map<string, ((arg?: unknown) => void)[]>()
  private destroyed = false
  constructor(
    private readonly path: string,
    private readonly range?: { start?: number; end?: number }
  ) {
    setTimeout(() => void this.pump(), 0)
  }
  on(event: string, handler: (arg?: unknown) => void): this {
    this.handlers.set(event, [...(this.handlers.get(event) ?? []), handler])
    return this
  }
  once(event: string, handler: (arg?: unknown) => void): this {
    return this.on(event, handler)
  }
  destroy(): void {
    this.destroyed = true
  }
  private emit(event: string, arg?: unknown): void {
    for (const h of this.handlers.get(event) ?? []) h(arg)
  }
  private async pump(): Promise<void> {
    try {
      const { size } = await native.call<NativeStat>('fs.stat', this.path)
      const end = Math.min(size, (this.range?.end ?? size - 1) + 1)
      for (let at = this.range?.start ?? 0; at < end && !this.destroyed; at += CHUNK) {
        const raw = await native.call<string>(
          'fs.readFile',
          this.path,
          'base64',
          at,
          Math.min(CHUNK, end - at)
        )
        if (this.destroyed) break
        this.emit('data', Buffer.from(raw, 'base64'))
      }
      if (!this.destroyed) this.emit('end')
    } catch (err) {
      this.emit('error', err)
    }
    this.emit('close')
  }
}

export function createWriteStream(p: PathLike): {
  write(data: unknown): boolean
  end(cb?: () => void): void
  on(): unknown
  once(): unknown
  destroy(): void
} {
  const path = toPath(p)
  let chain: Promise<void> = native.call('fs.writeFile', path, '', 'utf8', false)
  const stream = {
    write(data: unknown): boolean {
      chain = chain.then(() => promises.appendFile(path, data))
      return true
    },
    end(cb?: () => void): void {
      void chain.then(() => cb?.())
    },
    on: () => stream,
    once: () => stream,
    destroy(): void {}
  }
  return stream
}

export function watch(): { close(): void; on(): unknown } {
  const w = { close(): void {}, on: () => w }
  return w
}

export const constants = { F_OK: 0, R_OK: 4, W_OK: 2, X_OK: 1, COPYFILE_EXCL: 1 }

const fs = {
  promises,
  constants,
  Stats,
  Dirent,
  statSync,
  lstatSync,
  existsSync,
  accessSync,
  readdirSync,
  readFileSync,
  writeFileSync,
  appendFileSync,
  mkdirSync,
  rmSync,
  unlinkSync,
  rmdirSync,
  renameSync,
  copyFileSync,
  realpathSync,
  utimesSync,
  mkdtempSync,
  openSync,
  closeSync,
  fsyncSync,
  stat,
  readFile,
  writeFile,
  mkdir,
  readdir,
  unlink,
  rename,
  access,
  rm,
  createReadStream,
  createWriteStream,
  watch
}
export default fs
