import { ONLINE_TAGS, ONLINE_ALL } from './online-multiplayer'
import type { Game, LaunchResult } from './types'

/** The multiplayer services PeerParty can stand in for (README, "What it covers"). */
export type PeerPartyService =
  'steamworks' | 'eos' | 'playfab' | 'galaxy' | 'photon' | 'ugs' | 'demonware' | 'xbox'

export const PEERPARTY_SERVICE_LABELS: Record<PeerPartyService, string> = {
  steamworks: 'Steamworks',
  eos: 'Epic Online Services',
  playfab: 'PlayFab',
  galaxy: 'GOG Galaxy',
  photon: 'Photon',
  ugs: 'Unity Gaming Services',
  demonware: 'Demonware',
  xbox: 'Xbox app'
}

/** Why the PeerParty square is not offered for a game. */
export type PeerPartyBlock =
  | 'remote'
  | 'rom'
  | 'recomp'
  | 'not-installed'
  | 'no-folder'
  | 'competitive'
  | 'no-multiplayer'
  | 'anti-cheat'
  | 'anti-cheat-unknown'
  | 'no-exe'
  | 'no-service'

/**
 * Tags that block PeerParty: games whose online play is likely protected by server-side or kernel anti-cheat (Free to
 * Play, Competitive, eSports, MMO). A plain "PvP" tag does not block: many LAN-friendly games without anti-cheat carry
 * it (TowerFall, Spelunky 2, Age of Mythology); anti-cheat itself is found by the folder scan, Valve Anti-Cheat by
 * Steam's listing, and anti-cheat that leaves no files by PEERPARTY_KERNEL_ANTICHEAT.
 */
export const PEERPARTY_BLOCK_TAGS: readonly string[] = [
  'Free to Play',
  'Competitive',
  'eSports',
  ...ONLINE_TAGS.mmo!
]

/**
 * Games whose kernel anti-cheat leaves no file in their folder for the scan to find, by title: Activision's Ricochet,
 * in Call of Duty since 2019 (Modern Warfare, Modern Warfare II and III, Black Ops Cold War, 6 and 7, Vanguard, Warzone
 * and the Call of Duty HQ app). Not Call of Duty 4: Modern Warfare or Modern Warfare Remastered, which have none.
 */
export const PEERPARTY_KERNEL_ANTICHEAT: ReadonlyArray<{ name: string; title: RegExp }> = [
  {
    name: 'Ricochet',
    title:
      /^call of duty[®™]?(?:\s*hq)?$|^call of duty[®™]?:\s*(?:modern warfare[®™]?(?:\s*(?:ii|iii|2|3)[®™]?)?|black ops(?:[®™]?\s*(?:cold war|6|7))|vanguard|warzone(?:\s*\d+(?:\.0)?)?)\s*$/i
  }
]

/** The kernel anti-cheat a game's title is listed with (PEERPARTY_KERNEL_ANTICHEAT), else null. */
export function peerPartyKernelAntiCheat(title: string): string | null {
  const t = title.trim()
  return PEERPARTY_KERNEL_ANTICHEAT.find((k) => k.title.test(t))?.name ?? null
}

/**
 * An Xbox 360 game that Windows runs in its backward-compatibility emulator (an Xbox app package named
 * "Xbox360BackwardCompatibility…", started through EmuMenu.exe): not a PC game, so PeerParty cannot carry it.
 */
export function isXbox360BackwardCompatible(
  game: Pick<Game, 'source' | 'externalId'>,
  exe?: string | null
): boolean {
  if (game.source !== 'xbox') return false
  if (/xbox360backwardcompatib/i.test(game.externalId)) return true
  return !!exe && /(?:^|[\\/])emumenu\.exe$/i.test(exe)
}

/** Kept equal to renderer lib/localMultiplayer.ts LOCAL_MULTIPLAYER_TAGS (a renderer test checks it). */
export const PEERPARTY_LOCAL_TAGS: readonly string[] = [
  '4 Player Local',
  'Co-Op Campaign',
  'Local Co-Op',
  'Local Multiplayer',
  'Split Screen'
]

/** Tags (Steam tags, genres, tags; case-insensitive) that mark a game as multiplayer. */
export const PEERPARTY_MULTIPLAYER_TAGS: readonly string[] = [
  ...new Set([
    ...ONLINE_TAGS[ONLINE_ALL]!,
    ...PEERPARTY_LOCAL_TAGS,
    'Multiplayer',
    'Co-op',
    'LAN',
    'LAN Co-Op',
    'LAN PvP',
    'Online PvP',
    'Asynchronous Multiplayer'
  ])
]

const lowerTags = (game: Pick<Game, 'metadata'>): Set<string> =>
  new Set(
    [
      ...(game.metadata.steamTags?.tags ?? []),
      ...(game.metadata.genres ?? []),
      ...(game.metadata.tags ?? [])
    ].map((t) => t.trim().toLowerCase())
  )

/**
 * The blocking tags a game has (PEERPARTY_BLOCK_TAGS order), from its Steam tags, genres and tags alike, so a game
 * from another store whose genres say PvP or MMO is blocked too.
 */
