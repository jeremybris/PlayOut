// Node's `crypto` for the Android build: the hashes and random values PlayOut's main-process code uses, in pure
// JavaScript (@noble/hashes) so ids and cache keys are computed identically on Windows and Android.
import { md5, sha1 } from '@noble/hashes/legacy.js'
import { sha256, sha512 } from '@noble/hashes/sha2.js'
import { Buffer } from 'buffer'

type Algorithm = 'md5' | 'sha1' | 'sha256' | 'sha512'
const HASHES = { md5, sha1, sha256, sha512 }

interface HashState {
  update(data: Uint8Array): unknown
  digest(): Uint8Array
}

class Hash {
  private readonly state: HashState
  constructor(algorithm: string) {
    const factory = HASHES[algorithm.toLowerCase() as Algorithm]
    if (!factory) throw new Error(`Digest method not supported: ${algorithm}`)
    this.state = factory.create() as unknown as HashState
  }
  update(data: string | ArrayBufferView | ArrayBuffer, encoding?: BufferEncoding): this {
    const bytes =
      typeof data === 'string'
        ? Buffer.from(data, encoding ?? 'utf8')
        : data instanceof ArrayBuffer
          ? new Uint8Array(data)
          : new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
    this.state.update(bytes)
    return this
  }
  digest(): Buffer
  digest(encoding: BufferEncoding): string
  digest(encoding?: BufferEncoding): Buffer | string {
    const out = Buffer.from(this.state.digest())
    return encoding ? out.toString(encoding) : out
  }
}

export function createHash(algorithm: string): Hash {
  return new Hash(algorithm)
}

export function randomBytes(size: number): Buffer {
  const bytes = new Uint8Array(size)
  globalThis.crypto.getRandomValues(bytes)
  return Buffer.from(bytes)
}

export function randomUUID(): string {
  if (typeof globalThis.crypto.randomUUID === 'function') return globalThis.crypto.randomUUID()
  const b = randomBytes(16)
  b[6] = (b[6] & 0x0f) | 0x40
  b[8] = (b[8] & 0x3f) | 0x80
  const h = b.toString('hex')
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`
}

export function randomInt(min: number, max?: number): number {
  const [lo, hi] = max === undefined ? [0, min] : [min, max]
  return lo + Math.floor(Math.random() * (hi - lo))
}

export function timingSafeEqual(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false
  let diff = 0
  for (let i = 0; i < a.length; i++) diff |= a[i] ^ b[i]
  return diff === 0
}

export const webcrypto = globalThis.crypto

export default { createHash, randomBytes, randomUUID, randomInt, timingSafeEqual, webcrypto }
