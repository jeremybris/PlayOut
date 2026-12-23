//! The menu behind the Play button's chevron: the port of PlayMenu.tsx.

use std::collections::HashSet;
use std::future::Future;
use std::rc::Rc;
use std::sync::LazyLock;

use dioxus::prelude::*;
use playout_shared::api::{ApiResult, RecompFolderKind, RefreshMetadataOptions};
use playout_shared::convert::{
    conversions_for_game, ConvertRequest, GameConversion, GameConversionGame, GameConversionSystem,
};
use playout_shared::emulators::{effective_emulator_command, EffectiveEmulatorCommandOptions};
use playout_shared::launch_options::{remembered_choice, resolve_launch_options};
use playout_shared::recomp_play::{recomp_added_id, recomp_in_place_of, recomp_to_play};
use playout_shared::translate_vars;
use playout_shared::types::{
    EmulatorCommand, Game, GameUserPatch, InstallProgress, InstallState, LaunchSpec,
    MetadataCandidate, RemoteGameInfo, RomDownloadProgress, RomDownloadProgressState, ScraperId,
    SourceId, StoreSourceId, StreamSession, SystemInfo,
};
use regex::Regex;

use crate::api::client::api;
use crate::components::chip::Chip;
use crate::components::menu_item::{Menu, MenuItem};
use crate::components::spinner::Spinner;
use crate::components::text_field::TextField;
use crate::cx;
use crate::dom::{self, use_node_ref, DomRect, ListenOptions, NodeRef, WindowInfo};
use crate::hooks::use_action_handlers::{use_action_handlers_on_layer, LayerContext};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::i18n::use_t;
use crate::icons::{
    ArrowBigUp, ArrowLeftRight, Cast, ChevronLeft, CircleStop, Columns2, Cpu, Download,
    ExternalLink, Eye, EyeOff, FolderOpen, Pause, Play, Puzzle, RefreshCw, Search, Store, Trash2,
    Wrench, X,
};
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::{set_focus, FocusContext};
use crate::lib::format::intl::js_trim;
use crate::lib::format::{format_bytes, format_date, DateStyle};
use crate::lib::host::host;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::launch_options::option_label;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::streaming::{
    download_running, remote_primary_action, stream_active, stream_busy, RemotePrimaryAction,
};
use crate::portal::Portal;
use crate::react::{cleanup, no_cleanup, use_effect_with, use_mount, use_ref};
use crate::rt;
use crate::rt::spawn;
use crate::state::convert::{start_watched_conversion, use_convert_store};
use crate::state::install_queue::queue_starting;
use crate::state::installs::INSTALLS_STORE;
use crate::state::library::LIBRARY_STORE;
use crate::state::local_delete::{can_delete_locally, start_local_delete, LocalDeleteState};
use crate::state::settings::use_settings_store;
use crate::state::system::use_system_store;
use crate::state::ui::{Modal, ToastKind, UI_STORE};

use super::game_edit_sheet::use_alive;
use super::similar_menu::{js_round, use_anchored_style};

const LOG: Log = create_log("playmenu");

const MENU_FOCUS_KEY: &str = "playmenu";
/// Gap between the Play button's top edge and the menu, in canvas units.
const MENU_GAP_U: f64 = 12.0;

/// "Open <Store>": the URI that brings the store client forward (its library / downloads view).
const fn store_client_uri(store: StoreSourceId) -> &'static str {
    match store {
        StoreSourceId::Steam => "steam://open/downloads",
        StoreSourceId::Epic => "com.epicgames.launcher://store/library",
        StoreSourceId::Gog => "goggalaxy://",
        StoreSourceId::Ea => "origin2://library/open",
        StoreSourceId::Battlenet => "battlenet://",
        StoreSourceId::Ubisoft => "uplay://",
        StoreSourceId::Xbox => "msxbox://",
    }
}

const fn scraper_name(scraper: ScraperId) -> &'static str {
    match scraper {
        ScraperId::Steamgriddb => "SteamGridDB",
        ScraperId::Igdb => "IGDB",
        ScraperId::Screenscraper => "ScreenScraper",
        ScraperId::Thegamesdb => "TheGamesDB",
        ScraperId::Steam => "Steam",
        ScraperId::Hltb => "HowLongToBeat",
        ScraperId::Gog => "GOG",
    }
}

/// `PlayMenuProps.queue`.
#[derive(Clone, PartialEq)]
pub struct PlayMenuQueue {
    pub position: i64,
    pub paused: bool,
    pub on_remove: EventHandler<()>,
    pub on_pause: Option<EventHandler<()>>,
    pub on_resume: Option<EventHandler<()>>,
}

/// `PlayMenuProps.streaming`.
#[derive(Clone, PartialEq)]
pub struct PlayMenuStreaming {
    pub hosts: Vec<RemoteGameInfo>,
    pub session: Option<StreamSession>,
    pub download: Option<RomDownloadProgress>,
    pub on_stream: EventHandler<Option<String>>,
    pub on_stop: EventHandler<()>,
    pub on_download: EventHandler<()>,
    pub on_cancel_download: EventHandler<()>,
    /// A recompilation-only game's original on a paired PC: Download from it (GameDetail's host_copy).
    pub host_copy: Option<RemoteGameInfo>,
}

