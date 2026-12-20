import { createReadStream, promises as fs } from 'fs'
import { createGunzip } from 'zlib'

/**
 * A small reader for .tar.gz archives (no npm dependency, and no 7-Zip, which Linux does not have): the archive is
 * gunzipped as a stream and read header by header, and only the regular files whose exact names are asked for are
 * written, each to the one path given for it. So an entry named `../x`, an absolute name or any other name is never
 * written anywhere (it is skipped), and a wanted name that arrives as a link, a device or anything but a regular file
 * fails the read. ustar, GNU (`L` long names) and pax (`x` path / size records) headers are read; every header's
 * checksum is checked, and the number and size of the entries are capped.
 */

export interface TarLimits {
  /** The largest entry (bytes, as its header says). */
  maxEntryBytes: number
  /** All entries together (bytes, as their headers say). */
  maxTotalBytes: number
  /** The most entries, headers of long names and pax records included. */
  maxEntries: number
}

export const DEFAULT_TAR_LIMITS: TarLimits = {
  maxEntryBytes: 256 * 1024 * 1024,
  maxTotalBytes: 512 * 1024 * 1024,
  maxEntries: 64
}

/** A pax record or a GNU long name is a few hundred bytes: anything larger is no such header. */
const META_MAX_BYTES = 64 * 1024
const BLOCK = 512

export class TarError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'TarError'
  }
}

/** Reads exact byte counts from a stream of chunks, without joining the whole stream. */
class ChunkReader {
  private chunks: Buffer[] = []
  private have = 0
  private ended = false

  constructor(private readonly source: AsyncIterator<Buffer>) {}

  private async fill(n: number): Promise<void> {
    while (this.have < n && !this.ended) {
      let next: IteratorResult<Buffer>
      try {
        next = await this.source.next()
      } catch (err) {
        throw new TarError(`the archive could not be unpacked: ${(err as Error).message}`)
      }
      if (next.done) this.ended = true
      else if (next.value.length) {
        this.chunks.push(next.value)
        this.have += next.value.length
      }
    }
  }

  private take(n: number): Buffer {
    const out = Buffer.allocUnsafe(n)
    let at = 0
    while (at < n) {
      const c = this.chunks[0]!
      const k = Math.min(c.length, n - at)
      c.copy(out, at, 0, k)
      at += k
      if (k === c.length) this.chunks.shift()
      else this.chunks[0] = c.subarray(k)
    }
    this.have -= n
    return out
  }

  /** Exactly `n` bytes, or null when the stream ends first. */
  async read(n: number): Promise<Buffer | null> {
    await this.fill(n)
    return this.have < n ? null : this.take(n)
  }

  /** 1 to `max` bytes, or null at the end of the stream. */
  async readSome(max: number): Promise<Buffer | null> {
    await this.fill(1)
    if (!this.have) return null
    return this.take(Math.min(this.have, max))
  }

  /** Whether the stream ends here. */
  async atEnd(): Promise<boolean> {
    await this.fill(1)
    return this.have === 0
  }
}

/** A NUL-terminated field as text. */
function field(block: Buffer, start: number, length: number): string {
  const raw = block.subarray(start, start + length)
  const end = raw.indexOf(0)
  return (end < 0 ? raw : raw.subarray(0, end)).toString('utf8')
}

/** A numeric field: octal text, or GNU's base-256 (high bit set) for large values. */
function numberField(block: Buffer, start: number, length: number): number {
  const raw = block.subarray(start, start + length)
  if (raw[0]! & 0x80) {
    let n = raw[0]! & 0x7f
    for (let i = 1; i < raw.length; i++) {
      n = n * 256 + raw[i]!
      if (!Number.isSafeInteger(n)) throw new TarError('a header has a number too large')
    }
    return n
  }
  const text = field(block, start, length).trim()
  if (!text) return 0
  if (!/^[0-7]+$/.test(text)) throw new TarError('a header has a malformed number')
  return parseInt(text, 8)
}

/** Whether the header's stored checksum is the sum of its bytes (the checksum field counted as spaces). */
function checksumOk(block: Buffer): boolean {
  let sum = 0
  for (let i = 0; i < BLOCK; i++) sum += i >= 148 && i < 156 ? 0x20 : block[i]!
  let stored: number
  try {
    stored = numberField(block, 148, 8)
  } catch {
    return false
  }
  return stored === sum
}

/** A tar entry name as compared with the wanted names: no leading `./`. */
export function normalizeTarName(name: string): string {
  let n = name
  while (n.startsWith('./')) n = n.slice(2)
  return n
}

/** The `path` and `size` of a pax extended header's records (`<len> <key>=<value>\n`). */
function paxRecords(data: Buffer): { path?: string; size?: number } {
  const out: { path?: string; size?: number } = {}
  let at = 0
  while (at < data.length) {
    const space = data.indexOf(0x20, at)
    if (space < 0) break
    const len = Number(data.subarray(at, space).toString('ascii'))
    if (!Number.isSafeInteger(len) || len <= 0 || at + len > data.length)
      throw new TarError('a pax header is malformed')
    const record = data
      .subarray(space + 1, at + len)
      .toString('utf8')
      .replace(/\n$/, '')
    const eq = record.indexOf('=')
    if (eq > 0) {
      const key = record.slice(0, eq)
      const value = record.slice(eq + 1)
      if (key === 'path') out.path = value
      else if (key === 'size') {
        if (!/^\d+$/.test(value) || !Number.isSafeInteger(Number(value)))
          throw new TarError('a pax header has a malformed size')
        out.size = Number(value)
      }
    }
    at += len
  }
  return out
}

