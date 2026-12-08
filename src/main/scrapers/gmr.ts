// Game Mag Ratings (https://neurocontrarian.github.io/game-mag-ratings/, by neurocontrarian): period magazine review
// scores of console and computer games, from UVL (uvlist.net and its contributors, adapted, CC BY-NC 4.0). Its "Final
// Score" is the review score of ROM games (review-scores.ts), IGDB's rating being the backup when it has none.
//
// The site is one static JSON file (data/uvl.json, about 8 MB). It is downloaded into userData/gmr-cache only when a
// review-scores pass has ROM games to look up, revalidated (ETag / If-Modified-Since) at most once a day, and turned
// into a compact index (platform + normalised title, alternative names included); the file's text and its parsed
// object are let go at once, the index after a quiet spell (or when the window is parked).
//
// The Final Score is the site's own, in its default Metacritic mode ('replace'): a table row is one (platform, name,
// release date); when it has fewer than `minReviews` magazine reviews and a Metacritic one, Metacritic's score alone
// counts, else the magazine reviews alone; Final Score = (average + median) / 2 of the scores counted.
//
// Matching is conservative (a wrong score is worse than none): the game's title (the user's override first), with a
// No-Intro "Name, The - Subtitle" article moved to the front, must equal a name or an alternative name of a row on one
// of the game's GMR platforms once normalised; then with roman numerals read as numbers; then without edition words.
// Two different games sharing that key is no match, nor is a same-named row released more than three years away.
import { GMR_DATA_URL } from '../../shared/gmr'
import type { Game } from '../../shared/types'
import type { Logger } from '../logger'
import { cachedFetch } from '../recomp/http-cache'
import { cleanRomTitle } from '../util/text'
import { normalizeTitle, stripEdition } from './hltb'
import { platformKeyForGame } from './platform-ids'

export { GMR_DATA_URL, GMR_SITE_URL } from '../../shared/gmr'
/** The data file is revalidated (ETag / If-Modified-Since) at most this often. */
export const GMR_REVALIDATE_MS = 24 * 60 * 60 * 1000
/** The index is let go after this long without a lookup. */
export const GMR_IDLE_MS = 10 * 60 * 1000
/** No new download attempt this long after one failed. */
export const GMR_RETRY_AFTER_FAILURE_MS = 30 * 60 * 1000
/** A same-named row released further from the game's year than this is another game (a remake, a port years later). */
export const GMR_MAX_YEAR_GAP = 3
const DOWNLOAD_TIMEOUT_MS = 180_000

/** The part of uvl.json read here (everything else is ignored). */
export interface GmrData {
  platforms: [string, string][]
  names: string[]
  altnames: string[]
  games: { id: number[]; n: number[]; p: number[]; d: (number | null)[]; y: (number | null)[] }
  reviews: { off: number[]; m: number[]; s: number[] }
  alt?: Record<string, number[]>
  aggregators?: number[]
  minReviews?: number
}

/** One table row of the site (platform, name, release date) with its Final Score. */
export interface GmrRow {
  /** The row's GMR platform name ('SNES', 'Mega Drive'). */
  platform: string
  /** Index into `names` (tells two different games of one key apart). */
  name: number
  year?: number
  /** (average + median) / 2, unrounded (0-100). */
  score: number
  /** Reviews counted. */
  count: number
  /** The uvlist.net id of the row's first game. */
  uvlId: number
}

export interface GmrIndex {
  /** `${gmrPlatform}|${tier}:${key}` -> rows; tier 'e' exact, 'r' roman numerals as numbers, 's' edition-stripped. */
  byKey: Map<string, { row: GmrRow; primary: boolean }[]>
  rows: number
}

export interface GmrSource {
  /** The index, downloading or revalidating the data when due; null when it could not be read (nothing stamped). */
  get(): Promise<GmrIndex | null>
  /** Let the index go now (the window is parked); the next get() reads the cached file again. */
  trim(): void
  dispose(): void
}

/**
 * PlayOut system id -> GMR platforms, the preferred first. Every id is listed (no aliases are resolved); systems GMR
 * does not have are left out and go straight to IGDB.
 */