#[derive(Props, Clone, PartialEq)]
pub struct PlayMenuProps {
    pub game: Game,
    /// The tracked background install of this (uninstalled) game, if any.
    #[props(default)]
    pub install: Option<InstallProgress>,
    /// The store's name when the game comes from a store client ('Steam'); None for manual / rom games.
    #[props(default)]
    pub store_name: Option<String>,
    /// The Play split button; the menu opens above it, left-aligned.
    pub anchor: NodeRef,
    pub on_close: EventHandler<()>,
    /// Launch, optionally with a specific emulator command id.
    pub on_play: EventHandler<Option<String>>,
    /// Start one of the game's launch options ("Play: <option>"), or one of its tools (the second value).
    #[props(default)]
    pub on_play_option: Option<EventHandler<(String, bool)>>,
    /// Install (or retry) through the store client.
    pub on_install: EventHandler<()>,
    /// Set while the game is in the install queue (0 = downloading now, 1 = next): a waiting game gets "Remove from
    /// queue" in Install's / Download's place, the active one before its first progress Cancel tracking / Cancel
    /// download; both call on_remove (the queue store's remove). Every queued game also gets "Pause download" or, once
    /// `paused`, "Resume download" (on_pause / on_resume) right after that first entry.
    #[props(default)]
    pub queue: Option<PlayMenuQueue>,
    /// Close the whole detail panel (after hiding or removing the game).
    pub on_close_detail: EventHandler<()>,
    /// Open the Recompilation page (games with a recompilation; the UP button launches it once installed).
    #[props(default)]
    pub on_recomp: Option<EventHandler<()>>,
    /// Delete the installed recompilation and the files it built (asks first); only while one is installed.
    #[props(default)]
    pub on_delete_recomp: Option<EventHandler<()>>,
    /// A PS3 game on this PC: check Sony's update list and install what it misses through RPCS3.
    #[props(default)]
    pub on_ps3_update: Option<EventHandler<()>>,
    /// An installed Steam game of this PC: turn its DLC on or off (screens/steam_dlc).
    #[props(default)]
    pub on_manage_dlc: Option<EventHandler<()>>,
    /// A game PeerParty is offered for: start it in split-screen (the grid's bottom-left square does the same).
    #[props(default)]
    pub on_split_screen: Option<EventHandler<()>>,
    /// Streaming (ARCHITECTURE.md §4.13). `hosts`: the paired hosts the game streams from (a host-only game's own
    /// host, or the hosts that also have this PC's game); `session` / `download`: this game's stream and ROM download.
    #[props(default)]
    pub streaming: Option<PlayMenuStreaming>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Menu,
    Search,
    Convert,
}

#[derive(Debug, Clone, PartialEq)]
enum SearchState {
    Idle,
    Searching,
    Done(Vec<MetadataCandidate>),
    Error(String),
}

/// One entry of the menu.
struct Entry {
    /// Its focus key after `playmenu:`.
    key: String,
    icon: Element,
    label: String,
    trailing: Option<Element>,
    danger: bool,
    disabled: bool,
    on_press: Rc<dyn Fn()>,
}

impl Entry {
    fn new(
        key: impl Into<String>,
        icon: Element,
        label: String,
        on_press: impl Fn() + 'static,
    ) -> Self {
        Entry {
            key: key.into(),
            icon,
            label,
            trailing: None,
            danger: false,
            disabled: false,
            on_press: Rc::new(on_press),
        }
    }

    fn trailing(mut self, trailing: Option<Element>) -> Self {
        self.trailing = trailing;
        self
    }

    /// `trailing={<span className="playmenu__hint">…}`.
    fn hint(self, text: impl Into<String>) -> Self {
        self.trailing(Some(hint(text.into())))
    }

    fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

fn hint(text: String) -> Element {
    rsx! {
        span { class: "playmenu__hint", "{text}" }
    }
}

/// An id or a path the original tested for truth.
fn filled(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

/// Do `work` whether or not the menu is still open, then `done`; a failure is logged as `what` and told as `failed`.
fn run<R: 'static>(
    work: impl Future<Output = ApiResult<R>> + 'static,
    what: &'static str,
    failed: String,
    done: impl FnOnce(R) + 'static,
) {
    rt::spawn_detached(async move {
        match work.await {
            Ok(result) => done(result),
            Err(err) => {
                LOG.error(format_args!("{what} failed: {err}"));
                UI_STORE.toast(&failed, Some(ToastKind::Error), None);
            }
        }
    });
}

/// The launch / context menu behind the Play button's chevron (and Y): alternative emulators for ROMs, install folder,
/// store page, metadata refresh and search, hide, and remove for manual games. For an uninstalled game the entries that
/// need an install (folder, emulators) are hidden and Install, Cancel tracking (while an install is tracked) and Open
/// <Store> appear instead. Streaming adds "Stream from <host>" for the paired hosts that have the game, and gives a
/// host-only game Stream / Download / Cancel download first. A game waiting in the install queue starts with "Remove
/// from queue" instead, and any queued game offers Pause / Resume download.
/// Portaled out of the tree (the panel's transform would trap a fixed backdrop) with its own focus and action layer.
#[component]
pub fn PlayMenu(props: PlayMenuProps) -> Element {
    let PlayMenuProps {
        game,
        install,
        store_name,
        anchor,
        on_close,
        on_play,
        on_play_option,
        on_install,
        queue,
        on_close_detail,
        on_recomp,
        on_delete_recomp,
        on_ps3_update,
        on_manage_dlc,
        on_split_screen,
        streaming,
    } = props;
    let t = use_t();
    let alive = use_alive();
    let preferred_emulators = use_settings_store(|s| {
        s.settings
            .as_deref()
            .map(|settings| settings.emulators.preferred.clone())
    });
    let running_id =
        use_system_store(|s| s.running.as_ref().map(|running| running.game_id.clone()));
    let title = display_title(&game);

    let mut mode = use_signal(|| Mode::Menu);
    let mut system = use_signal(|| None::<SystemInfo>);
    let mut query = use_signal(|| title.clone());
    let mut search = use_signal(|| SearchState::Idle);
    let style = use_anchored_style(anchor, place);

    // PORT-NOTE: on_close and on_close_detail were also called once an answer came, however late; closing what was
    // closed already did nothing. Here such a handler is gone with its component, so it is asked for first: the menu's
    // through `alive`, the game page's through the layer its Modal provides (a signal that lives as long as the page).
    let page_layer = use_hook(try_consume_context::<Signal<LayerContext>>);
    let close_detail = move || {
        if page_layer.is_none_or(|layer| layer.try_peek().is_ok()) {
            on_close_detail.call(());
        }
    };
    let close_if_open = {
        let alive = alive.clone();
        move || {
            if alive.get() {
                on_close.call(());
            }
        }
    };

    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: MENU_FOCUS_KEY.to_string(),
        preferred_child_focus_key: Some(format!("{MENU_FOCUS_KEY}:play")),
        ..Default::default()
    });
    let leave_convert = move || {
        mode.set(Mode::Menu);
        set_focus(&format!("{MENU_FOCUS_KEY}:convert"));
    };
    let on_back: ActionHandler = Rc::new(move |_action, _source| {
        let mut mode = mode;
        let shown = *mode.peek();
        match shown {
            Mode::Search => {
                mode.set(Mode::Menu);
                set_focus(&format!("{MENU_FOCUS_KEY}:search"));
            }
            Mode::Convert => {
                let mut leave_convert = leave_convert;
                leave_convert();
            }
            Mode::Menu => on_close.call(()),
        }
        true
    });
    use_action_handlers_on_layer(
        &layer.layer_id,
        [(ButtonAction::Back, on_back)]
            .into_iter()
            .collect::<ActionHandlers>(),
        None,
    );
    // <LayerContext.Provider value={layerId}>
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));
    // `event.target === event.currentTarget`: a click on the backdrop itself closes the menu.
    let backdrop = use_node_ref();
    use_mount(move || {
        dom::listen(backdrop, "click", ListenOptions::SELF_ONLY, move |_event| {
            on_close.call(())
        })
    });

    let recomp_id = filled(recomp_to_play(&game));
    let stood_in_for = filled(recomp_in_place_of(&game)).is_some();
    // ROM games: the system's emulator list for "Play with …".
    // (None for a game its recompilation stands in for, its disc image deleted or its game file gone: no emulator can
    // start it.)
    let system_id = match &game.launch {
        LaunchSpec::Emulator { system_id, .. } if !stood_in_for => filled(Some(system_id.clone())),
        _ => None,
    };
    use_effect_with((system_id, t.clone()), move |(system_id, t)| {
        let Some(system_id) = system_id.clone() else {
            return no_cleanup();
        };
        let t = t.clone();
        let task = spawn(async move {
            match api().get_systems().await {
                Ok(systems) => system.set(systems.into_iter().find(|s| s.id == system_id)),
                Err(err) => {
                    LOG.error(format_args!("getSystems failed: {err}"));
                    UI_STORE.toast(
                        &t.t("gameDetail.toasts.emulatorListFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            }
        });
        cleanup(move || task.cancel())
    });

    let run_search = use_callback({
        let id = game.id.clone();
        let alive = alive.clone();
        move |text: String| {
            let wanted = js_trim(&text).to_string();
            if wanted.is_empty() {
                search.set(SearchState::Idle);
                return;
            }
            search.set(SearchState::Searching);
            let id = id.clone();
            let alive = alive.clone();
            rt::spawn_detached(async move {
                let found = match api().search_metadata(&id, &wanted).await {
                    Ok(candidates) => SearchState::Done(candidates),
                    Err(err) => {
                        LOG.error(format_args!("searchMetadata failed: {err}"));
                        // PORT-NOTE: the message alone. `String(err)` also showed what JS and the IPC bridge put before
                        // it ("Error: Error invoking remote method '…': Error: ").
                        SearchState::Error(err.to_string())
                    }
                };
                if alive.get() {
                    search.set(found);
                }
            });
        }
    });

    // Convert: the game's own file through its platform's conversions only (shared convert's conversions_for_game: those
    // that keep it in the library), as Settings › Convert runs them (the result goes next to it; the game keeps its
    // play time and art). Known once its system is (loaded above for "Play with …"). Not while the game runs (its file
    // is in use) or another conversion does.
    let system_info = system();
    let definition = system_info.as_ref().map(SystemInfo::definition);
    let conversions: Vec<GameConversion> = if host().convert {
        conversions_for_game(
            &GameConversionGame::from(&game),
            definition.as_ref().map(GameConversionSystem::from).as_ref(),
        )
    } else {
        Vec::new()
    };
    let convert_running =
        use_convert_store(|s| s.status.as_ref().is_some_and(|status| status.running));
    let game_running = running_id.as_deref() == Some(game.id.as_str());
    let convert_blocked = convert_running || game_running;
    // Entries from more than one of the game's file types (rare): each names its own.
    let mixed_from = conversions
        .iter()
        .map(|conversion| {
            if conversion.from.is_folder() {
                "folder".to_string()
            } else {
                conversion.from.exts.join(",")
            }
        })
        .collect::<HashSet<_>>()
        .len()
        > 1;
    use_effect_with((mode(), convert_blocked), |&(mode, convert_blocked)| {
        if mode == Mode::Convert {
            let first = if convert_blocked {
                "conv-back"
            } else {
                "conv:0"
            };
            set_focus(&format!("{MENU_FOCUS_KEY}:{first}"));
        }
    });
    let start_conversion = {
        let t = t.clone();
        let title = title.clone();
        move |conversion: &GameConversion| {
            let request = ConvertRequest {
                platform_id: conversion.platform_id.clone(),
                pair_id: conversion.pair_id.clone(),
                reversed: conversion.reversed,
                paths: vec![conversion.path.clone()],
            };
            let path = conversion.path.clone();
            let to = conversion.to.label.clone();
            let title = title.clone();
            let t = t.clone();
            rt::spawn_detached(async move {
                match start_watched_conversion(request, &path, &title, &to).await {
                    // A run that ended at once toasted its outcome already.
                    Ok(next) if next.running => {
                        UI_STORE.toast(
                            &t.tv(
                                "gameDetail.playMenu.convert.started",
                                translate_vars! { "title" => &title, "to" => &to },
                            ),
                            Some(ToastKind::Info),
                            None,
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        LOG.error(format_args!("startConvert failed: {err}"));
                        let text = filled(Some(ipc_error_message(&err))).unwrap_or_else(|| {
                            t.tv(
                                "gameDetail.playMenu.convert.failed",
                                translate_vars! { "title" => &title },
                            )
                        });
                        UI_STORE.toast(&text, Some(ToastKind::Error), None);
                    }
                }
            });
            on_close.call(());
        }
    };

    let search_started = use_ref(|| false);
    let enter_search = move || {
        let mut mode = mode;
        let mut search_started = search_started;
        mode.set(Mode::Search);
        if !search_started.cloned() {
            search_started.set(true);
            run_search.call(query.peek().clone());
        }
    };
    use_effect_with(mode(), |mode| {
        if *mode == Mode::Search {
            set_focus(&format!("{MENU_FOCUS_KEY}:query"));
        }
    });

    let content = match mode() {
        Mode::Menu => {
            let mut entries: Vec<Entry> = Vec::new();

            // The command Play runs (the game's choice, the scan's, the preferred one, the default; the core's order).
            // A saved choice may name a command PlayOut merged into another (aliases): the merged one is shown.
            let current_emulator = definition.as_ref().and_then(|definition| {
                effective_emulator_command(
                    definition,
                    &game,
                    preferred_emulators.as_ref(),
                    EffectiveEmulatorCommandOptions::default(),
                )
                .map(|command| command.id)
            });
            let emulators: &[EmulatorCommand] = system_info
                .as_ref()
                .map_or(&[], |system| system.emulators.as_slice());
            let current_label = emulators
                .iter()
                .find(|command| Some(&command.id) == current_emulator.as_ref())
                .map(|command| command.label.clone());

            // Streaming. A host-only game's first entry is its Stream / Download (Cancel download while one runs); a
            // ROM that downloads streams from its host too. This PC's own games list "Stream from <host>" for each host
            // that has them. Entries that write this PC's record of the game (metadata, hide) are left out for a
            // host's game.
            let remote = game.remote.as_ref();
            let remote_action = remote_primary_action(&game);
            let session = streaming.as_ref().and_then(|s| s.session.as_ref());
            let live = stream_active(session);
            let connecting = stream_busy(session);
            let download = streaming.as_ref().and_then(|s| s.download.as_ref());
            let host_copy = streaming.as_ref().and_then(|s| s.host_copy.as_ref());
            let downloading = download_running(download);
            // A finished download is about to become this PC's game: no second Download while the library catches up.
            let downloaded = download.is_some_and(|d| d.state == RomDownloadProgressState::Done);
            let size_of = |info: &RemoteGameInfo| {
                info.size_bytes
                    .filter(|bytes| *bytes != 0)
                    .map(format_bytes)
            };

            // Uninstalled store games: the install actions and the client itself.
            let store_name = filled(store_name);
            let tracking = !game.installed
                && install
                    .as_ref()
                    .is_some_and(|install| install.state != InstallState::Failed);
            let store_client = store_name
                .as_ref()
                .and_then(|_| game.source.as_store())
                .map(store_client_uri);

            // The install queue: a waiting game leaves it; the active one with no progress yet stops (never Install /
            // Download). An installed game of this PC is never treated as queued: Play stays first.
            let queued = queue.is_some();
            let in_queue = queue
                .as_ref()
                .filter(|_| !game.installed || remote.is_some());
            let waiting_in_queue = in_queue.is_some_and(|queue| queue.position > 0);
            let from_host = remote.is_some() || host_copy.is_some();
            let starting = queue_starting(
                in_queue.map(|queue| queue.position),
                if from_host {
                    download.map(|download| download.state.as_str())
                } else {
                    install.as_ref().map(|install| install.state.as_str())
                },
            );
            let leave_queue = {
                let on_remove = queue.as_ref().map(|queue| queue.on_remove);
                move || {
                    if let Some(on_remove) = on_remove {
                        on_remove.call(());
                    }
                    on_close.call(());
                }
            };

            // The first entry, whichever it is, has the key the menu opens on.
            if waiting_in_queue {
                entries.push(Entry::new(
                    "play",
                    rsx! { X {} },
                    t.t("gameDetail.playMenu.removeFromQueue"),
                    leave_queue,
                ));
            } else if starting {
                let label = if from_host {
                    t.t("gameDetail.playMenu.cancelDownload")
                } else {
                    t.t("gameDetail.playMenu.cancelTracking")
                };
                entries.push(
                    Entry::new("play", rsx! { CircleStop {} }, label, leave_queue)
                        .hint(t.t("gameDetail.playMenu.starting")),
                );
            } else if let (Some(remote), Some(streaming)) = (remote, streaming.as_ref()) {
                let on_stop = streaming.on_stop;
                let on_stream = streaming.on_stream;
                let on_download = streaming.on_download;
                let on_cancel_download = streaming.on_cancel_download;
                if live {
                    entries.push(Entry::new(
                        "play",
                        rsx! { CircleStop {} },
                        t.t("gameDetail.playMenu.stopStreaming"),
                        move || on_stop.call(()),
                    ));
                } else if connecting {
                    // Starting can take a while (Moonlight's pairing, the host's start): Cancel ends it.
                    entries.push(
                        Entry::new(
                            "play",
                            rsx! { CircleStop {} },
                            t.t("gameDetail.playMenu.cancelStream"),
                            move || on_stop.call(()),
                        )
                        .hint(&remote.host_name),
                    );
                } else if downloading {
                    entries.push(Entry::new(
                        "play",
                        rsx! { CircleStop {} },
                        t.t("gameDetail.playMenu.cancelDownload"),
                        move || on_cancel_download.call(()),
                    ));
                } else if downloaded {
                    // Nothing: it turns into this PC's game in a moment.
                } else {
                    match remote_action {
                        Some(RemotePrimaryAction::Download) => {
                            let failed = download
                                .is_some_and(|d| d.state == RomDownloadProgressState::Failed);
                            let label = if failed {
                                t.t("gameDetail.playMenu.retryDownload")
                            } else {
                                t.t("gameDetail.playMenu.download")
                            };
                            let size = size_of(remote).filter(|_| remote.downloadable);
                            entries.push(
                                Entry::new("play", rsx! { Download {} }, label, move || {
                                    on_download.call(())
                                })
                                .hint(size.unwrap_or_else(|| remote.host_name.clone())),
                            );
                        }
                        Some(RemotePrimaryAction::Stream) => {
                            let host_id = remote.host_id.clone();
                            entries.push(
                                Entry::new(
                                    "play",
                                    rsx! { Cast {} },
                                    t.t("gameDetail.playMenu.stream"),
                                    move || on_stream.call(Some(host_id.clone())),
                                )
                                .hint(&remote.host_name),
                            );
                        }
                        // Neither streams nor downloads: say so (and the menu keeps something to focus).
                        None => entries.push(
                            Entry::new(
                                "play",
                                rsx! { Cast {} },
                                t.tv(
                                    "gameDetail.playMenu.notAvailableFrom",
                                    translate_vars! { "host" => &remote.host_name },
                                ),
                                || {},
                            )
                            .disabled(true),
                        ),
                    }
                }
            } else if game.installed || stood_in_for {
                // Play starts the installed recompilation (its emulators stay below as Play with …).
                let trailing = if recomp_id.is_some() {
                    Some(hint(t.t("gameDetail.playMenu.recompilationHint")))
                } else {
                    filled(current_label).map(hint)
                };
                entries.push(
                    Entry::new(
                        "play",
                        rsx! { Play {} },
                        t.t("gameDetail.playMenu.play"),
                        move || on_play.call(None),
                    )
                    .trailing(trailing),
                );
                // Its original on a paired PC: download it, so the recompilation has its files.
                if let (Some(streaming), Some(host_copy), false) =
                    (streaming.as_ref(), host_copy, downloaded)
                {
                    let on_download = streaming.on_download;
                    let on_cancel_download = streaming.on_cancel_download;
                    entries.push(if downloading {
                        Entry::new(
                            "cancel-download",
                            rsx! { X {} },
                            t.t("gameDetail.playMenu.cancelDownload"),
                            move || on_cancel_download.call(()),
                        )
                    } else {
                        Entry::new(
                            "download",
                            rsx! { Download {} },
                            t.tv(
                                "gameDetail.playMenu.downloadFrom",
                                translate_vars! { "host" => &host_copy.host_name },
                            ),
                            move || on_download.call(()),
                        )
                        .trailing(size_of(host_copy).map(hint))
                    });
                }
            } else if tracking {
                let id = game.id.clone();
                let failed = t.t("gameDetail.playMenu.toasts.stopTrackingFailed");
                let stopped = match &store_name {
                    Some(store) => t.tv(
                        "gameDetail.playMenu.toasts.trackingStopped",
                        translate_vars! { "title" => &title, "store" => store },
                    ),
                    None => t.tv(
                        "gameDetail.playMenu.toasts.trackingStoppedNoStore",
                        translate_vars! { "title" => &title },
                    ),
                };
                entries.push(Entry::new(
                    "play",
                    rsx! { CircleStop {} },
                    t.t("gameDetail.playMenu.cancelTracking"),
                    move || {
                        let work = {
                            let id = id.clone();
                            async move { api().cancel_install_tracking(&id).await }
                        };
                        let id = id.clone();
                        let stopped = stopped.clone();
                        run(work, "cancelInstallTracking", failed.clone(), move |()| {
                            INSTALLS_STORE.remove(&id);
                            UI_STORE.toast(&stopped, None, None);
                        });
                        on_close.call(());
                    },
                ));
            } else if let Some(store) = &store_name {
                let failed = install
                    .as_ref()
                    .is_some_and(|install| install.state == InstallState::Failed);
                let label = if failed {
                    t.t("gameDetail.playMenu.retryInstall")
                } else {
                    t.t("gameDetail.playMenu.install")
                };
                entries.push(
                    Entry::new("play", rsx! { Download {} }, label, move || {
                        on_install.call(())
                    })
                    .hint(store),
                );
            }

            if let Some(queue) = in_queue {
                let paused = queue.paused;
                let toggle = if paused {
                    queue.on_resume
                } else {
                    queue.on_pause
                };
                if let Some(toggle) = toggle {
                    let (icon, label) = if paused {
                        (rsx! { Play {} }, t.t("gameDetail.playMenu.resumeDownload"))
                    } else {
                        (rsx! { Pause {} }, t.t("gameDetail.playMenu.pauseDownload"))
                    };
                    entries.push(
                        Entry::new("pause", icon, label, move || {
                            toggle.call(());
                            on_close.call(());
                        })
                        .trailing(paused.then(|| hint(t.t("gameDetail.playMenu.paused")))),
                    );
                }
            }
            if let (None, true, Some(streaming)) = (remote, live || connecting, streaming.as_ref())
            {
                let on_stop = streaming.on_stop;
                let label = if live {
                    t.t("gameDetail.playMenu.stopStreaming")
                } else {
                    t.t("gameDetail.playMenu.cancelStream")
                };
                entries.push(Entry::new(
                    "stop",
                    rsx! { CircleStop {} },
                    label,
                    move || on_stop.call(()),
                ));
            }
            if let (None, false, Some(uri)) = (remote, game.installed, store_client) {
                let store = store_name.clone().unwrap_or_default();
                let failed = t.tv(
                    "gameDetail.playMenu.toasts.openStoreFailed",
                    translate_vars! { "store" => &store },
                );
                entries.push(Entry::new(
                    "client",
                    rsx! { Store {} },
                    t.tv(
                        "gameDetail.playMenu.openStore",
                        translate_vars! { "store" => &store },
                    ),
                    move || {
                        run(
                            async move { api().open_external(uri).await },
                            "openExternal",
                            failed.clone(),
                            |()| {},
                        );
                        on_close.call(());
                    },
                ));
            }

            // Entries that need the game on disk are hidden while it is not installed.
            // Play starts the current emulator, so the others are listed; with a recompilation installed Play starts
            // that, and every emulator is listed (the game can still be played in its emulator).
            if let Some(system) = system_info.as_ref().filter(|_| game.installed) {
                for command in emulators.iter().filter(|command| {
                    recomp_id.is_some() || Some(&command.id) != current_emulator.as_ref()
                }) {
                    let missing = (!is_available(command, system)).then(|| {
                        let text = t.t("gameDetail.playMenu.notFound");
                        rsx! {
                            Chip { "{text}" }
                        }
                    });
                    let id = command.id.clone();
                    entries.push(
                        Entry::new(
                            format!("emu:{}", command.id),
                            rsx! { Cpu {} },
                            t.tv(
                                "gameDetail.playMenu.playWith",
                                translate_vars! { "emulator" => &command.label },
                            ),
                            move || on_play.call(Some(id.clone())),
                        )
                        .trailing(missing),
                    );
                }
            }

            // Launch options (shared launch_options): "Play: <option>" when there are two or more ways to start the game
            // (the folder's suggested programs included: this is where they are found), and the game's tools.
            if let Some(on_play_option) = on_play_option.filter(|_| {
                game.installed
                    && remote.is_none()
                    && !matches!(game.launch, LaunchSpec::Emulator { .. })
            }) {
                let (play_options, tool_options): (Vec<_>, Vec<_>) = resolve_launch_options(&game)
                    .into_iter()
                    .filter(|option| !option.hidden)
                    .partition(|option| option.is_play);
                let remembered_id = remembered_choice(&game).map(|option| option.id);
                if play_options.len() >= 2 {
                    for option in play_options {
                        let default = (Some(&option.id) == remembered_id.as_ref()).then(|| {
                            let text = t.t("gameDetail.playMenu.defaultOption");
                            rsx! {
                                Chip { "{text}" }
                            }
                        });
                        let label = option_label(&game, &option, &t);
                        let id = option.id;
                        entries.push(
                            Entry::new(
                                format!("opt:{id}"),
                                rsx! { Play {} },
                                t.tv(
                                    "gameDetail.playMenu.playOption",
                                    translate_vars! { "option" => label },
                                ),
                                move || on_play_option.call((id.clone(), false)),
                            )
                            .trailing(default),
                        );
                    }
                }
                for option in tool_options {
                    let label = option_label(&game, &option, &t);
                    let id = option.id;
                    entries.push(Entry::new(
                        format!("opt:{id}"),
                        rsx! { Wrench {} },
                        label,
                        move || on_play_option.call((id.clone(), true)),
                    ));
                }
            }

            if let Some(streaming) = streaming.as_ref().filter(|_| !live) {
                // A host-only PC game on several hosts: the first entry streams from its own host, the rest are listed
                // after it.
                let own_host = remote
                    .filter(|_| remote_action == Some(RemotePrimaryAction::Stream))
                    .map(|remote| &remote.host_id);
                let on_stream = streaming.on_stream;
                for host in streaming
                    .hosts
                    .iter()
                    .filter(|host| Some(&host.host_id) != own_host)
                {
                    let host_id = host.host_id.clone();
                    entries.push(
                        Entry::new(
                            format!("stream:{}", host.host_id),
                            rsx! { Cast {} },
                            t.tv(
                                "gameDetail.playMenu.streamFrom",
                                translate_vars! { "host" => &host.host_name },
                            ),
                            move || on_stream.call(Some(host_id.clone())),
                        )
                        .disabled(connecting),
                    );
                }
            }

            // The rows whose work is the game page's own.
            let page_rows = [
                (
                    on_split_screen,
                    "split",
                    rsx! { Columns2 {} },
                    "gameDetail.playMenu.splitScreen",
                ),
                (
                    on_recomp,
                    "recomp",
                    rsx! { ArrowBigUp {} },
                    "gameDetail.playMenu.recompilation",
                ),
                (
                    on_ps3_update,
                    "ps3-update",
                    rsx! { Download {} },
                    "gameDetail.playMenu.ps3Update",
                ),
                (
                    on_manage_dlc,
                    "dlc",
                    rsx! { Puzzle {} },
                    "gameDetail.playMenu.manageDlc",
                ),
                (
                    on_delete_recomp,
                    "recomp-delete",
                    rsx! { Trash2 {} },
                    "gameDetail.playMenu.deleteRecomp",
                ),
            ];
            for (on_press, key, icon, label) in page_rows {
                if let Some(on_press) = on_press {
                    entries.push(Entry::new(key, icon, t.t(label), move || on_press.call(())));
                }
            }

            if !conversions.is_empty() {
                entries.push(Entry::new(
                    "convert",
                    rsx! { ArrowLeftRight {} },
                    t.t("gameDetail.playMenu.convertEntry"),
                    move || {
                        let mut mode = mode;
                        mode.set(Mode::Convert);
                    },
                ));
            }

            let files_path = game.exe_path.clone().or_else(|| game.rom_path.clone());
            let on_disk = filled(files_path.clone().or_else(|| game.install_dir.clone())).is_some();
            if recomp_id.is_some() || (game.installed && on_disk) {
                let recomp_id = recomp_id.clone();
                let file = filled(files_path);
                let folder = filled(game.install_dir.clone());
                let recomp_failed = t.t("gameDetail.playMenu.toasts.recompFolderFailed");
                let failed = t.t("gameDetail.playMenu.toasts.installFolderFailed");
                entries.push(Entry::new(
                    "folder",
                    rsx! { FolderOpen {} },
                    t.t("gameDetail.playMenu.openFolder"),
                    move || {
                        // Played from its recompilation: that recompilation's folder.
                        if let Some(id) = recomp_id.clone() {
                            run(
                                async move {
                                    api()
                                        .open_recomp_folder(&id, RecompFolderKind::Install)
                                        .await
                                },
                                "openRecompFolder",
                                recomp_failed.clone(),
                                |()| {},
                            );
                        } else if let Some(file) = file.clone() {
                            run(
                                async move { api().show_item_in_folder(&file).await },
                                "open folder",
                                failed.clone(),
                                |()| {},
                            );
                        } else if let Some(folder) = folder.clone() {
                            run(
                                async move { api().open_path(&folder).await },
                                "open folder",
                                failed.clone(),
                                |()| {},
                            );
                        } else {
                            return;
                        }
                        on_close.call(());
                    },
                ));
            }

            let store_url = game
                .metadata
                .links
                .as_ref()
                .and_then(|links| links.store.clone())
                .or_else(|| {
                    (game.source == SourceId::Steam)
                        .then(|| format!("steam://store/{}", game.external_id))
                });
            if let Some(url) = filled(store_url) {
                let failed = t.t("gameDetail.playMenu.toasts.storePageFailed");
                entries.push(Entry::new(
                    "store",
                    rsx! { ExternalLink {} },
                    t.t("gameDetail.playMenu.openStorePage"),
                    move || {
                        let url = url.clone();
                        run(
                            async move { api().open_external(&url).await },
                            "openExternal",
                            failed.clone(),
                            |()| {},
                        );
                        on_close.call(());
                    },
                ));
            }

            if remote.is_none() {
                let id = game.id.clone();
                let failed = t.t("gameDetail.playMenu.toasts.refreshFailed");
                let refreshing = t.tv(
                    "gameDetail.playMenu.toasts.refreshing",
                    translate_vars! { "title" => &title },
                );
                entries.push(Entry::new(
                    "refresh",
                    rsx! { RefreshCw {} },
                    t.t("gameDetail.playMenu.refreshMetadata"),
                    move || {
                        let ids = [id.clone()];
                        let refreshing = refreshing.clone();
                        run(
                            async move {
                                let options = RefreshMetadataOptions { force: Some(true) };
                                api().refresh_metadata(Some(&ids), Some(options)).await
                            },
                            "refreshMetadata",
                            failed.clone(),
                            move |_| {
                                UI_STORE.toast(&refreshing, None, None);
                            },
                        );
                        on_close.call(());
                    },
                ));
                entries.push(Entry::new(
                    "search",
                    rsx! { Search {} },
                    t.t("gameDetail.playMenu.searchMetadataEntry"),
                    enter_search,
                ));

                let id = game.id.clone();
                let hidden = !game.hidden;
                let (icon, label, failed) = if game.hidden {
                    (
                        rsx! { Eye {} },
                        t.t("gameDetail.playMenu.showGame"),
                        t.t("gameDetail.playMenu.toasts.showFailed"),
                    )
                } else {
                    (
                        rsx! { EyeOff {} },
                        t.t("gameDetail.playMenu.hideGame"),
                        t.t("gameDetail.playMenu.toasts.hideFailed"),
                    )
                };
                let close_if_open = close_if_open.clone();
                let t = t.clone();
                entries.push(Entry::new("hide", icon, label, move || {
                    let id = id.clone();
                    let t = t.clone();
                    let close_if_open = close_if_open.clone();
                    let patch = GameUserPatch {
                        hidden: Some(hidden),
                        ..Default::default()
                    };
                    run(
                        async move { api().update_game(&id, patch).await },
                        "updateGame",
                        failed.clone(),
                        move |updated| {
                            let vars = translate_vars! { "title" => display_title(&updated) };
                            LIBRARY_STORE.apply_game(updated);
                            let text = if hidden {
                                t.tv("gameDetail.playMenu.toasts.hidden", vars)
                            } else {
                                t.tv("gameDetail.playMenu.toasts.shown", vars)
                            };
                            UI_STORE.toast(&text, None, None);
                            close_if_open();
                            close_detail();
                        },
                    );
                }));
            }

            // A game added by its .exe, or a recompilation added from the browser and not installed (an installed one
            // has Delete recompilation).
            let added_recomp = filled(recomp_added_id(&game)).is_some();
            if remote.is_none()
                && (game.source == SourceId::Manual || (added_recomp && recomp_id.is_none()))
            {
                let id = game.id.clone();
                let title = title.clone();
                let t = t.clone();
                entries.push(
                    Entry::new(
                        "remove",
                        rsx! { Trash2 {} },
                        t.t("gameDetail.playMenu.removeFromLibrary"),
                        move || {
                            on_close.call(());
                            let vars = translate_vars! { "title" => &title };
                            let id = id.clone();
                            let failed = t.t("gameDetail.playMenu.toasts.removeFailed");
                            let removed = t.tv(
                                "gameDetail.playMenu.toasts.removed",
                                translate_vars! { "title" => &title },
                            );
                            UI_STORE.open_modal(Modal::Confirm {
                                title: t.t("gameDetail.playMenu.remove.title"),
                                message: if added_recomp {
                                    t.tv("gameDetail.playMenu.remove.messageRecomp", vars)
                                } else {
                                    t.tv("gameDetail.playMenu.remove.message", vars)
                                },
                                confirm_label: Some(t.t("gameDetail.playMenu.remove.confirm")),
                                cancel_label: None,
                                danger: Some(true),
                                option: None,
                                on_confirm: Rc::new(move |_checked| {
                                    let work = {
                                        let id = id.clone();
                                        async move { api().remove_game(&id).await }
                                    };
                                    let id = id.clone();
                                    let removed = removed.clone();
                                    run(work, "removeGame", failed.clone(), move |()| {
                                        LIBRARY_STORE.remove_game(&id);
                                        UI_STORE.toast(&removed, None, None);
                                        close_detail();
                                    });
                                }),
                            });
                        },
                    )
                    .danger(),
                );
            }
            if can_delete_locally(
                Some(&game),
                LocalDeleteState {
                    running_id: running_id.clone(),
                    queued: queued || tracking,
                },
            ) {
                // Delete from this PC: the files (ROM, manual game's folder) or the store's own uninstall; the core
                // decides which.
                let game = game.clone();
                entries.push(
                    Entry::new(
                        "delete-local",
                        rsx! { Trash2 {} },
                        t.t("gameDetail.playMenu.deleteFromPc"),
                        move || {
                            on_close.call(());
                            let game = game.clone();
                            rt::spawn_detached(async move {
                                start_local_delete(&game, Some(Rc::new(close_detail))).await;
                            });
                        },
                    )
                    .danger(),
                );
            }

            rsx! {
                Menu {
                    for entry in entries {
                        MenuItem {
                            key: "{entry.key}",
                            focus_key: format!("{MENU_FOCUS_KEY}:{}", entry.key),
                            icon: entry.icon,
                            label: entry.label,
                            trailing: entry.trailing,
                            danger: entry.danger,
                            disabled: entry.disabled,
                            on_press: move |_: ()| (entry.on_press)(),
                        }
                    }
                }
            }
        }
        Mode::Convert => {
            let note = if game_running {
                t.t("gameDetail.playMenu.convert.closeGameFirst")
            } else if convert_running {
                t.t("gameDetail.playMenu.convert.conversionRunning")
            } else if mixed_from {
                String::new()
            } else {
                conversions
                    .first()
                    .map(|conversion| conversion.from.label.clone())
                    .unwrap_or_default()
            };
            let rows = conversions
                .into_iter()
                .enumerate()
                .map(|(index, conversion)| {
                    let label = if mixed_from {
                        t.tv(
                            "gameDetail.playMenu.convert.fromTo",
                            translate_vars! {
                                "from" => &conversion.from.label,
                                "to" => &conversion.to.label
                            },
                        )
                    } else {
                        t.tv(
                            "gameDetail.playMenu.convert.to",
                            translate_vars! { "to" => &conversion.to.label },
                        )
                    };
                    let trailing = (!conversion.playable)
                        .then(|| hint(t.t("gameDetail.playMenu.convert.notPlayableHere")));
                    let start_conversion = start_conversion.clone();
                    rsx! {
                        MenuItem {
                            key: "{conversion.pair_id}:{conversion.reversed}",
                            focus_key: format!("{MENU_FOCUS_KEY}:conv:{index}"),
                            icon: rsx! { ArrowLeftRight {} },
                            label,
                            trailing,
                            disabled: convert_blocked,
                            on_press: move |_: ()| start_conversion(&conversion),
                        }
                    }
                });
            let on_convert_back = move |_: ()| {
                let mut leave_convert = leave_convert;
                leave_convert();
            };
            rsx! {
                Menu {
                    aria_label: t.tv(
                        "gameDetail.playMenu.convert.label",
                        translate_vars! { "title" => &title },
                    ),
                    MenuItem {
                        focus_key: format!("{MENU_FOCUS_KEY}:conv-back"),
                        icon: rsx! { ChevronLeft {} },
                        label: t.t("gameDetail.playMenu.convert.back"),
                        trailing: hint(note),
                        on_press: on_convert_back,
                    }
                    {rows}
                }
            }
        }
        Mode::Search => {
            let results = match search() {
                SearchState::Searching => rsx! {
                    Spinner {
                        label: t.t("gameDetail.playMenu.search.searching"),
                        class: "playmenu__status",
                    }
                },
                SearchState::Error(message) => {
                    let text = t.tv(
                        "gameDetail.playMenu.search.failed",
                        translate_vars! { "message" => message },
                    );
                    rsx! {
                        p { class: "playmenu__status playmenu__status--error", "{text}" }
                    }
                }
                SearchState::Done(candidates) if candidates.is_empty() => rsx! {
                    p { class: "playmenu__status", {t.t("gameDetail.playMenu.search.noMatches")} }
                },
                SearchState::Done(candidates) => {
                    let rows = candidates.into_iter().enumerate().map(|(index, candidate)| {
                        let source = scraper_name(candidate.scraper);
                        let meta = [
                            filled(candidate.release_date.clone()).map(|date| {
                                format_date(Some(&date), Some(DateStyle::Year), None)
                            }),
                            candidate.platform.clone(),
                            Some(source.to_string()),
                        ]
                        .into_iter()
                        .filter_map(filled)
                        .collect::<Vec<_>>()
                        .join(" · ");
                        let id = game.id.clone();
                        let applied = t.tv(
                            "gameDetail.playMenu.toasts.applied",
                            translate_vars! { "source" => source },
                        );
                        let failed = t.t("gameDetail.playMenu.toasts.applyFailed");
                        let close_if_open = close_if_open.clone();
                        // PORT-NOTE: the index is part of the key: a source that lists a match twice made React warn,
                        // and Dioxus needs different keys.
                        rsx! {
                            MenuItem {
                                key: "{candidate.scraper}:{candidate.external_id}:{index}",
                                focus_key: format!("{MENU_FOCUS_KEY}:cand:{index}"),
                                label: candidate.title.clone(),
                                trailing: rsx! {
                                    span { class: "playmenu__cand-meta", "{meta}" }
                                },
                                on_press: move |_: ()| {
                                    let id = id.clone();
                                    let candidate = candidate.clone();
                                    let applied = applied.clone();
                                    let close_if_open = close_if_open.clone();
                                    run(
                                        async move { api().apply_metadata(&id, candidate).await },
                                        "applyMetadata",
                                        failed.clone(),
                                        move |updated| {
                                            LIBRARY_STORE.apply_game(updated);
                                            UI_STORE.toast(&applied, Some(ToastKind::Success), None);
                                            close_if_open();
                                        },
                                    );
                                },
                            }
                        }
                    });
                    rsx! {
                        Menu { aria_label: t.t("gameDetail.playMenu.search.matches"), {rows} }
                    }
                }
                SearchState::Idle => rsx! {
                    p { class: "playmenu__status", {t.t("gameDetail.playMenu.search.prompt")} }
                },
            };
            let search_title = t.t("gameDetail.playMenu.search.title");
            rsx! {
                div { class: "playmenu__search",
                    div { class: "playmenu__search-title", "{search_title}" }
                    TextField {
                        focus_key: format!("{MENU_FOCUS_KEY}:query"),
                        value: query(),
                        on_change: move |text: String| query.set(text),
                        on_submit: run_search,
                        placeholder: t.t("gameDetail.playMenu.search.placeholder"),
                        icon: rsx! { Search {} },
                        osk_title: search_title.clone(),
                        clearable: true,
                        auto_focus: true,
                        aria_label: search_title.clone(),
                    }
                    div { class: "playmenu__results", {results} }
                }
            }
        }
    };

    rsx! {
        Portal {
            div { "data-ref": "{backdrop}", class: "playmenu-backdrop",
                FocusContext { value: MENU_FOCUS_KEY,
                    div {
                        "data-ref": "{layer.node}",
                        class: cx!("playmenu", (mode() == Mode::Search).then_some("playmenu--search")),
                        style: "{style}",
                        role: "menu",
                        aria_label: t.t("gameDetail.playMenu.label"),
                        "data-focus-key": MENU_FOCUS_KEY,
                        {content}
                    }
                }
            }
        }
    }
}

/// Menu position: left-aligned with the anchor, bottom edge MENU_GAP_U above it.
fn place(rect: DomRect, window: &WindowInfo) -> String {
    let unit = window.inner_height / 1080.0;
    format!(
        "left: {}px; bottom: {}px;",
        js_round(rect.left),
        js_round(window.inner_height - rect.top + MENU_GAP_U * unit)
    )
}

/// True when the command's emulator was resolved. `available_emulators` may hold command ids or the %EMULATOR_X% names
/// the commands reference (both shapes are accepted).
fn is_available(command: &EmulatorCommand, system: &SystemInfo) -> bool {
    static EMULATOR_PLACEHOLDER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i-u)%EMULATOR_([A-Z0-9_-]+)%").expect("static regex"));
    let available: HashSet<String> = system
        .available_emulators
        .iter()
        .map(|id| id.to_lowercase())
        .collect();
    if available.contains(&command.id.to_lowercase()) {
        return true;
    }
    let mut referenced = EMULATOR_PLACEHOLDER
        .captures_iter(&command.command)
        .map(|found| found[1].to_lowercase())
        .peekable();
    referenced.peek().is_some() && referenced.all(|id| available.contains(&id))
}

// PORT-NOTE: PlayMenu.tsx has no test file; these check its two pure steps.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sits_left_aligned_above_its_button() {
        let rect = DomRect {
            left: 96.4,
            top: 900.0,
            ..Default::default()
        };
        let window = WindowInfo {
            inner_width: 1920.0,
            inner_height: 1080.0,
            ..Default::default()
        };
        assert_eq!(place(rect, &window), "left: 96px; bottom: 192px;");
    }

    #[test]
    fn an_emulator_is_available_by_its_id_or_by_every_name_its_command_uses() {
        let command = |id: &str, command: &str| EmulatorCommand {
            id: id.to_string(),
            command: command.to_string(),
            ..Default::default()
        };
        let system = SystemInfo {
            available_emulators: vec!["Dolphin".to_string(), "RETROARCH".to_string()],
            ..Default::default()
        };
        assert!(is_available(&command("dolphin", "x"), &system));
        assert!(is_available(
            &command("retroarch-snes9x", "%EMULATOR_RetroArch% -L core %ROM%"),
            &system
        ));
        assert!(!is_available(
            &command("wrapped", "%EMULATOR_WRAPPER% %EMULATOR_RETROARCH%"),
            &system
        ));
        assert!(!is_available(&command("plain", "%ROM%"), &system));
    }
}
