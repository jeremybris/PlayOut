// Box art for ROM games without any account or API key: the libretro thumbnail collection, which names its images
// after No-Intro / Redump game names, the names ROM files usually carry. It is read from its home on GitHub
// (github.com/libretro-thumbnails, one repository per system), then from the project's own server
// (thumbnails.libretro.com). Pure URL building; backend/index.ts downloads through the image cache.

/** File name without its last extension ("Game (USA).sfc" -> "Game (USA)"). */
function stemOf(name: string): string {
  const dot = name.lastIndexOf('.')
  return dot <= 0 ? name : name.slice(0, dot)
}

/** "Super Mario World (USA) [!]" -> { title: 'Super Mario World', tags: ['USA', '!'] }. */
function cleanRomTitle(fileName: string, stripExtension = true): { title: string; tags: string[] } {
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

/** ES-DE system id -> the name of that system in the libretro thumbnail collection. */
export const LIBRETRO_SYSTEMS: Readonly<Record<string, string>> = {
  '3do': 'The 3DO Company - 3DO',
  amiga: 'Commodore - Amiga',
  amigacd32: 'Commodore - CD32',
  amstradcpc: 'Amstrad - CPC',
  atari2600: 'Atari - 2600',
  atari5200: 'Atari - 5200',
  atari7800: 'Atari - 7800',
  atarijaguar: 'Atari - Jaguar',
  atarilynx: 'Atari - Lynx',
  atarist: 'Atari - ST',
  c64: 'Commodore - 64',
  colecovision: 'Coleco - ColecoVision',
  dos: 'DOS',
  dreamcast: 'Sega - Dreamcast',
  famicom: 'Nintendo - Nintendo Entertainment System',
  fds: 'Nintendo - Family Computer Disk System',
  gamegear: 'Sega - Game Gear',
  gb: 'Nintendo - Game Boy',
  gba: 'Nintendo - Game Boy Advance',
  gbc: 'Nintendo - Game Boy Color',
  gc: 'Nintendo - GameCube',
  genesis: 'Sega - Mega Drive - Genesis',
  intellivision: 'Mattel - Intellivision',
  mark3: 'Sega - Master System - Mark III',
  mastersystem: 'Sega - Master System - Mark III',
  megacd: 'Sega - Mega-CD - Sega CD',
  megacdjp: 'Sega - Mega-CD - Sega CD',
  megadrive: 'Sega - Mega Drive - Genesis',
  megadrivejp: 'Sega - Mega Drive - Genesis',
  msx: 'Microsoft - MSX',
  msx1: 'Microsoft - MSX',
  msx2: 'Microsoft - MSX2',
  n3ds: 'Nintendo - Nintendo 3DS',
  n64: 'Nintendo - Nintendo 64',
  n64dd: 'Nintendo - Nintendo 64DD',
  nds: 'Nintendo - Nintendo DS',
  neogeocd: 'SNK - Neo Geo CD',
  neogeocdjp: 'SNK - Neo Geo CD',
  nes: 'Nintendo - Nintendo Entertainment System',
  ngp: 'SNK - Neo Geo Pocket',
  ngpc: 'SNK - Neo Geo Pocket Color',
  odyssey2: 'Magnavox - Odyssey2',
  pcengine: 'NEC - PC Engine - TurboGrafx 16',
  pcenginecd: 'NEC - PC Engine CD - TurboGrafx-CD',
  pcfx: 'NEC - PC-FX',
  pokemini: 'Nintendo - Pokemon Mini',
  ps2: 'Sony - PlayStation 2',
  ps3: 'Sony - PlayStation 3',
  psp: 'Sony - PlayStation Portable',
  psvita: 'Sony - PlayStation Vita',
  psx: 'Sony - PlayStation',
  satellaview: 'Nintendo - Satellaview',
  saturn: 'Sega - Saturn',
  saturnjp: 'Sega - Saturn',
  scummvm: 'ScummVM',
  sega32x: 'Sega - 32X',
  sega32xjp: 'Sega - 32X',
  sega32xna: 'Sega - 32X',
  segacd: 'Sega - Mega-CD - Sega CD',
  sfc: 'Nintendo - Super Nintendo Entertainment System',
  'sg-1000': 'Sega - SG-1000',
  snes: 'Nintendo - Super Nintendo Entertainment System',
  snesna: 'Nintendo - Super Nintendo Entertainment System',
  sufami: 'Nintendo - Sufami Turbo',
  supergrafx: 'NEC - PC Engine SuperGrafx',
  tg16: 'NEC - PC Engine - TurboGrafx 16',
  'tg-cd': 'NEC - PC Engine CD - TurboGrafx-CD',
  vectrex: 'GCE - Vectrex',
  virtualboy: 'Nintendo - Virtual Boy',
  wii: 'Nintendo - Wii',
  wiiu: 'Nintendo - Wii U',
  wonderswan: 'Bandai - WonderSwan',
  wonderswancolor: 'Bandai - WonderSwan Color',
  xbox: 'Microsoft - Xbox',
  zxspectrum: 'Sinclair - ZX Spectrum'
}

export type ThumbnailKind = 'Named_Boxarts' | 'Named_Snaps'

/** The repository replaces the characters a file name cannot hold on every system with an underscore. */
export function thumbnailName(name: string): string {
  return name.replace(/[&*/:`<>?\\|"]/g, '_')
}

const REGIONS = ['USA', 'World', 'USA, Europe', 'Europe', 'Japan', 'Japan, USA']

/**
 * The names to try for a ROM file, most likely first: the file's own name ("Game (USA) (Rev 1)"), the name with its
 * first tag only ("Game (USA)"), then, for a file with no region tag, the cleaned title with the common regions.
 */
export function thumbnailNames(fileName: string, isDirectory = false): string[] {
  const stem = isDirectory ? fileName : stemOf(fileName)
  // "Game (USA) (Disc 1)" and a ".m3u" of the same game share the art of "Game (USA)".
  const withoutDisc = stem.replace(/\s*\((Disc|Disk|CD|Side)\s*[^)]*\)/gi, '').trim()
  const { title, tags } = cleanRomTitle(stem, false)
  const names = [stem, withoutDisc]
  const firstTag = stem.match(/^[^([]*\([^)]*\)/)
  if (firstTag) names.push(firstTag[0].trim())
  const hasRegion = tags.some((t) =>
    REGIONS.some((r) => t.split(',')[0].trim() === r.split(',')[0])
  )
  if (!hasRegion) for (const region of REGIONS) names.push(`${title} (${region})`)
  return [...new Set(names.map((n) => n.trim()).filter(Boolean))]
}

/** The image URLs to try for a ROM, or none when the system has no thumbnails folder. */
export function thumbnailUrls(
  systemId: string,
  fileName: string,
  kind: ThumbnailKind = 'Named_Boxarts',
  isDirectory = false
): string[] {
  const system = LIBRETRO_SYSTEMS[systemId]
  if (!system) return []
  const names = thumbnailNames(fileName, isDirectory).map((n) =>
    encodeURIComponent(thumbnailName(n))
  )
  const repository = encodeURIComponent(system.replace(/ /g, '_'))
  return [
    ...names.map(
      (name) =>
        `https://raw.githubusercontent.com/libretro-thumbnails/${repository}/master/${kind}/${name}.png`
    ),
    `https://thumbnails.libretro.com/${encodeURIComponent(system)}/${kind}/${names[0]}.png`
  ]
}
