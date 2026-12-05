import type { Game } from '@shared/types'
import { useState, type ReactElement } from 'react'
import { cx } from '../../lib/cx'
import { createLog } from '../../lib/log'
import { heroIsCoverFallback, heroUrl } from '../../lib/media'
import {
  EMPTY_HERO_LAYERS,
  advanceHeroLayers,
  dropHeroLayer,
  markHeroLayerLoaded,
  settleHeroLayer
} from './heroLayers'

const log = createLog('library:hero')

export interface HeroBackdropProps {
  game: Game | undefined
}

/**
 * Full-bleed hero art of the focused game behind the Library (blurred by .library__backdrop). A new image is
 * stacked on top of the current one and faded in once it has loaded (crossfade --dur-hero); the layers
 * underneath, including the art on screen, are kept until the new one has fully faded in and are dropped
 * when that fade ends, so the art never flashes to the background between games, even when focus moves
 * again before the new art has loaded (rules in heroLayers.ts).
 */
export function HeroBackdrop({ game }: HeroBackdropProps): ReactElement {
  const url = game ? heroUrl(game) : undefined
  const blur = game ? heroIsCoverFallback(game) : false
  const [state, setState] = useState(EMPTY_HERO_LAYERS)

  // Adjust the layer stack from the new props during render (React's "previous props" pattern).
  const next = advanceHeroLayers(state, url, blur)
  if (next !== state) setState(next)

  const markLoaded = (key: number): void => setState((s) => markHeroLayerLoaded(s, key))
  const dropLayer = (key: number): void => setState((s) => dropHeroLayer(s, key))
  const settle = (key: number): void => setState((s) => settleHeroLayer(s, key))

  return (
    <div className="backdrop" aria-hidden="true">
      {state.layers.map((layer) => (
        <div
          key={layer.key}
          className={cx(
            'backdrop__layer',
            layer.loaded && !layer.leaving && 'backdrop__layer--visible'
          )}
          onTransitionEnd={(event) => {
            if (event.propertyName === 'opacity') settle(layer.key)
          }}
        >
          <img
            className={cx('backdrop__art', layer.blur && 'backdrop__art--blur')}
            src={layer.url}
            alt=""
            decoding="async"
            draggable={false}
            onLoad={() => markLoaded(layer.key)}
            onError={() => {
              log.warn(`hero art failed to load: ${layer.url}`)
              dropLayer(layer.key)
            }}
          />
        </div>
      ))}
    </div>
  )
}
