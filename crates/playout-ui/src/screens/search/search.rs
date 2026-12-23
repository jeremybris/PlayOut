//! The search sheet: the port of Search.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::Game;

use super::query::search_library;
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::components::empty_state::EmptyState;
use crate::components::game_card::GameCard;
use crate::components::modal::{Modal, ModalSize};
use crate::components::on_screen_keyboard::OnScreenKeyboard;
use crate::components::text_field::{TextField, TextFieldSize};
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::{Search as SearchIcon, SearchX};
use crate::lib::copies::CopyOptions;
use crate::lib::format::intl::js_trim;
use crate::lib::library::visible_games;
use crate::lib::streaming::{collapsed_with_remote, host_games_shown, with_remote_games};
use crate::react::use_memo_with;
use crate::state::library::use_library_store;
use crate::state::settings::use_settings_store;
use crate::state::streaming::use_streaming_store;
use crate::state::ui::{use_ui_store, InputMethod, Modal as UiModal, UI_STORE};
use crate::store::Shared;

const ROW_ID: &str = "search";
const FIELD_KEY: &str = "search:field";
const OSK_KEY: &str = "search:osk";

/// The sheet's button hints: the gamepad's include the on-screen keyboard's X and Y. Built per language.
fn search_hints(t: &T, gamepad: bool) -> Vec<Hint> {
    let hint = |button: HintButton, key: &str| Hint {
        button,
        label: t.t(key),
    };
    let open = hint(HintButton::A, "search.hints.open");
    let close = hint(HintButton::B, "search.hints.close");
    if gamepad {
        vec![
            open,
            hint(HintButton::X, "search.hints.backspace"),
            hint(HintButton::Y, "search.hints.space"),
            close,
        ]
    } else {
        vec![open, close]
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct SearchOverlayProps {
    pub on_close: EventHandler<()>,
}

/// Search sheet dropping from the top: a large text field (on-screen keyboard beside it for gamepad users, the Windows
/// touch keyboard on touch) and a live-filtered grid of cards. A / Enter on a card opens the detail panel on top; B
/// closes.
#[component]
pub fn SearchOverlay(props: SearchOverlayProps) -> Element {
    let t = use_t();
    let games = use_library_store(|s| s.games.clone());
    let platforms = use_library_store(|s| s.platforms.clone());
    let platforms_by_id = use_library_store(|s| s.platforms_by_id.clone());
    let settings = use_settings_store(|s| s.settings.clone());
    let input_method = use_ui_store(|s| s.input_method);
    let mut query = use_signal(String::new);

    let gamepad = input_method == InputMethod::Gamepad;
    let trimmed = js_trim(&query.read()).to_string();
    // A game owned in several stores is one result, as in the Library (lib/copies.rs); a paired host's games are found
    // too (Streaming), each its own result.
    let remote = use_streaming_store(|s| s.remote.clone());
    let show_host_games = settings
        .as_deref()
        .is_none_or(|s| s.streaming.show_host_games);
    let collapsed = use_memo_with(
        (games, settings, remote, show_host_games),
        |(games, settings, remote, show_host_games)| {
            let settings = settings.as_deref();
            Shared::new(collapsed_with_remote(
                &with_remote_games(
                    &visible_games(games, settings),
                    &host_games_shown(games, remote.as_deref(), *show_host_games),
                ),
                CopyOptions {
                    show_duplicates: Some(settings.is_some_and(|s| s.library.show_duplicates)),
                },
            ))
        },
    );
    let results = use_memo_with(
        (collapsed.clone(), platforms, trimmed.clone()),
        |(collapsed, platforms, trimmed)| {
            Shared::new(search_library(&collapsed.games, platforms, trimmed))
        },
    );

    let open = use_callback(|game: Game| {
        UI_STORE.open_modal(UiModal::Detail { game_id: game.id });
    });
    let hints = search_hints(&t, gamepad);
    let subtitle = if trimmed.is_empty() {
        t.t("search.subtitle")
    } else if results.is_empty() {
        t.t("search.noMatches")
    } else {
        t.tv(
            "search.results",
            translate_vars! { "count" => results.len() },
        )
    };

    rsx! {
        Modal {
            size: ModalSize::Sheet,
            focus_key: "search",
            preferred_child_focus_key: if gamepad { OSK_KEY.to_string() } else { FIELD_KEY.to_string() },
            title: t.t("search.title"),
            subtitle,
            on_close: props.on_close,
            class: "search-sheet".to_string(),
            body_class: "search__body".to_string(),
            TextField {
                focus_key: FIELD_KEY,
                class: "search__field",
                size: TextFieldSize::Lg,
                icon: rsx! { SearchIcon {} },
                placeholder: t.t("search.placeholder"),
                aria_label: t.t("search.placeholder"),
                value: query(),
                on_change: move |value: String| query.set(value),
                clearable: true,
                auto_focus: !gamepad,
            }
            div { class: cx!("search__layout", gamepad.then_some("search__layout--keyboard")),
                if gamepad {
                    div { class: "search__keyboard",
                        // No auto_focus: the keyboard also mounts when the input method flips to gamepad mid-session
                        // (first D-pad press in a sheet opened with the mouse or '/') and must not steal focus from
                        // the results then. On a gamepad open the Modal's preferred_child_focus_key: OSK_KEY plus the
                        // keyboard's own preferred child land on 'q'.
                        OnScreenKeyboard {
                            inline: true,
                            focus_key: OSK_KEY.to_string(),
                            value: query(),
                            placeholder: t.t("search.placeholder"),
                            on_change: move |value: String| query.set(value),
                            on_done: |_: String| {},
                        }
                    }
                }
                div { class: "search__results",
                    if trimmed.is_empty() {
                        EmptyState {
                            class: "search__empty",
                            icon: rsx! { SearchIcon {} },
                            title: t.t("search.empty.title"),
                            description: if gamepad { t.t("search.empty.gamepad") } else { t.t("search.empty.keyboard") },
                        }
                    } else if results.is_empty() {
                        EmptyState {
                            class: "search__empty",
                            icon: rsx! { SearchX {} },
                            title: t.t("search.noGames.title"),
                            description: t.tv("search.noGames.description", translate_vars! { "query" => trimmed.as_str() }),
                        }
                    } else {
                        div { class: "search__grid", role: "list", aria_label: t.t("search.resultsLabel"),
                            for game in results.iter() {
                                GameCard {
                                    key: "{game.id}",
                                    game: game.clone(),
                                    row_id: ROW_ID,
                                    platform: platforms_by_id.get(&game.platform_id).cloned(),
                                    on_select: open,
                                    copies: collapsed.copies.get(&game.id).copied(),
                                }
                            }
                        }
                    }
                }
            }
            ButtonHints { hints }
        }
    }
}
