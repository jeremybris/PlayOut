// Starting games on Android, and timing them. A game is another app: PlayOut hands over with an intent and goes to
// the background. Android gives an app no view of other apps' processes, so a session is what happens between
// PlayOut going to the background after a launch and PlayOut coming back to the front.
import type { Game, LaunchError, LaunchResult } from '../../../src/shared/types'
import type { EventBus } from '../../../src/main/events'
import type { LauncherService, RunningGame } from '../../../src/main/launcher/types'
import type { Logger } from '../../../src/main/logger'
import type { ActiveSession, LibraryService } from '../../../src/main/services/library-service'
import { packageOf } from './apps'
import type { AndroidEmulationService } from './emulation'
import { native } from './native'

/** A launch that did not take PlayOut to the background within this time did not start anything. */
const LEAVE_TIMEOUT_MS = 8_000
/** Sessions shorter than this are a launch that bounced straight back (a crash, a missing core). */
const MIN_SESSION_MS = 4_000

export function createAndroidLauncher(deps: {
  library: LibraryService
  emulation: AndroidEmulationService
  events: EventBus
  log: Logger
}): LauncherService {
  const { library, emulation, events, log } = deps
  let active: (ActiveSession & { left: boolean; timer?: number }) | null = null

  const fail = (game: Game, error: LaunchError): LaunchResult => {
    events.emit('launch:error', { gameId: game.id, error })
    return { ok: false, error }
  }

  function end(reason: string): void {
    if (!active) return
    const session = active
    active = null
    window.clearTimeout(session.timer)
    const ms = Date.now() - Date.parse(session.startedAt)
    log.info(`session of ${session.gameId} ended (${reason}) after ${Math.round(ms / 1000)} s`)
    library.endSession(session, ms < MIN_SESSION_MS ? 0 : undefined)
  }

  native.on('pause', () => {
    if (active) active.left = true
  })
  native.on('resume', () => {
    if (active?.left) end('PlayOut is in front again')
  })

  return {
    async launch(game, options) {
      if (active) end('another game was started')
      let start: () => Promise<unknown>
      const pkg = packageOf(game)
      if (pkg) start = () => native.call('apps.launch', pkg)
      else if (game.launch.kind === 'emulator') {
        const resolved = await emulation.intentFor(game, options?.emulatorId)
        if (!resolved.ok) return fail(game, resolved.error)
        log.info(`launch ${game.title}: ${JSON.stringify(resolved.intent)}`)
        start = () => native.call('intent.start', resolved.intent)
      } else if (game.launch.kind === 'uri' && /^https?:/i.test(game.launch.uri)) {
        const uri = game.launch.uri
        start = () => native.call('sys.openUrl', uri)
      } else
        return fail(game, {
          kind: 'failed',
          message: `${game.title} is a Windows game: it cannot be started on Android.`
        })

      try {
        await start()
      } catch (err) {
        const message = (err as Error).message || String(err)
        log.warn(`launch of ${game.title} failed: ${message}`)
        return fail(game, {
          kind: /not installed|no activity|ActivityNotFound/i.test(message)
            ? pkg
              ? 'file-missing'
              : 'emulator-missing'
            : 'failed',
          message: pkg
            ? `${game.title} could not be started: ${message}`
            : `The emulator could not be started: ${message}`
        })
      }
      const session = library.beginSession(game.id)
      active = { ...session, left: false }
      active.timer = window.setTimeout(() => {
        if (active && active.sessionId === session.sessionId && !active.left)
          end('nothing came to the front')
      }, LEAVE_TIMEOUT_MS)
      return { ok: true, startedAt: session.startedAt }
    },

    running(): RunningGame | null {
      return active ? { gameId: active.gameId, startedAt: active.startedAt } : null
    },
    track() {},
    async stop(gameId) {
      if (active?.gameId !== gameId) return false
      end('stopped')
      return true
    },
    dispose() {
      end('PlayOut is closing')
    }
  }
}
