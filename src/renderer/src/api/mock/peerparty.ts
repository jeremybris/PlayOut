// PeerParty in the mock (main/peerparty): an installed PC game with a multiplayer tag and no competitive tags is offered
// LAN play when its store's multiplayer service is one PeerParty covers (Steam games use Steamworks and Epic Online
// Services, Epic and EA games EOS, GOG games GOG Galaxy, Xbox app games the Xbox app). Helldivers 2 and Elden Ring have
// anti-cheat in their folders, so they are not. A game's first status answers `checking` and the scan's result follows
// as 'peerparty:status'. The first start downloads PeerParty (progress events), later ones start at once; the game then
// runs as a normal session with a 'peerparty:session' beside it. The overlay's PeerParty tab: a session started with
// `peerparty=1` has LAN play on with 2 players; one started from the game page is "Starting…" for a few seconds, then
// on with 1 player. The LAN invite is "sent" while a session runs. Split-screen (`mode: 'split'`) is offered for the
// same games and starts one player per controller the page counted (2 at least, the game's maximum at most); its
// session says how many, and the overlay's tab shows them with PeerParty's keys instead of the LAN board.
// Offline Mode (Settings › Library): turning it on "downloads" its PeerParty ('peerparty:offline', `offlinefail=1`
// makes the download fail); with it on, Play starts an installed PC game through it (a 'peerparty:session' of mode
// 'offline') unless the game has anti-cheat or a competitive tag, which starts normally with a
// 'peerparty:offline-notice'. `offline=1` starts with Offline Mode on and its PeerParty downloaded.
import type { PlayOutApi } from '@shared/api'
import {
  peerPartyBlockTags,
  peerPartyHasMultiplayer,
  splitScreenPlan,
  type OfflineModeStatus,
  type PeerPartyBlock,
  type PeerPartyProgress,
  type PeerPartyService,
  type PeerPartySession,
  type PeerPartyStatus
} from '@shared/peerparty'
import type { Game } from '@shared/types'
import type { MockEmitter } from './emitter'

export type PeerPartyApi = Pick<
  PlayOutApi,
  | 'peerPartyStatus'
  | 'playWithPeerParty'
  | 'peerPartyCompatible'
  | 'peerPartySession'
  | 'peerPartyOfflineStatus'
  | 'peerPartyOfflineRefresh'
  | 'peerPartyOverlay'
  | 'peerPartyInvite'
>

export interface PeerPartyMockDeps {
  emitter: MockEmitter
  games: Map<string, Game>
  /** Start a play session of the game; returns why it could not (another game runs), else null. */
  startSession: (gameId: string) => string | null
  /** `peerparty=1` with `overlay=1`: the game already running under the overlay preview runs through PeerParty. */
  runningGameId?: () => string | null
  startWithSession?: boolean
  /** With startWithSession: that session is split-screen, 3 players (`peerparty=split`). */
  startSplit?: boolean
  /** Whether Settings › Library's Offline Mode is on. */
  offlineMode?: () => boolean
  /** `offline=1`: Offline Mode's PeerParty is downloaded already. */
  offlineInstalled?: boolean
  /** `offlinefail=1`: Offline Mode's download fails. */
  offlineFail?: boolean
  log?: (...args: unknown[]) => void
}

/** The nightly build the mock "downloads" for Offline Mode. */
export const MOCK_OFFLINE_NAME = 'PeerParty Nightly (111f72c)'

/**
 * Offline Mode for a game (as main's 'offline' eligibility): null when it never applies (another PC's game, an
 * emulated one, one not installed), else whether Play starts it through PeerParty and why not.
 */
export function mockOfflineVerdict(game: Game): { through: boolean; reason: string | null } | null {
  if (game.remote || game.source === 'rom' || game.launch.kind === 'emulator') return null
  if (!game.installed || !game.installDir) return null
  if (peerPartyBlockTags(game).length) return { through: false, reason: REASONS.competitive }
  if (game.metadata.steamTags?.vac || ANTI_CHEAT[game.title])
    return { through: false, reason: REASONS['anti-cheat'] }
  return { through: true, reason: null }
}

