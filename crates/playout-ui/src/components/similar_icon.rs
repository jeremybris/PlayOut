use dioxus::prelude::*;

use crate::react::use_id;

/// The Similar button's glyph: two overlapping circles, the right one filled softly and their overlap striped, drawn
/// like the Lucide icons beside it (24 x 24, 2-wide strokes in the current colour) so it takes the page's icon colour.
#[component]
pub fn SimilarIcon(
    /// `SVGProps`: put on the `<svg>` after its own attributes, so they win.
    #[props(extends = GlobalAttributes)]
    attributes: Vec<Attribute>,
) -> Element {
    let id = use_id().replace(':', "");
    let left = format!("similar-left-{id}");
    let right = format!("similar-right-{id}");
    let outside_left = format!("similar-outside-{id}");
    rsx! {
        svg {
            "viewBox": "0 0 24 24",
            "fill": "none",
            "stroke": "currentColor",
            "stroke-width": "2",
            "stroke-linecap": "round",
            "stroke-linejoin": "round",
            "aria-hidden": "true",
            ..attributes,
            defs {
                clipPath { id: "{left}",
                    circle { "cx": "8.5", "cy": "12", "r": "6.5" }
                }
                clipPath { id: "{right}",
                    circle { "cx": "15.5", "cy": "12", "r": "6.5" }
                }
                mask { id: "{outside_left}",
                    rect { "width": "24", "height": "24", "fill": "white", "stroke": "none" }
                    circle { "cx": "8.5", "cy": "12", "r": "6.5", "fill": "black", "stroke": "none" }
                }
            }
            // The right circle's own part, filled softly (the overlap stays clear for its stripes).
            circle {
                "cx": "15.5",
                "cy": "12",
                "r": "6.5",
                "fill": "currentColor",
                "fill-opacity": "0.35",
                "stroke": "none",
                "mask": "url(#{outside_left})",
            }
            // The overlap's stripes.
            g { "clip-path": "url(#{left})",
                g { "clip-path": "url(#{right})", "stroke-width": "1.4",
                    path { "d": "M10 10.5 13.5 7" }
                    path { "d": "M10 14 14 10" }
                    path { "d": "M10.5 17 14 13.5" }
                }
            }
            circle { "cx": "8.5", "cy": "12", "r": "6.5" }
            circle { "cx": "15.5", "cy": "12", "r": "6.5" }
        }
    }
}
