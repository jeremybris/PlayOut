// Test archives built header by header (ustar / GNU / pax), so a test's archive is exactly what it says
// (util/tar.test.ts, peerparty/offline-release.test.ts).

export interface TarEntry {
  name: string
  type?: string
  data?: Buffer | string
  linkname?: string
  /** Header size field, when it must lie. */
  size?: number
  /** POSIX ustar magic (`ustar\0` + `00`) instead of GNU's (`ustar  \0`). */
  posix?: boolean
  prefix?: string
  badChecksum?: boolean
}

function header(e: TarEntry, size: number): Buffer {
  const h = Buffer.alloc(512)
  h.write(e.name.slice(0, 100), 0, 'utf8')
  h.write('0000644\0', 100)
  h.write('0000000\0', 108)
  h.write('0000000\0', 116)
  h.write(size.toString(8).padStart(11, '0') + '\0', 124)
  h.write('00000000000\0', 136)
  h.write(e.type ?? '0', 156, 'latin1')
  if (e.linkname) h.write(e.linkname, 157)
  if (e.posix) {
    h.write('ustar\0', 257, 'latin1')
    h.write('00', 263, 'latin1')
  } else h.write('ustar  \0', 257, 'latin1')
  if (e.prefix) h.write(e.prefix, 345)
  h.fill(0x20, 148, 156)
  let sum = 0
  for (const b of h) sum += b
  if (e.badChecksum) sum += 1
  h.write(sum.toString(8).padStart(6, '0') + '\0 ', 148, 'latin1')
  return h
}

export function tar(entries: TarEntry[], end = true): Buffer {
  const parts: Buffer[] = []
  for (const e of entries) {
    const data = typeof e.data === 'string' ? Buffer.from(e.data) : (e.data ?? Buffer.alloc(0))
    parts.push(
      header(e, e.size ?? data.length),
      data,
      Buffer.alloc((512 - (data.length % 512)) % 512)
    )
  }
  if (end) parts.push(Buffer.alloc(1024))
  return Buffer.concat(parts)
}

export function pax(records: Record<string, string>): string {
  return Object.entries(records)
    .map(([k, v]) => {
      const body = ` ${k}=${v}\n`
      let len = body.length + 1
      while (`${len}${body}`.length !== len) len = `${len}${body}`.length
      return `${len}${body}`
    })
    .join('')
}
