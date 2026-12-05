import { Minus, Plus } from 'lucide-react'
import {
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
  type PointerEvent,
  type ReactElement
} from 'react'
import {
  COVER_SCALE_STEPS,
  coverScaleIndex,
  libraryLayout,
  stepCoverScale
} from '@shared/cover-scale'
import { useFocusableControl } from '../../hooks/useFocusableControl'
import { setFocus } from '../../input/focus'
import { useT } from '../../i18n'
import { cx } from '../../lib/cx'
import { useUiStore } from '../../state/ui'
import { coverSizeButtonKeys } from './coverSize'

/** A wheel (or a trackpad's stream of small wheel events) changes one step per this many ms at most. */
const WHEEL_STEP_MS = 120

export interface CoverSizeSliderProps {
  /** The current step (settings.ui.libraryCoverScale). */
  value: number
  /** A new step: the covers of every Library tab follow it. */
  onChange: (value: number) => void
  /** The track's focus key; − and + take coverSizeButtonKeys(focusKey). */
  focusKey: string
  /**
   * The covers per row of each step (COVER_SCALE_STEPS order) at the Library's width, shown as the value. Left out:
   * the counts of a 16:9 screen (10 down to 4).
   */
  perRow?: readonly number[]
  /**
   * The player is at the control: one of its parts has the focus, the pointer is over it or the diamond is being
   * dragged. Called on every change of that (the cover preview shows while it is true). `focusLeft` is true when it
   * ended because the focus moved off the control (to another row), rather than only the pointer leaving it.
   */
  onEngagedChange?: (engaged: boolean, focusLeft: boolean) => void
}

/**
 * The Library cover-size slider (Settings > Library): "−" on the left, a track whose diamond marks the step, "+" on
 * the right, and the covers per row the step gives as text. The left end is the smallest size. Drag the diamond (it
 * snaps to the steps), tap the track, turn the wheel over it or press − / +; with a controller, left / right on the
 * focused track change the size (and never move focus off it), on − / + they move the focus to the track and change
 * the size there, and up / down go to the neighbouring settings rows as usual.
 */
