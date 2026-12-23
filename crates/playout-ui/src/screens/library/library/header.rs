//! The Library's header row and the buttons of its bands (part of the port of Library.tsx).

use std::collections::HashMap;

use dioxus::prelude::*;
use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_locale_core::Locale;
use playout_shared::translate_vars;
use playout_shared::types::HltbProgressSource;

use super::super::filters_pill::FiltersPill;
use super::super::keys::{
    DELETE_TAB_KEY, FOLDERS_KEY, HEADER_KEY, IMPORT_KEY, PLAYABLE_KEY, POWER_KEY, QUEUE_KEY,
    SEARCH_KEY, SORT_KEY,
};
use crate::components::select_field::{SelectField, SelectFieldDirection, SelectFieldVariant};
use crate::components::sort_icon::with_sort_icons;
use crate::components::text_field::TextField;
use crate::cx;
use crate::hooks::use_focusable_control::{
    use_focusable_control, FocusableControl, FocusableControlOptions,
};
use crate::i18n::{use_language, use_t};
use crate::icons::{Download, FolderOpen, Gamepad2, ListOrdered, Power, X};
use crate::input::focus::{use_focusable, FocusContext, UseFocusableConfig};
use crate::lib::format::intl::system_locale;
use crate::lib::library_view::{library_sort_options, LibrarySort};
use crate::lib::platform_filters::PlatformFilter;
use crate::lib::release_eras::ReleaseEra;
use crate::lib::steam_tags::TagFilter;
use crate::lib::store_filters::StoreFilter;
use crate::react::*;
use crate::state::install_queue::use_install_queue;
use crate::state::library::use_library_store;
use crate::state::ui::{Modal, QuickpanelFocus, UI_STORE};

/// `value.toLocaleString()`: a whole number grouped as the system's language does it (English's way for an unknown one).
fn to_locale_string(value: i64) -> String {
    let locale = Locale::try_from_str(system_locale()).unwrap_or(icu_locale_core::locale!("en-US"));
    match DecimalFormatter::try_new((&locale).into(), Default::default()) {
        Ok(formatter) => formatter.format(&Decimal::from(value)).to_string(),
        Err(_) => value.to_string(),
    }
}

#[derive(Props, Clone, PartialEq)]
pub(super) struct LibraryHeaderProps {
    query: String,
    on_query: EventHandler<String>,
    playable_first: bool,
    on_playable_first: EventHandler<()>,
    /// The folder button (a tab with Platform or PC filters): opens the folders of the games they pick.
    #[props(default)]
    on_open_folders: Option<EventHandler<()>>,
    sort: LibrarySort,
    sort_reversed: bool,
    on_sort: EventHandler<LibrarySort>,
    platforms: Vec<String>,
    platform_options: Vec<PlatformFilter>,
    on_platforms: EventHandler<Vec<String>>,
    sizes: Vec<String>,
    on_sizes: EventHandler<Vec<String>>,
    hltb: Vec<String>,
    on_hltb: EventHandler<Vec<String>>,
    difficulty: Vec<String>,
    on_difficulty: EventHandler<Vec<String>>,
    reviews: Vec<String>,
    on_reviews: EventHandler<Vec<String>>,
    controls: Vec<String>,
    controls_options: Vec<String>,
    on_controls: EventHandler<Vec<String>>,
    players: Vec<String>,
    on_players: EventHandler<Vec<String>>,
    online: Vec<String>,
    on_online: EventHandler<Vec<String>>,
    tags: Vec<String>,
    tag_options: Vec<TagFilter>,
    on_tags: EventHandler<Vec<String>>,
    stores: Vec<String>,
    store_options: Vec<StoreFilter>,
    on_stores: EventHandler<Vec<String>>,
    eras: Vec<String>,
    era_options: Vec<ReleaseEra>,
    on_eras: EventHandler<Vec<String>>,
    hidden: bool,
    on_hidden: EventHandler<bool>,
    hidden_count: usize,
    favorites: bool,
    on_favorites: EventHandler<bool>,
    favorite_count: usize,
    recomp: bool,
    on_recomp: EventHandler<bool>,
    recomp_count: usize,
    developers: Vec<String>,
    on_developers: EventHandler<Vec<String>>,
    publishers: Vec<String>,
    on_publishers: EventHandler<Vec<String>>,
    custom: Vec<String>,
    on_custom: EventHandler<Vec<String>>,
    custom_counts: HashMap<String, usize>,
    on_clear_filters: EventHandler<()>,
    on_delete_tab: EventHandler<()>,
    can_delete_tab: bool,
}

