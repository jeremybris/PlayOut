//! Where the displays are in device-independent pixels.
//!
//! Windows places displays in physical pixels. Electron (Chromium) lays them out again in device-independent pixels:
//! the primary one at the origin, and every other one against the edge it touches, each in its own scale. Dividing the
//! physical origin by the scale instead would make displays of different scales overlap.

use playout_core::host::Bounds;

/// A display as Windows has it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Physical {
    pub bounds: Bounds,
    pub scale: f64,
}

fn scaled(value: i32, scale: f64) -> i32 {
    (f64::from(value) / scale).round() as i32
}

/// Whether the ranges `a..a+a_len` and `b..b+b_len` share more than a point.
fn overlap(a: i32, a_len: i32, b: i32, b_len: i32) -> bool {
    a < b + b_len && b < a + a_len
}

/// Where `child` goes against `parent` (already placed at `placed`), when they touch.
fn against(parent: &Physical, placed: Bounds, child: &Physical) -> Option<Bounds> {
    let (p, c) = (parent.bounds, child.bounds);
    let width = scaled(c.width, child.scale);
    let height = scaled(c.height, child.scale);
    // How far the child starts along the shared edge: measured on the display that part of the edge belongs to.
    let along = |offset: i32| {
        scaled(
            offset,
            if offset >= 0 {
                parent.scale
            } else {
                child.scale
            },
        )
    };
    if overlap(p.y, p.height, c.y, c.height) {
        let y = placed.y + along(c.y - p.y);
        if c.x == p.x + p.width {
            return Some(Bounds::new(placed.x + placed.width, y, width, height));
        }
        if c.x + c.width == p.x {
            return Some(Bounds::new(placed.x - width, y, width, height));
        }
    }
    if overlap(p.x, p.width, c.x, c.width) {
        let x = placed.x + along(c.x - p.x);
        if c.y == p.y + p.height {
            return Some(Bounds::new(x, placed.y + placed.height, width, height));
        }
        if c.y + c.height == p.y {
            return Some(Bounds::new(x, placed.y - height, width, height));
        }
    }
    None
}

/// The bounds of every display in device-independent pixels, in the order given. `primary` is the index of the one at
/// the origin.
pub fn layout(displays: &[Physical], primary: usize) -> Vec<Bounds> {
    let mut placed: Vec<Option<Bounds>> = vec![None; displays.len()];
    let own = |d: &Physical| {
        Bounds::new(
            scaled(d.bounds.x, d.scale),
            scaled(d.bounds.y, d.scale),
            scaled(d.bounds.width, d.scale),
            scaled(d.bounds.height, d.scale),
        )
    };
    let Some(first) = displays.get(primary) else {
        return Vec::new();
    };
    placed[primary] = Some(own(first));
    loop {
        let next = displays.iter().enumerate().find_map(|(index, child)| {
            if placed[index].is_some() {
                return None;
            }
            displays.iter().zip(&placed).find_map(|(parent, at)| {
                against(parent, (*at)?, child).map(|bounds| (index, bounds))
            })
        });
        match next {
            Some((index, bounds)) => placed[index] = Some(bounds),
            None => break,
        }
    }
    displays
        .iter()
        .zip(placed)
        // A display that touches none (it cannot happen in Windows' own settings) keeps its scaled origin.
        .map(|(d, at)| at.unwrap_or_else(|| own(d)))
        .collect()
}

/// A rectangle of device-independent pixels on a display, in physical pixels.
pub fn to_physical(rect: Bounds, dip: Bounds, physical: Bounds, scale: f64) -> Bounds {
    let px = |value: i32| (f64::from(value) * scale).round() as i32;
    Bounds::new(
        physical.x + px(rect.x - dip.x),
        physical.y + px(rect.y - dip.y),
        px(rect.width),
        px(rect.height),
    )
}

#[cfg(test)]
#[path = "display_layout_tests.rs"]
mod tests;
