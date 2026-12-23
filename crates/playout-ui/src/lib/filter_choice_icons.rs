//! The icon of each Filters choice, as the Filters sub-menus draw it before the choice's name (Library's FiltersPill)
//! and the Library's tabs draw it in place of the choice's words while Settings > Library "Icons for tabs" is on
//! (TabStrip). Each returns `None` for a choice without an icon (an "All …" choice, a genre without a picture), which
//! then keeps its words. The port of lib/filterChoiceIcons.tsx.

use dioxus::prelude::*;
use playout_shared::difficulty::{is_difficulty_id, is_tools_difficulty};

use super::console_icons::console_icon;
use super::controls::CONTROLS_FILTERS;
use super::custom_filter_icons::CustomFilterIconView;
use super::difficulty_icons::difficulty_icon;
use super::era_icons::era_icon;
use super::filter_colors::{
    CONTROLS_COLORS, GENRE_COLORS, HIDDEN_COLOR, LOCAL_COLORS, ONLINE_COLORS,
};
use super::genre_pictures::genre_picture;
use super::hltb::HLTB_BUCKETS;
use super::install_size::SIZE_BUCKETS;
use super::library_tabs::{TabNameKind, TabNamePart};
use super::local_multiplayer::{LAN_PARTY, LOCAL_LENGTH_CHOICES, PLAYER_BANDS, SPLIT_SCREEN};
use super::platform_filters::ALL_ROM_PLATFORMS;
use super::reviews::REVIEW_BANDS;
use super::store_filters::{ALL_STORES, OTHER_PC, STORE_FILTERS};
use crate::components::console_icon::ConsoleIcon;
use crate::components::controls_icon::ControlsIcon;
use crate::components::difficulty_icon::DifficultyIcon;
use crate::components::era_icon::EraIcon;
use crate::components::genre_icon::{GenreIcon, GENRE_LINE_ICONS};
use crate::components::hltb_clock::HltbClock;
use crate::components::players_art::PlayersArt;
use crate::components::review_star_icon::ReviewStarIcon;
use crate::components::size_pie::SizePie;
use crate::components::store_icon::StoreIcon;
use crate::icons::{
    ArrowBigUp, Columns2, EyeClosed, Globe, Handshake, Heart, HeartHandshake, LucideIcon, Network,
    PartyPopper, Sword, Swords, Trophy, Users,
};

/// Online Multiplayer's choices' icons ("All Online Multiplayer" has none, like every sub-menu's All).
fn online_icon(id: &str) -> Option<LucideIcon> {
    Some(match id {
        "pvp" => Swords,
        "coop" => Handshake,
        "esports" => Trophy,
        "mmo" => Globe,
        "versus" => Sword,
        "team" => Users,
        _ => return None,
    })
}

/// Local Multiplayer's length choices' icons: a party for Party Games, a heart handshake for S.O. Games.
fn local_length_icon(id: &str) -> Option<LucideIcon> {
    Some(match id {
        "party" => PartyPopper,
        "so" => HeartHandshake,
        _ => return None,
    })
}

/// `style={{ color }}`, absent without a colour.
fn color_style(color: Option<&str>) -> Option<String> {
    color.map(|color| format!("color: {color};"))
}

/// A line icon in the box Platform's console pictures use, so the sub-menu's names line up, in its colour.
#[allow(non_snake_case)]
pub fn menu_icon(Icon: LucideIcon, color: Option<&str>) -> Element {
    rsx! {
        span { class: "console-icon", aria_hidden: "true", style: color_style(color),
            Icon { class: "console-icon__generic" }
        }
    }
}

/// An icon drawn in the text colour, in `color` instead (lib/filter_colors.rs); `display: contents` adds no box.
pub fn tinted(icon: Element, color: Option<&str>) -> Element {
    match color {
        Some(color) => rsx! {
            span { class: "filters-menu__tint", style: "color: {color};", {icon} }
        },
        None => icon,
    }
}

/// Filters > Platform below the line: a store's badge, or Other's PC badge. "All Stores" has none, and neither has an
/// id that is no longer a store (StoreIcon would draw it as a PC badge, which would not say which one it is).
pub fn store_choice_icon(id: &str) -> Option<Element> {
    (id == OTHER_PC || STORE_FILTERS.iter().any(|f| f.id == id))
        .then(|| rsx! { StoreIcon { store_id: id } })
}

