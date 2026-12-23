//! Stepping through a game's screenshots. The port of lib/screenshots.ts.

/// The step from `index` by `delta` through `count` screenshots, wrapping round at both ends.
pub fn step_screenshot(index: usize, delta: i64, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (index as i64 + delta).rem_euclid(count as i64) as usize
}