export const CoverSizeSlider = memo(function CoverSizeSlider({
  value,
  onChange,
  focusKey,
  perRow,
  onEngagedChange
}: CoverSizeSliderProps): ReactElement {
  const t = useT()
  const index = coverScaleIndex(value)
  const last = COVER_SCALE_STEPS.length - 1
  const keys = coverSizeButtonKeys(focusKey)
  const latest = useRef({ value, onChange, focusKey })
  useEffect(() => {
    latest.current = { value, onChange, focusKey }
  })

  const step = useCallback((delta: 1 | -1) => {
    const next = stepCoverScale(latest.current.value, delta)
    if (next === latest.current.value) return
    // Kept at once, so presses faster than a render each step from the last one.
    latest.current.value = next
    latest.current.onChange(next)
  }, [])
  const setIndex = useCallback((i: number) => {
    const next = COVER_SCALE_STEPS[Math.max(0, Math.min(COVER_SCALE_STEPS.length - 1, i))]!
    if (next === latest.current.value) return
    latest.current.value = next
    latest.current.onChange(next)
  }, [])
  // On − / +: left / right move the focus to the track (where they keep working) and change the size there, like
  // left / right on the track itself. Up / down leave the row as on any other setting.
  const buttonArrow = useCallback(
    (direction: string): boolean => {
      if (direction !== 'left' && direction !== 'right') return true
      void setFocus(latest.current.focusKey)
      step(direction === 'left' ? -1 : 1)
      return false
    },
    [step]
  )

  // − and + stay focus stops at the ends (dimmed, A does nothing), so a focused one never loses the focus.
  const smaller = useFocusableControl<HTMLButtonElement>({
    focusKey: keys.smaller,
    onPress: () => step(-1),
    onArrowPress: buttonArrow
  })
  const larger = useFocusableControl<HTMLButtonElement>({
    focusKey: keys.larger,
    onPress: () => step(1),
    onArrowPress: buttonArrow
  })
  const track = useFocusableControl<HTMLDivElement>({
    focusKey,
    onArrowPress: (direction) => {
      if (direction !== 'left' && direction !== 'right') return true
      step(direction === 'left' ? -1 : 1)
      // Consumed even at the ends: left / right only ever change the size here.
      return false
    }
  })

  // ---- pointer: drag the diamond or tap the track (snapping to the nearest step) -------------------------------
  const railRef = useRef<HTMLDivElement | null>(null)
  const [dragging, setDragging] = useState(false)
  const indexAt = useCallback((clientX: number): number | null => {
    const rail = railRef.current
    if (!rail) return null
    const rect = rail.getBoundingClientRect()
    if (!(rect.width > 0)) return null
    const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width))
    return Math.round(ratio * (COVER_SCALE_STEPS.length - 1))
  }, [])
  const onPointerDown = useCallback(
    (event: PointerEvent<HTMLDivElement>) => {
      if (event.button !== 0) return
      event.preventDefault()
      try {
        event.currentTarget.setPointerCapture(event.pointerId)
      } catch {
        // a synthetic pointer (tests) has nothing to capture
      }
      setDragging(true)
      track.focusSelf({ source: 'mouse' })
      const i = indexAt(event.clientX)
      if (i !== null) setIndex(i)
    },
    [indexAt, setIndex, track]
  )
  const onPointerMove = useCallback(
    (event: PointerEvent<HTMLDivElement>) => {
      if (!dragging) return
      const i = indexAt(event.clientX)
      if (i !== null) setIndex(i)
    },
    [dragging, indexAt, setIndex]
  )
  const onPointerUp = useCallback(
    (event: PointerEvent<HTMLDivElement>) => {
      if (!dragging) return
      setDragging(false)
      const i = indexAt(event.clientX)
      if (i !== null) setIndex(i)
      if (event.currentTarget.hasPointerCapture?.(event.pointerId)) {
        event.currentTarget.releasePointerCapture(event.pointerId)
      }
    },
    [dragging, indexAt, setIndex]
  )

  // ---- wheel: down (or right) = bigger, up (or left) = smaller ---------------------------------------------------
  // A native listener, not React's passive one: the wheel over the control changes the size and must not also scroll
  // the settings page under it.
  const groupRef = useRef<HTMLDivElement | null>(null)
  const lastWheel = useRef(0)
  useEffect(() => {
    const group = groupRef.current
    if (!group) return
    const onWheel = (event: globalThis.WheelEvent): void => {
      const delta = event.deltaY !== 0 ? event.deltaY : event.deltaX
      if (delta === 0) return
      event.preventDefault()
      const now = Date.now()
      if (now - lastWheel.current < WHEEL_STEP_MS) return
      lastWheel.current = now
      step(delta > 0 ? 1 : -1)
    }
    group.addEventListener('wheel', onWheel, { passive: false })
    return () => group.removeEventListener('wheel', onWheel)
  }, [step])

  // ---- engaged: focus on any part, the pointer over it, or a drag ---------------------------------------------
  // The pointer over it counts only while the mouse is the input in use: a cursor left resting on the control must not
  // keep the preview over the rows the D-pad moves on to.
  const [hovered, setHovered] = useState(false)
  const mouse = useUiStore((s) => s.inputMethod === 'mouse')
  const focused = smaller.focused || larger.focused || track.focused
  const engaged = focused || (hovered && mouse) || dragging
  const reportEngaged = useRef(onEngagedChange)
  useEffect(() => {
    reportEngaged.current = onEngagedChange
  })
  // Whether a part had the focus when the control was last engaged, to tell the focus leaving from the pointer leaving.
  const wasFocused = useRef(false)
  useEffect(() => {
    reportEngaged.current?.(engaged, !engaged && wasFocused.current && !focused)
    if (engaged) wasFocused.current = focused
  }, [engaged, focused])

  const columns =
    perRow?.[index] ??
    libraryLayout({ width: 0, unit: 1, gap: 0, scale: COVER_SCALE_STEPS[index]! }).columns
  const valueText = t('settingsLibrary.coverSize.perRow', { count: columns })
  const position = `${(index / last) * 100}%`
  return (
    <div
      ref={groupRef}
      className="cover-size"
      role="group"
      aria-label={t('settingsLibrary.coverSize.label')}
      onPointerEnter={(event) => {
        if (event.pointerType === 'mouse') setHovered(true)
      }}
      onPointerLeave={() => setHovered(false)}
    >
      <button
        ref={smaller.ref}
        type="button"
        className="cover-size__button"
        aria-label={t('settingsLibrary.coverSize.smaller')}
        aria-disabled={index === 0 || undefined}
        {...smaller.props}
        onClick={index === 0 ? undefined : smaller.props.onClick}
      >
        <Minus aria-hidden="true" />
      </button>
      <div
        ref={track.ref}
        className={cx('cover-size__track', dragging && 'cover-size__track--drag')}
        role="slider"
        aria-label={t('settingsLibrary.coverSize.label')}
        aria-orientation="horizontal"
        aria-valuemin={1}
        aria-valuemax={COVER_SCALE_STEPS.length}
        aria-valuenow={index + 1}
        aria-valuetext={valueText}
        {...track.props}
        onPointerDown={onPointerDown}
        onPointerMove={(event) => {
          track.props.onPointerMove(event)
          onPointerMove(event)
        }}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerUp}
      >
        <div ref={railRef} className="cover-size__rail">
          {COVER_SCALE_STEPS.map((s, i) => (
            <span
              key={s}
              className={cx('cover-size__tick', s === 1 && 'cover-size__tick--default')}
              style={{ left: `${(i / last) * 100}%` }}
              aria-hidden="true"
            />
          ))}
          <span className="cover-size__thumb" style={{ left: position }} aria-hidden="true" />
        </div>
      </div>
      <button
        ref={larger.ref}
        type="button"
        className="cover-size__button"
        aria-label={t('settingsLibrary.coverSize.larger')}
        aria-disabled={index === last || undefined}
        {...larger.props}
        onClick={index === last ? undefined : larger.props.onClick}
      >
        <Plus aria-hidden="true" />
      </button>
      <span className="cover-size__value" aria-hidden="true">
        {valueText}
      </span>
    </div>
  )
})
