//! Shared shape of the band icons before Filters > Size's and Filters > H.L.T.B.'s choices (SizePie, HltbClock): a
//! slice that fills more for each larger band, and an icon that grows with the band. The port of lib/bandIcon.ts.

use std::f64::consts::PI;
use std::sync::LazyLock;

/// JS `value.toFixed(2)`: like `{:.2}`, except that an exact tie rounds away from zero (Rust rounds it to even).
fn to_fixed2(value: f64) -> String {
    // Two decimals tie exactly only on an odd number of eighths, and those are exact in binary.
    let eighths = value * 8.0;
    if eighths.fract() == 0.0 && eighths % 2.0 != 0.0 {
        return format!("{:.2}", value + value.signum() * 0.001);
    }
    // `+ 0.0`: JS prints -0 as "0.00".
    format!("{:.2}", value + 0.0)
}

/// `step` as a band of `steps` (1 = the first).
fn band_step(step: f64, steps: f64) -> f64 {
    step.max(1.0).min(steps)
}

/// Where band `step` of `steps` stands between the first (0) and the last (1).
fn band_share(step: f64, steps: f64) -> f64 {
    if steps > 1.0 {
        ((step - 1.0) / (steps - 1.0)).max(0.0).min(1.0)
    } else {
        1.0
    }
}

/// How much of a band icon's slice is filled for band `step` of `steps` (1 = smallest): one more share per band, out of
/// one share more than there are bands, so the largest band is almost full (Size: 7/8, H.L.T.B.: 6/7).
pub fn band_fill(step: f64, steps: f64) -> f64 {
    band_step(step, steps) / (steps + 1.0)
}

/// A band icon's width and height: the whole icon grows with the band, from about half the box Platform's console
/// pictures use for the smallest to nearly the full box for the largest.
pub fn band_icon_size(step: f64, steps: f64) -> String {
    let grow = if steps > 1.0 {
        (band_step(step, steps) - 1.0) / (steps - 1.0)
    } else {
        1.0
    };
    format!("calc({} * var(--u))", to_fixed2(19.0 + 19.0 * grow))
}

/// How much of Filters > Reviews' star is filled for band `step` of `steps` (1 = lowest): one share per band, so the
/// best band is full and the lowest keeps a sliver (1/9 of nine bands). Unlike band_fill, the top band is complete.
pub fn star_fill(step: f64, steps: f64) -> f64 {
    band_step(step, steps) / steps
}

/// A slice of a circle that starts at the top and runs clockwise for `fill` (0-1) of the way round.
pub fn slice_path(cx: f64, cy: f64, r: f64, fill: f64) -> String {
    let angle = 2.0 * PI * fill;
    let x = to_fixed2(cx + r * angle.sin());
    let y = to_fixed2(cy - r * angle.cos());
    let large = if fill > 0.5 { 1 } else { 0 };
    format!("M{cx} {cy} L{cx} {} A{r} {r} 0 {large} 1 {x} {y} Z", cy - r)
}

/// A five-point star in a 24 x 24 box (the game page's StarRating and Filters > Reviews' ReviewStarIcon).
pub const STAR: &str =
    "M12 1.6l3.09 6.26 6.91 1-5 4.87 1.18 6.88L12 17.36l-6.18 3.25L7 13.73 2 8.86l6.91-1z";

type Pt = (f64, f64);

/// STAR's corners, in order (the path above, written out).
const STAR_POINTS: &[Pt] = &[
    (12.0, 1.6),
    (15.09, 7.86),
    (22.0, 8.86),
    (17.0, 13.73),
    (18.18, 20.61),
    (12.0, 17.36),
    (5.82, 20.61),
    (7.0, 13.73),
    (2.0, 8.86),
    (8.91, 7.86),
];

/// Half the width of ReviewStarIcon's outline: how far into the star the outline covers.
pub const STAR_STROKE_HALF: f64 = 0.75;

fn polygon_area(pts: &[Pt]) -> f64 {
    let mut a = 0.0;
    for (i, (x1, y1)) in pts.iter().enumerate() {
        let (x2, y2) = pts[(i + 1) % pts.len()];
        a += x1 * y2 - x2 * y1;
    }
    a / 2.0
}

