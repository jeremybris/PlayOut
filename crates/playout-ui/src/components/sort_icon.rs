//! The Sort menu's icons: the port of SortIcon.tsx.

use dioxus::prelude::*;
use playout_shared::types::LibrarySortId;

use crate::assets::css_url;
use crate::components::hltb_clock::HltbClock;
use crate::components::review_star_icon::ReviewStarIcon;
use crate::components::select_field::SelectOption;
use crate::components::size_pie::SizePie;
use crate::icons::{
    Calendar, CalendarPlus, ChartNoAxesColumnIncreasing, History, LucideIcon, Users,
};
use crate::lib::difficulty_icons::difficulty_icon;
use crate::lib::hltb::HLTB_BUCKETS;
use crate::lib::install_size::SIZE_BUCKETS;
use crate::lib::library_view::LibrarySortOption;
use crate::lib::reviews::REVIEW_BANDS;

/// A line icon in the box the filter sub-menus' pictures use, so the Sort menu's names line up with theirs; drawn with a
/// heavier stroke and at full strength (`.sort-icon`), so it weighs as much as the filled star, pie and stopwatch.
fn line_icon(icon: LucideIcon) -> Element {
    let Icon = icon;
    rsx! {
        span { class: "console-icon sort-icon", aria_hidden: "true",
            Icon { class: "console-icon__generic", stroke_width: 2.75 }
        }
    }
}

/// The Difficulty order's icon: the Hard arm's outline in the text colour (the picture used as a mask), so it is
/// black, white or grey like the other orders' icons. The Difficulty filter keeps its coloured pictures.
fn difficulty_mark() -> Option<Element> {
    let url = difficulty_icon(Some("hard"))?;
    Some(rsx! {
        span { class: "console-icon sort-icon", aria_hidden: "true",
            span { class: "sort-icon__mask", mask_image: css_url(&url) }
        }
    })
}

/// The Sort menu's icon of an order, left of its name: the filters' own pictures where the order has a matching filter
/// (the Hard arm for Difficulty, the fullest stopwatch, star and pie for H.L.T.B., Reviews and Size), line icons for the
/// rest. A-Z has none (the user's choice: the only order without one).
pub fn sort_icon(sort: LibrarySortId) -> Option<Element> {
    let icon = match sort {
        LibrarySortId::TitleAsc => return None,
        LibrarySortId::Difficulty => return difficulty_mark(),
        LibrarySortId::Hltb => {
            let steps = HLTB_BUCKETS.len();
            rsx! { HltbClock { step: steps, steps } }
        }
        LibrarySortId::MostPlayed => line_icon(ChartNoAxesColumnIncreasing),
        LibrarySortId::Recent => line_icon(History),
        LibrarySortId::Players => line_icon(Users),
        LibrarySortId::Added => line_icon(CalendarPlus),
        LibrarySortId::Release => line_icon(Calendar),
        LibrarySortId::Reviews => {
            let steps = REVIEW_BANDS.len();
            rsx! { ReviewStarIcon { step: steps, steps } }
        }
        LibrarySortId::Size => {
            let steps = SIZE_BUCKETS.len();
            rsx! { SizePie { step: steps, steps } }
        }
    };
    Some(icon)
}

/// The Sort menu's options with their icons (library_sort_options keeps the order and the names), as SelectField takes
/// them.
pub fn with_sort_icons(options: &[LibrarySortOption]) -> Vec<SelectOption<LibrarySortId>> {
    options
        .iter()
        .map(|o| SelectOption {
            // A-Z has no icon, but an empty slot of the same width, so its name lines up with the others'.
            icon: sort_icon(o.value).or_else(|| {
                Some(rsx! {
                    span { class: "console-icon", aria_hidden: "true" }
                })
            }),
            ..SelectOption::new(o.value, o.label.clone())
        })
        .collect()
}