export const GMR_PLATFORMS: Readonly<Record<string, readonly string[]>> = (() => {
  const table: [string[], string[]][] = [
    [['nes', 'famicom'], ['NES']],
    [['fds'], ['Famicom Disk System']],
    [['snes', 'sfc', 'snesna'], ['SNES']],
    [['n64', 'n64dd'], ['N64']],
    [['gc'], ['GameCube']],
    [['wii'], ['Wii']],
    [['wiiu'], ['Wii U']],
    [['switch'], ['Switch']],
    [['switch2'], ['Switch 2']],
    [['gb', 'sgb'], ['GB']],
    [['gbc'], ['GBC', 'GB']],
    [['gba'], ['GBA']],
    [['nds'], ['Nintendo DS']],
    [['n3ds'], ['3DS']],
    [['virtualboy'], ['Virtual Boy']],
    [['mastersystem', 'mark3'], ['Master System']],
    [['sg-1000', 'multivision'], ['SG-1000']],
    [['genesis', 'megadrive', 'megadrivejp'], ['Mega Drive']],
    [['segacd', 'megacd', 'megacdjp'], ['Mega-CD']],
    [['sega32x', 'sega32xjp', 'sega32xna'], ['32X']],
    [['saturn', 'saturnjp'], ['Saturn']],
    [['dreamcast'], ['Dreamcast']],
    [['gamegear'], ['Game Gear']],
    [['psx'], ['PS']],
    [['ps2'], ['PS2']],
    [['ps3'], ['PS3']],
    [['ps4'], ['PS4']],
    [['ps5'], ['PS5']],
    [['psp'], ['PSP']],
    [['psvita'], ['PS Vita']],
    [['xbox'], ['Xbox']],
    [['xbox360'], ['X360']],
    [['xboxone'], ['Xbox One']],
    [['pcengine', 'tg16'], ['PC Engine']],
    [['pcenginecd', 'tg-cd'], ['PC Engine CD']],
    [['supergrafx'], ['Supergrafx', 'PC Engine']],
    [['pcfx'], ['PC-FX']],
    [['neogeo'], ['Neo-Geo', 'Arcade']],
    [['neogeocd', 'neogeocdjp'], ['Neo-Geo']],
    [['ngp', 'ngpc'], ['Neo Geo Pocket Color']],
    [
      ['arcade', 'mame', 'mame-advmame', 'fba', 'fbneo'],
      ['Arcade', 'Neo-Geo']
    ],
    [
      [
        'cps',
        'cps1',
        'cps2',
        'cps3',
        'model2',
        'model3',
        'naomi',
        'naomi2',
        'naomigd',
        'atomiswave',
        'stv',
        'triforce',
        'type-x',
        'consolearcade',
        'pcarcade',
        'daphne',
        'laserdisc'
      ],
      ['Arcade']
    ],
    [['atari2600'], ['Atari 2600']],
    [['atari5200'], ['Atari 5200']],
    [['atari7800'], ['Atari 7800']],
    [['atari800', 'atarixe'], ['Atari 400/800']],
    [['atarijaguar', 'atarijaguarcd'], ['Jaguar']],
    [['atarilynx'], ['Lynx']],
    [['atarist'], ['Atari ST', 'Atari Falcon']],
    [['3do'], ['3DO']],
    [['colecovision'], ['ColecoVision']],
    [['adam'], ['Coleco Adam']],
    [['intellivision'], ['Intellivision']],
    [['vectrex'], ['Vectrex']],
    [
      ['odyssey2', 'videopac'],
      ['Odyssey2', 'G7400']
    ],
    [['arcadia'], ['Arcadia 2001']],
    [['astrocde'], ['Astrocade']],
    [['cdimono1'], ['CD-I']],
    [['wonderswan'], ['WonderSwan']],
    [['wonderswancolor'], ['WonderSwan Color', 'WonderSwan']],
    [['gamecom'], ['Tiger Game.COM']],
    [['ngage', 'symbian'], ['N-Gage']],
    [['j2me'], ['Mobile']],
    [['android', 'androidgames'], ['Android']],
    [
      ['amiga', 'amiga600'],
      ['Amiga', 'Amiga AGA']
    ],
    [['amiga1200'], ['Amiga AGA', 'Amiga']],
    [['amigacd32'], ['Amiga CD32']],
    [['amstradcpc'], ['Amstrad CPC']],
    [['apple2'], ['Apple II']],
    [['apple2gs'], ['Apple IIGS']],
    [['archimedes'], ['Archimedes']],
    [['bbcmicro'], ['BBC']],
    [['electron'], ['Electron']],
    [['c64'], ['C64', 'C128']],
    [['plus4'], ['C16/Plus4']],
    [['vic20'], ['VIC-20']],
    [['coco'], ['Tandy Coco']],
    [['trs-80'], ['TRS-80']],
    [['dragon32', 'tanodragon'], ['Dragon32']],
    [['fmtowns'], ['FM Towns']],
    [['msx', 'msx1'], ['MSX']],
    [
      ['msx2', 'msxturbor'],
      ['MSX2', 'MSX']
    ],
    [['oric'], ['Oric']],
    [['samcoupe'], ['SAM']],
    [['moto', 'to8'], ['Thomson']],
    [['ti99'], ['TI99']],
    [['zx81'], ['ZX 81']],
    [['zxspectrum'], ['ZX Spectrum']],
    [['dos'], ['MS-DOS']],
    [['windows3x'], ['Win3.1']],
    [['macintosh'], ['Mac OS Classic']]
  ]
  const out: Record<string, readonly string[]> = {}
  for (const [ids, platforms] of table) for (const id of ids) out[id] = platforms
  return out
})()

