import { mkdtempSync, readFileSync, existsSync, rmSync, writeFileSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { gzipSync } from 'zlib'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { normalizeTarName, readTarGzEntries, TarError } from './tar'
import { pax, tar, type TarEntry } from './tar.fixture'

let dir: string
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), 'playout-tar-'))
})
afterEach(() => rmSync(dir, { recursive: true, force: true }))

function archive(entries: TarEntry[], end = true): string {
  const file = join(dir, 'a.tar.gz')
  writeFileSync(file, gzipSync(tar(entries, end)))
  return file
}

describe('readTarGzEntries', () => {
  it('writes only the wanted regular files, to their own paths (ustar, ./ names, directories)', async () => {
    const file = archive([
      { name: 'pkg/', type: '5' },
      { name: './pkg/peerparty', data: '\x7fELF-program' },
      { name: 'pkg/other.txt', data: 'not wanted' },
      { name: 'peerparty.exe', prefix: 'pkg', posix: true, data: 'MZ-windows' }
    ])
    const a = join(dir, 'a.part')
    const b = join(dir, 'b.part')
    const written = await readTarGzEntries(
      file,
      new Map([
        ['pkg/peerparty', a],
        ['pkg/peerparty.exe', b]
      ])
    )
    expect([...written.keys()].sort()).toEqual(['pkg/peerparty', 'pkg/peerparty.exe'])
    expect(readFileSync(a, 'utf8')).toBe('\x7fELF-program')
    expect(readFileSync(b, 'utf8')).toBe('MZ-windows')
    expect(existsSync(join(dir, 'pkg'))).toBe(false)
    expect(existsSync(join(dir, 'other.txt'))).toBe(false)
  })

  it('reads a GNU long name and a pax path (and pax size)', async () => {
    const long = `pkg/${'x'.repeat(120)}/peerparty`
    const file = archive([
      { name: '././@LongLink', type: 'L', data: `${long}\0` },
      { name: 'cut-short', data: 'long one' },
      { name: 'PaxHeaders/p', type: 'x', data: pax({ path: 'pkg/pax-named', size: '3' }) },
      { name: 'wrong-name', data: 'abc' }
    ])
    const a = join(dir, 'a')
    const b = join(dir, 'b')
    await readTarGzEntries(
      file,
      new Map([
        [long, a],
        ['pkg/pax-named', b]
      ])
    )
    expect(readFileSync(a, 'utf8')).toBe('long one')
    expect(readFileSync(b, 'utf8')).toBe('abc')
  })

  it('never writes ../ or absolute names, which match no wanted name', async () => {
    const file = archive([
      { name: '../evil', data: 'x' },
      { name: '/etc/evil', data: 'x' },
      { name: 'pkg/peerparty', data: 'ok' }
    ])
    const a = join(dir, 'sub-a')
    await readTarGzEntries(file, new Map([['pkg/peerparty', a]]))
    expect(readFileSync(a, 'utf8')).toBe('ok')
    expect(existsSync(join(dir, '..', 'evil'))).toBe(false)
  })

  it('fails when a wanted name is a symlink, a hard link or a device', async () => {
    for (const type of ['1', '2', '3', '4', '6']) {
      const file = archive([{ name: 'pkg/peerparty', type, linkname: '/bin/sh' }])
      await expect(
        readTarGzEntries(file, new Map([['pkg/peerparty', join(dir, `t${type}`)]]))
      ).rejects.toThrow(TarError)
      expect(existsSync(join(dir, `t${type}`))).toBe(false)
    }
    // A link that is not wanted is skipped, never followed.
    const ok = archive([
      { name: 'pkg/link', type: '2', linkname: '/etc/passwd' },
      { name: 'pkg/peerparty', data: 'ok' }
    ])
    await expect(
      readTarGzEntries(ok, new Map([['pkg/peerparty', join(dir, 'p')]]))
    ).resolves.toBeTruthy()
  })

  it('fails on a bad header checksum, a truncated archive, a missing or doubled entry', async () => {
    const want = new Map([['pkg/peerparty', join(dir, 'p')]])
    await expect(
      readTarGzEntries(archive([{ name: 'pkg/peerparty', data: 'a', badChecksum: true }]), want)
    ).rejects.toThrow(/checksum/)
    const full = tar([{ name: 'pkg/peerparty', data: Buffer.alloc(2000, 1) }])
    const cut = join(dir, 'cut.tar.gz')
    writeFileSync(cut, gzipSync(full.subarray(0, 1200)))
    await expect(readTarGzEntries(cut, want)).rejects.toThrow(/truncated/)
    await expect(
      readTarGzEntries(archive([{ name: 'pkg/peerparty', data: 'a' }], false), want)
    ).rejects.toThrow(/truncated/)
    await expect(
      readTarGzEntries(archive([{ name: 'pkg/other', data: 'a' }]), want)
    ).rejects.toThrow(/has no pkg\/peerparty/)
    await expect(
      readTarGzEntries(
        archive([
          { name: 'pkg/peerparty', data: 'a' },
          { name: 'pkg/peerparty', data: 'b' }
        ]),
        want
      )
    ).rejects.toThrow(/twice/)
    const notGzip = join(dir, 'plain')
    writeFileSync(notGzip, 'not a gzip file')
    await expect(readTarGzEntries(notGzip, want)).rejects.toThrow(TarError)
  })

  it('a missing optional entry is no failure', async () => {
    const file = archive([{ name: 'pkg/peerparty', data: 'a' }])
    const written = await readTarGzEntries(
      file,
      new Map([
        ['pkg/peerparty', join(dir, 'p')],
        ['pkg/NOTICES.md', join(dir, 'n')]
      ]),
      { optional: new Set(['pkg/NOTICES.md']) }
    )
    expect([...written.keys()]).toEqual(['pkg/peerparty'])
  })

  it('caps the size of an entry, of the whole archive and the number of entries', async () => {
    const want = new Map([['pkg/peerparty', join(dir, 'p')]])
    const limits = { maxEntryBytes: 1000, maxTotalBytes: 1500, maxEntries: 3 }
    await expect(
      readTarGzEntries(archive([{ name: 'pkg/peerparty', data: Buffer.alloc(1001) }]), want, {
        limits
      })
    ).rejects.toThrow(/too large/)
    await expect(
      readTarGzEntries(
        archive([
          { name: 'a', data: Buffer.alloc(900) },
          { name: 'pkg/peerparty', data: Buffer.alloc(900) }
        ]),
        want,
        { limits }
      )
    ).rejects.toThrow(/too large/)
    // A header may claim a size the data does not have: the cap is read from the header.
    await expect(
      readTarGzEntries(archive([{ name: 'pkg/peerparty', size: 10_000 }]), want, { limits })
    ).rejects.toThrow(/too large/)
    await expect(
      readTarGzEntries(
        archive([
          { name: 'a' },
          { name: 'b' },
          { name: 'c' },
          { name: 'pkg/peerparty', data: 'x' }
        ]),
        want,
        { limits }
      )
    ).rejects.toThrow(/too many/)
  })

  it('normalizes leading ./ only', () => {
    expect(normalizeTarName('././a/b')).toBe('a/b')
    expect(normalizeTarName('../a')).toBe('../a')
  })
})