/// The game count ("Hidden" or "Favorites" before it in those views), the search pill and the sort / category pills; a
/// container that remembers its last focused control. The count stays short: the title block has ~340u next to the
/// fixed-width search field (the reference's geometry), which a "N games · M not installed" form does not fit; the
/// greyed cards and their "Not installed" markers carry that information in the grid.
#[component]
pub(super) fn LibraryHeader(props: LibraryHeaderProps) -> Element {
    let t = use_t();
    // The Sort menu alphabetical in the language shown.
    let language = use_language();
    let sort_options = use_memo_with(language, |language| {
        with_sort_icons(&library_sort_options(Some(language)))
    });
    // "fetching covers 1,234 left" while the cover lane runs, "fetching details N left" while only the full lane
    // does (ARCHITECTURE.md §4.6 "Progress"); nothing while the queues are idle.
    let progress = use_library_store(|s| s.metadata_progress.clone());
    // "sizes N left" while the install-size pass looks up games that are not installed (after covers and details).
    let sizes_left = use_library_store(|s| s.sizes_left);
    // "Looking up H.L.T.B. times… N left" while the H.L.T.B. sort is shown and HowLongToBeat times are being looked up
    // (the sort's own lookups of games without a time only: the start-up pass, which also re-checks games with times,
    // keeps the bottom bar); nothing when idle, and nothing while HLTB is paused (the run stops then and reports total
    // 0; the sort asks again on its next 30-minute round).
    let sort = props.sort;
    let hltb_left = use_library_store(move |s| {
        let scan = &s.hltb_scan;
        if sort == LibrarySort::Hltb
            && scan.source == Some(HltbProgressSource::Sort)
            && scan.total > 0
        {
            (scan.total - scan.done).max(0)
        } else {
            0
        }
    });
    let progress = progress.filter(|progress| progress.queued.is_some_and(|queued| queued != 0));
    let cover_lane = progress
        .as_ref()
        .and_then(|progress| progress.cover_lane)
        .filter(|left| *left != 0);
    let full_lane = progress
        .as_ref()
        .and_then(|progress| progress.full_lane)
        .filter(|left| *left != 0);
    let fetching = if let Some(left) = cover_lane {
        t.tv(
            "library.progress.covers",
            translate_vars! { "left" => to_locale_string(left) },
        )
    } else if let Some(left) = full_lane {
        t.tv(
            "library.progress.details",
            translate_vars! { "left" => to_locale_string(left) },
        )
    } else if hltb_left > 0 {
        t.tv(
            "lib.view.hltbLookup",
            translate_vars! { "count" => hltb_left },
        )
    } else if sizes_left > 0 {
        t.tv(
            "library.progress.sizes",
            translate_vars! { "left" => to_locale_string(sizes_left) },
        )
    } else {
        String::new()
    };
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(HEADER_KEY.to_string()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        preferred_child_focus_key: Some(SEARCH_KEY.to_string()),
        ..Default::default()
    });
    let title = if props.hidden {
        t.t("library.title.hidden")
    } else if props.favorites {
        t.t("library.title.favorites")
    } else {
        String::new()
    };
    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div { "data-ref": "{focusable.node}", class: "library__header",
                // The folder button stands where the count was (a tab with Platform / PC filters), its own size like the
                // row's other round buttons.
                if let Some(on_open_folders) = props.on_open_folders {
                    OpenFoldersButton { on_press: on_open_folders }
                }
                // The whole library has no title (the search field left it no room); the Hidden and Favorites views keep
                // theirs, so it is clear which games are shown. The art and size progress line stays while there is some.
                // With neither, no block at all: an empty one would still take a gap of the row.
                if !title.is_empty() || !fetching.is_empty() {
                    div { class: "library__title-block",
                        if !title.is_empty() {
                            h1 { class: "library__title", "{title}" }
                        }
                        if !fetching.is_empty() {
                            span { class: "library__count", "{fetching}" }
                        }
                    }
                }
                TextField {
                    focus_key: SEARCH_KEY,
                    class: "library__search",
                    placeholder: t.t("library.search.placeholder"),
                    aria_label: t.t("library.search.label"),
                    osk_title: t.t("library.search.keyboardTitle"),
                    value: props.query,
                    on_change: props.on_query,
                    clearable: true,
                }
                PlayableFirstButton {
                    active: props.playable_first,
                    on_press: props.on_playable_first,
                }
                DownloadQueueButton {}
                SelectField {
                    focus_key: SORT_KEY.to_string(),
                    variant: SelectFieldVariant::Pill,
                    class: "library__select library__select--sort".to_string(),
                    label: t.t("library.sort"),
                    value: sort,
                    options: sort_options,
                    direction: if props.sort_reversed { SelectFieldDirection::Up } else { SelectFieldDirection::Down },
                    on_change: props.on_sort,
                }
                FiltersPill {
                    platforms: props.platforms,
                    platform_options: props.platform_options,
                    on_platforms: props.on_platforms,
                    tags: props.tags,
                    tag_options: props.tag_options,
                    on_tags: props.on_tags,
                    stores: props.stores,
                    store_options: props.store_options,
                    on_stores: props.on_stores,
                    eras: props.eras,
                    era_options: props.era_options,
                    on_eras: props.on_eras,
                    sizes: props.sizes,
                    on_sizes: props.on_sizes,
                    hltb: props.hltb,
                    on_hltb: props.on_hltb,
                    difficulty: props.difficulty,
                    on_difficulty: props.on_difficulty,
                    reviews: props.reviews,
                    on_reviews: props.on_reviews,
                    controls: props.controls,
                    controls_options: props.controls_options,
                    on_controls: props.on_controls,
                    players: props.players,
                    on_players: props.on_players,
                    online: props.online,
                    on_online: props.on_online,
                    hidden: props.hidden,
                    on_hidden: props.on_hidden,
                    hidden_count: props.hidden_count,
                    favorites: props.favorites,
                    on_favorites: props.on_favorites,
                    favorite_count: props.favorite_count,
                    recomp: props.recomp,
                    on_recomp: props.on_recomp,
                    recomp_count: props.recomp_count,
                    developers: props.developers,
                    on_developers: props.on_developers,
                    publishers: props.publishers,
                    on_publishers: props.on_publishers,
                    custom: props.custom,
                    on_custom: props.on_custom,
                    custom_counts: props.custom_counts,
                    on_clear_filters: props.on_clear_filters,
                }
                DeleteTabButton {
                    on_press: props.on_delete_tab,
                    disabled: !props.can_delete_tab,
                }
            }
        }
    }
}

