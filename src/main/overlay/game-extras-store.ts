import { readFileSync } from 'fs'
import { promises as fs } from 'fs'
import { dirname } from 'path'
import { FRAME_LIMIT_MAX } from '../../shared/overlay-extras'

/**
 * The overlay's per-game memory (userData\overlay\game-extras.json): the frame rate limit picked for each game and
 * the RivaTuner profile (exe) it was written to, so it is put on again when the game starts and taken off the right
 * profile when the game's exe turns out to be another one. Keys are PlayOut game ids, or 'exe:<lower-case exe>' for
 * programs PlayOut did not start.
 *
 * It also remembers every exe a "Sync FPS + refresh" limit was written to (key '$synced'), so turning sync off takes
 * those limits off again, even after a restart or with no game running.
 *
 * Limits are on only while their game's session runs: '$on' holds every exe a limit is written to right now (taken
 * off at the session's end, or at the next start after a crash). '$autoHdr' holds the overlay's Auto HDR choice
 * (`want`, put on at each session's start) and, while PlayOut's change is in effect, Windows' own value (`before`,
 * put back at the session's end or after a crash). A file from before '$version' 2 left every game's limit on by
 * design: each one is read as on, so the next start takes them off.
 */

export interface GameExtras {
  /** 0 = unlimited. */
  frameLimit: number
  /** The RivaTuner profile it was written to, e.g. 'Game.exe'. */
  exe: string
}

/** The overlay's Auto HDR choice and, while it is in effect, Windows' own value before it (null: not set). */
export interface AutoHdrRecord {
  want: boolean | null
  before?: boolean | null
}

export interface GameExtrasStore {
  get(key: string): GameExtras | null
  set(key: string, value: GameExtras | null): Promise<void>
  /** The exe a sync limit was last written to for this key, or null. */
  getSynced(key: string): string | null
  /** Record (or with null forget) the exe a sync limit was written to. */
  setSynced(key: string, exe: string | null): Promise<void>
  /** Every [key, exe] a sync limit is still on. */
  allSynced(): [string, string][]
  /** The exe a limit of this key is written to right now (during its session), or null. */
  getOn(key: string): string | null
  /** Record (or with null forget) the exe a limit is on in right now. */
  setOn(key: string, exe: string | null): Promise<void>
  /** Every [key, exe] a limit is still on in (a crash left them when no session runs). */
  allOn(): [string, string][]
  autoHdr(): AutoHdrRecord
  setAutoHdr(record: AutoHdrRecord): Promise<void>
  /** Forget the frame limits (the power helper was removed and put every profile back); Auto HDR stays. */
  clear(): Promise<void>
}

/** The file's key for the sync record (never a game key: game ids are not this, and exe keys start with 'exe:'). */
export const SYNCED_KEY = '$synced'
export const ON_KEY = '$on'
export const AUTO_HDR_KEY = '$autoHdr'
export const VERSION_KEY = '$version'
/** 2: limits are on only during their game's session ('$on'). Before, they stayed in the games' profiles. */
const VERSION = 2
const RESERVED = new Set([SYNCED_KEY, ON_KEY, AUTO_HDR_KEY, VERSION_KEY])
// eslint-disable-next-line no-control-regex -- control characters cannot be in a file name
const EXE = /^[^\\/:*?"<>|\x00-\x1f]{1,260}$/

const KEY = /^.{1,300}$/s

function valid(v: unknown): v is GameExtras {
  if (typeof v !== 'object' || v === null) return false
  const o = v as Record<string, unknown>
  return (
    typeof o.frameLimit === 'number' &&
    Number.isInteger(o.frameLimit) &&
    o.frameLimit >= 0 &&
    o.frameLimit <= FRAME_LIMIT_MAX &&
    typeof o.exe === 'string' &&
    o.exe.length > 0 &&
    o.exe.length <= 260
  )
}

interface Loaded {
  entries: Map<string, GameExtras>
  synced: Map<string, string>
  on: Map<string, string>
  autoHdr: AutoHdrRecord
}

function exeMap(v: unknown, into: Map<string, string>): void {
  if (typeof v === 'object' && v !== null && !Array.isArray(v))
    for (const [k, exe] of Object.entries(v as Record<string, unknown>))
      if (KEY.test(k) && typeof exe === 'string' && EXE.test(exe)) into.set(k, exe)
}

function autoHdrOf(v: unknown): AutoHdrRecord {
  if (typeof v !== 'object' || v === null || Array.isArray(v)) return { want: null }
  const o = v as Record<string, unknown>
  const want = typeof o.want === 'boolean' ? o.want : null
  if (!('before' in o)) return { want }
  return { want, before: typeof o.before === 'boolean' ? o.before : null }
}

/** The file's entries that are well formed; a missing or malformed file reads as empty. */
function load(file: string): Loaded {
  const out: Loaded = {
    entries: new Map(),
    synced: new Map(),
    on: new Map(),
    autoHdr: { want: null }
  }
  let raw: unknown
  try {
    raw = JSON.parse(readFileSync(file, 'utf8'))
  } catch {
    return out
  }
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return out
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (k === SYNCED_KEY) exeMap(v, out.synced)
    else if (k === ON_KEY) exeMap(v, out.on)
    else if (k === AUTO_HDR_KEY) out.autoHdr = autoHdrOf(v)
    else if (KEY.test(k) && valid(v)) out.entries.set(k, { frameLimit: v.frameLimit, exe: v.exe })
  }
  if ((raw as Record<string, unknown>)[VERSION_KEY] !== VERSION)
    for (const [k, e] of out.entries) if (e.frameLimit > 0 && !out.on.has(k)) out.on.set(k, e.exe)
  return out
}

