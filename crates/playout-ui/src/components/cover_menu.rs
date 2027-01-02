//! The options menu over a cover: the port of CoverMenu.tsx.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use dioxus::core::Task;
use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::api::RecompFolderKind;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::recomp_play::recomp_to_play;
use playout_shared::translate_vars;
use playout_shared::types::{CustomFilter, Game, Platform, RomDownloadProgressState, SourceId};

use crate::api::client::api;
use crate::components::menu_item::{Menu, MenuItem};
use crate::components::platform_badge::PlatformBadge;
use crate::dom::{self, NodeRef};
use crate::hooks::use_action_handlers::{use_action_handlers_on_layer, LayerContext};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::i18n::{use_t, T};
use crate::icons::{
    Cast, Check, ChevronRight, CircleCheck, CircleStop, Download, FolderOpen, Hourglass, Info,
    Layers, ListFilterPlus, ListPlus, Pause, Play, Puzzle, Trash2, X,
};
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, set_focus, Direction, FocusContext,
};
use crate::lib::custom_filter_icons::CustomFilterIconView;
use crate::lib::custom_filters::known_custom_ids;
use crate::lib::focus_keys::{add_games_tile_focus_key, card_focus_key, parse_card_focus_key};
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::streaming::{
    download_running, find_game, remote_primary_action, stream_active, stream_busy, stream_hosts,
    RemotePrimaryAction,
};
use crate::portal::Portal;
use crate::react::*;
use crate::rt;
use crate::state::custom_filters::{
    game_in_filter, open_create_custom_filter, toggle_game_in_filter, use_custom_filters,
};
use crate::state::favorite::{
    close_cover_menu, copies_for, focus_first, set_preferred_copy, show_in_folder, toggle_completed,
};
use crate::state::install_queue::{
    is_installed_here, queue_place_text, queue_starting, use_install_queue, use_queue_paused,
    use_queue_position, INSTALL_QUEUE_STORE,
};
use crate::state::installs::use_install_progress;
use crate::state::library::use_library_store;
use crate::state::local_delete::{can_delete_locally, start_local_delete, LocalDeleteState};
use crate::state::steam_dlc::can_manage_steam_dlc;
use crate::state::streaming::{
    use_rom_download, use_stream_session, use_streaming_store, STREAMING_STORE,
};
use crate::state::system::use_system_store;
use crate::state::ui::{use_ui_store, Modal, SteamDlcMode, ToastKind, UI_STORE};

const LOG: Log = create_log("cover-menu");

const FOCUS_KEY: &str = "cover-menu";
/// Gap between the menu and the screen edge, px at 1080p.
const EDGE_U: f64 = 16.0;

/// The first row of a host-only game's menu, whichever it is (Download, Cancel Download or Stream).
const REMOTE_FIRST_KEY: &str = "cover-menu:remote:first";

struct RemoteItem {
    key: String,
    label: String,
    icon: Element,
    run: Rc<dyn Fn()>,
}

/// The cover menu row of a game waiting in the install queue: leaves the queue (its place as the note).
const QUEUE_KEY: &str = "cover-menu:queue";
/// The cover menu row that pauses or resumes a queued game.
const PAUSE_KEY: &str = "cover-menu:pause";
/// The cover menu row that opens the list of the user's filters (Add to … / Remove from …).
const CUSTOM_KEY: &str = "cover-menu:custom";
/// The cover menu row that opens the copy list.
const PREFERRED_KEY: &str = "cover-menu:preferred";
/// The first row of a local game's menu when it is not waiting in the queue.
const FOLDER_KEY: &str = "cover-menu:folder";
/// A filter's row in that list.
fn custom_filter_key(id: &str) -> String {
    format!("{FOCUS_KEY}:custom:{id}")
}

/// `void useInstallQueueStore.getState().remove(gameId)`.
fn remove_from_queue(game_id: &str) {
    let game_id = game_id.to_string();
    rt::spawn_detached(async move {
        INSTALL_QUEUE_STORE.remove(&game_id).await;
    });
}

/// Pause Download / Resume Download for a queued game (InstallQueueEntry.paused).
fn pause_item(game_id: &str, paused: bool, t: &T) -> RemoteItem {
    let game_id = game_id.to_string();
    RemoteItem {
        key: "pause".to_string(),
        label: if paused {
            t.t("components.coverMenu.resumeDownload")
        } else {
            t.t("components.coverMenu.pauseDownload")
        },
        icon: if paused {
            rsx! { Play {} }
        } else {
            rsx! { Pause {} }
        },
        run: Rc::new(move || {
            let game_id = game_id.clone();
            rt::spawn_detached(async move {
                if paused {
                    INSTALL_QUEUE_STORE.resume(Some(&game_id)).await;
                } else {
                    INSTALL_QUEUE_STORE.pause(Some(&game_id)).await;
                }
            });
        }),
    }
}

