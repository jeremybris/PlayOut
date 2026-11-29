// The ROM folder scan of the Android build: the rules of the desktop scan (main/emulation/rom-scanner.ts: one
// subfolder per system, nested folders, folders that are games, .m3u playlists and .cue sheets hiding their members,
// noload.txt) over one recursive listing the shell returns. Pure: the listing and the text reader are passed in.
import type { ScannedGame, SystemDefinition } from '@shared/types'
import mameAssets from '../../../../../resources/systems/mame-assets.json'
import type { AndroidFileEntry } from './bridge'
import { cleanRomTitle, dirnameOf, relativeTo, resolvePath, stemOf } from './paths'

const SKIPPED_FOLDERS = new Set([
  'media',
  'images',
  'manuals',
  'videos',
  'downloaded_media',
  'bios',
  'saves',
  'savestates'
])

const IGNORED_FILES = new Set([
  'desktop.ini',
  'thumbs.db',
  'noload.txt',
  'flatten.txt',
  'systeminfo.txt',
  'systems.txt',
  'gamelist.xml',
  '.nomedia'
])

const ARCADE_PLATFORM_KEYS = new Set(['arcade', 'mame', 'neogeo'])
const ARCADE_ASSETS = new Set(
  [...(mameAssets.bioses as string[]), ...(mameAssets.devices as string[])].map((n) =>
    n.toLowerCase()
  )
)

/** Extension from the last dot, lower-case; '.' when there is none (ES-DE's extensionless marker). */
export function extensionOf(name: string): string {
  const dot = name.lastIndexOf('.')
  return dot <= 0 ? '.' : name.slice(dot).toLowerCase()
}

export function isHiddenName(name: string): boolean {
  return name.startsWith('.') || IGNORED_FILES.has(name.toLowerCase())
}

export function parseM3u(text: string, baseDir: string): string[] {
  return text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith('#'))
    .map((line) => resolvePath(baseDir, line))
}

export function parseCueFiles(text: string, baseDir: string): string[] {
  const files: string[] = []
  for (const match of text.matchAll(/^\s*FILE\s+(?:"([^"]+)"|(\S+))/gim))
    files.push(resolvePath(baseDir, match[1] ?? match[2]))
  return files
}

interface Candidate {
  path: string
  name: string
  isDirectory: boolean
  size: number
}

export function romToScannedGame(
  system: SystemDefinition,
  romsRoot: string,
  candidate: Candidate
): ScannedGame {
  const { title, tags } = cleanRomTitle(candidate.name)
  const extra: Record<string, string | number | boolean> = {
    tags: tags.join(', '),
    extension: extensionOf(candidate.name),
    fileSize: candidate.size
  }
  if (candidate.isDirectory) extra.directory = true
  return {
    source: 'rom',
    externalId: relativeTo(romsRoot, candidate.path),
    platformId: system.id,
    title,
    romPath: candidate.path,
    launch: { kind: 'emulator', systemId: system.id, romPath: candidate.path },
    tracking: { mode: 'spawned' },
    extra
  }
}

export interface RomScanInput {
  romsRoot: string
  /** Every file and folder below the ROM root, as one flat listing. */
  entries: AndroidFileEntry[]
  findSystemForFolder(name: string): SystemDefinition | undefined
  /** Read a playlist or cue sheet; null when it cannot be read. */
  readText(path: string): Promise<string | null>
  maxDepth?: number
}

export interface RomScanOutput {
  games: ScannedGame[]
  unknownFolders: string[]
  systemsScanned: string[]
}

export async function scanRomListing(input: RomScanInput): Promise<RomScanOutput> {
  const romsRoot = input.romsRoot.replace(/\/+$/, '')
  const maxDepth = input.maxDepth ?? 8
  const children = new Map<string, AndroidFileEntry[]>()
  for (const entry of input.entries) {
    const parent = dirnameOf(entry.path)
    let list = children.get(parent)
    if (!list) children.set(parent, (list = []))
    list.push(entry)
  }
  const visible = (dir: string): AndroidFileEntry[] =>
    (children.get(dir) ?? [])
      .filter((e) => !isHiddenName(e.name))
      .sort((a, b) => a.name.localeCompare(b.name, 'en'))
  const hasFile = (dir: string, name: string): boolean =>
    (children.get(dir) ?? []).some((e) => !e.dir && e.name.toLowerCase() === name)

  const games: ScannedGame[] = []
  const unknownFolders: string[] = []
  const systemsScanned: string[] = []

  for (const top of visible(romsRoot)) {
    if (!top.dir) continue
    if (SKIPPED_FOLDERS.has(top.name.toLowerCase())) continue
    const system = input.findSystemForFolder(top.name)
    if (!system) {
      unknownFolders.push(top.name)
      continue
    }
    if (hasFile(top.path, 'noload.txt')) continue
    systemsScanned.push(system.id)

    const extensions = new Set(system.extensions.map((e) => e.toLowerCase()))
    const dirExtensions = (system.dirExtensions ?? []).map((e) => e.toLowerCase())
    const arcade = ARCADE_PLATFORM_KEYS.has(system.platformKey)
    const candidates: Candidate[] = []
    const excluded = new Set<string>()

    const walk = async (dir: string, depth: number): Promise<void> => {
      for (const e of visible(dir)) {
        if (e.dir) {
          const lower = e.name.toLowerCase()
          const dirExt = extensionOf(e.name)
          // ES-DE: a directory named like a game file is the game ('.' marks extensionless files, never folders).
          if (
            (dirExt !== '.' && extensions.has(dirExt)) ||
            dirExtensions.some((ext) => lower.endsWith(ext))
          ) {
            candidates.push({ path: e.path, name: e.name, isDirectory: true, size: 0 })
            continue
          }
          if (SKIPPED_FOLDERS.has(lower)) continue
          if (depth >= maxDepth) continue
          if (hasFile(e.path, 'noload.txt')) continue
          await walk(e.path, depth + 1)
          continue
        }
        const ext = extensionOf(e.name)
        if (!extensions.has(ext)) continue
        if (arcade && ARCADE_ASSETS.has(stemOf(e.name).toLowerCase())) continue
        if (ext === '.m3u' || ext === '.cue') {
          const text = await input.readText(e.path)
          if (text !== null) {
            const referenced = ext === '.m3u' ? parseM3u(text, dir) : parseCueFiles(text, dir)
            for (const ref of referenced) excluded.add(ref.toLowerCase())
          }
        }
        candidates.push({ path: e.path, name: e.name, isDirectory: false, size: e.size })
      }
    }
    await walk(top.path, 0)

    for (const candidate of candidates) {
      if (excluded.has(candidate.path.toLowerCase())) continue
      games.push(romToScannedGame(system, romsRoot, candidate))
    }
  }

  const seen = new Set<string>()
  const unique = games.filter((g) => {
    const key = g.externalId.toLowerCase()
    if (seen.has(key)) return false
    seen.add(key)
    return true
  })
  return { games: unique, unknownFolders, systemsScanned }
}