/// A button of the bands: focused by `focus_key`, pressed with A / Enter / click, never scrolled to.
fn use_band_button(focus_key: &str, on_press: EventHandler<()>) -> FocusableControl {
    use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key.to_string()),
        on_press: Some(on_press),
        scroll: Some(false.into()),
        ..Default::default()
    })
}

/// The playable-first button between the search and the Sort pill: on, the games installed on this PC come before the
/// rest, each part in the tab's sort (and direction); the filters decide which games show either way. A round
/// pill-height bubble like the X; it glows in the accent colour while on. Pressing keeps the focus on it.
#[component]
fn PlayableFirstButton(active: bool, on_press: EventHandler<()>) -> Element {
    let t = use_t();
    let control = use_band_button(PLAYABLE_KEY, on_press);
    let title = if active {
        t.t("library.playableFirst.on")
    } else {
        t.t("library.playableFirst.off")
    };
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!("library__playable", active.then_some("library__playable--on")),
            aria_label: t.t("library.playableFirst.label"),
            aria_pressed: "{active}",
            title: "{title}",
            ..control.props,
            Download { aria_hidden: "true" }
        }
    }
}

/// The download queue button right of Playable first: opens the Quick panel at its downloads list (the install queue,
/// state/install_queue.rs). While games wait or download, a badge on it counts them.
#[component]
fn DownloadQueueButton() -> Element {
    let t = use_t();
    let count = use_install_queue().len();
    let press = use_callback(|_: ()| {
        UI_STORE.open_modal(Modal::Quickpanel {
            focus: Some(QuickpanelFocus::Downloads),
        });
    });
    let control = use_band_button(QUEUE_KEY, press);
    let label = if count > 0 {
        t.tv(
            "library.downloadQueue.count",
            translate_vars! { "count" => count },
        )
    } else {
        t.t("library.downloadQueue.empty")
    };
    let badge = if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    };
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "library__playable library__queue",
            aria_label: "{label}",
            title: "{label}",
            ..control.props,
            ListOrdered { aria_hidden: "true" }
            if count > 0 {
                span { class: "library__queue-badge", aria_hidden: "true", "{badge}" }
            }
        }
    }
}