export function peerPartyBlockTags(game: Pick<Game, 'metadata'>): string[] {
  const have = lowerTags(game)
  return PEERPARTY_BLOCK_TAGS.filter((t) => have.has(t.toLowerCase()))
}

/** Online or Local Multiplayer filter, a multiplayer/LAN tag, or LaunchBox's 2+ players. */
export function peerPartyHasMultiplayer(game: Pick<Game, 'metadata'>): boolean {
  const have = lowerTags(game)
  return (
    PEERPARTY_MULTIPLAYER_TAGS.some((t) => have.has(t.toLowerCase())) ||
    (game.metadata.localPlayers?.max ?? 0) >= 2
  )
}

/**
 * How a game is started through PeerParty: 'lan' plays one copy over the network (the L.A.N. Party square), 'split'
 * runs several copies on this PC in one shared window (split-screen, `--split-screen`), each joining the others over
 * PeerParty's LAN hook, which is why the same games qualify for both.
 */
export type PeerPartyMode = 'lan' | 'split'

/**
 * What a PeerParty session or progress is for: LAN play, split-screen, or Offline Mode (Settings > Library: every PC
 * game without anti-cheat starts through code-reviewer-x/PeerParty's build, internet play off). Offline Mode is never
 * a PeerPartyMode, so `playWithPeerParty` cannot start it; Play does (main/ipc/handlers.ts launchGame).
 */
export type PeerPartySessionMode = PeerPartyMode | 'offline'

/** What the game page asks of `playWithPeerParty`. `pads`: the controllers connected now (split-screen only). */
export interface PeerPartyPlayOptions {
  mode: PeerPartyMode
  pads?: number
}

/** The most players PeerParty's split-screen runs (2.0: `--instances 1..16`). */
export const PEERPARTY_MAX_PLAYERS = 16
/** Split-screen always starts at least this many copies (one controller or none: player 1 plays on keyboard and mouse). */
export const SPLIT_SCREEN_MIN_PLAYERS = 2

/** The most split-screen players for a game: its known local maximum (2 or more) when it has one, else 16. */
export function splitScreenMaxPlayers(game: Pick<Game, 'metadata'>): number {
  const max = game.metadata.localPlayers?.max
  return typeof max === 'number' && Number.isFinite(max) && max >= SPLIT_SCREEN_MIN_PLAYERS
    ? Math.min(PEERPARTY_MAX_PLAYERS, Math.floor(max))
    : PEERPARTY_MAX_PLAYERS
}

/**
 * The automatic split-screen set-up: one player per connected controller, at least 2 and at most the game's maximum
 * (splitScreenMaxPlayers). `keyboardMouse`: player 1 keeps the keyboard and mouse unless every player has a pad.
 */
export function splitScreenPlan(
  pads: number,
  game: Pick<Game, 'metadata'>
): { players: number; keyboardMouse: boolean } {
  const n = Number.isFinite(pads) && pads > 0 ? Math.floor(pads) : 0
  const players = Math.max(SPLIT_SCREEN_MIN_PLAYERS, Math.min(n, splitScreenMaxPlayers(game)))
  return { players, keyboardMouse: n < players }
}

export interface PeerPartyProgress {
  /** The game being started, or null for a download not tied to one. */
  gameId: string | null
  /** The start this belongs to (absent: a download not tied to one start). */
  mode?: PeerPartySessionMode
  phase: 'checking' | 'downloading' | 'verifying' | 'installing' | 'starting' | 'done' | 'failed'
  percent?: number
  bytesDone?: number
  bytesTotal?: number
  message?: string
}

/** What the game page shows for PeerParty ('peerparty:status'). */
export interface PeerPartyStatus {
  gameId: string
  /** The PeerParty square is offered (blocked === null and not checking). */
  supported: boolean
  /** The game's folder is being scanned for the first time; the square stays empty until 'peerparty:status'. */
  checking: boolean
  /** Services found (folder files, the exe's demonware.net, an Xbox app game). */
  services: PeerPartyService[]
  blocked: PeerPartyBlock | null
  /** One sentence saying why it is blocked (for logs / tooltips), else null. */
  reason: string | null
  /** Anti-cheat names found in its folder. */
  antiCheat: string[]
  /** The program PeerParty would start, or null. */
  exe: string | null
  /** PlayOut's copy of PeerParty: its release tag, null before the first download. */
  installedVersion: string | null
  /** A download, check or start running now for this game (or a download for any game). */
  busy: PeerPartyProgress | null
  /** This game runs through PeerParty now. */
  running: boolean
  /**
   * Offline Mode (Settings > Library) while it is on: whether Play starts this game through Offline Mode's PeerParty
   * (`through`), or starts it normally and why (`reason`). `checking` while its folder is scanned. Null while Offline
   * Mode is off, and for a game it never applies to (an emulated game, a recompilation, another PC's game, one that is
   * not installed).
   */
  offline?: { through: boolean; checking: boolean; reason: string | null } | null
}

/**
 * Filters > Local Multiplayer > L.A.N. Party: the games the game page offers PeerParty for ('peerparty:compatible').
 * `scanning`: folders not scanned before are still being checked, one at a time, so more may follow.
 */