/// The menu of a game only a paired host has (Streaming): Download or Cancel Download for a ROM the host hands out
/// (Remove from Queue while it waits in the install queue; Cancel Download, never Download, once its turn came even
/// before its first progress; Pause / Resume Download while queued), Stream (from each host that has it) and Details,
/// then the rows given (Create a filter, Custom filters). Each row closes the menu first, like the local rows.
#[component]
fn RemoteMenuItems(
    game: Game,
    /// Rows after the host's (Create a filter, Custom filters).
    children: Element,
) -> Element {
    let t = use_t();
    let remote = use_streaming_store(|s| s.remote.clone());
    let download = use_rom_download(Some(&game.id));
    let session = use_stream_session(Some(&game.id));
    let queue_position = use_queue_position(Some(&game.id), None);
    let paused = use_queue_paused(Some(&game.id));
    let primary = remote_primary_action(&game);
    let hosts = stream_hosts(&game, remote.as_deref().map(|remote| &remote.also_on_host));
    let mut items: Vec<RemoteItem> = Vec::new();
    // A finished download: the card turns into the local game in a moment, so no second Download meanwhile (like the
    // detail page's "Adding to library…").
    let done = download
        .as_ref()
        .is_some_and(|download| download.state == RomDownloadProgressState::Done);
    if primary == Some(RemotePrimaryAction::Download) && !done {
        let game_id = game.id.clone();
        items.push(if queue_position.is_some_and(|position| position > 0) {
            RemoteItem {
                key: "queue".to_string(),
                label: t.t("components.coverMenu.removeFromQueue"),
                icon: rsx! { X {} },
                run: Rc::new(move || remove_from_queue(&game_id)),
            }
        } else if queue_starting(
            queue_position,
            download.as_ref().map(|download| download.state.as_str()),
        ) {
            // Its turn came but no progress yet (main reaching the host): Download would only queue it again.
            RemoteItem {
                key: "cancel".to_string(),
                label: t.t("components.coverMenu.cancelDownload"),
                icon: rsx! { X {} },
                run: Rc::new(move || remove_from_queue(&game_id)),
            }
        } else if download_running(download.as_ref()) {
            RemoteItem {
                key: "cancel".to_string(),
                label: t.t("components.coverMenu.cancelDownload"),
                icon: rsx! { X {} },
                run: Rc::new(move || {
                    let game_id = game_id.clone();
                    rt::spawn_detached(async move {
                        STREAMING_STORE.cancel_download(&game_id).await;
                    });
                }),
            }
        } else {
            let game = game.clone();
            RemoteItem {
                key: "download".to_string(),
                label: t.t("components.coverMenu.download"),
                icon: rsx! { Download {} },
                run: Rc::new(move || {
                    let game = game.clone();
                    rt::spawn_detached(async move {
                        STREAMING_STORE.download_rom(&game).await;
                    });
                }),
            }
        });
        // Queued (waiting, or downloading now): Pause Download, or Resume Download once paused.
        if queue_position.is_some() {
            items.push(pause_item(&game.id, paused, &t));
        }
    }
    // This game's stream starting or running: Cancel / Stop in place of Stream (one stream at a time).
    if stream_active(session.as_ref()) || stream_busy(session.as_ref()) {
        items.push(RemoteItem {
            key: "stop".to_string(),
            label: if stream_active(session.as_ref()) {
                t.t("components.coverMenu.stopStreaming")
            } else {
                t.t("components.coverMenu.cancelStream")
            },
            icon: rsx! { CircleStop {} },
            run: Rc::new(|| {
                rt::spawn_detached(async {
                    STREAMING_STORE.stop_stream().await;
                });
            }),
        });
    } else {
        let named = hosts.len() > 1 || primary == Some(RemotePrimaryAction::Download);
        for host in hosts {
            let game = game.clone();
            let host_id = host.host_id.clone();
            items.push(RemoteItem {
                key: format!("stream:{}", host.host_id),
                label: if named {
                    t.tv(
                        "components.coverMenu.streamFrom",
                        translate_vars! { "host" => &host.host_name },
                    )
                } else {
                    t.t("components.coverMenu.stream")
                },
                icon: rsx! { Cast {} },
                run: Rc::new(move || {
                    let game = game.clone();
                    let host_id = host_id.clone();
                    rt::spawn_detached(async move {
                        STREAMING_STORE.stream_game(&game, Some(&host_id)).await;
                    });
                }),
            });
        }
    }
    let game_id = game.id.clone();
    items.push(RemoteItem {
        key: "details".to_string(),
        label: t.t("components.coverMenu.details"),
        icon: rsx! { Info {} },
        run: Rc::new(move || {
            UI_STORE.open_modal(Modal::Detail {
                game_id: game_id.clone(),
            });
        }),
    });
    rsx! {
        Menu {
            for (i, item) in items.into_iter().enumerate() {
                MenuItem {
                    key: "{item.key}",
                    focus_key: if i == 0 { REMOTE_FIRST_KEY.to_string() } else { format!("{FOCUS_KEY}:remote:{}", item.key) },
                    label: item.label,
                    icon: item.icon,
                    on_press: move |_| {
                        close_cover_menu(None);
                        (item.run)();
                    },
                }
            }
            {children}
        }
    }
}

