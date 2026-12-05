import { Gamepad2, ImageUpscale } from 'lucide-react'
import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ReactElement
} from 'react'
import { PlatformBadge } from '../../components/PlatformBadge'
import { useT } from '../../i18n'
import { cx } from '../../lib/cx'
import { coverUrl } from '../../lib/media'
import { COVER_HEIGHT_U, COVER_SCALE_STEPS, libraryLayout } from '@shared/cover-scale'
import { useLibraryStore } from '../../state/library'
import { CoverSizeSlider } from './CoverSizeSlider'
import { PREVIEW_COUNT, PREVIEW_LINGER_MS, previewGames, useLibraryGridSize } from './coverSize'

/** The preview's fade-out (settings.css .cover-size-preview), after which it is taken off the page. */
const PREVIEW_EXIT_MS = 200
/** Room kept between the preview and the edge of the settings pane, in px. */
const PREVIEW_MARGIN = 8

export interface CoverSizeRowProps {
  /** settings.ui.libraryCoverScale. */
  value: number
  onChange: (value: number) => void
  /** The slider track's focus key. */
  focusKey: string
}

/**
 * Settings > Library > Cover size: the label and description, the cover-size slider (its value the covers per row the
 * Library shows at this window's width), and while the player adjusts it (a part of it focused, the pointer over it, a
 * drag, or up to 1.5 s after the last change) a strip of covers from the library drawn at exactly the size the Library
 * will draw them (the step's fitted size, shared/cover-scale.ts libraryLayout). The strip floats over the rows above
 * or below the row (below it when the covers fit there, else on the side with more room); when the covers would be
 * cut off, the pane first scrolls the row up, smoothly, until they fit whole or it can scroll no further.
 */
export function CoverSizeRow({ value, onChange, focusKey }: CoverSizeRowProps): ReactElement {
  const t = useT()
  const grid = useLibraryGridSize()
  const perRow = useMemo(
    () => COVER_SCALE_STEPS.map((scale) => libraryLayout({ ...grid, scale }).columns),
    [grid]
  )
  const layout = libraryLayout({ ...grid, scale: value })
  const [engaged, setEngaged] = useState(false)
  const [recent, setRecent] = useState(false)
  const lingerTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  useEffect(
    () => () => {
      if (lingerTimer.current) clearTimeout(lingerTimer.current)
    },
    []
  )

  const change = useCallback(
    (next: number) => {
      onChange(next)
      setRecent(true)
      if (lingerTimer.current) clearTimeout(lingerTimer.current)
      lingerTimer.current = setTimeout(() => {
        lingerTimer.current = null
        setRecent(false)
      }, PREVIEW_LINGER_MS)
    },
    [onChange]
  )
  // The focus moving to another row hides the preview at once, so it never covers the row the player has moved to;
  // the wait after the last change is only for the pointer leaving the control.
  const engagedChange = useCallback((next: boolean, focusLeft: boolean) => {
    setEngaged(next)
    if (!focusLeft) return
    if (lingerTimer.current) clearTimeout(lingerTimer.current)
    lingerTimer.current = null
    setRecent(false)
  }, [])

  return (
    <div className="settings-row cover-size-row">
      <span className="control__icon">
        <ImageUpscale />
      </span>
      <div className="settings-row__text">
        <span className="settings-row__label">{t('settingsLibrary.coverSize.label')}</span>
        <span className="settings-row__desc">{t('settingsLibrary.coverSize.description')}</span>
      </div>
      <div className="settings-row__actions">
        <CoverSizeSlider
          value={value}
          onChange={change}
          focusKey={focusKey}
          perRow={perRow}
          onEngagedChange={engagedChange}
        />
      </div>
      <CoverSizePreview
        scale={layout.effectiveScale}
        columns={layout.columns}
        visible={engaged || recent}
      />
    </div>
  )
}

