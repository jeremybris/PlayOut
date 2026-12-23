//! What changed between two pictures of the offscreen page: the rectangle Chromium reported with each frame (`paint`)
//! and Windows.Graphics.Capture does not. The in-game overlay sends only that part into the game.

use playout_core::host::{Bitmap, Bounds};

/// The smallest rectangle around every pixel that differs. The whole picture when its size changed, `None` when the
/// two are alike.
pub fn changed_area(before: &Bitmap, after: &Bitmap) -> Option<Bounds> {
    let (width, height) = (after.width as usize, after.height as usize);
    let row = width * 4;
    if (before.width, before.height) != (after.width, after.height)
        || before.bgra.len() != after.bgra.len()
        || after.bgra.len() != row * height
    {
        return Some(Bounds::new(0, 0, width as i32, height as i32));
    }
    if row == 0 {
        return None;
    }
    let rows = || {
        before
            .bgra
            .chunks_exact(row)
            .zip(after.bgra.chunks_exact(row))
    };
    let top = rows().position(|(old, new)| old != new)?;
    let bottom = rows().rposition(|(old, new)| old != new)? + 1;
    // The changed columns so far: only what lies outside them is looked at in the next row.
    let (mut left, mut right) = (width, 0);
    for (old, new) in rows().take(bottom).skip(top) {
        if old == new {
            continue;
        }
        let differs = |x: &usize| old[x * 4..][..4] != new[x * 4..][..4];
        left = (0..left).find(differs).unwrap_or(left);
        right = (right..width).rev().find(differs).map_or(right, |x| x + 1);
    }
    Some(Bounds::new(
        left as i32,
        top as i32,
        (right - left) as i32,
        (bottom - top) as i32,
    ))
}

#[cfg(test)]
#[path = "frame_diff_tests.rs"]
mod tests;
