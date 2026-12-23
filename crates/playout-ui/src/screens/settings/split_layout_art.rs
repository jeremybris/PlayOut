//! The picture of a two-player split screen: the port of SplitLayoutArt.tsx.

use dioxus::prelude::*;

/// How the screen is split: `'stacked' | 'sideBySide'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SplitLayout {
    Stacked,
    SideBySide,
}

impl SplitLayout {
    pub const fn as_str(self) -> &'static str {
        match self {
            SplitLayout::Stacked => "stacked",
            SplitLayout::SideBySide => "sideBySide",
        }
    }
}

/// A screen split for two players: a rectangle divided by a line through the middle, horizontal (stacked: 1 on top,
/// 2 below) or vertical (side by side: 1 left, 2 right), each half numbered.
#[component]
pub fn SplitLayoutArt(layout: SplitLayout) -> Element {
    let stacked = layout == SplitLayout::Stacked;
    rsx! {
        svg {
            class: "split-art",
            view_box: "0 0 64 40",
            "width": "64",
            "height": "40",
            "aria-hidden": "true",
            "focusable": "false",
            rect {
                class: "split-art__frame",
                "x": "1.5",
                "y": "1.5",
                "width": "61",
                "height": "37",
                "rx": "4",
            }
            if stacked {
                line { class: "split-art__line", x1: "1.5", y1: "20", x2: "62.5", y2: "20" }
            } else {
                line { class: "split-art__line", x1: "32", y1: "1.5", x2: "32", y2: "38.5" }
            }
            text {
                class: "split-art__num",
                "x": if stacked { "32" } else { "16.75" },
                "y": if stacked { "11" } else { "20" },
                "1"
            }
            text {
                class: "split-art__num",
                "x": if stacked { "32" } else { "47.25" },
                "y": if stacked { "29.25" } else { "20" },
                "2"
            }
        }
    }
}