interface Placement {
  side: 'above' | 'below'
  /** The room on that side inside the settings pane, in px; the strip is clipped to it. */
  room: number
  /** The covers do not fit that room whole: their cut-off bottom fades out. */
  clipped: boolean
}

/**
 * The floating strip of covers. Mounted only while shown (and for its fade-out): it fades and slides in. The library
 * is read only while it is mounted, so scans and metadata updates cost nothing while it is hidden.
 */
const CoverSizePreview = memo(function CoverSizePreview({
  scale,
  columns,
  visible
}: {
  /** The fitted cover's width over 240u, as the Library's --library-cover-scale. */
  scale: number
  columns: number
  visible: boolean
}): ReactElement | null {
  // Mounted as soon as it is to be shown, and taken off the page once its fade-out has run. `entered` comes a frame
  // after mounting, so the closed state is drawn first and the opening animates.
  const [mounted, setMounted] = useState(visible)
  const [entered, setEntered] = useState(false)
  if (visible && !mounted) setMounted(true)
  useEffect(() => {
    if (visible) {
      const frame = requestAnimationFrame(() => setEntered(true))
      return () => cancelAnimationFrame(frame)
    }
    const timer = setTimeout(() => {
      setEntered(false)
      setMounted(false)
    }, PREVIEW_EXIT_MS)
    return () => clearTimeout(timer)
  }, [visible])

  if (!mounted) return null
  return <CoverSizePreviewPanel scale={scale} columns={columns} open={visible && entered} />
})

/** The panel's padding (settings.css --cover-preview-pad), in units of --u. */
const PREVIEW_PAD_U = 24

/**
 * The shown strip: placed on mount and whenever the pane scrolls, the window resizes or the size changes. Its height
 * is worked out from the new size rather than measured, as the cards are still growing or shrinking to it then.
 */