const GMR_PLATFORM_NAMES = new Set(Object.values(GMR_PLATFORMS).flat())

/** A hack, homebrew, unlicensed or pirate dump: never shown the original game's magazine score. */
const HACK_WORD = /\b(?:hack|homebrew|aftermarket|pirate|unl)\b/i
/** GoodTools' hack flags: [h], [h1], [h1C], [hI], [hM04] (lower-case h; "HK" is Hong Kong). */
const HACK_FLAG = /^h(?:\d+[A-Za-z]*\d*|[A-Z][A-Za-z0-9]*)?$/

function isHack(tags: unknown): boolean {
  return String(tags ?? '')
    .split(',')
    .map((t) => t.trim())
    .some((t) => HACK_WORD.test(t) || HACK_FLAG.test(t))
}

function titleOf(game: Game): string {
  return game.user?.titleOverride?.trim() || game.title?.trim() || ''
}

function yearOf(releaseDate: string | undefined): number | undefined {
  const m = releaseDate?.match(/^(\d{4})/)
  return m ? Number.parseInt(m[1]!, 10) : undefined
}

/** Roman numerals as numbers, word by word; never "x" ("Mega Man X" is not "Mega Man 10") nor "i". */
const ROMAN: Record<string, string> = {
  ii: '2',
  iii: '3',
  iv: '4',
  v: '5',
  vi: '6',
  vii: '7',
  viii: '8',
  ix: '9'
}

export function romanNumbers(normalized: string): string {
  return normalized
    .split(' ')
    .map((w) => ROMAN[w] ?? w)
    .join(' ')
}

type Tier = 'e' | 'r' | 's'
const TIERS: readonly Tier[] = ['e', 'r', 's']

function keyOf(tier: Tier, title: string): string {
  const e = normalizeTitle(title)
  if (!e) return ''
  return tier === 'e' ? e : tier === 'r' ? romanNumbers(e) : stripEdition(e)
}

/** The site's median: numeric order; an even count gives the mean of the two middle values. */
function median(sorted: readonly number[]): number {
  const n = sorted.length
  const h = n >> 1
  return n % 2 ? sorted[h]! : (sorted[h - 1]! + sorted[h]!) / 2
}

