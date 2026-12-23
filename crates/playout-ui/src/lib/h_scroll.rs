//! The maths of a horizontal strip that scrolls without a native scroll bar (the Library's tab strip): whether it
//! overflows, the size and place of the custom bar's pill, dragging the pill, paging from the track, telling a drag of
//! the strip from a click on a tab, the wheel and the right stick.

use crate::dom::DomEvent;

/// Rounding slack: a strip at most this many pixels wider than its box does not count as overflowing.
pub const OVERFLOW_SLACK_PX: f64 = 1.0;

/// A pointer that moved at least this far sideways (and more sideways than up / down) drags instead of clicking.
pub const DRAG_THRESHOLD_PX: f64 = 8.0;

/// Pixels a second the right stick scrolls at full deflection (input/stick_scroll.rs's vertical speed).
pub const STICK_X_SPEED: f64 = 1400.0;

/// A wheel line (deltaMode 1) in pixels.
pub const WHEEL_LINE_PX: f64 = 40.0;

/// A click on the track scrolls this share of the visible width toward the click.
pub const PAGE_FRACTION: f64 = 0.8;

/// JS `Math.min(max, Math.max(min, value))` (`f64::clamp` panics when `min > max`).
fn clamp(value: f64, min: f64, max: f64) -> f64 {
    value.max(min).min(max)
}

/// JS `Math.sign` (`f64::signum` gives 1 for 0).
fn sign(value: f64) -> f64 {
    if value > 0.0 {
        1.0
    } else if value < 0.0 {
        -1.0
    } else {
        value
    }
}

