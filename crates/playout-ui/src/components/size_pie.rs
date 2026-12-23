use dioxus::prelude::*;

use crate::lib::band_icon::{band_fill, band_icon_size, size_color, slice_path};

/// A Filters > Size band's pie before its name: band `step` of `steps` (1 = smallest). The slice starts at the top and
/// fills clockwise one eighth per band, so the largest band is almost full (7/8), and the whole pie grows with the band.
/// Drawn in the box Platform's console pictures use so the rows line up.
#[component]
pub fn SizePie(
    step: usize,
    steps: usize,
    /// Blue (smallest) to yellow to red (largest), for Filters > Size; else the text colour (the Sort menu's icon).
    #[props(default)]
    colored: bool,
) -> Element {
    let fill: f64 = band_fill(step as f64, steps as f64);
    let size = band_icon_size(step as f64, steps as f64);
    let mut style = format!("width: {size}; height: {size};");
    if colored {
        style.push_str(&format!(
            " color: {};",
            size_color(step as f64, steps as f64)
        ));
    }
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            svg {
                class: "size-pie",
                "viewBox": "0 0 24 24",
                style: "{style}",
                "data-fill": "{fill:.3}",
                circle {
                    "cx": "12",
                    "cy": "12",
                    "r": "10.5",
                    "fill": "none",
                    "stroke": "currentColor",
                    "stroke-opacity": "0.45",
                    "stroke-width": "1.5",
                }
                path { "d": slice_path(12.0, 12.0, 10.0, fill), "fill": "currentColor" }
            }
        }
    }
}