/// Filters > Platform above the line: a system's console picture. The sub-menu draws a plain controller for a system
/// without one (ConsoleIcon); here that is no icon, as a controller would not say which system it is.
pub fn platform_choice_icon(id: &str) -> Option<Element> {
    console_icon(Some(id)).map(|_| rsx! { ConsoleIcon { system_id: id } })
}

/// Filters > Genre: its picture in its colour; none for a genre without one.
pub fn genre_choice_icon(id: &str) -> Option<Element> {
    (GENRE_LINE_ICONS.contains_key(id) || genre_picture(id).is_some()).then(|| {
        tinted(
            rsx! { GenreIcon { genre_id: id } },
            GENRE_COLORS.get(id).copied(),
        )
    })
}

/// Filters > Release: an era's picture.
pub fn era_choice_icon(id: &str) -> Option<Element> {
    era_icon(Some(id)).map(|_| rsx! { EraIcon { era_id: id } })
}

/// Filters > Size: the band's pie, more filled and bigger as the band grows.
pub fn size_choice_icon(id: &str) -> Option<Element> {
    let i = SIZE_BUCKETS.iter().position(|b| b.id == id)?;
    Some(rsx! { SizePie { step: i + 1, steps: SIZE_BUCKETS.len(), colored: true } })
}

/// Filters > H.L.T.B.: the band's stopwatch with its red slice.
pub fn hltb_choice_icon(id: &str) -> Option<Element> {
    let i = HLTB_BUCKETS.iter().position(|b| b.id == id)?;
    Some(rsx! { HltbClock { step: i + 1, steps: HLTB_BUCKETS.len(), red_slice: true } })
}

/// Filters > Difficulty: the level's picture.
pub fn difficulty_choice_icon(id: &str) -> Option<Element> {
    (is_difficulty_id(id) && !is_tools_difficulty(id) && difficulty_icon(Some(id)).is_some())
        .then(|| rsx! { DifficultyIcon { difficulty_id: id } })
}

/// Filters > Reviews: the band's gold star, full for the best band.
pub fn review_choice_icon(id: &str) -> Option<Element> {
    let i = REVIEW_BANDS.iter().position(|b| b.id == id)?;
    let steps = REVIEW_BANDS.len();
    Some(rsx! { ReviewStarIcon { step: steps - i, steps, gold: true } })
}

/// Filters > Controls: the choice's picture in its colour.
pub fn controls_choice_icon(id: &str) -> Option<Element> {
    CONTROLS_FILTERS.iter().any(|c| c.id == id).then(|| {
        tinted(
            rsx! { ControlsIcon { controls_id: id } },
            CONTROLS_COLORS.get(id).copied(),
        )
    })
}

/// Filters > Local Multiplayer: a length's icon, PeerParty's network, split-screen's two columns, or a player count's
/// controller with its number, each in its colour ("All Local Multiplayer" has none).
pub fn local_choice_icon(id: &str) -> Option<Element> {
    let color = LOCAL_COLORS.get(id).copied();
    let length = LOCAL_LENGTH_CHOICES
        .iter()
        .any(|c| c.id == id)
        .then(|| local_length_icon(id))
        .flatten();
    if let Some(length) = length {
        return Some(menu_icon(length, color));
    }
    if id == LAN_PARTY.id {
        return Some(menu_icon(Network, color));
    }
    if id == SPLIT_SCREEN.id {
        return Some(menu_icon(Columns2, color));
    }
    let band = PLAYER_BANDS.iter().find(|b| b.id == id)?;
    Some(rsx! {
        span { class: "console-icon", aria_hidden: "true", style: color_style(color),
            PlayersArt { count: band.badge }
        }
    })
}

/// Filters > Online Multiplayer: the choice's icon in its colour.
pub fn online_choice_icon(id: &str) -> Option<Element> {
    online_icon(id).map(|icon| menu_icon(icon, ONLINE_COLORS.get(id).copied()))
}

/// Filters > Custom: one of the user's filters' icon in its own colour.
pub fn custom_choice_icon(icon: &str) -> Element {
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            CustomFilterIconView { icon, class: "console-icon__generic" }
        }
    }
}

/// Filters > Hidden: a closed eye, the games kept out of sight.
pub fn hidden_icon(class_name: &str) -> Element {
    rsx! {
        EyeClosed { class: class_name, style: "color: {HIDDEN_COLOR};", aria_hidden: "true" }
    }
}

/// The `fill` of an icon that is filled while its filter is on.
fn fill_when(on: bool) -> &'static str {
    if on {
        "currentColor"
    } else {
        "none"
    }
}

