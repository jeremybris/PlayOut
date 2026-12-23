//! A review score as five stars: the port of StarRating.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;

use crate::i18n::use_t;
use crate::lib::band_icon::STAR;
use crate::lib::format::stars_for;

#[component]
fn Stars(#[props(into)] class: String) -> Element {
    rsx! {
        span { class: "{class}", aria_hidden: "true",
            for i in 0..5 {
                svg { key: "{i}", view_box: "0 0 24 24", class: "stars__star",
                    path { d: STAR }
                }
            }
        }
    }
}

/// A review score out of 100 as five stars filled in proportion (84: four stars and a fifth's first fifth), in the
/// theme's white over faint outlines. `credit` is a line under the tooltip: the source's credit (Game Mag Ratings'
/// licence).
#[component]
pub fn StarRating(
    score: f64,
    #[props(default, into)] source: Option<String>,
    #[props(default, into)] credit: Option<String>,
) -> Element {
    let t = use_t();
    let stars = stars_for(score);
    let text = match source.filter(|source| !source.is_empty()) {
        Some(source) => t.tv(
            "components.starRating.labelWithSource",
            translate_vars! { "stars" => stars, "source" => source },
        ),
        None => t.tv(
            "components.starRating.label",
            translate_vars! { "stars" => stars },
        ),
    };
    let title = match credit.filter(|credit| !credit.is_empty()) {
        Some(credit) => format!("{text}\n{credit}"),
        None => text.clone(),
    };
    let filled = stars / 5.0 * 100.0;
    rsx! {
        span { class: "stars", role: "img", aria_label: "{text}", title: "{title}",
            Stars { class: "stars__row stars__row--empty" }
            span { class: "stars__fill", width: "{filled}%",
                Stars { class: "stars__row stars__row--full" }
            }
        }
    }
}
