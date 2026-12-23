//! Settings › Storage: the port of sections/Storage.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::recomp_play::recomp_in_place_of;
use playout_shared::translate_vars;
use playout_shared::types::{Game, SourceId, StorageDrive};

use super::storage_view::{storage_games, storage_totals, StorageGame, StorageTotals};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::spinner::Spinner;
use crate::i18n::use_t;
use crate::icons::{ArrowBigUp, HardDrive, RotateCcw, Trash2};
use crate::lib::format::format_bytes;
use crate::lib::library::display_title;
use crate::lib::platforms::store_name_of;
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::screens::settings::common::{fk, LOG};
use crate::state::library::use_library_store;
use crate::state::local_delete::{can_delete_locally, start_local_delete, LocalDeleteState};
use crate::state::system::use_system_store;
use crate::state::ui::{Modal, SettingsSection, UI_STORE};
use crate::store::Shared;

const SECTION: SettingsSection = SettingsSection::Storage;

/// Settings › Storage: what the games on this PC take on disk against the PC's drives. A bar (like a console's storage
/// screen) shows the games, everything else ("Other": the drives' size minus their free space minus the games, never
/// scanned) and the free space; below it every game on this PC, largest first, each with Delete.
#[component]
pub fn StorageSection() -> Element {
    let t = use_t();
    let games = use_library_store(|s| s.games.clone());
    let platforms_by_id = use_library_store(|s| s.platforms_by_id.clone());
    let running_id =
        use_system_store(|s| s.running.as_ref().map(|running| running.game_id.clone()));
    let mut drives = use_signal(|| None::<Shared<Vec<StorageDrive>>>);
    let mut failed = use_signal(|| false);

    let load = use_callback(move |_: ()| {
        spawn(async move {
            let problem = match api().get_storage_drives().await {
                // No drive at all means Windows could not be asked: shown as a failure (Try again), not as an empty PC.
                Ok(next) if next.is_empty() => "no drives reported".to_string(),
                Ok(next) => {
                    drives.set(Some(Shared::new(next)));
                    set_if_changed(&mut failed, false);
                    return;
                }
                Err(err) => err.to_string(),
            };
            LOG.error(format_args!("getStorageDrives failed: {problem}"));
            set_if_changed(&mut failed, true);
        });
    });
    // Read again when the library changes (a game deleted or installed frees or takes space).
    use_effect_with(games.clone(), move |_| load.call(()));

    let list = use_memo_with(games.clone(), |games| Rc::new(storage_games(games)));
    let shown_drives = drives();
    let totals: Option<StorageTotals> =
        use_memo_with((shown_drives.clone(), games), |(drives, _games)| {
            drives.as_ref().map(|drives| storage_totals(drives, &list))
        });

    let place_of = |game: &Game| -> String {
        if game.source == SourceId::Rom {
            platforms_by_id
                .get(&game.platform_id)
                .map_or_else(|| "ROM".to_string(), |platform| platform.name.clone())
        } else {
            store_name_of(game.source).unwrap_or_else(|| "PC".to_string())
        }
    };

    let summary = match totals {
        _ if failed() => rsx! {
            p { class: "settings-note",
                {t.t("settingsStorage.readFailed")}
                " "
                Button {
                    focus_key: fk(SECTION, "retry"),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! {
                        RotateCcw {}
                    },
                    on_press: load,
                    {t.t("settingsStorage.tryAgain")}
                }
            }
        },
        None => rsx! {
            Spinner { label: t.t("settingsStorage.reading") }
        },
        Some(totals) => {
            let name = match &shown_drives {
                Some(drives) if drives.len() > 1 => {
                    let roots: Vec<&str> = drives
                        .iter()
                        .map(|d| d.root.strip_suffix('\\').unwrap_or(&d.root))
                        .collect();
                    t.tv(
                        "settingsStorage.thisPcDrives",
                        translate_vars! { "drives" => roots.join(", ") },
                    )
                }
                _ => t.t("settingsStorage.thisPc"),
            };
            let games_text = format_bytes(totals.games);
            let other_text = format_bytes(totals.other);
            let free_text = format_bytes(totals.free);
            let games_width = totals.games_share * 100.0;
            let other_width = totals.other_share * 100.0;
            rsx! {
                div { class: "storage",
                    div { class: "storage__head",
                        span { class: "storage__name", "{name}" }
                        span { class: "storage__size",
                            {
                                t.tv(
                                    "settingsStorage.size",
                                    translate_vars! { "size" => format_bytes(totals.total) },
                                )
                            }
                        }
                    }
                    div {
                        class: "storage__bar",
                        role: "img",
                        aria_label: t
                            .tv(
                                "settingsStorage.barLabel",
                                translate_vars! {
                                    "games" => &games_text, "other" => &other_text, "free" => &free_text,
                                },
                            ),
                        span {
                            class: "storage__seg storage__seg--games",
                            width: "{games_width}%",
                        }
                        span {
                            class: "storage__seg storage__seg--other",
                            width: "{other_width}%",
                        }
                    }
                    div { class: "storage__free",
                        {t.tv("settingsStorage.free", translate_vars! { "size" => &free_text })}
                    }
                    div { class: "storage__legend",
                        div { class: "storage__legend-row",
                            span { class: "storage__dot storage__dot--games" }
                            span { class: "storage__legend-label", {t.t("settingsStorage.games")} }
                            span { class: "storage__legend-value", "{games_text}" }
                        }
                        div { class: "storage__legend-row",
                            span { class: "storage__dot storage__dot--other" }
                            span { class: "storage__legend-label", {t.t("settingsStorage.other")} }
                            span { class: "storage__legend-value", "{other_text}" }
                        }
                    }
                }
            }
        }
    };

    let rows = list.iter().enumerate().map(|(index, entry)| {
        let StorageGame {
            game,
            bytes,
            estimate,
            ..
        } = entry;
        let deletable = can_delete_locally(
            Some(game),
            LocalDeleteState {
                running_id: running_id.clone(),
                queued: false,
            },
        );
        // Played from its recompilation (its disc image gone): its files are the recompilation's, deleted on the game's
        // Recompilation page.
        let recomp = recomp_in_place_of(game).filter(|id| !id.is_empty());
        let title = display_title(game);
        let size = match bytes {
            None => "—".to_string(),
            Some(bytes) if *estimate => t.tv(
                "settingsStorage.about",
                translate_vars! { "size" => format_bytes(*bytes) },
            ),
            Some(bytes) => format_bytes(*bytes),
        };
        let focus_key = fk(SECTION, &format!("delete:{}", game.id));
        let action = match recomp {
            Some(recomp_id) => {
                let game_id = game.id.clone();
                rsx! {
                    Button {
                        focus_key,
                        variant: ButtonVariant::Ghost,
                        icon: rsx! {
                            ArrowBigUp {}
                        },
                        aria_label: t
                            .tv(
                                "settingsStorage.openRecomp",
                                translate_vars! { "title" => &title },
                            ),
                        on_press: move |_: ()| {
                            UI_STORE
                                .open_modal(Modal::Recomp {
                                    game_id: game_id.clone(),
                                    focus: None,
                                    recomp_id: Some(recomp_id.clone()),
                                });
                        },
                        {t.t("settingsStorage.recomp")}
                    }
                }
            }
            None => {
                let list = list.clone();
                rsx! {
                    Button {
                        focus_key,
                        variant: ButtonVariant::Ghost,
                        icon: rsx! {
                            Trash2 {}
                        },
                        aria_label: t
                            .tv(
                                "settingsStorage.deleteLabel",
                                translate_vars! { "title" => &title },
                            ),
                        disabled: !deletable,
                        on_press: move |_: ()| {
                            let list = list.clone();
                            rt::spawn_detached(async move {
                                start_local_delete(&list[index].game, None).await;
                            });
                        },
                        {t.t("settingsStorage.delete")}
                    }
                }
            }
        };
        rsx! {
            div {
                key: "{game.id}",
                class: "settings-row storage__game",
                role: "listitem",
                span { class: "control__icon", HardDrive {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", "{title}" }
                    span { class: "settings-row__desc", {place_of(game)} }
                }
                span { class: "storage__game-size", "{size}" }
                div { class: "settings-row__actions", {action} }
            }
        }
    });

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsStorage.title")} }
            {summary}

            div { class: "section__title storage__list-title",
                {
                    t.tv(
                        "settingsStorage.listTitle",
                        translate_vars! { "count" => list.len() },
                    )
                }
            }
            if list.is_empty() {
                p { class: "settings-note", {t.t("settingsStorage.none")} }
            } else {
                div { class: "storage__games", role: "list", {rows} }
            }
        }
    }
}