/// The Library grid's row id (its cards' focus keys: card:library:<game id>).
const LIBRARY_ROW_ID: &str = "library";

/// Of the grid's card keys in the order shown: the one after `focus_key` (else the one before).
pub(crate) fn neighbour_of(card_keys: &[String], focus_key: &str) -> Option<String> {
    let tile = add_games_tile_focus_key(LIBRARY_ROW_ID);
    let keys: Vec<&String> = card_keys
        .iter()
        .filter(|key| !key.is_empty() && **key != tile)
        .collect();
    let index = keys.iter().position(|key| *key == focus_key)?;
    keys.get(index + 1)
        .or_else(|| index.checked_sub(1).and_then(|before| keys.get(before)))
        .map(|key| (*key).clone())
}

/// The card keys a test's page has: unit tests have no document to put the grid's cards in.
#[cfg(test)]
pub(super) static TEST_CARD_KEYS: crate::window_local::WindowLocal<
    std::cell::RefCell<Option<Vec<String>>>,
> = crate::window_local::WindowLocal::new(|| std::cell::RefCell::new(None));

/// The keys of the Library cards in the page, in the order the grid shows them.
async fn grid_card_keys() -> Option<Vec<String>> {
    #[cfg(test)]
    {
        if let Some(keys) = TEST_CARD_KEYS.cloned() {
            return Some(keys);
        }
    }
    let cards = NodeRef::document()
        .query_all_metrics(&format!("[data-card-key^=\"card:{LIBRARY_ROW_ID}:\"]"))
        .await?;
    Some(
        cards
            .into_iter()
            .map(|card| card.data.get("cardKey").cloned().unwrap_or_default())
            .collect(),
    )
}

/// The focus key of the Library card after the one `focus_key` names (else the one before), as the grid shows them.
async fn neighbour_card_key(focus_key: &str) -> Option<String> {
    neighbour_of(&grid_card_keys().await?, focus_key)
}

/// A copy's name in the copy list: its store ('Steam'), or a ROM's system ('PlayStation 2').
fn store_name(game: &Game, platforms_by_id: &IndexMap<String, Platform>) -> String {
    if game.source == SourceId::Rom {
        return platforms_by_id.get(&game.platform_id).map_or_else(
            || game.platform_id.clone(),
            |platform| platform.name.clone(),
        );
    }
    game.source
        .as_store()
        .and_then(|store| STORE_PLATFORMS.get(&store))
        .map_or_else(|| "PC".to_string(), |platform| platform.name.clone())
}

/// Where a copy's files are: the installed copy with a known path, the shown one first.
fn folder_copy(copies: &[Game]) -> Option<&Game> {
    copies.iter().find(|copy| {
        copy.installed
            && copy
                .exe_path
                .as_ref()
                .or(copy.rom_path.as_ref())
                .or(copy.install_dir.as_ref())
                .is_some_and(|path| !path.is_empty())
    })
}

/// The recompilation whose folder Show in Folder opens: the one Play starts for this card's own copy (its disc image may
/// be gone), or another copy's when no copy has files of its own. Never another copy's in place of the files there are:
/// that recompilation may be of another console's version.
pub(super) fn recomp_folder(game: &Game, copies: &[Game]) -> Option<String> {
    let of = |copy: &Game| recomp_to_play(copy).filter(|id| !id.is_empty());
    of(game).or_else(|| match folder_copy(copies) {
        Some(_) => None,
        None => copies.iter().find_map(of),
    })
}

