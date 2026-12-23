use dioxus::prelude::*;

use crate::lib::band_icon::{review_gold, star_clip_top, star_fill, STAR};
use crate::react::use_id;

/// A Filters > Reviews band's star before its name: band `step` of `steps` (1 = lowest). The outline is always drawn,
/// faint like SizePie's ring so the fill stands apart from it; the inside fills from the bottom up, one equal share per
/// band of the inside the outline leaves showing, so 95-100 is full and 0-40 keeps a visible sliver at its feet
/// (band_icon.rs star_fill, star_clip_top). Every star is the same size, drawn in the text colour like Size's pies and
/// H.L.T.B.'s stopwatches, in the box Platform's console pictures use so the rows line up. The fill's clip has an id
/// of its own (use_id), so the stars of one menu never share one.
#[component]
pub fn ReviewStarIcon(
    step: usize,
    steps: usize,
    /// In gold, brighter for better bands (Filters > Reviews); else the text colour (the Sort menu's icon).
    #[props(default)]
    gold: bool,
) -> Element {
    let fill: f64 = star_fill(step as f64, steps as f64);
    let top: f64 = star_clip_top(step as f64, steps as f64);
    let clip_id = format!("review-star-{}", id_part(&use_id()));
    let style = gold.then(|| format!("color: {};", review_gold(step as f64, steps as f64)));
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            svg {
                class: "review-star",
                "viewBox": "0 0 24 24",
                "data-fill": "{fill:.3}",
                style,
                defs {
                    clipPath { id: "{clip_id}",
                        rect {
                            "x": "0",
                            "y": "{top:.2}",
                            "width": "24",
                            "height": format!("{:.2}", 24.0 - top),
                        }
                    }
                }
                path { "d": STAR, "fill": "currentColor", "clip-path": "url(#{clip_id})" }
                path {
                    "d": STAR,
                    "fill": "none",
                    "stroke": "currentColor",
                    "stroke-opacity": "0.45",
                    "stroke-width": "1.5",
                    "stroke-linejoin": "round",
                }
            }
        }
    }
}

/// `useId().replace(/[^a-zA-Z0-9_-]/g, '')`: the id's characters that are safe inside `url(#...)`.
pub(super) fn id_part(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect()
}