/** Final Score = (average + median) / 2 of the scores counted; undefined for none. */
export function gmrFinalScore(scores: readonly number[]): number | undefined {
  if (!scores.length) return undefined
  const a = [...scores].sort((x, y) => x - y)
  const avg = a.reduce((s, v) => s + v, 0) / a.length
  return (avg + median(a)) / 2
}

/** Throws when the file does not look like the site's data (a broken download counts as a failure). */
function checkData(data: GmrData): void {
  const ok =
    !!data &&
    Array.isArray(data.platforms) &&
    Array.isArray(data.names) &&
    Array.isArray(data.altnames) &&
    !!data.games &&
    Array.isArray(data.games.id) &&
    Array.isArray(data.games.n) &&
    Array.isArray(data.games.p) &&
    Array.isArray(data.games.d) &&
    Array.isArray(data.games.y) &&
    !!data.reviews &&
    Array.isArray(data.reviews.off) &&
    Array.isArray(data.reviews.m) &&
    Array.isArray(data.reviews.s) &&
    data.reviews.off.length === data.games.id.length + 1
  if (!ok) throw new Error('the Game Mag Ratings data is not in the expected format')
}

/** The site's table rows with their games (indexes into `games`). */
function rowsWithGames(data: GmrData): { row: GmrRow; games: number[] }[] {
  checkData(data)
  const g = data.games
  const r = data.reviews
  const minRev = data.minReviews || 3
  const isMeta = new Set(data.aggregators ?? [])
  const groups = new Map<string, number[]>()
  for (let i = 0; i < g.id.length; i++) {
    // The site's row: (platform, name, release date); every unknown date is one value.
    const key = `${g.p[i]}|${g.n[i]}|${g.d[i] ?? 'null'}`
    const list = groups.get(key)
    if (list) list.push(i)
    else groups.set(key, [i])
  }
  const out: { row: GmrRow; games: number[] }[] = []
  for (const games of groups.values()) {
    const mags: number[] = []
    const metas: number[] = []
    for (const i of games)
      for (let k = r.off[i]!; k < r.off[i + 1]!; k++) {
        const score = r.s[k]
        if (typeof score !== 'number') continue
        ;(isMeta.has(r.m[k]!) ? metas : mags).push(score)
      }
    // 'replace': fewer than minReviews magazine reviews and a Metacritic one -> Metacritic alone; else magazines only.
    const counted = metas.length && mags.length < minRev ? metas : mags
    const score = gmrFinalScore(counted)
    if (score === undefined) continue
    const first = games[0]!
    const platform = data.platforms[g.p[first]!]?.[0]
    if (typeof platform !== 'string') continue
    const year = g.y[first]
    out.push({
      row: {
        platform,
        name: g.n[first]!,
        ...(typeof year === 'number' && year > 0 ? { year } : {}),
        score,
        count: counted.length,
        uvlId: g.id[first]!
      },
      games
    })
  }
  return out
}

/** The site's table rows (platform, name, release date) with their Final Scores ('replace' Metacritic mode). */
export function gmrRows(data: GmrData): GmrRow[] {
  return rowsWithGames(data).map((r) => r.row)
}

/** The lookup index of the rows on the platforms PlayOut maps (the caller drops the parsed data afterwards). */
export function buildGmrIndex(data: GmrData): GmrIndex {
  const byKey = new Map<string, { row: GmrRow; primary: boolean }[]>()
  let rows = 0
  const add = (
    platform: string,
    title: string | undefined,
    row: GmrRow,
    primary: boolean
  ): void => {
    if (typeof title !== 'string' || !title) return
    for (const tier of TIERS) {
      const key = keyOf(tier, title)
      if (!key) continue
      const k = `${platform}|${tier}:${key}`
      const list = byKey.get(k)
      if (!list) byKey.set(k, [{ row, primary }])
      else if (!list.some((h) => h.row === row && h.primary === primary))
        list.push({ row, primary })
    }
  }
  for (const { row, games } of rowsWithGames(data)) {
    if (!GMR_PLATFORM_NAMES.has(row.platform)) continue
    rows++
    add(row.platform, data.names[row.name], row, true)
    for (const i of games)
      for (const a of data.alt?.[String(i)] ?? []) add(row.platform, data.altnames[a], row, false)
  }
  return { byKey, rows }
}