/// The options menu Y (or a right click) opens over a cover in the Library: Remove from Queue (a game waiting in the
/// install queue; Pause / Resume Download for any queued one), Show in Folder, Mark as Completed, Create a filter (the
/// user's own filter, with this game in it) and Custom filters (once there are any: Add to / Remove from each filter,
/// the list staying open), Preferred Copy, which lists the stores the game was found in and picks the one the library
/// shows, and Delete from this PC for the installed copy (state/local_delete.rs). Portaled out of the tree with its own
/// focus and action layer; B closes it, or steps back from the copy list.
#[component]
pub fn CoverMenuHost() -> Element {
    let menu = use_ui_store(|s| s.cover_menu.clone());
    // Subscribed so the copy list follows library changes; copies_for reads the store itself.
    let games = use_library_store(|s| s.games.clone());
    let by_id = use_library_store(|s| s.by_id.clone());
    // A host-only game (Streaming) is not in the library store; its menu offers what works on it here.
    let remote = use_streaming_store(|s| s.remote.clone());
    let game = menu
        .as_ref()
        .and_then(|menu| find_game(&menu.game_id, &by_id, remote.as_deref()));
    // The game left the library while its menu was open (a rescan, an account import): close the menu instead of
    // leaving it pending, and let close_cover_menu put focus somewhere that exists.
    use_effect_with((menu.clone(), game.is_some()), |(menu, found)| {
        if menu.is_some() && !*found {
            close_cover_menu(None);
        }
    });
    // games: recompute when the library changes.
    let copies = use_memo_with((game.clone(), games), |(game, _)| match game {
        Some(game) if game.remote.is_none() => copies_for(&game.id),
        _ => Vec::new(),
    });
    let (Some(menu), Some(game)) = (menu, game) else {
        return rsx! {};
    };
    // PORT-NOTE: a list of one. Dioxus compares keys only between the items of a list, so a `key` on the component
    // alone would not remount the menu when it moves to another card.
    rsx! {
        for focus_key in [menu.focus_key] {
            CoverMenu {
                key: "{focus_key}",
                game: game.clone(),
                copies: copies.clone(),
                focus_key: focus_key.clone(),
            }
        }
    }
}

/// Which list the menu shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Menu,
    Copies,
    Custom,
}

/// The menu's position as CSS text: centred on the cover, kept on screen. `None` when the menu is not in the page.
async fn place_menu(panel: NodeRef, focus_key: &str) -> Option<String> {
    let card = NodeRef::query_document(&format!(
        "[data-card-key=\"{}\"]",
        dom::css_escape(focus_key)
    ));
    let (metrics, window, card_rect) =
        futures::join!(panel.metrics(), dom::window_info(), card.rect());
    let (metrics, window) = (metrics?, window?);
    let unit = window.inner_height / 1080.0;
    let edge = EDGE_U * unit;
    let width = metrics.offset_width;
    let height = metrics.offset_height;
    let rect = card_rect.unwrap_or(dom::DomRect {
        left: window.inner_width / 2.0,
        top: window.inner_height / 2.0,
        ..Default::default()
    });
    let left = edge
        .max(rect.left + rect.width / 2.0 - width / 2.0)
        .min(window.inner_width - width - edge);
    let top = edge
        .max(rect.top + rect.height / 2.0 - height / 2.0)
        .min(window.inner_height - height - edge);
    // `Math.round`: halves go up.
    let round = |value: f64| (value + 0.5).floor();
    Some(format!("left: {}px; top: {}px;", round(left), round(top)))
}