export function createGameExtrasStore(file: string): GameExtrasStore {
  let loaded: Loaded | null = null
  const data = (): Loaded => (loaded ??= load(file))
  const all = (): Map<string, GameExtras> => data().entries
  let queue: Promise<void> = Promise.resolve()

  /** Write the whole file atomically (a temp file renamed over it), one write at a time. */
  function save(): Promise<void> {
    const { synced, on, autoHdr } = data()
    const text = JSON.stringify(
      {
        [VERSION_KEY]: VERSION,
        ...Object.fromEntries(all()),
        ...(synced.size ? { [SYNCED_KEY]: Object.fromEntries(synced) } : {}),
        ...(on.size ? { [ON_KEY]: Object.fromEntries(on) } : {}),
        ...(autoHdr.want !== null || 'before' in autoHdr ? { [AUTO_HDR_KEY]: autoHdr } : {})
      },
      null,
      2
    )
    const work = async (): Promise<void> => {
      await fs.mkdir(dirname(file), { recursive: true })
      const tmp = `${file}.${process.pid}.tmp`
      await fs.writeFile(tmp, text)
      await fs.rename(tmp, file)
    }
    const next = queue.then(work, work)
    queue = next.catch(() => undefined)
    return next
  }

  /** Record (or with null forget) an exe under a key in one of the exe maps. */
  async function setIn(map: Map<string, string>, key: string, exe: string | null): Promise<void> {
    if (!KEY.test(key) || RESERVED.has(key)) throw new Error('Not a game key')
    if (exe !== null && !EXE.test(exe)) throw new Error('Not a program name')
    if (exe === null) {
      if (!map.has(key)) return
      map.delete(key)
    } else {
      if (map.get(key) === exe) return
      map.set(key, exe)
    }
    await save()
  }

  return {
    get(key) {
      const v = all().get(key)
      return v ? { ...v } : null
    },
    getSynced(key) {
      return data().synced.get(key) ?? null
    },
    setSynced(key, exe) {
      return setIn(data().synced, key, exe)
    },
    allSynced() {
      return [...data().synced]
    },
    getOn(key) {
      return data().on.get(key) ?? null
    },
    setOn(key, exe) {
      return setIn(data().on, key, exe)
    },
    allOn() {
      return [...data().on]
    },
    autoHdr() {
      return { ...data().autoHdr }
    },
    async setAutoHdr(record) {
      const next: AutoHdrRecord = { want: typeof record.want === 'boolean' ? record.want : null }
      if ('before' in record && record.before !== undefined)
        next.before = typeof record.before === 'boolean' ? record.before : null
      const d = data()
      if (JSON.stringify(next) === JSON.stringify(d.autoHdr)) return
      d.autoHdr = next
      await save()
    },
    async clear() {
      const d = data()
      if (!d.entries.size && !d.synced.size && !d.on.size) return
      d.entries.clear()
      d.synced.clear()
      d.on.clear()
      await save()
    },
    async set(key, value) {
      if (!KEY.test(key) || RESERVED.has(key)) throw new Error('Not a game key')
      if (value !== null && !valid(value)) throw new Error('Not a valid frame limit')
      const map = all()
      if (value === null) {
        if (!map.has(key)) return
        map.delete(key)
      } else map.set(key, { frameLimit: value.frameLimit, exe: value.exe })
      await save()
    }
  }
}