export interface PeerPartyCompatible {
  ids: string[]
  scanning: boolean
}

/** A game running through PeerParty ('peerparty:session'). */
export interface PeerPartySession {
  gameId: string
  title: string
  startedAt: string
  exe: string
  pid?: number
  /** LAN play, split-screen or Offline Mode (absent in a session from before split-screen: LAN). */
  mode?: PeerPartySessionMode
  /** Split-screen: the copies started on this PC. */
  players?: number
}

/** Name of PlayOut's PeerParty folder in userData (peerparty.exe, peerparty-data, logs). */
export const PEERPARTY_FOLDER = 'PeerParty'
export const PEERPARTY_REPO_URL = 'https://github.com/MaximumFreak/PeerParty'

/**
 * Offline Mode's own PeerParty (code-reviewer-x/PeerParty, a fork of MaximumFreak/PeerParty, MIT): its rolling
 * `nightly` build, downloaded into this folder of userData, apart from the LAN / split-screen copy in PEERPARTY_FOLDER.
 */
export const PEERPARTY_OFFLINE_FOLDER = 'PeerPartyOffline'
export const PEERPARTY_OFFLINE_REPO_URL = 'https://github.com/code-reviewer-x/PeerParty'

/** Offline Mode's PeerParty for Settings > Library ('peerPartyOfflineStatus', 'peerparty:offline'). */
export interface OfflineModeStatus {
  /** Its PeerParty is downloaded and checked. */
  installed: boolean
  /** The release's name ("PeerParty Nightly (111f72c)"), null before the first download. */
  name: string | null
  /** The commit the build was made from (from the release's name), else null. */
  commit: string | null
  /** When GitHub was last asked about the build (ISO time), else null. */
  checkedAt: string | null
  /** A download or check running now, else null. */
  progress: PeerPartyProgress | null
  /** Why the last download failed (shown with Try again), else null. */
  error: string | null
}

/**
 * How a Play with Offline Mode on went: started through PeerParty (`started`), refused (`failed`: the error is shown
 * as for any launch), or to be started normally (`normal`), with a notice saying why when the user should know.
 */
export type OfflinePlayOutcome =
  | { kind: 'started'; result: LaunchResult }
  | { kind: 'failed'; result: LaunchResult }
  | { kind: 'normal'; notice: string | null }

/**
 * The overlay's PeerParty tab ('peerPartyOverlay'), shown in place of Friends while a game runs through PeerParty.
 * `lan`: 'on' while PeerParty's LAN engine runs in the game (its peer board file is held open), 'starting' for a
 * while after the start until it does, else 'off'. `players`: the players of this game PeerParty sees on the network,
 * this PC's included; left out when PeerParty's files could not be read as expected. A split-screen session has
 * `mode: 'split'` and `splitPlayers` instead (its copies share this PC, so there is no one to invite).
 */
export interface PeerPartyOverlayStatus {
  active: boolean
  gameTitle?: string
  lan: 'on' | 'starting' | 'off'
  players?: number
  /** 'split': a split-screen session (no LAN board or invite; `splitPlayers` copies on this PC). */
  mode?: PeerPartyMode
  splitPlayers?: number
}

/**
 * The overlay's "Invite everyone on the LAN" ('peerPartyInvite'): 'sent' when a PeerParty game took the invite,
 * 'none' when none answered, 'error' (with `message`) when it could not be asked.
 */
export interface PeerPartyInviteResult {
  result: 'sent' | 'none' | 'error'
  message?: string
}

/** The base name of a Windows or POSIX path, lower-cased. */
const baseNameLower = (path: string): string => (path.split(/[\\/]/).pop() ?? path).toLowerCase()

/**
 * Whether the overlay shows the PeerParty tab for a session: the overlay opened over that game (by PlayOut's game id,
 * or by its program when the overlay knows only the program), or over nothing in particular. Never for an Offline Mode
 * session.
 */
export function peerPartyForOverlay(
  session: Pick<PeerPartySession, 'gameId' | 'exe' | 'mode'> | null | undefined,
  target: { gameId?: string; program?: string }
): boolean {
  // Offline Mode has no LAN to show or invite to: the overlay keeps its Friends tab.
  if (!session || session.mode === 'offline') return false
  if (target.gameId) return target.gameId === session.gameId
  if (target.program) return baseNameLower(target.program) === baseNameLower(session.exe)
  return true
}

/**
 * The game page's Offline Mode state for Play: main's answer, unless another game's PeerParty session runs now (main's
 * answer may be older than that session), when Play starts the game normally, `otherReason` saying why.
 */
export function offlinePlayState(
  offline: PeerPartyStatus['offline'] | undefined,
  session: Pick<PeerPartySession, 'gameId' | 'title'> | null | undefined,
  gameId: string,
  otherReason: (title: string) => string
): PeerPartyStatus['offline'] {
  if (!offline) return null
  if (!offline.through || !session || session.gameId === gameId) return offline
  return { through: false, checking: false, reason: otherReason(session.title) }
}