/// Whether content `scroll_width` wide does not fit in a box `client_width` wide.
pub fn overflows(scroll_width: f64, client_width: f64) -> bool {
    scroll_width - client_width > OVERFLOW_SLACK_PX
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollMetrics {
    pub scroll_width: f64,
    pub client_width: f64,
    pub scroll_left: f64,
}

impl ScrollMetrics {
    /// The furthest the strip scrolls.
    fn max_left(&self) -> f64 {
        (self.scroll_width - self.client_width).max(0.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ThumbGeometry {
    /// The pill's width in pixels.
    pub width: f64,
    /// The pill's left edge from the track's, in pixels.
    pub left: f64,
}

/// The pill of a track `track_width` wide: as wide as the visible share of the content (never under `min_thumb`, never
/// over the track), so the further there is to scroll the shorter it is; placed at the scrolled fraction.
pub fn thumb_geometry(metrics: &ScrollMetrics, track_width: f64, min_thumb: f64) -> ThumbGeometry {
    let ScrollMetrics {
        scroll_width,
        client_width,
        scroll_left,
    } = *metrics;
    let track = track_width.max(0.0);
    let ratio = if scroll_width > 0.0 {
        clamp(client_width / scroll_width, 0.0, 1.0)
    } else {
        1.0
    };
    let width = track.min(min_thumb.max(track * ratio));
    let max = scroll_width - client_width;
    let fraction = if max > 0.0 {
        clamp(scroll_left / max, 0.0, 1.0)
    } else {
        0.0
    };
    ThumbGeometry {
        width,
        left: (track - width) * fraction,
    }
}

/// The scroll_left that puts the pill's left edge at `thumb_left` (dragging the pill); `metrics.scroll_left` is not
/// read.
pub fn scroll_left_for_thumb(
    thumb_left: f64,
    metrics: &ScrollMetrics,
    track_width: f64,
    thumb_width: f64,
) -> f64 {
    let max = metrics.max_left();
    let room = track_width - thumb_width;
    if room <= 0.0 || max == 0.0 {
        return 0.0;
    }
    clamp((thumb_left / room) * max, 0.0, max)
}

/// Where a click at `x` on the track (from its left edge) scrolls to: one page toward the click, or nowhere on the
/// pill.
pub fn page_target(x: f64, thumb: &ThumbGeometry, metrics: &ScrollMetrics) -> f64 {
    let max = metrics.max_left();
    let step = metrics.client_width * PAGE_FRACTION;
    if x < thumb.left {
        return clamp(metrics.scroll_left - step, 0.0, max);
    }
    if x > thumb.left + thumb.width {
        return clamp(metrics.scroll_left + step, 0.0, max);
    }
    metrics.scroll_left
}

/// Whether a pointer that moved (dx, dy) since it went down is dragging the strip (else it is still a click / tap).
/// `threshold`: DRAG_THRESHOLD_PX when left out.
pub fn is_drag(dx: f64, dy: f64, threshold: Option<f64>) -> bool {
    dx.abs() >= threshold.unwrap_or(DRAG_THRESHOLD_PX) && dx.abs() > dy.abs()
}

/// What [`wheel_delta_x`] reads of a wheel event.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WheelDelta {
    pub delta_x: f64,
    pub delta_y: f64,
    /// 0 pixels, 1 lines, 2 pages.
    pub delta_mode: i32,
}

impl From<&DomEvent> for WheelDelta {
    fn from(event: &DomEvent) -> Self {
        WheelDelta {
            delta_x: event.delta_x,
            delta_y: event.delta_y,
            delta_mode: event.delta_mode,
        }
    }
}

/// How far one wheel event scrolls the strip sideways: the larger axis (a vertical wheel scrolls it too), in pixels.
pub fn wheel_delta_x(event: impl Into<WheelDelta>, page_px: f64) -> f64 {
    let event = event.into();
    let delta = if event.delta_x.abs() > event.delta_y.abs() {
        event.delta_x
    } else {
        event.delta_y
    };
    match event.delta_mode {
        1 => delta * WHEEL_LINE_PX,
        2 => delta * page_px,
        _ => delta,
    }
}

/// How far the right stick scrolls in `ms` milliseconds at `deflection` (-1 left .. 1 right, past the dead zone):
/// gently near the centre, quickly at the edge (the vertical stick scroll's curve).
pub fn stick_step_x(deflection: f64, ms: f64) -> f64 {
    if deflection == 0.0 {
        return 0.0;
    }
    let seconds = ms.max(0.0).min(50.0) / 1000.0;
    sign(deflection) * deflection * deflection * STICK_X_SPEED * seconds
}

/// The scroll_left that brings an item (`item_left` from the content's start, `item_width` wide) fully into view, at
/// least `margin` pixels inside both edges (the strip's faded ends), moving as little as possible; unchanged when it
/// already is. An item wider than the room left between the margins lines up with the start margin.
pub fn reveal_left(item_left: f64, item_width: f64, metrics: &ScrollMetrics, margin: f64) -> f64 {
    let max = metrics.max_left();
    let room = (metrics.client_width - 2.0 * margin).max(0.0);
    let mut left = metrics.scroll_left;
    if item_width > room || item_left - margin < left {
        left = item_left - margin;
    } else if item_left + item_width + margin > left + metrics.client_width {
        left = item_left + item_width + margin - metrics.client_width;
    }
    clamp(left, 0.0, max)
}

/// What [`carry_step`] answers.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CarryStep {
    /// The whole pixels to scroll now.
    pub px: f64,
    /// The remainder to carry to the next step.
    pub carry: f64,
}

/// Whole-pixel steps from fractional ones: scrollLeft snaps to device pixels, so a light push of the stick (well under
/// a pixel a frame) would be lost frame after frame. Adds `step` to the carried remainder and returns the whole pixels
/// to scroll now and the remainder to carry; a change of direction drops the old remainder.
pub fn carry_step(carry: f64, step: f64) -> CarryStep {
    let start = if sign(carry) != 0.0 && sign(carry) != sign(step) {
        0.0
    } else {
        carry
    };
    let total = start + step;
    // `|| 0`: neither -0 nor NaN.
    let px = Some(total.trunc())
        .filter(|px| *px != 0.0 && !px.is_nan())
        .unwrap_or(0.0);
    CarryStep {
        px,
        carry: total - px,
    }
}