function CoverSizePreviewPanel({
  scale,
  columns,
  open
}: {
  scale: number
  columns: number
  open: boolean
}): ReactElement {
  const t = useT()
  const games = useLibraryStore((s) => s.games)
  const platformsById = useLibraryStore((s) => s.platformsById)
  const picks = useMemo(() => previewGames(games), [games])
  // Covers whose picture failed to load: drawn as the card shape, as GameCard does.
  const [broken, setBroken] = useState<ReadonlySet<string>>(() => new Set())

  const panelRef = useRef<HTMLDivElement | null>(null)
  const [placement, setPlacement] = useState<Placement | null>(null)
  const place = useCallback(() => {
    const panel = panelRef.current
    const row = panel?.parentElement
    if (!panel || !row) return
    const pane = row.closest('.settings__content') ?? row.parentElement
    const rowRect = row.getBoundingClientRect()
    const paneRect = pane?.getBoundingClientRect() ?? rowRect
    const above = Math.max(0, rowRect.top - paneRect.top - PREVIEW_MARGIN)
    const below = Math.max(0, paneRect.bottom - rowRect.bottom - PREVIEW_MARGIN)
    // One --u in px, from the padding (24u, which never animates); the cards' own height may still be in transition.
    const pad = parseFloat(getComputedStyle(panel).paddingTop) || 0
    const u = pad / PREVIEW_PAD_U
    const border = panel.offsetHeight - panel.clientHeight
    const needed = COVER_HEIGHT_U * u * scale + 2 * pad + border
    // Below when the whole strip fits there, else on the side with more room.
    const side = below >= needed || below >= above ? 'below' : 'above'
    const room = Math.floor(side === 'below' ? below : above)
    // A px or so short (rounding) is not worth the fade over the covers' bottom.
    const clipped = needed > room + 1
    setPlacement((prev) =>
      prev?.side === side && prev.room === room && prev.clipped === clipped
        ? prev
        : { side, room, clipped }
    )
  }, [scale])
  // When the covers do not fit whole below the row, the pane scrolls the row up (smoothly, once per size) until they
  // do, or as far as it can: whole covers are the point of the preview. Its scroll events then re-place the strip.
  // Quick size changes cut one smooth scroll short with the next, so once the pane comes to rest after a scroll of
  // ours, the room is checked again.
  const scrolling = useRef(false)
  const makeRoom = useCallback(() => {
    const panel = panelRef.current
    const row = panel?.parentElement
    const pane = row?.closest('.settings__content')
    if (!panel || !row || !pane) return
    const rowRect = row.getBoundingClientRect()
    const paneRect = pane.getBoundingClientRect()
    const below = paneRect.bottom - rowRect.bottom - PREVIEW_MARGIN
    const pad = parseFloat(getComputedStyle(panel).paddingTop) || 0
    const needed =
      COVER_HEIGHT_U * (pad / PREVIEW_PAD_U) * scale +
      2 * pad +
      (panel.offsetHeight - panel.clientHeight)
    const short = needed - below
    if (!(short > 1)) return
    const canScroll = pane.scrollHeight - pane.clientHeight - pane.scrollTop
    const headroom = rowRect.top - paneRect.top - PREVIEW_MARGIN
    const delta = Math.ceil(Math.min(short, canScroll, headroom))
    if (delta <= 0) return
    const reduced = window.matchMedia?.('(prefers-reduced-motion: reduce)').matches ?? false
    scrolling.current = true
    pane.scrollBy?.({ top: delta, behavior: reduced ? 'auto' : 'smooth' })
  }, [scale])
  useLayoutEffect(() => {
    makeRoom()
    place()
  }, [place, makeRoom])
  useEffect(() => {
    const pane = panelRef.current?.closest('.settings__content')
    const rested = (): void => {
      if (!scrolling.current) return
      scrolling.current = false
      makeRoom()
    }
    pane?.addEventListener('scroll', place, { passive: true })
    pane?.addEventListener('scrollend', rested)
    window.addEventListener('resize', place)
    return () => {
      pane?.removeEventListener('scroll', place)
      pane?.removeEventListener('scrollend', rested)
      window.removeEventListener('resize', place)
    }
  }, [place, makeRoom])

  const side = placement?.side ?? 'below'
  return (
    <div
      ref={panelRef}
      className={cx(
        'cover-size-preview',
        `cover-size-preview--${side}`,
        open && 'cover-size-preview--open',
        placement?.clipped && 'cover-size-preview--clipped'
      )}
      style={
        {
          '--library-cover-scale': scale,
          maxHeight: placement ? `${placement.room}px` : undefined
        } as CSSProperties
      }
      role="img"
      aria-label={t('settingsLibrary.coverSize.preview', { count: columns })}
      data-testid="cover-size-preview"
    >
      <div className="cover-size-preview__covers" aria-hidden="true">
        {picks.length > 0
          ? picks.map((game) => {
              const url = coverUrl(game)
              return (
                <div key={game.id} className="card cover-size-preview__card">
                  {url !== undefined && !broken.has(url) ? (
                    <img
                      className="card__cover"
                      src={url}
                      alt=""
                      decoding="async"
                      draggable={false}
                      onError={() => setBroken((prev) => new Set(prev).add(url))}
                    />
                  ) : (
                    <div className="card__placeholder">
                      <Gamepad2 className="card__placeholder-icon" aria-hidden="true" />
                    </div>
                  )}
                  <PlatformBadge
                    platform={platformsById.get(game.platformId)}
                    icon={platformsById.has(game.platformId) ? undefined : game.platformId}
                    name={platformsById.get(game.platformId)?.name ?? game.platformId}
                    className="card__badge"
                  />
                </div>
              )
            })
          : Array.from({ length: PREVIEW_COUNT }, (_, i) => (
              <div key={i} className="card cover-size-preview__card">
                <div className="card__placeholder">
                  <Gamepad2 className="card__placeholder-icon" aria-hidden="true" />
                </div>
              </div>
            ))}
      </div>
    </div>
  )
}