/// Filters > Favorites: the game page's heart in red, filled while the filter is on.
pub fn favorites_icon(class_name: &str, on: bool) -> Element {
    rsx! {
        Heart {
            class: "{class_name} filters-menu__icon--favorite",
            fill: fill_when(on),
            aria_hidden: "true",
        }
    }
}

/// Filters > Recompilations: the recompilation mark (the UP button beside Play), filled while the filter is on.
pub fn recomp_icon(class_name: &str, on: bool) -> Element {
    rsx! {
        ArrowBigUp {
            class: "{class_name} filters-menu__icon--recomp",
            fill: fill_when(on),
            aria_hidden: "true",
        }
    }
}

/// The three stores drawn for a tab's "All Stores" (TAB_TRIO).
pub const ALL_STORES_TRIO: [&str; 3] = ["steam", "gog", "epic"];
/// The three systems drawn for a tab's "All Platforms" (TAB_TRIO).
pub const ALL_PLATFORMS_TRIO: [&str; 3] = ["ps2", "xbox", "switch"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trio {
    Store,
    Platform,
}

/// A tab's "All Stores" / "All Platforms": three icons in one bubble, each in a small circle touching the bubble's
/// edge and the other two (one up-right, one left, one down-right, 120 degrees apart; library.css .tab-trio). The
/// Filters menu keeps the words for these choices.
fn tab_trio(kind: Trio) -> Element {
    let (name, ids) = match kind {
        Trio::Store => ("store", ALL_STORES_TRIO),
        Trio::Platform => ("platform", ALL_PLATFORMS_TRIO),
    };
    rsx! {
        span { class: "tab-trio tab-trio--{name}", aria_hidden: "true",
            for (i, id) in ids.into_iter().enumerate() {
                span { key: "{id}", class: "tab-trio__item tab-trio__item--{i}",
                    if kind == Trio::Store {
                        StoreIcon { store_id: id }
                    } else {
                        ConsoleIcon { system_id: id }
                    }
                }
            }
        }
    }
}

/// The class of a Hidden / Favorites / Recompilations icon in a tab, in the box the other choices' icons use.
const TAB_FLAG_ICON: &str = "console-icon__generic library__tab-flag";

fn tab_flag(icon: Element) -> Element {
    rsx! {
        span { class: "console-icon", aria_hidden: "true", {icon} }
    }
}

/// A tab's choice's icon (lib/library_tabs.rs tab_name_groups): the icon its Filters sub-menu shows for it, or `None`
/// when it has none (a developer, a publisher, an "All …" choice, a genre without a picture), which keeps its words.
/// `custom_icon` gives a custom filter's icon by its id.
pub fn tab_part_icon(
    part: &TabNamePart,
    custom_icon: Option<&dyn Fn(&str) -> Option<String>>,
) -> Option<Element> {
    let id = part.id.as_str();
    match part.kind {
        TabNameKind::Platform if id == ALL_ROM_PLATFORMS => Some(tab_trio(Trio::Platform)),
        TabNameKind::Platform => platform_choice_icon(id),
        TabNameKind::Store if id == ALL_STORES => Some(tab_trio(Trio::Store)),
        TabNameKind::Store => store_choice_icon(id),
        TabNameKind::Era => era_choice_icon(id),
        TabNameKind::Genre => genre_choice_icon(id),
        TabNameKind::Size => size_choice_icon(id),
        TabNameKind::Hltb => hltb_choice_icon(id),
        TabNameKind::Difficulty => difficulty_choice_icon(id),
        TabNameKind::Reviews => review_choice_icon(id),
        TabNameKind::Controls => controls_choice_icon(id),
        TabNameKind::Players => local_choice_icon(id),
        TabNameKind::Online => online_choice_icon(id),
        TabNameKind::Custom => custom_icon
            .and_then(|icon_of| icon_of(id))
            .filter(|icon| !icon.is_empty())
            .map(|icon| custom_choice_icon(&icon)),
        TabNameKind::Hidden => Some(tab_flag(hidden_icon(TAB_FLAG_ICON))),
        TabNameKind::Favorites => Some(tab_flag(favorites_icon(TAB_FLAG_ICON, true))),
        TabNameKind::Recomp => Some(tab_flag(recomp_icon(TAB_FLAG_ICON, true))),
        // genreName (a genre name saved before 0.1.185), developer, publisher: words only.
        TabNameKind::GenreName | TabNameKind::Developer | TabNameKind::Publisher => None,
    }
}