/** The release tag the mock "downloads". */
export const MOCK_PEERPARTY_VERSION = 'v0.5.1'

/** How long a session started in the mock shows "Starting…" in the overlay's PeerParty tab. */
const MOCK_LAN_STARTING_MS = 4000

/** Anti-cheat the mock finds in these games' folders. */
const ANTI_CHEAT: Record<string, string[]> = {
  'Helldivers 2': ['GameGuard'],
  'Elden Ring': ['Easy Anti-Cheat']
}

const REASONS: Record<PeerPartyBlock, string> = {
  remote: 'It is a game of another PC.',
  rom: 'It is played in an emulator.',
  recomp: 'It is a recompilation.',
  'not-installed': 'It is not installed.',
  'no-folder': 'Its folder is not known.',
  competitive: 'It is a competitive online game.',
  'no-multiplayer': 'It has no multiplayer.',
  'anti-cheat': 'It uses anti-cheat.',
  'anti-cheat-unknown': 'Its folder could not be checked for anti-cheat.',
  'no-exe': 'Its program was not found.',
  'no-service': 'It uses no multiplayer service PeerParty covers.'
}

/** The multiplayer services the mock "finds" in a game's folder, by its store. */
function servicesOf(game: Game): PeerPartyService[] {
  switch (game.source) {
    case 'steam':
      return ['steamworks', 'eos']
    case 'epic':
    case 'ea':
      return ['eos']
    case 'gog':
      return ['galaxy']
    case 'xbox':
      return ['xbox']
    default:
      return []
  }
}

/** Why the game is not offered PeerParty (the same order of checks as main's eligibility.ts), else null. */
export function mockPeerPartyBlock(game: Game): PeerPartyBlock | null {
  if (game.remote) return 'remote'
  if (game.source === 'rom' || game.launch.kind === 'emulator') return 'rom'
  if (!game.installed) return 'not-installed'
  if (!game.installDir) return 'no-folder'
  if (peerPartyBlockTags(game).length) return 'competitive'
  if (!peerPartyHasMultiplayer(game)) return 'no-multiplayer'
  if (game.metadata.steamTags?.vac) return 'anti-cheat'
  if (ANTI_CHEAT[game.title]) return 'anti-cheat'
  if (servicesOf(game).length === 0) return 'no-service'
  return null
}

