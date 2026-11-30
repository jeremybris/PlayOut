// Covers for ROM games without any account or key: the libretro thumbnail collection (libretro-art.ts). The
// scrapers of Settings › Metadata need sign-ins; a phone or handheld should show box art on its first start, so
// every ROM that has no cover is looked up here once, one game at a time, and the scrapers still replace or add to
// it when the user signs in.
import { basename, join } from 'path'
import type { Game } from '../../../src/shared/types'
import type { Logger } from '../../../src/main/logger'
import type { ImageCache } from '../../../src/main/scrapers/types'
import type { LibraryService } from '../../../src/main/services/library-service'
import { JsonStore } from '../../../src/main/store/json-store'
import { thumbnailUrls } from './libretro-art'

/** A ROM the collection had nothing for is asked about again after this long (the collection grows). */
const RETRY_MS = 30 * 24 * 60 * 60 * 1000

interface TriedFile {
  /** Game id -> when the collection was last asked and had no cover. */
  missing: Record<string, number>
}

export interface BoxArt {
  /** Look up the ROM games that have no cover yet (all of them, or only `ids`). */
  queue(ids?: readonly string[]): void
}

export function createBoxArt(deps: {
  library: LibraryService
  imageCache: ImageCache
  dir: string
  log: Logger
}): BoxArt {
  const { library, imageCache, log } = deps
  const tried = new JsonStore<TriedFile>({
    file: join(deps.dir, 'libretro-art.json'),
    defaults: () => ({ missing: {} })
  })
  const loaded = tried.load().catch(() => undefined)
  const pending = new Set<string>()
  let running = false

  const wants = (game: Game | undefined): game is Game =>
    !!game && game.source === 'rom' && !game.media.cover && !game.user.customMedia?.cover

  async function lookUp(game: Game): Promise<boolean> {
    const romPath = game.launch.kind === 'emulator' ? game.launch.romPath : game.romPath
    if (!romPath) return false
    for (const url of thumbnailUrls(game.platformId, basename(romPath))) {
      const media = await imageCache.importRemote(game.id, 'cover', url).catch(() => null)
      if (!media) continue
      // A scraper may have set one while this download ran: the scraper's stays.
      if (wants(library.getGame(game.id))) library.setMedia(game.id, 'cover', media)
      return true
    }
    return false
  }

  async function drain(): Promise<void> {
    if (running) return
    running = true
    await loaded
    let found = 0
    try {
      while (pending.size) {
        const id = pending.values().next().value as string
        pending.delete(id)
        const game = library.getGame(id)
        if (!wants(game)) continue
        const last = tried.get().missing[id]
        if (last && Date.now() - last < RETRY_MS) continue
        if (await lookUp(game)) found += 1
        else
          tried.set((d) => {
            d.missing[id] = Date.now()
          })
      }
    } catch (err) {
      log.warn('libretro box art failed', err)
    } finally {
      running = false
      if (found) log.info(`libretro box art: ${found} cover(s) added`)
    }
  }

  return {
    queue(ids) {
      const games = ids
        ? ids.map((id) => library.getGame(id))
        : library.games().filter((g) => g.source === 'rom')
      for (const game of games) if (wants(game)) pending.add(game.id)
      if (pending.size) void drain()
    }
  }
}