/** The GMR platforms of a game, the preferred first; [] when unmapped. */
export function gmrPlatformsFor(
  game: Pick<Game, 'source' | 'platformId' | 'extra'>
): readonly string[] {
  return (
    GMR_PLATFORMS[platformKeyForGame(game)] ??
    GMR_PLATFORMS[
      String(game.platformId ?? '')
        .trim()
        .toLowerCase()
    ] ??
    []
  )
}

/** Whether a game takes Game Mag Ratings' Final Score: a ROM game of a mapped platform, not a hack, not a host's. */
export function gmrEligible(game: Game): boolean {
  return (
    game.source === 'rom' &&
    !game.remote &&
    !game.extra?.recompOnly &&
    !isHack(game.extra?.tags) &&
    !!titleOf(game) &&
    gmrPlatformsFor(game).length > 0
  )
}

/**
 * The titles a game is looked up by: its title (the user's override first); with a No-Intro article moved to the front
 * ("Legend of Zelda, The - A Link to the Past" -> "The Legend of Zelda - A Link to the Past"); without ROM tags (an
 * override that still carries "(USA)").
 */
export function gmrTitleVariants(title: string): string[] {
  const t = title.trim()
  if (!t) return []
  const out = new Set<string>([t])
  const moved = t.replace(/^(.+?),\s*(The|A|An)\b(\s+-\s+.*|:.*)?$/i, '$2 $1$3')
  out.add(moved)
  for (const v of [t, moved]) {
    const cleaned = cleanRomTitle(v, false).title
    if (cleaned) out.add(cleaned)
  }
  return [...out]
}

/** Of a title's rows: the one of the game's year (within GMR_MAX_YEAR_GAP), else the one with the most reviews. */
function pickRow(rows: readonly GmrRow[], year: number | undefined): GmrRow | null {
  const list = [...new Set(rows)]
  if (!list.length) return null
  if (year === undefined) {
    return list.reduce((best, r) =>
      r.count > best.count || (r.count === best.count && (r.year ?? 9999) < (best.year ?? 9999))
        ? r
        : best
    )
  }
  const gap = (r: GmrRow): number => (r.year === undefined ? Infinity : Math.abs(r.year - year))
  const best = list.reduce((b, r) =>
    gap(r) < gap(b) || (gap(r) === gap(b) && r.count > b.count) ? r : b
  )
  if (best.year !== undefined && gap(best) > GMR_MAX_YEAR_GAP) return null
  return best
}

/** The game's row in the index, or null (no row, two different games of that title, or another year's game). */
export function matchGmr(game: Game, index: GmrIndex): GmrRow | null {
  const platforms = gmrPlatformsFor(game)
  const variants = gmrTitleVariants(titleOf(game))
  if (!platforms.length || !variants.length) return null
  const year = yearOf(game.metadata?.releaseDate)
  // A looser tier only when a stricter one found nothing on any of the game's platforms. A platform whose rows of the
  // title are all of another era (another game of that name) passes to the game's next platform (a GBC game listed
  // under GB), never to a looser tier.
  for (const tier of TIERS) {
    const keys = [...new Set(variants.map((v) => keyOf(tier, v)).filter(Boolean))]
    if (!keys.length) continue
    let found = false
    for (const platform of platforms) {
      let hits = keys.flatMap((k) => index.byKey.get(`${platform}|${tier}:${k}`) ?? [])
      if (!hits.length) continue
      found = true
      const names = new Set(hits.map((h) => h.row.name))
      if (names.size > 1) {
        // Two different games share the title: only a game whose own name it is (not an alternative name) is taken.
        const primary = new Set(hits.filter((h) => h.primary).map((h) => h.row.name))
        if (primary.size !== 1) return null
        const [only] = primary
        hits = hits.filter((h) => h.row.name === only)
      }
      const row = pickRow(
        hits.map((h) => h.row),
        year
      )
      if (row) return row
    }
    if (found) return null
  }
  return null
}