export function createPeerPartyMock(deps: PeerPartyMockDeps): {
  api: PeerPartyApi
  /** Offline Mode was turned on: its PeerParty "downloads" when it is not there yet. */
  refreshOffline(): Promise<OfflineModeStatus>
  /**
   * A Play with Offline Mode on, once the game's session began: the notice to show when it started normally, else
   * null (it runs through Offline Mode's PeerParty: a session of mode 'offline').
   */
  startedWithOfflineMode(game: Game): string | null
} {
  const { emitter, games } = deps
  const log = deps.log ?? (() => undefined)
  const scanned = new Set<string>()
  let installedVersion: string | null = null
  let busy: PeerPartyProgress | null = null
  let session: PeerPartySession | null = null
  /** Players the overlay's PeerParty tab counts for the session (`peerparty=1`: 2). */
  let players = 1
  const offlineOn = deps.offlineMode ?? (() => false)
  let offline: OfflineModeStatus = {
    installed: !!deps.offlineInstalled,
    name: deps.offlineInstalled ? MOCK_OFFLINE_NAME : null,
    commit: deps.offlineInstalled ? '111f72c' : null,
    checkedAt: deps.offlineInstalled ? new Date().toISOString() : null,
    progress: null,
    error: null
  }
  let offlineRun: Promise<OfflineModeStatus> | null = null
  const setOffline = (next: Partial<OfflineModeStatus>): void => {
    offline = { ...offline, ...next }
    emitter.emit('peerparty:offline', { ...offline })
  }
  function refreshOffline(): Promise<OfflineModeStatus> {
    if (offline.installed) return Promise.resolve({ ...offline })
    offlineRun ??= (async () => {
      setOffline({ error: null, progress: { gameId: null, phase: 'checking' } })
      await delay(300)
      const total = 40_478_208
      const stop = deps.offlineFail ? 40 : 100
      for (let percent = 0; percent <= stop; percent += 10) {
        setOffline({
          progress: {
            gameId: null,
            phase: 'downloading',
            percent,
            bytesDone: Math.round((total * percent) / 100),
            bytesTotal: total
          }
        })
        await delay(150)
      }
      if (deps.offlineFail) {
        setOffline({
          progress: null,
          error: 'PeerParty for Offline Mode could not be downloaded: HTTP 503'
        })
      } else {
        setOffline({ progress: { gameId: null, phase: 'verifying' } })
        await delay(250)
        setOffline({
          progress: null,
          installed: true,
          name: MOCK_OFFLINE_NAME,
          commit: '111f72c',
          checkedAt: new Date().toISOString()
        })
      }
      log(`peerparty offline: ${offline.installed ? 'downloaded' : 'download failed'}`)
      return { ...offline }
    })().finally(() => {
      offlineRun = null
    })
    return offlineRun
  }

  const delay = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms))

  function statusOf(game: Game): PeerPartyStatus {
    const blocked = mockPeerPartyBlock(game)
    return {
      gameId: game.id,
      supported: blocked === null,
      checking: false,
      services: blocked === null || blocked === 'anti-cheat' ? servicesOf(game) : [],
      blocked,
      reason: blocked ? REASONS[blocked] : null,
      antiCheat: ANTI_CHEAT[game.title] ?? [],
      exe: game.installDir ? `${game.installDir}\\${game.title.replace(/[^\w]+/g, '')}.exe` : null,
      installedVersion,
      busy: busy && busy.gameId === game.id ? busy : null,
      running: session?.gameId === game.id,
      offline: offlineOn()
        ? ((v) => (v ? { through: v.through, checking: false, reason: v.reason } : null))(
            mockOfflineVerdict(game)
          )
        : null
    }
  }

  function progress(p: PeerPartyProgress): void {
    busy = p.phase === 'done' || p.phase === 'failed' ? null : p
    emitter.emit('peerparty:progress', p)
  }

  function setSession(next: PeerPartySession | null): void {
    session = next
    emitter.emit('peerparty:session', { session })
  }

  // The game's session ended (the mock's sessions end on their own): PeerParty ends with it.
  emitter.on('session:ended', ({ gameId }) => {
    if (session?.gameId === gameId) setSession(null)
  })

  if (deps.startWithSession) {
    const gameId = deps.runningGameId?.()
    const game = gameId ? games.get(gameId) : undefined
    if (game) {
      installedVersion = MOCK_PEERPARTY_VERSION
      session = {
        gameId: game.id,
        title: game.user.titleOverride || game.title,
        // Started a minute ago: LAN play is on already.
        startedAt: new Date(Date.now() - 60_000).toISOString(),
        exe: statusOf(game).exe ?? 'Game.exe',
        ...(deps.startSplit ? { mode: 'split' as const, players: 3 } : { mode: 'lan' as const })
      }
      players = 2
    }
  }

  const api: PeerPartyApi = {
    async peerPartyStatus(gameId) {
      const game = games.get(gameId)
      if (!game) throw new Error(`Unknown game: ${gameId}`)
      const status = statusOf(game)
      // The first look at an eligible-looking game scans its folder: `checking` now, the result shortly.
      if (!scanned.has(gameId) && !game.remote && game.installed) {
        scanned.add(gameId)
        setTimeout(() => emitter.emit('peerparty:status', statusOf(game)), 600)
        return { ...status, supported: false, checking: true, blocked: null, reason: null }
      }
      return status
    },

    async playWithPeerParty(gameId, options) {
      const game = games.get(gameId)
      if (!game) throw new Error(`Unknown game: ${gameId}`)
      const title = game.user.titleOverride || game.title
      const mode = options?.mode ?? 'lan'
      const split = mode === 'split' ? splitScreenPlan(options?.pads ?? 0, game) : null
      const blocked = mockPeerPartyBlock(game)
      if (blocked)
        return {
          ok: false,
          error: { kind: 'failed', message: `${title} cannot use PeerParty. ${REASONS[blocked]}` }
        }
      if (!installedVersion) {
        progress({ gameId, mode, phase: 'checking' })
        await delay(300)
        const total = 33_460_224
        for (let percent = 0; percent <= 100; percent += 10) {
          progress({
            gameId,
            mode,
            phase: 'downloading',
            percent,
            bytesDone: Math.round((total * percent) / 100),
            bytesTotal: total
          })
          await delay(150)
        }
        progress({ gameId, mode, phase: 'verifying' })
        await delay(300)
        progress({ gameId, mode, phase: 'installing' })
        await delay(200)
        installedVersion = MOCK_PEERPARTY_VERSION
      }
      progress({ gameId, mode, phase: 'starting' })
      await delay(400)
      const problem = deps.startSession(gameId)
      if (problem) {
        progress({ gameId, mode, phase: 'failed', message: problem })
        return { ok: false, error: { kind: 'failed', message: problem } }
      }
      const startedAt = new Date().toISOString()
      progress({ gameId, mode, phase: 'done' })
      setSession({
        gameId,
        title,
        startedAt,
        exe: statusOf(game).exe ?? 'Game.exe',
        mode,
        ...(split ? { players: split.players } : {})
      })
      emitter.emit('peerparty:status', statusOf(game))
      log(
        split
          ? `peerparty: started ${title} in split-screen, ${split.players} players${split.keyboardMouse ? ' (player 1 on keyboard and mouse)' : ''}`
          : `peerparty: started ${title}`
      )
      return { ok: true, startedAt }
    },

    async peerPartyCompatible() {
      // The mock "scans" every folder at once.
      const ids = [...games.values()].filter((g) => mockPeerPartyBlock(g) === null).map((g) => g.id)
      return { ids, scanning: false }
    },

    async peerPartySession() {
      return session
    },

    async peerPartyOfflineStatus() {
      return { ...offline }
    },

    async peerPartyOfflineRefresh() {
      // Try again after a failure: the next try works (as it would once GitHub answers again).
      deps.offlineFail = false
      return refreshOffline()
    },

    async peerPartyOverlay() {
      if (!session) return { active: false, lan: 'off' }
      if (session.mode === 'split')
        return {
          active: true,
          gameTitle: session.title,
          lan: 'off',
          mode: 'split',
          ...(session.players ? { splitPlayers: session.players } : {})
        }
      const age = Date.now() - Date.parse(session.startedAt)
      return age < MOCK_LAN_STARTING_MS
        ? { active: true, gameTitle: session.title, lan: 'starting' }
        : { active: true, gameTitle: session.title, lan: 'on', players }
    },

    async peerPartyInvite() {
      await delay(500)
      const lan = !!session && session.mode !== 'split'
      log(`peerparty: invite ${lan ? 'sent' : 'not taken'}`)
      return lan ? { result: 'sent' } : { result: 'none' }
    }
  }
  function startedWithOfflineMode(game: Game): string | null {
    const verdict = mockOfflineVerdict(game)
    if (!verdict) return null
    const title = game.user.titleOverride || game.title
    if (!verdict.through || !offline.installed) {
      const reason = !verdict.through
        ? verdict.reason
        : (offline.error ?? 'PeerParty for Offline Mode is not downloaded yet.')
      if (!offline.installed && verdict.through) void refreshOffline()
      log(`peerparty offline: ${title} started normally: ${reason}`)
      return `${title} started normally, without Offline Mode. ${reason}`
    }
    setSession({
      gameId: game.id,
      title,
      startedAt: new Date().toISOString(),
      exe: statusOf(game).exe ?? 'Game.exe',
      mode: 'offline'
    })
    log(`peerparty offline: started ${title} through ${MOCK_OFFLINE_NAME}`)
    return null
  }

  return { api, refreshOffline, startedWithOfflineMode }
}
