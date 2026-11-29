// Path and hash helpers for the Android build: the renderer has no Node `path` or `crypto`, and Android paths are
// always POSIX.

export function joinPath(...parts: string[]): string {
  return parts
    .filter((p) => p !== '')
    .join('/')
    .replace(/\/{2,}/g, '/')
}

export function dirnameOf(path: string): string {
  const trimmed = path.replace(/\/+$/, '')
  const at = trimmed.lastIndexOf('/')
  return at <= 0 ? '/' : trimmed.slice(0, at)
}

export function basenameOf(path: string): string {
  const trimmed = path.replace(/\/+$/, '')
  return trimmed.slice(trimmed.lastIndexOf('/') + 1)
}

/** File name without its last extension ("Game (USA).sfc" -> "Game (USA)"). */
export function stemOf(name: string): string {
  const dot = name.lastIndexOf('.')
  return dot <= 0 ? name : name.slice(0, dot)
}

/** `path` relative to `root` (forward slashes); `path` itself when it is not below `root`. */
export function relativeTo(root: string, path: string): string {
  const base = root.replace(/\/+$/, '') + '/'
  return path.startsWith(base) ? path.slice(base.length) : path
}

/** Resolve `ref` against `baseDir` (a playlist's or cue sheet's entries), collapsing `.` and `..`. */
export function resolvePath(baseDir: string, ref: string): string {
  const raw = ref.replace(/\\/g, '/')
  const full = raw.startsWith('/') ? raw : `${baseDir}/${raw}`
  const out: string[] = []
  for (const part of full.split('/')) {
    if (!part || part === '.') continue
    if (part === '..') out.pop()
    else out.push(part)
  }
  return '/' + out.join('/')
}

function utf8(text: string): number[] {
  return Array.from(new TextEncoder().encode(text))
}

/** SHA-1 of a UTF-8 string, as bytes. */
export function sha1Bytes(text: string): number[] {
  const bytes = utf8(text)
  const bitLength = bytes.length * 8
  bytes.push(0x80)
  while (bytes.length % 64 !== 56) bytes.push(0)
  // 64-bit big-endian length; the high word only matters past 512 MB of input.
  const high = Math.floor(bitLength / 0x100000000)
  for (const word of [high, bitLength >>> 0])
    bytes.push((word >>> 24) & 0xff, (word >>> 16) & 0xff, (word >>> 8) & 0xff, word & 0xff)

  let h0 = 0x67452301
  let h1 = 0xefcdab89
  let h2 = 0x98badcfe
  let h3 = 0x10325476
  let h4 = 0xc3d2e1f0
  const w = new Array<number>(80)
  const rotl = (n: number, s: number): number => (n << s) | (n >>> (32 - s))

  for (let offset = 0; offset < bytes.length; offset += 64) {
    for (let i = 0; i < 16; i++) {
      const at = offset + i * 4
      w[i] = (bytes[at] << 24) | (bytes[at + 1] << 16) | (bytes[at + 2] << 8) | bytes[at + 3]
    }
    for (let i = 16; i < 80; i++) w[i] = rotl(w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16], 1)
    let a = h0
    let b = h1
    let c = h2
    let d = h3
    let e = h4
    for (let i = 0; i < 80; i++) {
      let f: number
      let k: number
      if (i < 20) {
        f = (b & c) | (~b & d)
        k = 0x5a827999
      } else if (i < 40) {
        f = b ^ c ^ d
        k = 0x6ed9eba1
      } else if (i < 60) {
        f = (b & c) | (b & d) | (c & d)
        k = 0x8f1bbcdc
      } else {
        f = b ^ c ^ d
        k = 0xca62c1d6
      }
      const temp = (rotl(a, 5) + f + e + k + w[i]) | 0
      e = d
      d = c
      c = rotl(b, 30)
      b = a
      a = temp
    }
    h0 = (h0 + a) | 0
    h1 = (h1 + b) | 0
    h2 = (h2 + c) | 0
    h3 = (h3 + d) | 0
    h4 = (h4 + e) | 0
  }
  const out: number[] = []
  for (const h of [h0, h1, h2, h3, h4])
    out.push((h >>> 24) & 0xff, (h >>> 16) & 0xff, (h >>> 8) & 0xff, h & 0xff)
  return out
}

/** The desktop app's hashShort (main/util/ids.ts): the first 16 characters of the base64url SHA-1. */
export function hashShort(input: string): string {
  const binary = String.fromCharCode(...sha1Bytes(input))
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '').slice(0, 16)
}

/** A short random id (sessions). */
export function newId(prefix = ''): string {
  const rand = hashShort(`${Date.now()}-${Math.random()}`).slice(0, 10)
  return prefix ? `${prefix}_${rand}` : rand
}

/** Lower-case sort key without a leading article or punctuation (main/util/text.ts sortTitle). */
export function sortTitle(title: string): string {
  return title
    .toLowerCase()
    .replace(/^(the|a|an)\s+/i, '')
    .replace(/[^\p{L}\p{N}\s]/gu, ' ')
    .replace(/\s+/g, ' ')
    .trim()
}

/**
 * "Super Mario World (USA) [!].sfc" -> { title: 'Super Mario World', tags: ['USA', '!'] } (main/util/text.ts
 * cleanRomTitle, without the Xbox image suffix that only the desktop's Convert produces).
 */
export function cleanRomTitle(
  fileName: string,
  stripExtension = true
): { title: string; tags: string[] } {
  let name = fileName
  if (stripExtension) name = name.replace(/\.[^./\\]+$/, '')
  const tags: string[] = []
  name = name.replace(/\s*[([]([^()[\]]*)[)\]]/g, (_m, tag: string) => {
    const t = tag.trim()
    if (t) tags.push(t)
    return ''
  })
  name = name.replace(/_/g, ' ').replace(/\s+/g, ' ').trim()
  name = name.replace(/\s+[-–—]+$/, '')
  const m = name.match(/^(.*),\s*(The|A|An)$/i)
  if (m) name = `${m[2]} ${m[1]}`
  return { title: name || fileName, tags }
}