/// The header's folder button: opens the folders of the games the tab's Platform / PC filters pick.
#[component]
fn OpenFoldersButton(on_press: EventHandler<()>) -> Element {
    let t = use_t();
    let control = use_band_button(FOLDERS_KEY, on_press);
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "library__playable library__folders",
            aria_label: t.t("library.folders.button"),
            title: t.t("library.folders.button"),
            ..control.props,
            FolderOpen { aria_hidden: "true" }
        }
    }
}

/// The X right of the Filters pill: removes the tab shown (not the last one: there is always a tab).
#[component]
fn DeleteTabButton(on_press: EventHandler<()>, disabled: bool) -> Element {
    let t = use_t();
    let press = use_callback(move |_: ()| {
        if !disabled {
            on_press.call(());
        }
    });
    let control = use_band_button(DELETE_TAB_KEY, press);
    let title = if disabled {
        t.t("library.tabs.lastTab")
    } else {
        t.t("library.tabs.delete")
    };
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "library__round-btn library__delete-tab",
            aria_label: t.t("library.tabs.delete"),
            title: "{title}",
            aria_disabled: "{disabled}",
            ..control.props,
            X { aria_hidden: "true" }
        }
    }
}

/// The Power button in the top-right corner (after the RB glyph) on every tab (Settings included): opens the Quick panel,
/// whose top section is the power menu (Exit PlayOut, sleep, restart, shut down), with volume, brightness, network and
/// the downloads below. Styled like the X, in the tab strip's focus row (D-pad right from the last tab reaches it).
#[component]
pub(super) fn PowerButton() -> Element {
    let t = use_t();
    let press = use_callback(|_: ()| {
        UI_STORE.open_modal(Modal::Quickpanel { focus: None });
    });
    let control = use_band_button(POWER_KEY, press);
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "library__round-btn library__power",
            aria_label: t.t("library.power"),
            title: t.t("library.power"),
            ..control.props,
            Power { aria_hidden: "true" }
        }
    }
}

/// "Library Import" at the left of the bottom band: opens the Add Games modal.
#[component]
pub(super) fn ImportButton(on_press: EventHandler<()>) -> Element {
    let t = use_t();
    let control = use_band_button(IMPORT_KEY, on_press);
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "library__import",
            ..control.props,
            Gamepad2 { aria_hidden: "true" }
            span { {t.t("library.import")} }
        }
    }
}