/** The review-score record of a GMR row (rounded like every other score). */
export function gmrScoreRecord(
  row: GmrRow,
  nowIso: string,
  via: string
): {
  source: 'gmr'
  score: number
  count: number
  gmrUvlId: number
  via: string
  gmrAt: string
  updatedAt: string
} {
  return {
    source: 'gmr',
    score: Math.max(0, Math.min(100, Math.round(row.score))),
    count: row.count,
    gmrUvlId: row.uvlId,
    via,
    gmrAt: nowIso,
    updatedAt: nowIso
  }
}

/**
 * The data file through a conditional-GET cache in `dir`, as an index: downloaded only when asked for, revalidated
 * at most once a day, not asked again for half an hour after a failure, and let go after GMR_IDLE_MS without a call.
 */
export function createGmrSource(deps: {
  dir: string
  log: Logger
  now?: () => number
  fetch?: typeof fetch
  /** Tests: the parse, to count it. */
  build?: (data: GmrData) => GmrIndex
}): GmrSource {
  const now = deps.now ?? Date.now
  const build = deps.build ?? buildGmrIndex
  let index: GmrIndex | null = null
  let checkedAt = 0
  let failedAt = -Infinity
  let idle: ReturnType<typeof setTimeout> | null = null
  let inFlight: Promise<GmrIndex | null> | null = null
  let disposed = false
  /** Bumped by every release: a load that began before one hands its index to its own caller only, never keeps it. */
  let generation = 0

  function release(): void {
    index = null
    checkedAt = 0
    generation++
  }

  function armIdle(): void {
    if (idle) clearTimeout(idle)
    idle = setTimeout(() => {
      idle = null
      release()
    }, GMR_IDLE_MS)
    ;(idle as { unref?: () => void }).unref?.()
  }

  async function load(): Promise<GmrIndex | null> {
    if (index && now() - checkedAt < GMR_REVALIDATE_MS) return index
    if (now() - failedAt < GMR_RETRY_AFTER_FAILURE_MS) return index
    const started = generation
    try {
      const res = await cachedFetch(
        GMR_DATA_URL,
        { dir: deps.dir, log: deps.log, now, fetch: deps.fetch, timeoutMs: DOWNLOAD_TIMEOUT_MS },
        {
          maxAgeMs: GMR_REVALIDATE_MS,
          notFoundIsError: true,
          // Android's native fetch bridge: the body is large, allow it more than its default minute.
          headers: { 'x-playout-timeout': String(DOWNLOAD_TIMEOUT_MS) }
        }
      )
      if (disposed) return null
      // Let go (trim(): the window parked, the app paused) while it was read: the pass that asked gets this index, and
      // nothing keeps it after.
      const released = generation !== started
      // A stale copy used because the host could not be reached: served, and the host asked again after a while.
      if (res.from === 'offline') failedAt = now()
      const stamp =
        res.from === 'offline' ? now() - GMR_REVALIDATE_MS + GMR_RETRY_AFTER_FAILURE_MS : now()
      if (released || !index || res.from === 'network') {
        if (!res.body) throw new Error('empty answer')
        // The text and the parsed object go out of scope here; only the index is kept.
        const built = build(JSON.parse(res.body) as GmrData)
        deps.log.info(`Game Mag Ratings: ${built.rows} rows indexed (${res.from})`)
        if (released) return built
        index = built
      }
      checkedAt = stamp
      return index
    } catch (err) {
      failedAt = now()
      deps.log.warn(`Game Mag Ratings data could not be read: ${(err as Error).message}`)
      return index
    }
  }

  return {
    async get() {
      if (disposed) return null
      armIdle()
      if (!inFlight)
        inFlight = load().finally(() => {
          inFlight = null
        })
      return inFlight
    },
    trim() {
      if (idle) clearTimeout(idle)
      idle = null
      release()
    },
    dispose() {
      disposed = true
      if (idle) clearTimeout(idle)
      idle = null
      release()
    }
  }
}