/// A polygon shrunk by `d` on every side: each edge moved inward by `d`, corners where neighbouring edges meet.
fn inset_polygon(pts: &[Pt], d: f64) -> Vec<Pt> {
    struct Line {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    }
    let sign = if polygon_area(pts) > 0.0 { 1.0 } else { -1.0 };
    let n = pts.len();
    let lines: Vec<Line> = pts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let q = pts[(i + 1) % n];
            let dx = q.0 - p.0;
            let dy = q.1 - p.1;
            let len = dx.hypot(dy);
            Line {
                x: p.0 - (dy / len) * sign * d,
                y: p.1 + (dx / len) * sign * d,
                dx,
                dy,
            }
        })
        .collect();
    lines
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let a = &lines[(i + n - 1) % n];
            let t = ((b.x - a.x) * b.dy - (b.y - a.y) * b.dx) / (a.dx * b.dy - a.dy * b.dx);
            (a.x + a.dx * t, a.y + a.dy * t)
        })
        .collect()
}

/// The part of a polygon at or below the line y = `c` (y grows downward).
fn clip_below(pts: &[Pt], c: f64) -> Vec<Pt> {
    let mut out = Vec::new();
    for (i, p) in pts.iter().enumerate() {
        let q = pts[(i + 1) % pts.len()];
        let p_in = p.1 >= c;
        if p_in {
            out.push(*p);
        }
        if p_in != (q.1 >= c) {
            out.push((p.0 + ((q.0 - p.0) * (c - p.1)) / (q.1 - p.1), c));
        }
    }
    out
}

/// The star's inside that ReviewStarIcon's outline leaves showing (STAR shrunk by half the outline's width).
pub static STAR_INNER: LazyLock<Vec<(f64, f64)>> =
    LazyLock::new(|| inset_polygon(STAR_POINTS, STAR_STROKE_HALF));

/// How much of the star's visible inside (STAR_INNER) lies at or below y = `c`, from 0 to 1.
pub fn star_visible_fill_below(c: f64) -> f64 {
    polygon_area(&clip_below(&STAR_INNER, c)).abs() / polygon_area(&STAR_INNER).abs()
}

/// Where ReviewStarIcon's bottom-up fill stops (its clip's top, in the 24 x 24 box) for band `step` of `steps`: chosen
/// so the filled part of the inside the outline leaves showing is star_fill's share of it, so each band shows the same
/// step more than the one below and the lowest keeps a visible sliver. The best band fills the whole box.
pub fn star_clip_top(step: f64, steps: f64) -> f64 {
    let fill = star_fill(step, steps);
    if fill >= 1.0 {
        return 0.0;
    }
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for (_, y) in STAR_INNER.iter() {
        lo = lo.min(*y);
        hi = hi.max(*y);
    }
    for _ in 0..50 {
        let mid = (lo + hi) / 2.0;
        if star_visible_fill_below(mid) > fill {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo + hi) / 2.0
}

/// Filters > Reviews' gold for band `step` of `steps` (1 = lowest): the same gold hue throughout, brighter for better
/// reviews, so 95-100 is the brightest and 0-40 the dimmest.
pub fn review_gold(step: f64, steps: f64) -> String {
    let t = band_share(step, steps);
    let mix = |from: f64, to: f64| ((from + (to - from) * t) * 10.0).round() / 10.0;
    format!(
        "hsl({} {}% {}%)",
        mix(40.0, 48.0),
        mix(55.0, 100.0),
        mix(28.0, 62.0)
    )
}

/// Filters > Size's colour for band `step` of `steps` (1 = smallest): blue for the smallest games, through yellow in
/// the middle, to red for the largest, like a heat scale.
pub fn size_color(step: f64, steps: f64) -> String {
    let t = band_share(step, steps);
    // Blue (215°) to yellow (50°) over the first half, yellow to red (0°) over the second.
    let hue = if t <= 0.5 {
        215.0 - (215.0 - 50.0) * (t / 0.5)
    } else {
        50.0 - 50.0 * ((t - 0.5) / 0.5)
    };
    format!("hsl({} 85% 58%)", hue.round())
}