#[component]
fn CoverMenu(
    game: Game,
    /// Every copy of the game, the shown one first (lib/copies.rs).
    copies: Vec<Game>,
    /// The card the menu was opened on.
    focus_key: String,
) -> Element {
    let t = use_t();
    let mut mode = use_signal(|| Mode::Menu);
    let custom_filters = use_custom_filters();
    // Recomputed with the copies so the rows' Add to / Remove from follow a change (game_in_filter reads them itself).
    let in_filter: Rc<HashSet<String>> = use_memo_with(
        (custom_filters.clone(), game.id.clone(), copies.clone()),
        |(filters, game_id, _)| {
            Rc::new(
                filters
                    .iter()
                    .filter(|filter| game_in_filter(filter, game_id))
                    .map(|filter| filter.id.clone())
                    .collect(),
            )
        },
    );
    let platforms_by_id = use_library_store(|s| s.platforms_by_id.clone());
    let running_id =
        use_system_store(|s| s.running.as_ref().map(|running| running.game_id.clone()));
    let queue_entries = use_install_queue();
    // A host-only game's rows call the streaming service; the rest (folder, completed, copies) would send its
    // `remote:` id to main, which knows nothing of it. An installed game of this PC is never treated as queued.
    let queue_position = use_queue_position(Some(&game.id), Some(is_installed_here(Some(&game))));
    let waiting = queue_position.is_some_and(|position| position > 0);
    let paused = use_queue_paused(queue_position.map(|_| game.id.as_str()));
    let install = use_install_progress(game.remote.is_none().then_some(game.id.as_str()));
    let first_key = if game.remote.is_some() {
        REMOTE_FIRST_KEY
    } else if waiting {
        QUEUE_KEY
    } else {
        FOLDER_KEY
    };
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: FOCUS_KEY.to_string(),
        preferred_child_focus_key: Some(first_key.to_string()),
        ..Default::default()
    });
    let panel = layer.node;
    let layer_id = layer.layer_id;
    // `LayerContext.Provider`: the id is the layer's for as long as the menu is mounted.
    use_context_provider({
        let layer_id = layer_id.clone();
        move || Signal::new(LayerContext(layer_id))
    });
    let back = use_callback(move |_: ()| {
        let shown = *mode.peek();
        match shown {
            Mode::Copies => {
                mode.set(Mode::Menu);
                set_focus(PREFERRED_KEY);
            }
            Mode::Custom => {
                mode.set(Mode::Menu);
                set_focus(CUSTOM_KEY);
            }
            Mode::Menu => close_cover_menu(None),
        }
    });
    let on_back: ActionHandler = Rc::new(move |_action, _source| {
        back.call(());
        true
    });
    // Y again closes the menu it opened.
    let on_y: ActionHandler = Rc::new(|_action, _source| {
        close_cover_menu(None);
        true
    });
    use_action_handlers_on_layer(
        &layer_id,
        [(ButtonAction::Back, on_back), (ButtonAction::Y, on_y)]
            .into_iter()
            .collect::<ActionHandlers>(),
        None,
    );
    // Left on a row of a list steps back; right on the row that opens one goes in.
    let left_goes_back = use_callback(move |direction: Direction| {
        if direction != Direction::Left {
            return true;
        }
        back.call(());
        false
    });
    let right_opens_custom = use_callback(move |direction: Direction| {
        if direction != Direction::Right {
            return true;
        }
        mode.set(Mode::Custom);
        false
    });
    let right_opens_copies = use_callback(move |direction: Direction| {
        if direction != Direction::Right {
            return true;
        }
        mode.set(Mode::Copies);
        false
    });

    let mut style = use_signal(|| "visibility: hidden;".to_string());
    use_layout_effect_with(
        (
            focus_key.clone(),
            mode(),
            copies.len(),
            custom_filters.len(),
        ),
        move |(focus_key, ..)| {
            let focus_key: Rc<str> = Rc::from(focus_key.as_str());
            // The page answers later: only the newest measurement counts, and none once the menu is gone.
            let pending: Rc<Cell<Option<Task>>> = Rc::new(Cell::new(None));
            let place = {
                let pending = pending.clone();
                move || {
                    let focus_key = focus_key.clone();
                    let task = rt::spawn_detached(async move {
                        if let Some(placed) = place_menu(panel, &focus_key).await {
                            set_if_changed(&mut style, placed);
                        }
                    });
                    if let Some(previous) = pending.replace(Some(task)) {
                        previous.cancel();
                    }
                }
            };
            place();
            let stop = dom::listen(
                NodeRef::window(),
                "resize",
                dom::ListenOptions::FRAME,
                move |_event| place(),
            );
            cleanup(move || {
                stop();
                if let Some(task) = pending.take() {
                    task.cancel();
                }
            })
        },
    );

    // Focus the first row of whichever list is showing. The copy list's first row is the shown copy; re-run only when
    // the list switches.
    {
        let first_copy = copies.first().map(|copy| copy.id.clone());
        let first_filter = custom_filters.first().map(|filter| filter.id.clone());
        use_effect_with(mode(), move |mode| {
            let key = match mode {
                Mode::Copies => format!("{FOCUS_KEY}:copy:{}", first_copy.unwrap_or_default()),
                Mode::Custom => custom_filter_key(&first_filter.unwrap_or_default()),
                Mode::Menu => first_key.to_string(),
            };
            set_focus(&key);
        });
    }

    // The game leaves the view with this removal: the menu is closing, no second press meanwhile.
    let leaving = use_ref(|| false);

    let folder = folder_copy(&copies).cloned();
    let recomp_folder_of = recomp_folder(&game, &copies);
    // Delete from this PC: the installed copy (the one Show in Folder opens), when nothing runs or downloads it.
    let deletable = copies
        .iter()
        .find(|copy| {
            let suffix = format!(":{}", copy.id);
            copy.installed
                && can_delete_locally(
                    Some(copy),
                    LocalDeleteState {
                        running_id: running_id.clone(),
                        queued: queue_entries.iter().any(|entry| {
                            entry.game_id == copy.id || entry.game_id.ends_with(&suffix)
                        }),
                    },
                )
        })
        .cloned();
    let completed = copies.iter().any(|copy| copy.completed == Some(true));
    // Manage DLC: the installed Steam copy of this PC, if the game has one.
    let steam_copy = copies
        .iter()
        .find(|copy| can_manage_steam_dlc(Some(copy)))
        .map(|copy| copy.id.clone());
    let shown = copies.first().unwrap_or(&game).clone();
    let choose: Rc<dyn Fn(String)> = {
        let focus_key = focus_key.clone();
        Rc::new(move |copy_id: String| {
            let row = parse_card_focus_key(Some(&focus_key)).map(|card| card.row_id);
            let focus_key = focus_key.clone();
            // Closed at once (no second save from a double press, nothing pending under a newer menu); once saved,
            // focus follows to the card that now stands for the game, unless the user has moved on meanwhile.
            close_cover_menu(None);
            rt::spawn_detached(async move {
                let saved = set_preferred_copy(&copy_id).await;
                let stayed = match get_current_focus_key() {
                    Some(current) => {
                        current == focus_key
                            || current.is_empty()
                            || !does_focusable_exist(&current)
                    }
                    None => true,
                };
                let Some(row) = row.filter(|row| !row.is_empty()) else {
                    return;
                };
                if !saved || !stayed || UI_STORE.get_state().cover_menu.is_some() {
                    return;
                }
                focus_first(&[Some(card_focus_key(&row, &copy_id)), Some(focus_key)]);
            });
        })
    };

    // Removing the game from a custom filter the Library is narrowed by takes its card out of the grid: the menu closes
    // at once and focus goes to the card beside it, not to the first card.
    let leaves_view = {
        let focus_key = focus_key.clone();
        let custom_filters = custom_filters.clone();
        let in_filter = in_filter.clone();
        move |filter_id: &str| -> bool {
            if parse_card_focus_key(Some(&focus_key))
                .map(|card| card.row_id)
                .as_deref()
                != Some(LIBRARY_ROW_ID)
            {
                return false;
            }
            let picked = known_custom_ids(&custom_filters, &UI_STORE.get_state().library.custom);
            if !picked.iter().any(|id| id == filter_id) {
                return false;
            }
            !picked
                .iter()
                .any(|id| id != filter_id && in_filter.contains(id))
        }
    };
    let toggle_filter: Rc<dyn Fn(String)> = {
        let focus_key = focus_key.clone();
        let in_filter = in_filter.clone();
        let game_id = game.id.clone();
        Rc::new(move |filter_id: String| {
            let mut leaving = leaving;
            if *leaving.peek() {
                return;
            }
            let leaves = in_filter.contains(&filter_id) && leaves_view(&filter_id);
            leaving.set(leaves);
            let focus_key = focus_key.clone();
            let game_id = game_id.clone();
            rt::spawn_detached(async move {
                // PORT-NOTE: the page is asked for the cards, so the menu closes a moment after the press; the change
                // still waits for it, as the grid must not lose the card before its neighbour is known.
                if leaves {
                    let neighbour = neighbour_card_key(&focus_key).await;
                    close_cover_menu(neighbour.as_deref());
                }
                toggle_game_in_filter(&filter_id, &game_id).await;
            });
        })
    };

    // The user's own filters: a new one with this game in it, then (once there are any) the list. A paired host's game
    // has them too (its id stays the same while the host has it).
    let filter_rows = {
        let game_id = game.id.clone();
        let in_count = in_filter.len();
        rsx! {
            MenuItem {
                focus_key: "{FOCUS_KEY}:create-filter",
                label: t.t("components.coverMenu.createFilter"),
                icon: rsx! { ListPlus {} },
                on_press: move |_| {
                    close_cover_menu(None);
                    open_create_custom_filter(&game_id);
                },
            }
            if !custom_filters.is_empty() {
                MenuItem {
                    focus_key: CUSTOM_KEY,
                    label: t.t("components.coverMenu.customFilters"),
                    icon: rsx! { ListFilterPlus {} },
                    trailing: rsx! {
                        span { class: "cover-menu__copy",
                            if in_count > 0 {
                                span { class: "cover-menu__note",
                                    {t.tv("components.coverMenu.inFilters", translate_vars! { "count" => in_count })}
                                }
                            }
                            ChevronRight {}
                        }
                    },
                    on_press: move |_| mode.set(Mode::Custom),
                    on_arrow_press: right_opens_custom,
                }
            }
        }
    };

    let note = |text: String| rsx! { span { class: "cover-menu__note", "{text}" } };

    let body = match mode() {
        Mode::Menu if game.remote.is_some() => rsx! {
            RemoteMenuItems { game: game.clone(), {filter_rows} }
        },
        Mode::Menu => {
            let queue_row = if let Some(position) = queue_position.filter(|position| *position > 0)
            {
                let game_id = game.id.clone();
                Some(rsx! {
                    MenuItem {
                        focus_key: QUEUE_KEY,
                        label: t.t("components.coverMenu.removeFromQueue"),
                        icon: rsx! { Hourglass {} },
                        trailing: note(queue_place_text(position)),
                        on_press: move |_| {
                            close_cover_menu(None);
                            remove_from_queue(&game_id);
                        },
                    }
                })
            } else if queue_position.is_some() {
                // Downloading now (or starting, before its first progress): stops it, and the next game starts.
                // Not the first row: A on a fresh menu never stops a download.
                let game_id = game.id.clone();
                let starting = queue_starting(
                    queue_position,
                    install.as_ref().map(|install| install.state.as_str()),
                );
                let status = if starting {
                    t.t("components.coverMenu.starting")
                } else if paused {
                    t.t("components.coverMenu.paused")
                } else {
                    t.t("components.coverMenu.downloading")
                };
                Some(rsx! {
                    MenuItem {
                        focus_key: "{FOCUS_KEY}:stop-install",
                        label: t.t("components.coverMenu.stopTracking"),
                        icon: rsx! { CircleStop {} },
                        trailing: note(status),
                        on_press: move |_| {
                            close_cover_menu(None);
                            remove_from_queue(&game_id);
                        },
                    }
                })
            } else {
                None
            };
            let pause_row = queue_position.is_some().then(|| {
                let item = pause_item(&game.id, paused, &t);
                rsx! {
                    MenuItem {
                        focus_key: PAUSE_KEY,
                        label: item.label,
                        icon: item.icon,
                        trailing: paused.then(|| note(t.t("components.coverMenu.paused"))),
                        on_press: move |_| {
                            close_cover_menu(None);
                            (item.run)();
                        },
                    }
                }
            });
            let folder_note = if recomp_folder_of.is_some() {
                Some(note(t.t("components.coverMenu.recompilation")))
            } else if folder.is_some() {
                None
            } else {
                Some(note(t.t("components.coverMenu.notInstalled")))
            };
            let folder_disabled = folder.is_none() && recomp_folder_of.is_none();
            let on_folder = {
                let t = t.clone();
                move |_: ()| {
                    if let Some(id) = recomp_folder_of.clone() {
                        let failed = t.t("components.coverMenu.recompFolderFailed");
                        rt::spawn_detached(async move {
                            if let Err(error) = api()
                                .open_recomp_folder(&id, RecompFolderKind::Install)
                                .await
                            {
                                LOG.error(format_args!("openRecompFolder failed: {error}"));
                                UI_STORE.toast(&failed, Some(ToastKind::Error), None);
                            }
                        });
                        close_cover_menu(None);
                        return;
                    }
                    let Some(folder) = &folder else { return };
                    show_in_folder(folder);
                    close_cover_menu(None);
                }
            };
            let game_id = game.id.clone();
            let several = copies.len() > 1;
            let shown_name = store_name(&shown, &platforms_by_id);
            let shown_platform = platforms_by_id.get(&shown.platform_id).cloned();
            let deletable = deletable.map(|copy| {
                let name = store_name(&copy, &platforms_by_id);
                (copy, name)
            });
            rsx! {
                Menu {
                    {queue_row}
                    {pause_row}
                    MenuItem {
                        focus_key: FOLDER_KEY,
                        label: t.t("components.coverMenu.showInFolder"),
                        icon: rsx! { FolderOpen {} },
                        disabled: folder_disabled,
                        trailing: folder_note,
                        on_press: on_folder,
                    }
                    if let Some(steam_id) = steam_copy {
                        MenuItem {
                            focus_key: "{FOCUS_KEY}:dlc",
                            label: t.t("components.coverMenu.manageDlc"),
                            icon: rsx! { Puzzle {} },
                            on_press: move |_| {
                                close_cover_menu(None);
                                UI_STORE.open_modal(Modal::SteamDlc {
                                    game_id: steam_id.clone(),
                                    mode: SteamDlcMode::Manage,
                                });
                            },
                        }
                    }
                    MenuItem {
                        focus_key: "{FOCUS_KEY}:completed",
                        label: if completed { t.t("components.coverMenu.unmarkCompleted") } else { t.t("components.coverMenu.markCompleted") },
                        icon: rsx! { CircleCheck {} },
                        selected: completed,
                        on_press: move |_| {
                            toggle_completed(&game_id);
                            close_cover_menu(None);
                        },
                    }
                    {filter_rows}
                    // Only for a game found in more than one store: a single copy has nothing to choose.
                    if several {
                        MenuItem {
                            focus_key: PREFERRED_KEY,
                            label: t.t("components.coverMenu.preferredCopy"),
                            icon: rsx! { Layers {} },
                            trailing: rsx! {
                                span { class: "cover-menu__copy",
                                    PlatformBadge { platform: shown_platform, name: shown_name, size: "sm" }
                                    span { class: "cover-menu__note",
                                        {t.tv("components.coverMenu.copies", translate_vars! { "count" => copies.len() })}
                                    }
                                    ChevronRight {}
                                }
                            },
                            on_press: move |_| mode.set(Mode::Copies),
                            on_arrow_press: right_opens_copies,
                        }
                    }
                    if let Some((copy, name)) = deletable {
                        MenuItem {
                            focus_key: "{FOCUS_KEY}:delete-local",
                            label: t.t("components.coverMenu.deleteLocal"),
                            icon: rsx! { Trash2 {} },
                            danger: true,
                            trailing: several.then(|| note(name)),
                            on_press: move |_| {
                                close_cover_menu(None);
                                let copy = copy.clone();
                                rt::spawn_detached(async move {
                                    start_local_delete(&copy, None).await;
                                });
                            },
                        }
                    }
                }
            }
        }
        Mode::Custom => {
            let rows = custom_filters.iter().map(|filter: &CustomFilter| {
                let on = in_filter.contains(&filter.id);
                let vars = translate_vars! { "name" => &filter.name };
                let label = if on {
                    t.tv("components.coverMenu.removeFromFilter", vars)
                } else {
                    t.tv("components.coverMenu.addToFilter", vars)
                };
                let icon = filter.icon.clone();
                let filter_id = filter.id.clone();
                let toggle_filter = toggle_filter.clone();
                rsx! {
                    MenuItem {
                        key: "{filter.id}",
                        focus_key: custom_filter_key(&filter.id),
                        label,
                        icon: rsx! { CustomFilterIconView { icon, class: "custom-filter-icon" } },
                        selected: on,
                        trailing: on.then(|| rsx! { Check { class: "select-menu__check" } }),
                        on_press: move |_| toggle_filter(filter_id.clone()),
                        on_arrow_press: left_goes_back,
                    }
                }
            });
            rsx! {
                Menu { aria_label: t.t("components.coverMenu.customFilters"), {rows} }
            }
        }
        Mode::Copies => {
            let rows = copies.iter().map(|copy| {
                let name = store_name(copy, &platforms_by_id);
                let platform = platforms_by_id.get(&copy.platform_id).cloned();
                let is_shown = copy.id == shown.id;
                let state = if copy.installed {
                    t.t("components.coverMenu.installed")
                } else {
                    t.t("components.coverMenu.notInstalled")
                };
                let copy_id = copy.id.clone();
                let choose = choose.clone();
                rsx! {
                    MenuItem {
                        key: "{copy.id}",
                        focus_key: format!("{FOCUS_KEY}:copy:{}", copy.id),
                        label: name.clone(),
                        icon: rsx! { PlatformBadge { platform, name, size: "sm" } },
                        selected: is_shown,
                        trailing: rsx! {
                            span { class: "cover-menu__copy",
                                span { class: "cover-menu__note", "{state}" }
                                if is_shown {
                                    Check { class: "select-menu__check" }
                                }
                            }
                        },
                        on_press: move |_| {
                            if is_shown {
                                close_cover_menu(None);
                            } else {
                                choose(copy_id.clone());
                            }
                        },
                        on_arrow_press: left_goes_back,
                    }
                }
            });
            rsx! {
                Menu { aria_label: t.t("components.coverMenu.copiesLabel"), {rows} }
            }
        }
    };
    let title = display_title(&game);
    let heading = match mode() {
        Mode::Copies => t.t("components.coverMenu.preferredCopy"),
        Mode::Custom => t.t("components.coverMenu.customFilters"),
        Mode::Menu => title.clone(),
    };

    rsx! {
        Portal {
            div {
                class: "select-menu-backdrop",
                // `event.target === event.currentTarget`: a click inside the menu is stopped by the menu itself.
                onclick: move |event| {
                    event.stop_propagation();
                    close_cover_menu(None);
                },
                FocusContext { value: FOCUS_KEY,
                    div {
                        "data-ref": "{panel}",
                        class: "select-menu cover-menu",
                        style: "{style}",
                        role: "menu",
                        aria_label: t.tv("components.coverMenu.label", translate_vars! { "title" => &title }),
                        "data-focus-key": FOCUS_KEY,
                        onclick: |event| event.stop_propagation(),
                        div { class: "cover-menu__title", "{heading}" }
                        {body}
                    }
                }
            }
        }
    }
}