/** Entry types that are links, devices or FIFOs: never written, and a failure at a wanted name. */
const NOT_REGULAR = new Set(['1', '2', '3', '4', '6'])
/** Regular files: '0', the old NUL, and '7' (contiguous). */
const REGULAR = new Set(['0', '\0', '7'])

/**
 * Writes the archive's regular files named in `wanted` (normalized name -> destination path) to their destinations,
 * and returns each one's size. Throws TarError for a bad header checksum, a truncated archive, a limit passed, a wanted
 * name that is not a regular file or comes twice, or a wanted name missing from the archive (unless it is `optional`). Destinations already
 * written are left for the caller to remove.
 */
export async function readTarGzEntries(
  file: string,
  wanted: ReadonlyMap<string, string>,
  options: { limits?: TarLimits; optional?: ReadonlySet<string> } = {}
): Promise<Map<string, { size: number }>> {
  const limits = options.limits ?? DEFAULT_TAR_LIMITS
  const gunzip = createReadStream(file).pipe(createGunzip())
  const reader = new ChunkReader(
    (gunzip as AsyncIterable<Buffer>)[Symbol.asyncIterator]() as AsyncIterator<Buffer>
  )
  const written = new Map<string, { size: number }>()
  let entries = 0
  let total = 0
  let longName: string | null = null
  let paxPath: string | null = null
  let paxSize: number | null = null

  const skip = async (n: number): Promise<void> => {
    let left = n
    while (left > 0) {
      const got = await reader.readSome(Math.min(left, 1024 * 1024))
      if (!got) throw new TarError('the archive is truncated')
      left -= got.length
    }
  }
  const padding = (size: number): number => (BLOCK - (size % BLOCK)) % BLOCK

  try {
    for (;;) {
      const header = await reader.read(BLOCK)
      if (!header) {
        if (await reader.atEnd()) throw new TarError('the archive is truncated (no end marker)')
        throw new TarError('the archive is truncated')
      }
      // The end: a block of zeros (two of them, by the standard; one is enough to stop).
      if (header.every((b) => b === 0)) break
      if (!checksumOk(header)) throw new TarError('a header checksum is wrong')
      if (++entries > limits.maxEntries) throw new TarError('the archive has too many entries')
      const type = String.fromCharCode(header[156]!)
      let size = numberField(header, 124, 12)
      if (paxSize !== null && (type === '0' || type === '\0' || type === '7')) size = paxSize
      if (size > limits.maxEntryBytes) throw new TarError('an entry in the archive is too large')
      total += size
      if (total > limits.maxTotalBytes) throw new TarError('the archive is too large')

      // Headers that describe the next entry.
      if (type === 'L' || type === 'x' || type === 'g' || type === 'K') {
        if (size > META_MAX_BYTES) throw new TarError('an extended header is too large')
        const data = await reader.read(size)
        if (!data) throw new TarError('the archive is truncated')
        await skip(padding(size))
        if (type === 'L') longName = field(data, 0, data.length)
        else if (type === 'x') {
          const pax = paxRecords(data)
          if (pax.path !== undefined) paxPath = pax.path
          if (pax.size !== undefined) paxSize = pax.size
        }
        // 'g' (global records) and 'K' (a long link name) change nothing PlayOut reads.
        continue
      }

      const magic = header.subarray(257, 263).toString('latin1')
      const prefix = magic === 'ustar\0' ? field(header, 345, 155) : ''
      const shortName = field(header, 0, 100)
      const rawName = paxPath ?? longName ?? (prefix ? `${prefix}/${shortName}` : shortName)
      longName = null
      paxPath = null
      paxSize = null
      const name = normalizeTarName(rawName)
      const dest = wanted.get(name)

      if (dest !== undefined && NOT_REGULAR.has(type))
        throw new TarError(`${name} in the archive is a link or a device, not a file`)
      if (dest === undefined || !REGULAR.has(type)) {
        // Directories, links (size 0) and every file not asked for: skipped, never written.
        await skip(size + padding(size))
        continue
      }
      if (written.has(name)) throw new TarError(`${name} is in the archive twice`)

      const handle = await fs.open(dest, 'w', 0o644)
      try {
        let left = size
        while (left > 0) {
          const got = await reader.readSome(Math.min(left, 1024 * 1024))
          if (!got) throw new TarError('the archive is truncated')
          await handle.write(got)
          left -= got.length
        }
      } finally {
        await handle.close()
      }
      written.set(name, { size })
      await skip(padding(size))
    }
  } finally {
    gunzip.destroy()
  }

  const missing = [...wanted.keys()].filter((n) => !written.has(n) && !options.optional?.has(n))
  if (missing.length) throw new TarError(`the archive has no ${missing.join(', ')}`)
  return written
}
