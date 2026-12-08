import { mkdtempSync, readFileSync, rmSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { Game } from '../../shared/types'
import {
  buildGmrIndex,
  createGmrSource,
  GMR_DATA_URL,
  GMR_PLATFORMS,
  GMR_REVALIDATE_MS,
  GMR_RETRY_AFTER_FAILURE_MS,
  gmrEligible,
  gmrFinalScore,
  gmrPlatformsFor,
  gmrRows,
  gmrScoreRecord,
  gmrTitleVariants,
  matchGmr,
  romanNumbers,
  type GmrData,
  type GmrIndex
} from './gmr'
import { gmrData, type GmrEntry as Entry } from './test-helpers'

const FIXTURE: Entry[] = [
  {
    name: 'Super Mario World',
    plat: 'SNES',
    d: 7629,
    y: 1990,
    reviews: [99, 99, 98, 98, 97, 83, 91, 96]
  },
  {
    name: 'Sonic the Hedgehog',
    plat: 'Mega Drive',
    d: 7843,
    y: 1991,
    reviews: [96, 98, 95, 95, 94, 97, 92, 90, 95, 100, 97, 90]
  },
  { name: 'Sonic the Hedgehog', plat: 'Mega Drive', d: 8705, y: 1993, reviews: [91] },
  {
    name: 'The Legend of Zelda: A Link to the Past',
    plat: 'SNES',
    d: 7980,
    y: 1991,
    reviews: [95, 96, 97],
    alt: ['ゼルダの伝説 神々のトライフォース', 'Zelda III']
  },
  // Two magazines and Metacritic: Metacritic alone counts.
  {
    name: 'Final Fantasy VI',
    plat: 'SNES',
    d: 8800,
    y: 1994,
    reviews: [90, 80],
    meta: 92,
    alt: ['Final Fantasy III']
  },
  // Three magazines and Metacritic: the magazines alone.
  { name: 'Mega Man X', plat: 'SNES', d: 8400, y: 1993, reviews: [90, 85, 80], meta: 50 },
  { name: 'Mega Man 10', plat: 'SNES', d: 8400, y: 1993, reviews: [10] },
  { name: 'Pokémon Red Version', plat: 'GB', d: 9600, y: 1996, reviews: [95, 94, 96] },
  {
    name: 'Street Fighter II: The World Warrior',
    plat: 'Arcade',
    d: 7700,
    y: 1991,
    reviews: [96, 97],
    alt: ['Street Fighter II']
  },
  // Two different games sharing an alternative name (neither is its own name).
  { name: 'Twin Game One', plat: 'SNES', d: 9000, y: 1994, reviews: [70], alt: ['Twin Game'] },
  { name: 'Twin Game Two', plat: 'SNES', d: 9100, y: 1994, reviews: [60], alt: ['Twin Game'] },
  // Metacritic alone.
  { name: 'Only Meta', plat: 'SNES', d: 9200, y: 1995, reviews: [], meta: 77 },
  // Same row twice (two uvlist ids of one release) and an undated pair.
  { name: 'Split Row', plat: 'SNES', d: 9300, y: 1995, reviews: [80] },
  { name: 'Split Row', plat: 'SNES', d: 9300, y: 1995, reviews: [60] },
  { name: 'No Date', plat: 'NES', d: null, y: 1987, reviews: [50] },
  { name: 'No Date', plat: 'NES', d: null, y: 1987, reviews: [70] },
  { name: 'No Date', plat: 'NES', d: 6000, y: 1986, reviews: [90] },
  { name: 'Ultimate Fighter Deluxe Edition', plat: 'SNES', d: 9400, y: 1995, reviews: [66] },
  { name: 'Windows Only', plat: 'Windows', d: 9400, y: 1995, reviews: [66] }
]

const data = (): GmrData => gmrData(FIXTURE)

function rom(title: string, platformId = 'snes', year?: number, over: Partial<Game> = {}): Game {
  return {
    id: `rom:${platformId}:${title}`,
    title,
    source: 'rom',
    externalId: `${platformId}/${title}.sfc`,
    platformId,
    metadataStatus: 'done',
    installed: true,
    metadata: year ? { releaseDate: `${year}-06-01` } : {},
    user: {},
    ...over
  } as unknown as Game
}

describe('Final Score', () => {
  it("is the site's (average + median) / 2", () => {
    expect(gmrFinalScore([90, 80, 70])).toBe(80)
    expect(gmrFinalScore([100, 90, 60, 50])).toBe(75)
    expect(gmrFinalScore([99, 83])).toBe(91)
    // Numeric order (not text order: 100 sorts after 9).
    expect(gmrFinalScore([100, 9, 50])).toBeCloseTo((53 + 50) / 2)
    expect(gmrFinalScore([])).toBeUndefined()
  })

  it("counts Metacritic alone under three magazine reviews, the magazines alone otherwise ('replace')", () => {
    const rows = gmrRows(data())
    const d = data()
    const row = (name: string): ReturnType<typeof gmrRows>[number] | undefined =>
      rows.find((r) => d.names[r.name] === name)
    expect(row('Final Fantasy VI')).toMatchObject({ score: 92, count: 1 })
    expect(row('Mega Man X')).toMatchObject({ score: 85, count: 3 })
    expect(row('Only Meta')).toMatchObject({ score: 77, count: 1 })
    expect(row('Super Mario World')).toMatchObject({ count: 8, year: 1990, platform: 'SNES' })
  })

  it('groups games of one (platform, name, date) into one row, undated ones together', () => {
    const d = data()
    const rows = gmrRows(d)
    const split = rows.filter((r) => d.names[r.name] === 'Split Row')
    expect(split).toHaveLength(1)
    expect(split[0]).toMatchObject({ score: 70, count: 2 })
    const noDate = rows.filter((r) => d.names[r.name] === 'No Date')
    expect(noDate.map((r) => r.count).sort()).toEqual([1, 2])
  })

  it('refuses data that is not the expected format', () => {
    const bad = data()
    bad.reviews.off.pop()
    expect(() => buildGmrIndex(bad)).toThrow()
    expect(() => buildGmrIndex({} as GmrData)).toThrow()
  })
})

describe('matching', () => {
  const index: GmrIndex = buildGmrIndex(data())

  it('finds a game by its name on its platform, alias system ids included', () => {
    expect(matchGmr(rom('Super Mario World'), index)).toMatchObject({ score: expect.any(Number) })
    expect(matchGmr(rom('Super Mario World', 'sfc'), index)?.count).toBe(8)
    expect(matchGmr(rom('Super Mario World', 'megadrive'), index)).toBeNull()
  })

  it("moves a No-Intro title's article to the front", () => {
    expect(gmrTitleVariants('Legend of Zelda, The - A Link to the Past')).toContain(
      'The Legend of Zelda - A Link to the Past'
    )
    expect(matchGmr(rom('Legend of Zelda, The - A Link to the Past'), index)?.count).toBe(3)
  })

  it('finds a game by an alternative name, on a second platform, and on arcade systems', () => {
    expect(matchGmr(rom('Final Fantasy III'), index)).toMatchObject({ score: 92 })
    expect(matchGmr(rom('Pokemon - Red Version', 'gbc'), index)).toMatchObject({ platform: 'GB' })
    expect(matchGmr(rom('Street Fighter II - The World Warrior', 'mame'), index)).toMatchObject({
      platform: 'Arcade'
    })
    expect(matchGmr(rom('Street Fighter II', 'fbneo'), index)).toMatchObject({ platform: 'Arcade' })
  })

  it('reads roman numerals as numbers, but never X as 10', () => {
    expect(romanNumbers('final fantasy vi')).toBe('final fantasy 6')
    expect(romanNumbers('mega man x')).toBe('mega man x')
    expect(matchGmr(rom('Final Fantasy 6'), index)).toMatchObject({ score: 92 })
    expect(matchGmr(rom('Mega Man X'), index)).toMatchObject({ score: 85 })
    expect(matchGmr(rom('Mega Man 10'), index)).toMatchObject({ score: 10 })
  })

  it('drops edition words only when nothing matches exactly', () => {
    expect(matchGmr(rom('Ultimate Fighter'), index)).toMatchObject({ score: 66 })
    expect(matchGmr(rom('Ultimate Fighter Deluxe Edition'), index)).toMatchObject({ score: 66 })
  })

  it('takes nothing when two different games share the title', () => {
    expect(matchGmr(rom('Twin Game'), index)).toBeNull()
  })

  it("takes the row of the game's year, else the most reviewed; none from years away", () => {
    expect(matchGmr(rom('Sonic the Hedgehog', 'megadrive', 1991), index)?.count).toBe(12)
    expect(matchGmr(rom('Sonic the Hedgehog', 'genesis', 1993), index)?.count).toBe(1)
    expect(matchGmr(rom('Sonic the Hedgehog', 'genesis'), index)?.count).toBe(12)
    expect(matchGmr(rom('Super Mario World', 'snes', 2001), index)).toBeNull()
    expect(matchGmr(rom('Super Mario World', 'snes', 1992), index)).not.toBeNull()
  })

  it("passes to the game's next platform when one has the title only from years away, never to a looser tier", () => {
    const eras = buildGmrIndex(
      gmrData([
        // Another game of the title, a decade earlier, on the game's first platform; its own row is under GB.
        { name: 'Pocket Quest', plat: 'GBC', d: 7300, y: 1989, reviews: [40] },
        { name: 'Pocket Quest', plat: 'GB', d: 10600, y: 1999, reviews: [88, 90, 92] },
        // Exact title only from years away; the edition-free (looser) title is of the game's year.
        { name: 'Far Game', plat: 'SNES', d: 7300, y: 1989, reviews: [40] },
        { name: 'Far Game Deluxe', plat: 'SNES', d: 9400, y: 1995, reviews: [90] }
      ])
    )
    expect(matchGmr(rom('Pocket Quest', 'gbc', 1999), eras)).toMatchObject({
      platform: 'GB',
      count: 3
    })
    expect(matchGmr(rom('Pocket Quest', 'gbc', 2010), eras)).toBeNull()
    expect(matchGmr(rom('Far Game', 'snes', 1995), eras)).toBeNull()
  })

  it('makes no empty keys (Japanese alternative names) and never matches an empty title', () => {
    expect([...index.byKey.keys()].some((k) => /\|[ers]:$/.test(k))).toBe(false)
    expect(matchGmr(rom(''), index)).toBeNull()
  })

  it('uses the title override', () => {
    const game = rom('SMW (USA)', 'snes', undefined, {
      user: { titleOverride: 'Super Mario World' }
    } as Partial<Game>)
    expect(matchGmr(game, index)?.count).toBe(8)
  })

  it('records a rounded score with its count and uvlist game', () => {
    const row = matchGmr(rom('Super Mario World'), index)!
    expect(gmrScoreRecord(row, '2026-01-01T00:00:00.000Z', 'title:x')).toEqual({
      source: 'gmr',
      score: Math.round(row.score),
      count: 8,
      gmrUvlId: 1000,
      via: 'title:x',
      gmrAt: '2026-01-01T00:00:00.000Z',
      updatedAt: '2026-01-01T00:00:00.000Z'
    })
  })
})

describe('eligibility', () => {
  it('takes ROM games of mapped platforms only, never hacks, recompilation cards or store games', () => {
    expect(gmrEligible(rom('Super Mario World'))).toBe(true)
    expect(gmrEligible(rom('Doom', 'windows'))).toBe(false)
    expect(gmrEligible(rom('Celeste Classic', 'pico8'))).toBe(false)
    expect(gmrEligible(rom('Zelda', 'n64', undefined, { extra: { recompOnly: 'zelda64' } }))).toBe(
      false
    )
    expect(gmrEligible(rom('Kaizo Mario', 'snes', undefined, { extra: { tags: 'Hack' } }))).toBe(
      false
    )
    expect(
      gmrEligible(rom('Super Mario World', 'snes', undefined, { extra: { tags: 'USA, h1C' } }))
    ).toBe(false)
    expect(
      gmrEligible(rom('Super Mario World', 'snes', undefined, { extra: { tags: 'USA, Unl' } }))
    ).toBe(false)
    expect(
      gmrEligible(rom('Super Mario World', 'snes', undefined, { extra: { tags: 'HK, Rev 1' } }))
    ).toBe(true)
    expect(gmrEligible(rom('Portal', 'steam', undefined, { source: 'steam' }))).toBe(false)
    expect(gmrPlatformsFor(rom('x', 'gbc'))).toEqual(['GBC', 'GB'])
  })

  it('maps only system ids PlayOut has to platforms Game Mag Ratings has', () => {
    const systems = JSON.parse(
      readFileSync(
        join(__dirname, '..', '..', '..', 'resources', 'systems', 'systems.json'),
        'utf8'
      )
    ) as { id: string }[] | { systems: { id: string }[] }
    const ids = new Set((Array.isArray(systems) ? systems : systems.systems).map((s) => s.id))
    // The site's platforms (data/uvl.json, 2026-12).
    const gmr = new Set(
      '32X|3DO|3DS|Amiga|Amiga AGA|Amiga CD32|Amstrad CPC|Amstrad PCW|Android|Apple II|Apple IIGS|Aquarius|Arcade|Arcadia 2001|Archimedes|Astrocade|Atari 2600|Atari 400/800|Atari 5200|Atari 7800|Atari Falcon|Atari ST|Atom|BBC|C128|C16/Plus4|C64|Camputers Lynx|CD-I|Coleco Adam|ColecoVision|Colour Genie|Commodore PET|Dragon32|Dreamcast|Electron|Enterprise|EXL 100|Famicom Disk System|FM Towns|G7400|Game Gear|GameCube|GB|GBA|GBC|Intellivision|Interact|Internet Only|iOS|Jaguar|Laser 200|Linux|Lynx|Mac OS Classic|Mac OS X|Master System|Mega Drive|Mega-CD|Memotech MTX|Mobile|MPF II|MS-DOS|MSX|MSX2|N-Gage|N64|Nascom|Neo Geo Pocket Color|Neo-Geo|NES|Nintendo DS|Odyssey2|Oric|PC Engine|PC Engine CD|PC-FX|PS|PS Vita|PS2|PS3|PS4|PS5|PSP|QL|SAM|Saturn|SG-1000|Sharp MZ|SNES|Sord M5|Supergrafx|Switch|Switch 2|Tandy Coco|Tatung Einstein|Thomson|TI99|Tiger Game.COM|TRS-80|Vectrex|VG5000|VIC-20|Virtual Boy|Wii|Wii U|Win3.1|Windows|WonderSwan|WonderSwan Color|WP|X360|Xbox|Xbox One|Xbox Series X|ZX 81|ZX Spectrum'.split(
        '|'
      )
    )
    expect(gmr.size).toBe(117)
    for (const [id, platforms] of Object.entries(GMR_PLATFORMS)) {
      expect(ids.has(id), id).toBe(true)
      for (const p of platforms) expect(gmr.has(p), `${id} -> ${p}`).toBe(true)
    }
  })
})

describe('createGmrSource', () => {
  const dirs: string[] = []
  afterEach(() => {
    for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
  })
  const log = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }
  const body = JSON.stringify(gmrData(FIXTURE))

  function setup(answer: (headers: Record<string, string>) => Response | Promise<Response>): {
    source: ReturnType<typeof createGmrSource>
    fetch: ReturnType<typeof vi.fn>
    build: ReturnType<typeof vi.fn>
    clock: { t: number }
  } {
    const dir = mkdtempSync(join(tmpdir(), 'gmr-'))
    dirs.push(dir)
    const clock = { t: Date.parse('2026-12-01T00:00:00Z') }
    const fetch = vi.fn(async (url: string, init?: RequestInit) => {
      expect(url).toBe(GMR_DATA_URL)
      return answer((init?.headers ?? {}) as Record<string, string>)
    })
    const build = vi.fn(buildGmrIndex)
    const source = createGmrSource({
      dir,
      log,
      now: () => clock.t,
      fetch: fetch as unknown as typeof globalThis.fetch,
      build
    })
    return { source, fetch, build, clock }
  }

  it('downloads once, keeps the index for a day, then revalidates without parsing again', async () => {
    const { source, fetch, build, clock } = setup((h) =>
      h['If-None-Match'] === '"v1"'
        ? new Response(null, { status: 304 })
        : new Response(body, { status: 200, headers: { etag: '"v1"' } })
    )
    const first = await source.get()
    expect(first?.rows).toBeGreaterThan(0)
    expect(fetch).toHaveBeenCalledTimes(1)
    expect(await source.get()).toBe(first)
    expect(fetch).toHaveBeenCalledTimes(1)
    clock.t += GMR_REVALIDATE_MS + 1
    expect(await source.get()).toBe(first)
    expect(fetch).toHaveBeenCalledTimes(2)
    expect(build).toHaveBeenCalledTimes(1)
    // Let go (the window parked): read again from the cached file, no request within the day.
    source.trim()
    const again = await source.get()
    expect(again?.rows).toBe(first?.rows)
    expect(fetch).toHaveBeenCalledTimes(2)
    expect(build).toHaveBeenCalledTimes(2)
    source.dispose()
  })

  it('answers null after a failure and does not ask again for half an hour', async () => {
    let fail = true
    const { source, fetch, clock } = setup(() => {
      if (fail) throw new TypeError('fetch failed')
      return new Response(body, { status: 200 })
    })
    expect(await source.get()).toBeNull()
    expect(await source.get()).toBeNull()
    expect(fetch).toHaveBeenCalledTimes(1)
    fail = false
    clock.t += GMR_RETRY_AFTER_FAILURE_MS + 1
    expect(await source.get()).not.toBeNull()
    expect(fetch).toHaveBeenCalledTimes(2)
    source.dispose()
  })

  it('serves a stale cached copy while the host cannot be reached', async () => {
    let fail = false
    const { source, clock } = setup(() => {
      if (fail) throw new TypeError('fetch failed')
      return new Response(body, { status: 200 })
    })
    expect(await source.get()).not.toBeNull()
    source.trim()
    fail = true
    clock.t += GMR_REVALIDATE_MS * 3
    expect((await source.get())?.rows).toBeGreaterThan(0)
    source.dispose()
  })

  it('never keeps an index whose download a trim (window parked, app paused) let go of', async () => {
    let release: () => void = () => {}
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    const { source, build } = setup(async () => {
      await gate
      return new Response(body, { status: 200 })
    })
    const pending = source.get()
    source.trim()
    release()
    // The pass that asked gets it...
    expect((await pending)?.rows).toBeGreaterThan(0)
    expect(build).toHaveBeenCalledTimes(1)
    // ...but it was not kept: the next pass builds it again (from the cached file).
    expect((await source.get())?.rows).toBeGreaterThan(0)
    expect(build).toHaveBeenCalledTimes(2)
    source.dispose()
  })

  it('counts a broken file as a failure', async () => {
    const { source } = setup(() => new Response('{"names": []}', { status: 200 }))
    expect(await source.get()).toBeNull()
    source.dispose()
  })
})
