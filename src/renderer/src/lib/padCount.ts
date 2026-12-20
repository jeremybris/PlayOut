// How many controllers are plugged in, for split-screen's one player per controller (state/peerparty.ts). The browser
// lists every pad Windows or Linux shows it, and Steam Input adds a virtual pad of its own for each controller it
// handles, so one DualSense can be listed twice: once read directly and once as Steam's virtual Xbox pad. Those
// stand-ins are counted once.

/** Valve's vendor id with the product id of Steam's virtual gamepad (a real Steam Controller or Deck has others). */
const STEAM_VIRTUAL = /(?:vendor:\s*28de\s+product:\s*11ff|\b28de-11ff\b)/i
/** XInput pads, as Chromium names them on Windows ("Xbox 360 Controller (XInput STANDARD GAMEPAD)"). */
const XINPUT = /\bxinput\b/i

/**
 * The physical controllers among the pads the browser lists (their `Gamepad.id`). A Steam virtual pad (Valve 28de:11ff,
 * or one named "Steam Virtual Gamepad") and an XInput pad may both be Steam Input's stand-in for a controller also
 * read directly (a PlayStation or Switch pad), and on Windows a Steam virtual pad is an XInput pad no one can tell from
 * a real one. So the pads read directly and the possible stand-ins are matched one for one: the count is the larger
 * of the two groups. An Xbox pad next to a PlayStation pad without Steam counts as one too; split-screen starts two
 * players at least, so that only matters from three players on, where starting too few is safer than too many.
 */
export function countControllers(ids: readonly string[]): number {
  let direct = 0
  let standIns = 0
  for (const raw of ids) {
    const id = raw.trim()
    if (!id) continue
    if (STEAM_VIRTUAL.test(id) || /steam virtual gamepad/i.test(id) || XINPUT.test(id)) standIns++
    else direct++
  }
  return Math.max(direct, standIns)
}

type PadLike = Pick<Gamepad, 'id' | 'connected'>

/** The pads the browser lists now (none where it has no gamepad support). */
function browserPads(): ReadonlyArray<PadLike | null> {
  return typeof navigator !== 'undefined' && typeof navigator.getGamepads === 'function'
    ? navigator.getGamepads()
    : []
}

/** The ids of the pads connected now (navigator.getGamepads unless a list is given). */
export function connectedPadIds(list: ReadonlyArray<PadLike | null> = browserPads()): string[] {
  return list.filter((p): p is PadLike => !!p?.connected).map((p) => p.id)
}

/** How long split-screen waits for a controller press when the browser shows no pad yet. */
export const PAD_WAIT_MS = 6000
/** After the first pad shows, how long the others revealed by the same press get to show too. */
export const PAD_SETTLE_MS = 400
const PAD_POLL_MS = 100

/**
 * The connected pads' ids, waiting for them when there are none yet. Chromium hides every pad from a page until a
 * controller button has been pressed in it since it loaded, so a user who has only used the mouse sees none even with
 * four controllers plugged in. This polls until a pad shows (the press reveals them all), gives the rest PAD_SETTLE_MS
 * to show, and gives up after PAD_WAIT_MS with what it has (none: a PC with no controller).
 */
export async function waitForPads(
  options: {
    read?: () => string[]
    timeoutMs?: number
    settleMs?: number
    sleep?: (ms: number) => Promise<void>
  } = {}
): Promise<string[]> {
  const read = options.read ?? (() => connectedPadIds())
  const sleep = options.sleep ?? ((ms: number) => new Promise<void>((r) => setTimeout(r, ms)))
  const timeoutMs = options.timeoutMs ?? PAD_WAIT_MS
  let ids = read()
  for (let waited = 0; !ids.length && waited < timeoutMs; waited += PAD_POLL_MS) {
    await sleep(PAD_POLL_MS)
    ids = read()
  }
  if (!ids.length) return ids
  await sleep(options.settleMs ?? PAD_SETTLE_MS)
  const after = read()
  return after.length >= ids.length ? after : ids
}
