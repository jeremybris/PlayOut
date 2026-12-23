//! Where a SelectField-style popup list goes (SelectField's pill popup, the Edit sheet's Genres & Tags dropdown).

use crate::dom::{self, DomRect, NodeRef};

/// Gap between the anchor and the popup, in canvas units.
const MENU_GAP_U: f64 = 8.0;
/// Estimated popup height per option and padding, in canvas units (placement only; the list scrolls).
const MENU_ITEM_U: f64 = 60.0;
const MENU_PAD_U: f64 = 24.0;
/// Kept clear at the top of the window by a list that opens upward: the status bar (clock, battery, Wi-Fi) floats
/// there over the game page and the Edit sheet, and would cover the list's first rows.
const TOP_INSET_U: f64 = 130.0;

/// The popup's inline style, in pixels. A list that opens downward has `top`, one that opens upward `bottom`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SelectMenuStyle {
    pub left: f64,
    /// The gap to the window's right edge, for a list lined up with its anchor's right edge (`left` is unused then).
    pub right: Option<f64>,
    pub min_width: f64,
    pub max_width: f64,
    pub max_height: f64,
    pub top: Option<f64>,
    pub bottom: Option<f64>,
}

impl SelectMenuStyle {
    /// The declarations for a `style` attribute.
    pub fn css(&self) -> String {
        let side = match self.right {
            Some(right) => format!("right: {right}px;"),
            None => format!("left: {}px;", self.left),
        };
        let mut css = format!(
            "{side} min-width: {}px; max-width: {}px; max-height: {}px;",
            self.min_width, self.max_width, self.max_height
        );
        if let Some(top) = self.top {
            css.push_str(&format!(" top: {top}px;"));
        }
        if let Some(bottom) = self.bottom {
            css.push_str(&format!(" bottom: {bottom}px;"));
        }
        css
    }
}

/// What `place_select_menu` found.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SelectMenuPlacement {
    pub style: SelectMenuStyle,
    /// The list opens upward.
    pub above: bool,
}

/// Popup position: left-aligned with and at least as wide as its anchor (the pill, or the Edit sheet's Genres & Tags
/// field); below it unless above has more room. Never taller than that room (less a gap at the window's edge): a
/// long list scrolls inside it (.select-menu > .menu) instead of running off the window.
///
/// `align_end`: lined up with the anchor's right edge instead, growing to the left (an anchor at a row's right end).
///
/// PORT-NOTE: the page answers asynchronously, so this is `async`; `None` when the anchor is gone.
pub async fn place_select_menu(
    anchor: NodeRef,
    count: usize,
    align_end: bool,
) -> Option<SelectMenuPlacement> {
    let (rect, window) = futures::join!(anchor.rect(), dom::window_info());
    let window = window?;
    let rect = rect?;
    let mut placed = select_menu_placement(&rect, window.inner_width, window.inner_height, count);
    if align_end {
        align_to_end(
            &mut placed.style,
            &rect,
            window.inner_width,
            window.inner_height,
        );
    }
    Some(placed)
}

/// The arithmetic of [`place_select_menu`], for an anchor and a window of known sizes.
pub fn select_menu_placement(
    rect: &DomRect,
    inner_width: f64,
    inner_height: f64,
    count: usize,
) -> SelectMenuPlacement {
    let unit = inner_height / 1080.0;
    let gap = MENU_GAP_U * unit;
    let estimate = (count as f64 * MENU_ITEM_U * unit + MENU_PAD_U * unit).min(inner_height * 0.8);
    let below = inner_height - rect.bottom - gap;
    let upward = rect.top - gap - TOP_INSET_U * unit;
    let above = below < estimate && upward > below;
    let room = (if above { upward } else { below }) - gap;
    let mut style = SelectMenuStyle {
        left: js_round(rect.left),
        right: None,
        min_width: js_round(rect.width),
        // Never past the window's right edge: a long option's name is cut short (…) instead.
        max_width: js_round(rect.width).max(js_round(inner_width - rect.left - gap)),
        // At least a few rows, should the anchor sit at the very edge.
        max_height: js_round(
            (inner_height * 0.8).min(room.max(3.0 * MENU_ITEM_U * unit + MENU_PAD_U * unit)),
        ),
        top: None,
        bottom: None,
    };
    if above {
        style.bottom = Some(js_round(inner_height - rect.top + gap));
    } else {
        style.top = Some(js_round(rect.bottom + gap));
    }
    SelectMenuPlacement { style, above }
}

/// Line the list up with its anchor's right edge; it may grow to the window's left edge.
fn align_to_end(style: &mut SelectMenuStyle, rect: &DomRect, inner_width: f64, inner_height: f64) {
    let gap = MENU_GAP_U * inner_height / 1080.0;
    style.right = Some(js_round(inner_width - rect.right));
    style.max_width = js_round(rect.width).max(js_round(rect.right - gap));
}

/// `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

// PORT-NOTE: selectMenuPlacement.ts has no test file; these check the arithmetic split from the page's answers.
#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f64, top: f64, width: f64, height: f64) -> DomRect {
        DomRect {
            left,
            top,
            right: left + width,
            bottom: top + height,
            width,
            height,
            ..Default::default()
        }
    }

    #[test]
    fn a_menu_goes_below_its_anchor_when_there_is_room() {
        let placed = select_menu_placement(&rect(100.0, 200.0, 300.0, 50.0), 1920.0, 1080.0, 4);
        assert!(!placed.above);
        assert_eq!(placed.style.top, Some(258.0));
        assert_eq!(placed.style.bottom, None);
        assert_eq!(placed.style.left, 100.0);
        assert_eq!(placed.style.min_width, 300.0);
        assert_eq!(placed.style.max_width, 1812.0);
        assert_eq!(placed.style.max_height, 814.0);
    }

    #[test]
    fn a_menu_at_a_rows_end_grows_to_the_left() {
        let anchor = rect(1500.0, 200.0, 300.0, 50.0);
        let mut style = select_menu_placement(&anchor, 1920.0, 1080.0, 4).style;
        align_to_end(&mut style, &anchor, 1920.0, 1080.0);
        assert_eq!(style.max_width, 1792.0);
        assert_eq!(
            style.css(),
            "right: 120px; min-width: 300px; max-width: 1792px; max-height: 814px; top: 258px;"
        );
    }

    #[test]
    fn a_menu_near_the_bottom_opens_upward() {
        let placed = select_menu_placement(&rect(100.0, 1000.0, 300.0, 50.0), 1920.0, 1080.0, 10);
        assert!(placed.above);
        assert_eq!(placed.style.top, None);
        assert_eq!(placed.style.bottom, Some(88.0));
        assert_eq!(placed.style.max_height, 854.0);
    }
}
