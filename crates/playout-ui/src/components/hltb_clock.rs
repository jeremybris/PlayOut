use std::f64::consts::PI;
use std::sync::LazyLock;

use dioxus::prelude::*;

use crate::lib::band_icon::{band_fill, band_icon_size, slice_path};

/// The dial's centre and face radius inside the 24-unit stopwatch (the buttons sit above it).
const CX: f64 = 12.0;
const CY: f64 = 13.6;
const FACE: f64 = 7.0;

/// `+value.toFixed(2)`.
fn round2(value: f64) -> f64 {
    format!("{value:.2}").parse().unwrap_or(value)
}

/// The twelve marks round the face, as in the user's stopwatch picture.
static MARKS: LazyLock<Vec<(f64, f64)>> = LazyLock::new(|| {
    (0..12)
        .map(|i| {
            let a = (PI / 6.0) * f64::from(i);
            (round2(CX + 5.4 * a.sin()), round2(CY - 5.4 * a.cos()))
        })
        .collect()
});

pub const HLTB_SLICE_RED: &str = "#f2453d";

/// A Filters > H.L.T.B. band's stopwatch before its name: band `step` of `steps` (1 = shortest). The slice starts at
/// the top of the dial and fills clockwise one seventh per band, so the longest band is almost full (6/7), with the hand
/// at the slice's edge; the whole stopwatch grows with the band, like Filters > Size's pies (size_pie.rs). Drawn in
/// the text colour, like the pies, in the box Platform's console pictures use so the rows line up. In Filters > H.L.T.B.
/// the time slice is red (`red_slice`); the Sort menu's stopwatch stays all in the text colour.
#[component]
pub fn HltbClock(step: usize, steps: usize, #[props(default)] red_slice: bool) -> Element {
    let fill: f64 = band_fill(step as f64, steps as f64);
    let size = band_icon_size(step as f64, steps as f64);
    let angle = 2.0 * PI * fill;
    let hand_x = format!("{:.2}", CX + 5.2 * angle.sin());
    let hand_y = format!("{:.2}", CY - 5.2 * angle.cos());
    let ring = FACE + 1.1;
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            svg {
                class: "hltb-clock",
                "viewBox": "0 0 24 24",
                style: "width: {size}; height: {size};",
                "data-fill": "{fill:.3}",
                "fill": "currentColor",
                // The top button and its stem, and the two side buttons.
                rect { "x": "9.6", "y": "0.6", "width": "4.8", "height": "2", "rx": "0.7" }
                rect { "x": "11.1", "y": "2.4", "width": "1.8", "height": "2" }
                rect {
                    "x": "3",
                    "y": "4.3",
                    "width": "3.4",
                    "height": "1.8",
                    "rx": "0.6",
                    "transform": "rotate(-45 4.7 5.2)",
                }
                rect {
                    "x": "17.6",
                    "y": "4.3",
                    "width": "3.4",
                    "height": "1.8",
                    "rx": "0.6",
                    "transform": "rotate(45 19.3 5.2)",
                }
                // The case, the face and the time slice.
                circle {
                    "cx": "{CX}",
                    "cy": "{CY}",
                    "r": "{ring}",
                    "fill": "none",
                    "stroke": "currentColor",
                    "stroke-width": "2.2",
                }
                circle { "cx": "{CX}", "cy": "{CY}", "r": "{FACE}", "opacity": "0.14" }
                path {
                    "d": slice_path(CX, CY, FACE, fill),
                    "fill": red_slice.then_some(HLTB_SLICE_RED),
                    "opacity": if red_slice { "0.9" } else { "0.45" },
                }
                for (i , (x , y)) in MARKS.iter().enumerate() {
                    circle { key: "{i}", "cx": "{x}", "cy": "{y}", "r": "0.6" }
                }
                // The hand at the slice's edge, on its pivot.
                line {
                    "x1": "{CX}",
                    "y1": "{CY}",
                    "x2": "{hand_x}",
                    "y2": "{hand_y}",
                    "stroke": "currentColor",
                    "stroke-width": "1.4",
                    "stroke-linecap": "round",
                }
                circle { "cx": "{CX}", "cy": "{CY}", "r": "1.3" }
            }
        }
    }
}
