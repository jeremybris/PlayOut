//! The game page: the port of GameDetail.tsx.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;

use dioxus::prelude::*;
use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_locale_core::Locale;
use playout_shared::api::ApiResult;
use playout_shared::peerparty::{
    offline_play_state, split_screen_max_players, PeerPartyMode, PeerPartySessionMode,
};
use playout_shared::recomp::{
    RecompExecutables, RecompLaunchFailure, RecompLaunchResult, RecompProgressPhase,
};
use playout_shared::recomp_play::{
    playable_here, recomp_achievements_for, recomp_added_id, recomp_only_key, recomp_to_play,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, GameDetails, GameMetadataStatus, InstallProgress, InstallState, LaunchSpec,
    LibraryTabFilters, Ps3UpdateResultOutcome, RemoteGameInfo, RomDownloadProgressState, SourceId,
    StoreSourceId,
};
use playout_shared::upgrades::{upgrade_running_message, UpgradeProgressState};

use super::achievements_list::AchievementsList;
use super::action_bar::{
    ActionBar, ActionBarOfflineMode, ActionBarQueued, ActionBarStreaming, ACHIEVEMENTS_FOCUS_KEY,
    PLAY_FOCUS_KEY,
};
use super::creator_button::{CreatorButton, CreatorKind};
use super::features::{
    play_menu_split_screen, PeerPartyFeature, PlayMenuSplitScreenOptions, RecompFeature,
    RecompFeatureState, SplitScreenFeature, UpgradeFeature,
};
use super::game_edit_sheet::{use_alive, GameEditSheet};
use super::play_menu::{PlayMenu, PlayMenuQueue, PlayMenuStreaming};
use super::similar_menu::SimilarMenu;
use super::steam_screenshots::SteamScreenshots;
use super::upgrade_menu::UpgradeMenu;
use super::use_tab_choice_active::use_tab_choice_active;
use crate::api::client::api;
use crate::assets::media_url;
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::components::chip::Chip;
use crate::components::controls_icon::LightgunIcon;
use crate::components::icon_button::{IconButton, IconButtonVariant};
use crate::components::modal::{Modal as ModalPanel, ModalSize};
use crate::components::pill::{Pill, PillSize, PillVariant};
use crate::components::platform_badge::{PlatformBadge, RecompBadge};
use crate::components::similar_icon::SimilarIcon;
use crate::cx;
use crate::dom::{use_node_ref, NodeRef};
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::hooks::use_game_details::use_game_details;
use crate::hooks::use_media_query::use_media_query;
use crate::i18n::use_t;
use crate::icons::{Gamepad, Gamepad2, Glasses, Keyboard, Layers, Pointer, X};
use crate::input::actions::{ActionHandler, ButtonAction};
use crate::input::focus::{is_focus_within, set_focus};
use crate::lib::controls::{game_controls, ControlsKind};
use crate::lib::format::intl::{js_trim, system_locale};
use crate::lib::format::{format_date, DateStyle};
use crate::lib::host::host;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::library::display_title;
use crate::lib::library_tabs::TabChoice;
use crate::lib::local_players::local_players_shown;
use crate::lib::log::{create_log, Log};
use crate::lib::media::{hero_url, logo_url};
use crate::lib::platforms::store_name_of;
use crate::lib::steam_tags::{
    detail_chips, genre_filter_for, tag_filter_for, DetailChip, DetailChipKind, DETAIL_TAG_COUNT,
};
use crate::lib::store_filters::is_store_filter;
use crate::lib::streaming::{
    busy_recomp_source, host_chip_label, local_copy_of_host_game, stream_active, stream_busy,
};
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::screens::recomp::recomp_exe_chooser::RecompExeChooser;
use crate::screens::recomp::recomp_view::{
    progress_text, recomp_button, recomp_progress_id, recomp_to_launch,
};
use crate::state::favorite::{can_favorite, toggle_favorite, use_is_favorite};
use crate::state::install_queue::{
    active_queue_entry, is_installed_here, use_install_queue_store, use_queue_entry,
    use_queue_position, use_queue_waiting_for, INSTALL_QUEUE_STORE,
};
use crate::state::installs::use_install_progress;
use crate::state::launch::{press_play, start_launch, LaunchChoice};
use crate::state::library::{
    use_current_game_id, use_game, use_library_store, use_platform, LIBRARY_STORE,
};
use crate::state::library_shown::library_shows_game;
use crate::state::library_tabs::{show_choice_in_library, toggle_tab_choice};
use crate::state::peerparty::{
    peer_party_progress_text, peer_party_title, session_mode, start_peer_party,
    use_peer_party_progress, use_peer_party_session, use_peer_party_status,
};
use crate::state::ps3_updates::use_ps3_update_store;
use crate::state::recomp::{clear_recomp_progress, recomp_busy, use_recomp_store};
use crate::state::settings::use_settings_store;
use crate::state::steam_dlc::{can_manage_steam_dlc, picks_steam_dlc, start_store_install};
use crate::state::streaming::{
    use_recomp_sources, use_remote_for, use_rom_download, use_stream_session, use_streaming_store,
    STREAMING_STORE,
};
use crate::state::system::use_system_store;
use crate::state::ui::{Modal, RecompFocus, SteamDlcMode, ToastKind, UI_STORE};
use crate::state::upgrades::use_upgrade_progress;

const LOG: Log = create_log("detail");

/// How often an open Steam game's panel asks for its player numbers again (the core's own limit is the same).
const LIVE_PLAYERS_INTERVAL_MS: u64 = 10 * 60 * 1000 + 5_000;

/// Focus keys of the panel's own controls (children of the 'detail' boundary); the bar's live in action_bar.rs.
struct DetailFocus {
    root: &'static str,
    close: &'static str,
    /// The Similar button, left of the platform pill.
    similar: &'static str,
    more: &'static str,
    /// The pressable chips (genre, a Steam tag, the store) that open the Library filtered by them.
    genre_chip: &'static str,
    store_chip: &'static str,
    developer: &'static str,
    publisher: &'static str,
    play: &'static str,
    achievements: &'static str,
}

impl DetailFocus {
    /// A further genre of the game (the first keeps `genre_chip`).
    fn other_genre_chip(&self, genre: &str) -> String {
        format!("detail:chip:genre:{}", genre.to_lowercase())
    }

    fn tag_chip(&self, tag: &str) -> String {
        format!("detail:chip:tag:{}", tag.to_lowercase())
    }
}

const DETAIL_FOCUS: DetailFocus = DetailFocus {
    root: "detail",
    close: "detail:close",
    similar: "detail:similar",
    more: "detail:more",
    genre_chip: "detail:chip:genre",
    store_chip: "detail:chip:store",
    developer: "detail:developer",
    publisher: "detail:publisher",
    play: PLAY_FOCUS_KEY,
    achievements: ACHIEVEMENTS_FOCUS_KEY,
};

/// Asks for a fresh copy of the game and puts it in the library, unless `live` went off meanwhile (the effect that
/// asked is over). The request itself always runs to its end, as a promise did.
fn apply_fresh(
    what: &'static str,
    live: &Rc<Cell<bool>>,
    request: impl Future<Output = ApiResult<Option<Game>>> + 'static,
) {
    let live = live.clone();
    rt::spawn_detached(async move {
        match request.await {
            Ok(Some(fresh)) if live.get() => LIBRARY_STORE.apply_game(fresh),
            Ok(_) => {}
            Err(err) => LOG.warn(format_args!("{what} failed: {err}")),
        }
    });
}

/// Opens the game's Recompilation page. `focus`: on its game files.
fn open_recomp_page(game_id: &str, focus: Option<RecompFocus>, recomp_id: Option<String>) {
    UI_STORE.open_modal(Modal::Recomp {
        game_id: game_id.to_string(),
        focus,
        recomp_id: recomp_id.filter(|id| !id.is_empty()),
    });
}

/// `count.toLocaleString()`: the number grouped as the system's language writes it.
fn to_locale_string(count: i64) -> String {
    system_locale()
        .parse::<Locale>()
        .ok()
        .and_then(|locale| DecimalFormatter::try_new(locale.into(), Default::default()).ok())
        .map_or_else(
            || count.to_string(),
            |formatter| formatter.format(&Decimal::from(count)).to_string(),
        )
}

#[derive(Props, Clone, PartialEq)]
pub struct GameDetailModalProps {
    #[props(into)]
    pub game_id: String,
    pub on_close: EventHandler<()>,
}

/// The game detail panel (design 3.x): hero art under left/bottom gradients, logo top-left, store pill and
/// close button top-right, chips + description + meta line bottom-left, and the action bar along the bottom.
/// Opens with fresh data from api.get_game; achievements load only when their list is expanded. An uninstalled
/// game opens the same panel with Install in Play's place (ARCHITECTURE.md §6.1): Install hands the game to
/// the store client, the tracked progress shows in the bar, and the confirming scan's `library:changed`
/// re-renders the panel with Play without closing it. A paired host's game (Streaming) opens the same panel from the
/// remote library: Stream or Download in Play's place, "On <host>" among the chips, and nothing that would ask this
/// PC's services about a game they have no record of (game settings). Its achievements are its host's: the counts come
/// with the host's offer and the list from the host (api.get_achievements with the `remote:` id). Its favourite is its
/// host's too: with
/// the favourites sync on (Settings › Streaming) the star and X set it there (api.set_remote_favorite). Metadata edits
/// of a host game do go through: the pen opens the Edit sheet with the `remote:` id, and the core keeps the edit in its
/// remote edits store (metadata_edits::remote_edits). The sheet is keyed by the game's id, so a host ROM download
/// that finishes while it is open (the panel switches to the local game) reopens it with the local record's layers.
#[component]
pub fn GameDetailModal(props: GameDetailModalProps) -> Element {
    let GameDetailModalProps { game_id, on_close } = props;
    let t = use_t();
    let alive = use_alive();
    // A converted ROM's record moves to its new file's id: the open page follows it (no "Game not found").
    let current_id = use_current_game_id(Some(&game_id));
    let local_game = use_game(current_id.as_deref());
    // A paired host's game (Streaming) is not in the library store: it comes from the remote library. A host ROM that
    // finished downloading is this PC's game from then on, under its own `rom:` id: the panel turns into that game.
    let remote_game = use_streaming_store({
        let game_id = game_id.clone();
        move |s| {
            s.remote
                .as_ref()
                .and_then(|remote| remote.games.iter().find(|g| g.id == game_id).cloned())
        }
    });
    let download = use_rom_download(Some(&game_id));
    // The downloaded game follows its record when that moves on at once (Trim Games converting the new ROM, a
    // recompilation's card merging into it), as a converted ROM's page does.
    let downloaded_id = use_current_game_id(
        download
            .as_ref()
            .and_then(|download| download.installed_game_id.as_deref()),
    );
    let downloaded_game = use_game(downloaded_id.as_deref());
    // And when the download's own progress is gone: this PC's game the host also has this very game for (use_game
    // below finds nothing until it is in the library).
    let host_copy_local_id = use_streaming_store({
        let game_id = game_id.clone();
        move |s| {
            local_copy_of_host_game(
                &game_id,
                s.remote.as_ref().map(|remote| &remote.also_on_host),
                None,
            )
        }
    });
    let now_local_id = use_current_game_id(host_copy_local_id.as_deref());
    let now_local_game = use_game(now_local_id.as_deref());
    let resolved = local_game
        .or(downloaded_game)
        .or(remote_game)
        .or(now_local_game);
    // While a download from the host runs or has just finished, 'streaming:library' can drop the host's copy before the
    // download says which game it became, or before 'library:changed' brings this PC's: the panel keeps the game it
    // last showed rather than show "Game not found" (the game only moved from the host to this PC).
    // PORT-NOTE: a value without subscribers, written while rendering. The original kept it in state for React's sake;
    // every render that changes it has the new value already.
    let mut last_shown = use_ref(|| None::<Game>);
    if resolved.is_some() && *last_shown.peek() != resolved {
        last_shown.set(resolved.clone());
    }
    let last_game = last_shown.cloned();
    let moving = download.as_ref().is_some_and(|download| {
        !matches!(
            download.state,
            RomDownloadProgressState::Failed | RomDownloadProgressState::Cancelled
        )
    });
    let game = resolved.or_else(|| last_game.clone().filter(|_| moving));
    // A recompilation's own card left the library (its last recompilation was deleted): the page closes.
    let own_card_gone = game.is_none()
        && last_game
            .as_ref()
            .is_some_and(|last| recomp_only_key(last).is_some());
    let mut closed_for_own_card = use_ref(|| false);
    use_effect_with(
        (own_card_gone, on_close),
        move |(own_card_gone, on_close)| {
            if !own_card_gone || closed_for_own_card.cloned() {
                return;
            }
            closed_for_own_card.set(true);
            on_close.call(());
        },
    );
    // A recompilation-only game (its recompilation installed, the game not on this PC) whose original a paired PC has:
    // Download gives the recompilation the original's files (UP still starts it). Its download and queue place go by the
    // host's copy. Once the downloaded game is in the library (the card then merges into it), Play as before; a host
    // that cannot be reached offers nothing new (Play), but a download already under way keeps showing.
    let recomp_sources = use_recomp_sources(
        game.as_ref()
            .filter(|game| game.remote.is_none() && recomp_only_key(game).is_some())
            .map(|game| game.id.as_str()),
    );
    let source_downloads = use_streaming_store(|s| s.downloads.clone());
    let queue_entries = use_install_queue_store(|s| s.entries.clone());
    // The copy with a download or queue place already (it stays the one shown when its host goes offline), else a
    // reachable host's.
    let recomp_source = busy_recomp_source(&recomp_sources, &source_downloads, &queue_entries)
        .or_else(|| {
            recomp_sources
                .iter()
                .find(|src| src.info.downloadable && !src.info.offline.unwrap_or(false))
        })
        .cloned();
    let source_id = recomp_source.as_ref().map(|src| src.remote_id.clone());
    let source_busy = source_id
        .as_ref()
        .is_some_and(|id| queue_entries.iter().any(|e| e.game_id == *id));
    let source_download = use_rom_download(source_id.as_deref());
    let source_landed = use_library_store({
        let installed_id = source_download
            .as_ref()
            .and_then(|download| download.installed_game_id.clone())
            .filter(|id| !id.is_empty());
        move |s| {
            installed_id
                .as_ref()
                .is_some_and(|id| s.by_id.contains_key(id))
        }
    });
    let host_copy: Option<RemoteGameInfo> = recomp_source
        .as_ref()
        .filter(|src| {
            !source_landed
                && (!src.info.offline.unwrap_or(false)
                    || source_busy
                    || source_download
                        .as_ref()
                        .is_some_and(|download| download.state != RomDownloadProgressState::Done))
        })
        .map(|src| src.info.clone());
    let shown_id = game
        .as_ref()
        .map_or_else(|| game_id.clone(), |game| game.id.clone());
    // What the install queue knows this game by: the host's copy while it downloads for the recompilation.
    let queue_id = match (&host_copy, &source_id) {
        (Some(_), Some(id)) => id.clone(),
        _ => shown_id.clone(),
    };
    let is_remote = game.as_ref().is_some_and(|game| game.remote.is_some());
    // The id this PC's services know the game by; None for a host-only game, which they have no record of.
    let local_id = game
        .as_ref()
        .filter(|game| game.remote.is_none())
        .map(|game| game.id.clone());
    let favorite = use_is_favorite(game.as_ref().map(|game| game.id.as_str()));
    let remote_favorites = use_settings_store(|s| {
        s.settings
            .as_ref()
            .is_none_or(|settings| settings.streaming.sync_favorites)
    });
    let platform = use_platform(game.as_ref().map(|game| game.platform_id.as_str()));
    let running_id =
        use_system_store(|s| s.running.as_ref().map(|running| running.game_id.clone()));
    let install = use_install_progress(
        game.as_ref()
            .filter(|game| !game.installed)
            .map(|game| game.id.as_str()),
    );
    // Waiting in the install queue (one game downloads at a time): its place, and the game it waits for.
    // An installed game of this PC is never treated as queued: it keeps Play.
    let queue_position =
        use_queue_position(Some(&queue_id), Some(is_installed_here(game.as_ref())));
    let queue_waiting_for = use_queue_waiting_for(Some(&queue_id));
    let queue_after =
        use_install_queue_store(|s| active_queue_entry(&s.entries).map(|e| e.title.clone()));
    let queue_entry = use_queue_entry(queue_position.is_some().then_some(queue_id.as_str()));
    // A host's game installs nowhere through a store client here: Stream / Download take Install's place.
    let store_name = game
        .as_ref()
        .filter(|game| game.remote.is_none())
        .and_then(|game| store_name_of(game.source));
    let show_hidden = use_settings_store(|s| {
        s.settings
            .as_ref()
            .is_some_and(|settings| settings.library.show_hidden)
    });
    // Narrow canvases show fewer genre and tag chips so the chip row stays one line (fewer, not hidden: a chip hidden
    // with CSS would still take gamepad focus).
    let narrow = use_media_query("(max-aspect-ratio: 1656 / 1080)");
    let narrower = use_media_query("(max-aspect-ratio: 1416 / 1080)");
    let tag_count = if narrower {
        DETAIL_TAG_COUNT - 2
    } else if narrow {
        DETAIL_TAG_COUNT - 1
    } else {
        DETAIL_TAG_COUNT
    };

    let mut description_open = use_signal(|| false);
    let mut achievements_open = use_signal(|| false);
    // A recompilation whose achievements PlayOut reads: read when the page opens (the core keeps the answer a few
    // minutes), so the stat's counts are current; nothing reads them in the background.
    let achievements_recomp = game.as_ref().and_then(recomp_achievements_for);
    use_effect_with(
        (
            achievements_recomp,
            game.as_ref().map(|game| game.id.clone()),
        ),
        |(recomp, game_id)| {
            let (Some(recomp), Some(game_id)) = (recomp, game_id.clone()) else {
                return;
            };
            if recomp.is_empty() || game_id.is_empty() {
                return;
            }
            rt::spawn_detached(async move {
                if let Err(err) = api().get_achievements(&game_id).await {
                    LOG.warn(format_args!("recompilation achievements failed: {err}"));
                }
            });
        },
    );
    // The description and the Steam store screenshots are not in the library the screens keep: asked for here, for the
    // game shown (a converted ROM's or a downloaded host game's new id included), and again when it changes.
    let details_state = use_game_details(game.as_ref().map(|game| game.id.as_str()));
    let details = details_state.details;
    let details_loaded = details_state.loaded;
    // The collapsed description is clamped by CSS; "More" appears only while that clamp hides text.
    let description = details.as_ref().and_then(describe);
    let description_ref = use_node_ref();
    let mut description_clamped = use_signal(|| false);
    use_layout_effect_with(
        (description.clone(), description_open(), achievements_open()),
        move |(description, open, achievements)| {
            // The original looked at the element: it is there only with a description and without the achievements.
            if description.is_none() || *open || *achievements {
                return no_cleanup();
            }
            let task = spawn(async move {
                if let Some(el) = description_ref.metrics().await {
                    set_if_changed(
                        &mut description_clamped,
                        el.scroll_height > el.client_height + 1.0,
                    );
                }
            });
            cleanup(move || task.cancel())
        },
    );
    let mut menu_anchor = use_signal(|| None::<NodeRef>);
    // The Upgrade menu (PC games): anchored to the four-square grid right of Play (its sparkles square) while open.
    let mut upgrade_anchor = use_signal(|| None::<NodeRef>);
    // The Similar menu's button while it is open (the list is worked out when it opens).
    let similar_ref = use_node_ref();
    let mut similar_anchor = use_signal(|| None::<NodeRef>);
    // An upgrade of this game running now (it may be rewriting its files): Play waits (the core refuses it too).
    let upgrade_running = use_upgrade_progress(&shown_id)
        .is_some_and(|progress| progress.state == UpgradeProgressState::Running);
    let mut edit_open = use_signal(|| false);
    let play_anchor = use_node_ref();

    // Fresh copy of the game (play time, metadata) the moment the panel opens.
    use_effect_with(local_id.clone(), |local_id| {
        let id = local_id.clone().filter(|id| !id.is_empty())?;
        let live = Rc::new(Cell::new(true));
        apply_fresh("getGame", &live, async move { api().get_game(&id).await });
        Some(move || live.set(false))
    });

    let installed = game.as_ref().map(|game| game.installed);
    // The install size beside Play / Install: measured for an installed game that has none yet, the store's storage
    // requirement for one that is not installed. The answer arrives as the game itself.
    // Again when the game finishes installing (or is uninstalled) while the panel is open.
    use_effect_with((local_id.clone(), installed), |(local_id, _)| {
        let id = local_id.clone().filter(|id| !id.is_empty())?;
        let live = Rc::new(Cell::new(true));
        apply_fresh("refreshInstallSize", &live, async move {
            api().refresh_install_size(&id).await
        });
        Some(move || live.set(false))
    });

    // Steam games: the players online now and the all-time peak (the Players stat), read when the panel opens and
    // every ten minutes while it stays open (the core reads Steam again after ten minutes, SteamCharts after a day).
    let is_steam = game
        .as_ref()
        .is_some_and(|game| game.source == SourceId::Steam);
    use_effect_with((local_id.clone(), is_steam), |(local_id, is_steam)| {
        let id = local_id.clone().filter(|id| *is_steam && !id.is_empty())?;
        let live = Rc::new(Cell::new(true));
        let refresh = {
            let live = live.clone();
            move || {
                let id = id.clone();
                apply_fresh("refreshLivePlayers", &live, async move {
                    api().refresh_live_players(&id).await
                });
            }
        };
        refresh();
        let timer = rt::set_interval(LIVE_PLAYERS_INTERVAL_MS, refresh);
        Some(move || {
            live.set(false);
            rt::clear_interval(timer);
        })
    });

    // A game that was never scraped gets one metadata request; results arrive through 'library:changed'. A host's
    // game comes with the host's metadata (this PC cannot scrape a game it has no record of).
    let mut metadata_requested = use_ref(|| false);
    use_effect_with((game.clone(), t.clone()), move |(game, t)| {
        let Some(game) = game else { return };
        if game.remote.is_some()
            || metadata_requested.cloned()
            || game.metadata_status != GameMetadataStatus::None
        {
            return;
        }
        metadata_requested.set(true);
        let ids = [game.id.clone()];
        let t = t.clone();
        rt::spawn_detached(async move {
            if let Err(err) = api().refresh_metadata(Some(&ids), None).await {
                LOG.warn(format_args!("refreshMetadata failed: {err}"));
                UI_STORE.toast(
                    &t.t("gameDetail.toasts.metadataFailed"),
                    Some(ToastKind::Error),
                    None,
                );
            }
        });
    });

    let is_running = game
        .as_ref()
        .is_some_and(|game| running_id.as_ref() == Some(&game.id));
    // PeerParty (LAN play): offered when the core found the game eligible (installed, multiplayer, no anti-cheat, a
    // multiplayer service PeerParty covers). The square says how far a download or start got.
    let peer_party_status = use_peer_party_status(game.as_ref());
    let progress_id = game
        .as_ref()
        .map(|game| game.id.clone())
        .unwrap_or_default();
    let peer_party_progress =
        use_peer_party_progress(&progress_id, Some(PeerPartySessionMode::Lan));
    // Split-screen (PeerParty with several copies on this PC): offered for the same games, one player per controller.
    let split_progress = use_peer_party_progress(&progress_id, Some(PeerPartySessionMode::Split));
    // Offline Mode (Settings › Library): Play's second line says whether it starts the game through PeerParty.
    let offline_progress =
        use_peer_party_progress(&progress_id, Some(PeerPartySessionMode::Offline));
    let peer_party_session = use_peer_party_session();
    // Another game's PeerParty session running: Play starts this one normally (the core's status may predate the
    // session).
    let offline_state = if host().offline_mode {
        offline_play_state(
            peer_party_status
                .as_ref()
                .and_then(|status| status.offline.as_ref()),
            peer_party_session.as_ref(),
            &progress_id,
            |title| {
                t.tv(
                    "gameDetail.offlineMode.otherRunning",
                    translate_vars! { "title" => title },
                )
            },
        )
    } else {
        None
    };
    let offline_mode = offline_state.map(|state| {
        let starting = offline_progress
            .as_ref()
            .filter(|progress| progress.mode == Some(PeerPartySessionMode::Offline));
        if let Some(progress) = starting {
            ActionBarOfflineMode {
                sub_label: peer_party_progress_text(progress),
                hint: t.t("gameDetail.offlineMode.through"),
            }
        } else if state.checking {
            ActionBarOfflineMode {
                sub_label: t.t("gameDetail.offlineMode.checking"),
                hint: t.t("gameDetail.offlineMode.checking"),
            }
        } else if state.through {
            ActionBarOfflineMode {
                sub_label: t.t("gameDetail.offlineMode.badge"),
                hint: t.t("gameDetail.offlineMode.through"),
            }
        } else {
            ActionBarOfflineMode {
                sub_label: t.t("gameDetail.offlineMode.startsNormally"),
                hint: t.tv(
                    "gameDetail.offlineMode.startsNormallyWhy",
                    translate_vars! { "reason" => state.reason.unwrap_or_default() },
                ),
            }
        }
    });
    let peer_party_offered = host().peer_party
        && peer_party_status
            .as_ref()
            .is_some_and(|status| status.supported);

    // Recompilations (the core's recomp): the UP square (top left of the grid right of Play). Any recompilation
    // installed = it starts one (the chosen one when installed, else the first installed: recomp_to_launch, passed to
    // the core by id so it starts the same one); else it opens the Recompilation page, which also opens when the start
    // needs game files or a save choice first.
    let recomp_info = game
        .as_ref()
        .filter(|game| game.remote.is_none())
        .and_then(|game| game.metadata.recomp.clone());
    // Busy follows the recompilation UP would start (an installed fallback updating), else the chosen one installing.
    let recomp_up_id = recomp_progress_id(recomp_info.as_ref());
    let recomp_progress = use_recomp_store(move |s| {
        recomp_up_id
            .as_ref()
            .and_then(|id| s.progress.get(id).cloned())
    });
    // A recompilation added to the library from the browser and not installed: Install installs it (its progress shows
    // as an install's; it then plays like any installed recompilation).
    let added_recomp: Option<String> = game.as_ref().and_then(recomp_added_id);
    let added_not_installed = added_recomp.is_some()
        && game
            .as_ref()
            .is_some_and(|game| recomp_to_play(game).is_none());
    let added_progress = use_recomp_store({
        let added_recomp = added_recomp.clone();
        move |s| {
            added_recomp
                .as_ref()
                .and_then(|id| s.progress.get(id).cloned())
        }
    });
    let added_install = game
        .as_ref()
        .zip(added_progress.as_ref())
        .filter(|_| added_not_installed)
        .and_then(|(game, progress)| {
            let failed = progress.phase == RecompProgressPhase::Failed;
            let done = progress.phase == RecompProgressPhase::Done;
            if !failed && !done && !recomp_busy(Some(progress)) {
                return None;
            }
            let text = progress_text(progress);
            let bytes = progress.bytes.zip(progress.total);
            Some(InstallProgress {
                game_id: game.id.clone(),
                source: StoreSourceId::Steam,
                // Done: Play (disabled) until the card says installed, never a second Install meanwhile.
                state: if failed {
                    InstallState::Failed
                } else if done {
                    InstallState::Done
                } else if progress.phase == RecompProgressPhase::Downloading {
                    InstallState::Downloading
                } else {
                    InstallState::Installing
                },
                percent: text.percent,
                bytes_done: bytes.map(|(done, _)| done as i64),
                bytes_total: bytes.map(|(_, total)| total as i64),
                message: Some(if failed {
                    progress
                        .message
                        .clone()
                        .unwrap_or_else(|| t.t("gameDetail.recomp.installFailed"))
                } else {
                    text.title
                }),
                stalled: None,
                started_at: String::new(),
                updated_at: String::new(),
            })
        });
    let install_added = use_callback({
        let added_recomp = added_recomp.clone();
        let t = t.clone();
        move |_: ()| {
            let Some(id) = added_recomp.clone() else {
                return;
            };
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().install_recomp(&id, None).await {
                    LOG.error(format_args!("installRecomp failed: {err}"));
                    let message = Some(ipc_error_message(&err))
                        .filter(|message| !message.is_empty())
                        .unwrap_or_else(|| t.t("gameDetail.recomp.installRecompFailed"));
                    UI_STORE.toast(&message, Some(ToastKind::Error), None);
                }
            });
        }
    });
    let open_recomp = use_callback({
        let id = game.as_ref().map(|game| game.id.clone());
        move |_: ()| {
            if let Some(id) = &id {
                open_recomp_page(id, None, None);
            }
        }
    });
    // UP asked which program starts the game (the recompilation's folder has several and nobody chose): the chooser
    // saves the pick and UP starts again; later starts use the pick.
    let mut exe_choice = use_signal(|| None::<RecompExecutables>);
    let launch_recomp = use_callback({
        let game = game.clone();
        let t = t.clone();
        let alive = alive.clone();
        move |recomp_id: String| {
            let Some(game) = &game else { return };
            let title = display_title(game);
            let game_id = game.id.clone();
            let t = t.clone();
            let alive = alive.clone();
            // Detached: the start goes on (and says how it went) when the panel closes meanwhile.
            rt::spawn_detached(async move {
                let start_failed = || {
                    t.tv(
                        "gameDetail.recomp.startFailed",
                        translate_vars! { "title" => &title },
                    )
                };
                let result = match api().launch_recomp(&game_id, Some(&recomp_id)).await {
                    Ok(result) => result,
                    Err(err) => {
                        LOG.error(format_args!("launchRecomp failed: {err}"));
                        UI_STORE.toast(&start_failed(), Some(ToastKind::Error), None);
                        return;
                    }
                };
                match result {
                    RecompLaunchResult::Ok { warning } => {
                        let starting = t.tv(
                            "gameDetail.recomp.starting",
                            translate_vars! { "title" => &title },
                        );
                        UI_STORE.toast(&starting, None, None);
                        if let Some(warning) = warning.filter(|warning| !warning.is_empty()) {
                            UI_STORE.toast(&warning, Some(ToastKind::Error), None);
                        }
                    }
                    RecompLaunchResult::NeedsFiles { .. } => {
                        let pick = t.tv(
                            "gameDetail.recomp.pickFiles",
                            translate_vars! { "title" => &title },
                        );
                        UI_STORE.toast(&pick, None, None);
                        open_recomp_page(&game_id, Some(RecompFocus::Files), Some(recomp_id));
                    }
                    RecompLaunchResult::SaveConflict { .. } => {
                        open_recomp_page(&game_id, None, Some(recomp_id));
                    }
                    RecompLaunchResult::ChooseExe { executables, .. } => {
                        if alive.get() {
                            exe_choice.set(Some(executables));
                        }
                    }
                    RecompLaunchResult::Failed { reason, message } => match reason {
                        RecompLaunchFailure::NotInstalled => open_recomp_page(&game_id, None, None),
                        RecompLaunchFailure::Running => {
                            // Installing/updating (the page shows its progress) or already running: say so and open
                            // the page.
                            UI_STORE.toast(&message, None, None);
                            open_recomp_page(&game_id, None, Some(recomp_id));
                        }
                        RecompLaunchFailure::Failed => {
                            let message = if message.is_empty() {
                                start_failed()
                            } else {
                                message
                            };
                            UI_STORE.toast(&message, Some(ToastKind::Error), None);
                        }
                    },
                }
            });
        }
    });

    // The recompilation the UP button starts (the chosen one when installed, else the first installed one): the menu's
    // "Delete recompilation" removes it and everything it built (the core's recomp uninstall: its folder, the files
    // PlayOut copied in, leftover downloads; the player's own files in it are zipped to the backups first).
    let deletable_recomp = recomp_to_launch(recomp_info.as_ref());
    let deletable_progress = use_recomp_store({
        let deletable_recomp = deletable_recomp.clone();
        move |s| {
            deletable_recomp
                .as_ref()
                .and_then(|id| s.progress.get(id).cloned())
        }
    });
    let delete_recomp = use_callback({
        let game = game.clone();
        let deletable_recomp = deletable_recomp.clone();
        let installed_count = recomp_info.as_ref().map_or(0, |info| info.installed.len());
        let t = t.clone();
        move |_: ()| {
            let (Some(game), Some(recomp_id)) = (game.clone(), deletable_recomp.clone()) else {
                return;
            };
            let t = t.clone();
            rt::spawn_detached(async move {
                let title = display_title(&game);
                // The confirm names the version it deletes (a game may have several recompilations installed).
                let name = api()
                    .get_game_recomps(&game.id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|data| data.entries.into_iter().find(|e| e.id == recomp_id))
                    .map(|entry| entry.name)
                    .filter(|name| !name.is_empty());
                let what = match &name {
                    Some(name) => t.tv(
                        "gameDetail.recomp.delete.messageNamed",
                        translate_vars! { "name" => name, "title" => &title },
                    ),
                    None => t.tv(
                        "gameDetail.recomp.delete.message",
                        translate_vars! { "title" => &title },
                    ),
                };
                // The last sentence only for a card that is there just for this recompilation.
                let message = if recomp_only_key(&game).is_some() && installed_count <= 1 {
                    format!("{what} {}", t.t("gameDetail.recomp.delete.leavesLibrary"))
                } else {
                    what
                };
                UI_STORE.open_modal(Modal::Confirm {
                    title: t.t("gameDetail.recomp.delete.title"),
                    message,
                    confirm_label: Some(t.t("gameDetail.recomp.delete.yes")),
                    cancel_label: Some(t.t("gameDetail.recomp.delete.no")),
                    danger: Some(true),
                    option: None,
                    on_confirm: Rc::new(move |_checked| {
                        let recomp_id = recomp_id.clone();
                        let name = name.clone();
                        let title = title.clone();
                        let t = t.clone();
                        rt::spawn_detached(async move {
                            match api().uninstall_recomp(&recomp_id).await {
                                Ok(()) => {
                                    clear_recomp_progress(&recomp_id);
                                    let deleted = match &name {
                                        Some(name) => t.tv(
                                            "gameDetail.recomp.delete.deletedNamed",
                                            translate_vars! { "name" => name },
                                        ),
                                        None => t.tv(
                                            "gameDetail.recomp.delete.deleted",
                                            translate_vars! { "title" => &title },
                                        ),
                                    };
                                    UI_STORE.toast(&deleted, Some(ToastKind::Success), None);
                                }
                                Err(err) => {
                                    LOG.error(format_args!("uninstallRecomp failed: {err}"));
                                    let message = Some(ipc_error_message(&err))
                                        .filter(|message| !message.is_empty())
                                        .unwrap_or_else(|| {
                                            t.tv(
                                                "gameDetail.recomp.delete.failed",
                                                translate_vars! { "title" => &title },
                                            )
                                        });
                                    UI_STORE.toast(&message, Some(ToastKind::Error), None);
                                }
                            }
                        });
                    }),
                });
            });
        }
    });

    // A PS3 game on this PC: the menu's "Update PS3 game" (the core's emulation::ps3_update_service; progress shows as
    // a bar).
    let ps3_busy = use_ps3_update_store({
        let id = game.as_ref().map(|game| game.id.clone());
        move |s| {
            s.current
                .as_ref()
                .is_some_and(|current| id.as_ref() == Some(&current.game_id))
        }
    });
    let is_ps3 = game.as_ref().is_some_and(|game| {
        game.remote.is_none()
            && game.installed
            && matches!(&game.launch, LaunchSpec::Emulator { system_id, .. } if system_id == "ps3")
    });
    let update_ps3 = use_callback({
        let game = game.clone();
        let t = t.clone();
        move |_: ()| {
            let Some(game) = &game else { return };
            let title = display_title(game);
            let checking = t.tv(
                "gameDetail.toasts.checkingUpdates",
                translate_vars! { "title" => &title },
            );
            UI_STORE.toast(&checking, None, None);
            let game_id = game.id.clone();
            let t = t.clone();
            rt::spawn_detached(async move {
                match api().update_ps3_game(&game_id).await {
                    Ok(r) => {
                        let kind = match r.outcome {
                            Ps3UpdateResultOutcome::Failed => ToastKind::Error,
                            Ps3UpdateResultOutcome::Installed => ToastKind::Success,
                            _ => ToastKind::Info,
                        };
                        UI_STORE.toast(&r.message, Some(kind), None);
                    }
                    Err(err) => {
                        LOG.error(format_args!("updatePs3Game failed: {err}"));
                        let message = Some(ipc_error_message(&err))
                            .filter(|message| !message.is_empty())
                            .unwrap_or_else(|| {
                                t.tv(
                                    "gameDetail.toasts.updateFailed",
                                    translate_vars! { "title" => &title },
                                )
                            });
                        UI_STORE.toast(&message, Some(ToastKind::Error), None);
                    }
                }
            });
        }
    });

    let play = use_callback({
        let game = game.clone();
        let t = t.clone();
        move |choice: LaunchChoice| {
            let Some(game) = game.as_ref().filter(|_| !is_running) else {
                return;
            };
            if upgrade_running {
                UI_STORE.toast(&upgrade_running_message(&t), Some(ToastKind::Error), None);
                return;
            }
            // A recompilation of it is installed (its disc image may be gone too): Play starts the recompilation (as UP
            // did). Play with an emulator picked in the Play menu still starts the emulator.
            let picked = choice.emulator_id.is_some() || choice.launch_option_id.is_some();
            if let Some(recomp_id) = recomp_to_play(game).filter(|_| !picked) {
                launch_recomp.call(recomp_id);
                return;
            }
            // A game with more than one way to start asks first (the launch chooser), unless one was picked or
            // remembered.
            press_play(game, Some(choice));
        }
    });
    let play_now = use_callback(move |_: ()| play.call(LaunchChoice::default()));

    // Install: the store client does the download; the tracker's progress arrives through 'install:progress'. While
    // another game downloads it waits in the install queue instead, and the toast says what it waits for. A Steam game
    // first shows its DLC picker (screens/steam_dlc), which starts the install (straight away when it has no DLC).
    let install_game = use_callback({
        let game = game.clone();
        let has_store = store_name.is_some();
        move |_: ()| {
            let Some(game) = game.clone().filter(|game| !game.installed && has_store) else {
                return;
            };
            if picks_steam_dlc(Some(&game)) {
                UI_STORE.open_modal(Modal::SteamDlc {
                    game_id: game.id,
                    mode: SteamDlcMode::Install,
                });
            } else {
                rt::spawn_detached(async move {
                    start_store_install(&game).await;
                });
            }
        }
    });

    // Streaming: the hosts this game streams from (its own host for a host-only game, else the hosts that have this
    // PC's game too), the stream in progress and the ROM download; the store toasts what fails.
    let stream_from: Vec<RemoteGameInfo> = use_remote_for(&shown_id)
        .iter()
        .filter(|info| info.streamable)
        .cloned()
        .collect();
    let session = use_stream_session(Some(&shown_id));
    let stream = use_callback({
        let game = game.clone();
        move |host_id: Option<String>| {
            if let Some(game) = game.clone() {
                rt::spawn_detached(async move {
                    STREAMING_STORE.stream_game(&game, host_id.as_deref()).await;
                });
            }
        }
    });
    let stream_first = use_callback({
        let host_id = stream_from.first().map(|info| info.host_id.clone());
        move |_: ()| stream.call(host_id.clone())
    });
    let stop_stream = use_callback(|_: ()| {
        rt::spawn_detached(async {
            STREAMING_STORE.stop_stream().await;
        });
    });
    let start_download = use_callback({
        let game = game.clone();
        let host_copy = host_copy.clone();
        let source_id = source_id.clone();
        move |_: ()| {
            let Some(game) = game.clone() else { return };
            let wanted = if game.remote.is_some() {
                game
            } else if let (Some(host_copy), Some(source_id)) =
                (host_copy.clone(), source_id.clone())
            {
                // The original of a recompilation-only game: the host's copy, under this game's name.
                Game {
                    id: source_id,
                    remote: Some(host_copy),
                    ..game
                }
            } else {
                return;
            };
            rt::spawn_detached(async move {
                STREAMING_STORE.download_rom(&wanted).await;
            });
        }
    });
    let stop_download = use_callback({
        let id = game
            .as_ref()
            .filter(|game| game.remote.is_some())
            .map(|game| game.id.clone())
            .or_else(|| source_id.clone().filter(|_| host_copy.is_some()));
        move |_: ()| {
            if let Some(id) = id.clone() {
                rt::spawn_detached(async move {
                    STREAMING_STORE.cancel_download(&id).await;
                });
            }
        }
    });

    // The confirming scan flipped the game to installed while the panel is open: the progress block (or
    // Install button) turns into Play in place; focus follows when it was on that control.
    let mut was_installed = use_ref(|| installed);
    use_effect_with(game.clone(), move |game| {
        let before = was_installed.cloned();
        let now = game.as_ref().map(|game| game.installed);
        was_installed.set(now);
        if before != Some(false) || now != Some(true) || !is_focus_within(DETAIL_FOCUS.root) {
            return no_cleanup();
        }
        let timer = rt::set_timeout(0, || set_focus(DETAIL_FOCUS.play));
        cleanup(move || rt::clear_timeout(timer))
    });

    // Every copy of the game (one card in the Library stands for all of them), as on a cover.
    let toggle_favourite = use_callback({
        let game = game.clone();
        move |_: ()| {
            if let Some(game) = game.as_ref().filter(|game| can_favorite(game, None)) {
                toggle_favorite(&game.id);
            }
        }
    });

    let open_menu = use_callback(move |anchor: NodeRef| menu_anchor.set(Some(anchor)));
    let mut close_menu = move || menu_anchor.set(None);

    // X = favourite, Y = play menu (design 6.2). The handlers must be registered from inside the Modal so they land on
    // its action layer (see PanelActions below).
    // PORT-NOTE: the original also declined while the Play button had no element yet; the bar is always there once
    // these handlers are.
    let open_menu_from_button = use_callback(move |_: ()| -> bool {
        if menu_anchor.peek().is_some() || *edit_open.peek() {
            return false;
        }
        menu_anchor.set(Some(play_anchor));
        true
    });

    let leave_queue = use_callback({
        let queue_id = queue_id.clone();
        move |_: ()| {
            let queue_id = queue_id.clone();
            rt::spawn_detached(async move {
                INSTALL_QUEUE_STORE.remove(&queue_id).await;
            });
        }
    });
    let pause_queued = use_callback({
        let queue_id = queue_id.clone();
        move |_: ()| {
            let queue_id = queue_id.clone();
            rt::spawn_detached(async move {
                INSTALL_QUEUE_STORE.pause(Some(&queue_id)).await;
            });
        }
    });
    let resume_queued = use_callback({
        let queue_id = queue_id.clone();
        move |_: ()| {
            let queue_id = queue_id.clone();
            rt::spawn_detached(async move {
                INSTALL_QUEUE_STORE.resume(Some(&queue_id)).await;
            });
        }
    });
    let start_party = use_callback({
        let game = game.clone();
        move |mode: PeerPartyMode| {
            if let Some(game) = &game {
                start_peer_party(game, Some(mode));
            }
        }
    });
    let start_lan = use_callback(move |_: ()| start_party.call(PeerPartyMode::Lan));
    let start_split = use_callback(move |_: ()| start_party.call(PeerPartyMode::Split));
    let open_upgrades = use_callback(move |anchor: NodeRef| upgrade_anchor.set(Some(anchor)));
    // What the Play menu's rows do: each closes the menu first.
    let menu_stream = use_callback(move |host_id: Option<String>| {
        close_menu();
        stream.call(host_id);
    });
    let menu_stop_stream = use_callback(move |_: ()| {
        close_menu();
        stop_stream.call(());
    });
    let menu_download = use_callback(move |_: ()| {
        close_menu();
        start_download.call(());
    });
    let menu_cancel_download = use_callback(move |_: ()| {
        close_menu();
        stop_download.call(());
    });
    let menu_recomp = use_callback(move |_: ()| {
        close_menu();
        open_recomp.call(());
    });
    let menu_ps3_update = use_callback(move |_: ()| {
        close_menu();
        update_ps3.call(());
    });
    let menu_delete_recomp = use_callback(move |_: ()| {
        close_menu();
        delete_recomp.call(());
    });
    let menu_split_screen = use_callback(move |_: ()| {
        close_menu();
        start_split.call(());
    });
    let menu_manage_dlc = use_callback({
        let id = shown_id.clone();
        move |_: ()| {
            close_menu();
            UI_STORE.open_modal(Modal::SteamDlc {
                game_id: id.clone(),
                mode: SteamDlcMode::Manage,
            });
        }
    });

    let Some(game) = game else {
        return rsx! {
            ModalPanel {
                size: ModalSize::Dialog,
                narrow: true,
                focus_key: DETAIL_FOCUS.root.to_string(),
                title: t.t("gameDetail.notFound.title"),
                on_close,
                p { class: "dialog__message", {t.t("gameDetail.notFound.message")} }
            }
        };
    };

    let title = display_title(&game);
    let hero = hero_url(&game).filter(|url| !url.is_empty());
    let logo = logo_url(&game).filter(|url| !url.is_empty());
    let meta = &game.metadata;
    // The game's genres (LaunchBox's for a ROM game, else the scraped ones) and its strongest Steam tags, as many as
    // the one line holds.
    let chips = detail_chips(&game, Some(tag_count));
    let first_genre = chips
        .iter()
        .find(|c| c.kind == DetailChipKind::Genre)
        .map(|c| c.label.clone());
    let local_players = local_players_shown(meta).filter(|players| *players != 0);
    let platform_label = platform
        .as_ref()
        .map(|platform| {
            platform
                .short_name
                .clone()
                .unwrap_or_else(|| platform.name.clone())
        })
        .unwrap_or_else(|| game.platform_id.clone());
    let plays_recomp = recomp_to_play(&game).is_some();

    let release_date = meta.release_date.clone().filter(|date| !date.is_empty());
    let developer = meta
        .developers
        .as_ref()
        .and_then(|names| names.first().cloned());
    let publisher = meta
        .publishers
        .as_ref()
        .and_then(|names| names.first().cloned())
        .filter(|name| !name.is_empty() && developer.as_ref() != Some(name));
    let developer = developer.filter(|name| !name.is_empty());

    let store_chip = store_name
        .clone()
        .filter(|_| game.owned.unwrap_or(false) && is_store_filter(game.source));
    let show_store = {
        let game_id = game.id.clone();
        let choice = LibraryTabFilters {
            stores: vec![game.source.to_string()],
            hidden: game.hidden && !show_hidden,
            ..Default::default()
        };
        move |_: ()| show_choice_in_library(&choice, &game_id)
    };

    // A recompilation of it is installed and Play already starts it: the UP square opens the Recompilation page
    // instead (accent-filled, as an installed recompilation), except while one installs or updates (UP shows its
    // progress). While its original can be downloaded from a paired PC, UP starts the recompilation as usual.
    let recomp = recomp_button(
        &title,
        recomp_info.as_ref(),
        recomp_progress.as_ref(),
        launch_recomp,
        open_recomp,
        None,
    )
    .filter(|_| host().recomp)
    .map(|up| {
        if plays_recomp && host_copy.is_none() && up.state != RecompFeatureState::Busy {
            RecompFeature {
                state: RecompFeatureState::Installed,
                on_press: open_recomp,
                label: t.t("gameDetail.recomp.squareLabel"),
            }
        } else {
            RecompFeature {
                state: up.state,
                on_press: up.on_press,
                label: up.label,
            }
        }
    });
    let session_runs = |mode: PeerPartySessionMode| {
        peer_party_session.as_ref().is_some_and(|session| {
            session.game_id == game.id && session_mode(Some(session)) == mode
        })
    };
    let peer_party = peer_party_status
        .as_ref()
        .filter(|_| peer_party_offered)
        .map(|status| PeerPartyFeature {
            on_press: start_lan,
            busy: peer_party_progress.is_some(),
            label: Some(match &peer_party_progress {
                Some(progress) => peer_party_progress_text(progress),
                None => peer_party_title(status),
            }),
            running: session_runs(PeerPartySessionMode::Lan),
        });
    let split_screen = peer_party_offered.then(|| SplitScreenFeature {
        on_press: start_split,
        busy: split_progress.is_some(),
        label: split_progress.as_ref().map(peer_party_progress_text),
        running: session_runs(PeerPartySessionMode::Split),
        players: split_screen_max_players(&game),
    });
    // An installed PC game of this PC (not a ROM, not a host's game) with a folder to work on.
    let upgrade = (host().upgrades
        && game.source != SourceId::Rom
        && game.installed
        && game.remote.is_none()
        && game.install_dir.as_ref().is_some_and(|dir| !dir.is_empty()))
    .then(|| UpgradeFeature {
        on_press: open_upgrades,
        open: upgrade_anchor.read().is_some(),
    });
    let paused = queue_entry
        .as_ref()
        .is_some_and(|entry| entry.paused.unwrap_or(false));
    let queued = queue_position.map(|position| ActionBarQueued {
        position,
        after: queue_after.clone(),
        waiting_for: queue_waiting_for.clone(),
        paused,
        from: queue_entry.as_ref().map(|entry| entry.from.clone()),
        on_remove: leave_queue,
        on_resume: Some(resume_queued),
    });
    let shown_download = if host_copy.is_some() {
        source_download.clone()
    } else {
        download.clone()
    };
    // A finished install that the library has not confirmed yet.
    let just_installed = !game.installed
        && install
            .as_ref()
            .is_some_and(|install| install.state == InstallState::Done);
    let menu_splits = play_menu_split_screen(PlayMenuSplitScreenOptions {
        offered: peer_party_offered,
        starting: split_progress.is_some(),
        running: is_running,
        just_installed,
        stream_connecting: stream_busy(session.as_ref()),
        stream_live: stream_active(session.as_ref()),
    });
    let (shown_install, start_install) = if added_not_installed {
        (added_install, install_added)
    } else {
        (install.clone(), install_game)
    };
    let mut hints = vec![
        Hint {
            button: HintButton::A,
            label: t.t("gameDetail.hints.select"),
        },
        Hint {
            button: HintButton::B,
            label: t.t("gameDetail.hints.back"),
        },
    ];
    // A host's game is a favourite on its host, only while the favourites sync is on.
    if !is_remote || remote_favorites {
        hints.push(Hint {
            button: HintButton::X,
            label: if favorite {
                t.t("gameDetail.hints.unfavourite")
            } else {
                t.t("gameDetail.hints.favourite")
            },
        });
    }
    hints.push(Hint {
        button: HintButton::Y,
        label: t.t("gameDetail.hints.options"),
    });
    let steam_chip_icon = (game.source == SourceId::Steam).then(|| {
        rsx! {
            PlatformBadge { icon: "steam".to_string(), name: "Steam".to_string(), size: "2rem" }
        }
    });

    // PORT-NOTE: the one-item `for` loops below stand for a `key` on a single element: Dioxus compares keys only
    // between the items of a list.
    rsx! {
        ModalPanel {
            size: ModalSize::Panel,
            bare: true,
            focus_key: DETAIL_FOCUS.root.to_string(),
            preferred_child_focus_key: DETAIL_FOCUS.play.to_string(),
            on_close,
            aria_label: title.clone(),
            class: "gdetail".to_string(),
            for hero in hero {
                img { key: "{hero}", class: "gdetail__art", src: media_url(&hero), alt: "", draggable: "false" }
            }
            div { class: "gdetail__gradient gdetail__gradient--left", aria_hidden: "true" }
            div { class: "gdetail__gradient gdetail__gradient--bottom", aria_hidden: "true" }

            div { class: "gdetail__logo-box",
                div { class: "gdetail__badges",
                    ControlsBadge { game: game.clone() }
                    if let Some(players) = local_players {
                        PlayersBadge { players }
                    }
                }
                if let Some(logo) = logo {
                    img { class: "gdetail__logo", src: media_url(&logo), alt: "{title}", draggable: "false" }
                } else {
                    h1 { class: "gdetail__title", "{title}" }
                }
            }

            div { class: "gdetail__header",
                span { "data-ref": "{similar_ref}", class: "gdetail__similar",
                    IconButton {
                        icon: rsx! { SimilarIcon {} },
                        aria_label: t.t("gameDetail.header.similar"),
                        variant: IconButtonVariant::Glass,
                        focus_key: DETAIL_FOCUS.similar.to_string(),
                        on_press: move |_| similar_anchor.set(Some(similar_ref)),
                    }
                }
                Pill {
                    variant: PillVariant::Solid,
                    size: PillSize::Sm,
                    class: "gdetail__store".to_string(),
                    aria_label: platform_label.clone(),
                    if plays_recomp {
                        RecompBadge { size: "2.4rem" }
                    } else {
                        PlatformBadge {
                            platform: platform.clone(),
                            icon: platform.is_none().then(|| game.platform_id.clone()),
                            name: platform_label.clone(),
                            size: "2.4rem",
                        }
                    }
                    span { "{platform_label}" }
                }
                IconButton {
                    icon: rsx! { X {} },
                    aria_label: t.t("gameDetail.header.close"),
                    variant: IconButtonVariant::Glass,
                    focus_key: DETAIL_FOCUS.close.to_string(),
                    on_press: on_close,
                }
            }

            if achievements_open() {
                AchievementsList {
                    game: game.clone(),
                    return_focus_key: DETAIL_FOCUS.achievements,
                    on_close: move |_| achievements_open.set(false),
                }
            } else {
                // Held unseen for the moment the details take to arrive (the panel's opening), so the chips above the
                // description do not jump up when it comes.
                div {
                    class: cx!(
                        "gdetail__text",
                        description_open().then_some("gdetail__text--expanded"),
                        (!details_loaded).then_some("gdetail__text--pending"),
                    ),
                    div { class: "gdetail__chips",
                        // The genres and the Steam tags (strongest first) add their Genre choice to the Library's
                        // current tab (pressed again: off); a genre or tag Filters > Genre does not offer stays plain.
                        // The store opens the Library on a tab of that store; a hidden game brings Filters > Hidden
                        // along there, so it shows.
                        for chip in chips {
                            GenreOrTag {
                                key: "{chip.kind.as_str()}:{chip.label}",
                                first_genre: first_genre.as_ref() == Some(&chip.label),
                                chip,
                                game_id: game.id.clone(),
                            }
                        }
                        if let Some(current) = &meta.current_players {
                            Chip { icon: steam_chip_icon,
                                {t.tv(
                                    "gameDetail.chips.playingNow",
                                    translate_vars! { "players" => to_locale_string(current.count) },
                                )}
                            }
                        }
                        if let Some(remote) = &game.remote {
                            Chip { {host_chip_label(remote)} }
                        } else if !playable_here(&game) {
                            if let Some(store) = store_chip {
                                FilterChip {
                                    focus_key: DETAIL_FOCUS.store_chip,
                                    title: t.tv("gameDetail.chips.showStore", translate_vars! { "store" => &store }),
                                    on_press: show_store,
                                    text: t.tv("gameDetail.chips.ownedOn", translate_vars! { "store" => &store }),
                                }
                            } else {
                                Chip { {t.t("gameDetail.chips.notInstalled")} }
                            }
                        }
                    }
                    if let Some(description) = description {
                        div { class: cx!("gdetail__desc", description_open().then_some("gdetail__desc--expanded")),
                            p { "data-ref": "{description_ref}", class: "gdetail__desc-text", "{description}" }
                            if description_open() || description_clamped() {
                                MoreButton {
                                    expanded: description_open(),
                                    on_toggle: move |_| description_open.toggle(),
                                }
                            }
                        }
                    }
                    div { class: "gdetail__meta",
                        if let Some(date) = release_date {
                            Released { date: format_date(Some(&date), Some(DateStyle::Short), None) }
                        }
                        if let Some(name) = developer {
                            CreatorButton {
                                kind: CreatorKind::Developer,
                                name,
                                game_id: game.id.clone(),
                                focus_key: DETAIL_FOCUS.developer,
                            }
                        }
                        if let Some(name) = publisher {
                            CreatorButton {
                                kind: CreatorKind::Publisher,
                                name,
                                game_id: game.id.clone(),
                                focus_key: DETAIL_FOCUS.publisher,
                            }
                        }
                    }
                    SteamScreenshots {
                        game: game.clone(),
                        saved: details.and_then(|details| details.steam_screenshots).map(|saved| saved.items),
                    }
                }
            }

            ActionBar {
                game: game.clone(),
                running: is_running,
                can_install: store_name.is_some() || added_not_installed,
                install: shown_install,
                menu_open: menu_anchor.read().is_some(),
                achievements_open: achievements_open(),
                on_play: play_now,
                plays_recomp,
                offline_mode,
                recomp,
                peer_party,
                split_screen,
                upgrade,
                on_install: start_install,
                queued,
                streaming: ActionBarStreaming {
                    session: session.clone(),
                    download: shown_download.clone(),
                    on_stream: stream_first,
                    on_stop: stop_stream,
                    on_download: start_download,
                    host_copy: host_copy.clone(),
                },
                play_ref: play_anchor,
                on_open_menu: open_menu,
                on_toggle_achievements: move |_| achievements_open.toggle(),
                on_open_edit: move |_| edit_open.set(true),
                on_open_quick_panel: move |_| {
                    UI_STORE.open_modal(Modal::Quickpanel { focus: None });
                },
                on_toggle_favorite: toggle_favourite,
            }

            if let Some(anchor) = similar_anchor() {
                for id in [game.id.clone()] {
                    SimilarMenu {
                        key: "{id}",
                        game: game.clone(),
                        anchor,
                        on_close: move |_| similar_anchor.set(None),
                    }
                }
            }
            if let Some(anchor) = upgrade_anchor() {
                UpgradeMenu { game: game.clone(), anchor, on_close: move |_| upgrade_anchor.set(None) }
            }
            if let Some(anchor) = menu_anchor() {
                PlayMenu {
                    game: game.clone(),
                    install,
                    store_name,
                    anchor,
                    on_close: move |_| close_menu(),
                    on_play: move |emulator_id: Option<String>| {
                        close_menu();
                        play.call(LaunchChoice {
                            emulator_id: emulator_id.filter(|id| !id.is_empty()),
                            ..Default::default()
                        });
                    },
                    on_play_option: {
                        let game = game.clone();
                        move |(option_id, is_tool): (String, bool)| {
                            close_menu();
                            let choice = LaunchChoice {
                                launch_option_id: Some(option_id),
                                ..Default::default()
                            };
                            // A tool (a config utility, an editor) starts even while the game runs: no play session.
                            if is_tool {
                                let game = game.clone();
                                rt::spawn_detached(async move {
                                    start_launch(&game, Some(choice)).await;
                                });
                            } else {
                                play.call(choice);
                            }
                        }
                    },
                    on_install: move |_| {
                        close_menu();
                        install_game.call(());
                    },
                    queue: queue_position.map(|position| PlayMenuQueue {
                        position,
                        paused,
                        on_remove: leave_queue,
                        on_pause: Some(pause_queued),
                        on_resume: Some(resume_queued),
                    }),
                    on_close_detail: on_close,
                    streaming: PlayMenuStreaming {
                        hosts: stream_from,
                        session,
                        download: shown_download,
                        on_stream: menu_stream,
                        on_stop: menu_stop_stream,
                        on_download: menu_download,
                        on_cancel_download: menu_cancel_download,
                        host_copy,
                    },
                    on_recomp: recomp_info.is_some().then_some(menu_recomp),
                    on_ps3_update: (is_ps3 && !ps3_busy).then_some(menu_ps3_update),
                    on_delete_recomp: (deletable_recomp.is_some() && !recomp_busy(deletable_progress.as_ref()))
                        .then_some(menu_delete_recomp),
                    on_split_screen: menu_splits.then_some(menu_split_screen),
                    on_manage_dlc: (host().steam_dlc && can_manage_steam_dlc(Some(&game)))
                        .then_some(menu_manage_dlc),
                }
            }
            if let Some(executables) = exe_choice() {
                RecompExeChooser {
                    title: title.clone(),
                    executables: executables.clone(),
                    on_chosen: move |_| {
                        exe_choice.set(None);
                        launch_recomp.call(executables.id.clone());
                    },
                    on_close: move |_| exe_choice.set(None),
                }
            }
            if edit_open() {
                for id in [game.id.clone()] {
                    GameEditSheet {
                        key: "{id}",
                        game: game.clone(),
                        on_close: move |_| edit_open.set(false),
                    }
                }
            }

            PanelActions { on_options: open_menu_from_button, on_favorite: toggle_favourite }
            ButtonHints { hints }
        }
    }
}

/// The description to show: the full text (the CSS clamp keeps it to --modal-desc-lines until expanded),
/// falling back to the short one; None when the game has neither.
fn describe(meta: &GameDetails) -> Option<String> {
    [&meta.description, &meta.short_description]
        .into_iter()
        .filter_map(|text| text.as_deref().map(js_trim))
        .find(|text| !text.is_empty())
        .map(str::to_string)
}

/// A genre or Steam tag among the chips: pressable when Filters > Genre offers it, else plain (the body of the
/// original's `chips.map`; no DOM of its own beyond the chip).
#[component]
fn GenreOrTag(
    chip: DetailChip,
    /// It has the label of the game's first genre chip.
    first_genre: bool,
    game_id: String,
) -> Element {
    let DetailChip { label, kind } = chip;
    let filter = match kind {
        DetailChipKind::Genre => genre_filter_for(&label),
        DetailChipKind::Tag => tag_filter_for(&label),
    };
    let class = (kind == DetailChipKind::Tag).then(|| "gdetail__tag".to_string());
    let Some(filter) = filter else {
        return rsx! {
            Chip { class, "{label}" }
        };
    };
    let focus_key = match kind {
        DetailChipKind::Tag => DETAIL_FOCUS.tag_chip(&label),
        DetailChipKind::Genre if first_genre => DETAIL_FOCUS.genre_chip.to_string(),
        DetailChipKind::Genre => DETAIL_FOCUS.other_genre_chip(&label),
    };
    rsx! {
        GenreChip {
            focus_key,
            filter_id: filter.id.clone(),
            filter_name: filter.label(),
            game_id,
            class,
            text: label,
        }
    }
}

/// A chip that opens the Library filtered by what it names (mouse, touch, or A on a gamepad). `active` (a genre on the
/// Library's current tab) draws it pressed.
#[component]
fn FilterChip(
    #[props(into)] focus_key: String,
    title: String,
    #[props(default)] class: Option<String>,
    #[props(default)] active: Option<bool>,
    on_press: EventHandler<()>,
    /// The original's `children`.
    text: String,
) -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(on_press),
        scroll: Some(false.into()),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "chip",
                "chip--pressable",
                active.unwrap_or(false).then_some("chip--on"),
                class,
            ),
            aria_pressed: active.map(|active| active.to_string()),
            title: "{title}",
            ..control.props,
            "{text}"
        }
    }
}

/// A genre or Steam tag chip that is a Genre filter choice: pressed, the choice is added to the Library's current tab
/// (its other filters kept) and the Library opens there on this game; pressed while the tab has it, it goes.
#[component]
fn GenreChip(
    focus_key: String,
    filter_id: String,
    filter_name: String,
    game_id: String,
    class: Option<String>,
    /// The original's `children`.
    text: String,
) -> Element {
    let t = use_t();
    let choice = TabChoice::Genre { id: filter_id };
    let active = use_tab_choice_active(&choice);
    let title = t.tv(
        if active {
            "gameDetail.chips.removeFilter"
        } else {
            "gameDetail.chips.addFilter"
        },
        translate_vars! { "name" => &filter_name },
    );
    rsx! {
        FilterChip {
            focus_key,
            title,
            class,
            active,
            on_press: move |_| {
                toggle_tab_choice(&choice, &game_id, Some(&|view| library_shows_game(&game_id, view)));
            },
            text,
        }
    }
}

/// Stands for the date while the sentence is split around it (a character no translation contains).
const DATE_MARK: &str = "\u{0000}";

/// "Released <date>" with the date in bold: the whole sentence is translated with {date} where the language puts it,
/// then split there so the date can be its own element.
#[component]
fn Released(date: String) -> Element {
    let t = use_t();
    let sentence = t.tv(
        "gameDetail.meta.released",
        translate_vars! { "date" => DATE_MARK },
    );
    let mut parts = sentence.split(DATE_MARK);
    let before = parts.next().unwrap_or_default();
    let after = parts.next().unwrap_or_default();
    rsx! {
        span {
            "{before}"
            strong { "{date}" }
            "{after}"
        }
    }
}

/// Inline "More" / "Less" expander after the description.
#[component]
fn MoreButton(expanded: bool, on_toggle: EventHandler<()>) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(DETAIL_FOCUS.more.to_string()),
        on_press: Some(on_toggle),
        scroll: Some(false.into()),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "gdetail__more",
            aria_expanded: "{expanded}",
            ..control.props,
            if expanded {
                {t.t("gameDetail.description.less")}
            } else {
                {t.t("gameDetail.description.more")}
            }
        }
    }
}

/// Registers the panel's X / Y shortcuts on the modal's own action layer (it renders nothing).
#[component]
fn PanelActions(on_options: Callback<(), bool>, on_favorite: EventHandler<()>) -> Element {
    // As on a cover in the Library: X favourites, Y opens the options.
    let favourite: ActionHandler = Rc::new(move |_, _| {
        on_favorite.call(());
        true
    });
    let options: ActionHandler = Rc::new(move |_, _| on_options.call(()));
    use_action_handlers(
        [(ButtonAction::X, favourite), (ButtonAction::Y, options)]
            .into_iter()
            .collect(),
        None,
    );
    rsx! {}
}

/// How the game is played (lib/controls.rs): a controller (full or partial support, Steam's categories; every console
/// game; also full controller with full mouse and keyboard), VR, touch (a pointing hand), a light gun, all of them
/// (layers), else keyboard and mouse. The word above its icon, left of the players badge.
#[component]
fn ControlsBadge(game: Game) -> Element {
    let controls = game_controls(&game);
    let icon = match controls.kind {
        ControlsKind::Vr | ControlsKind::VrOnly => rsx! {
            Glasses { class: "gdetail__players-icon" }
        },
        ControlsKind::Keyboard => rsx! {
            Keyboard { class: "gdetail__players-icon" }
        },
        ControlsKind::Touch => rsx! {
            Pointer { class: "gdetail__players-icon" }
        },
        ControlsKind::Lightgun => rsx! {
            LightgunIcon { class: "gdetail__players-icon", bold: true }
        },
        ControlsKind::All => rsx! {
            Layers { class: "gdetail__players-icon" }
        },
        ControlsKind::Controller | ControlsKind::Partial | ControlsKind::Both => rsx! {
            Gamepad { class: "gdetail__players-icon" }
        },
    };
    rsx! {
        div {
            class: cx!(
                "gdetail__players",
                "gdetail__controls",
                format!("gdetail__controls--{}", controls.kind),
            ),
            role: "img",
            aria_label: "{controls.text}",
            title: "{controls.text}",
            span { class: "gdetail__badge-label", "{controls.label}" }
            {icon}
        }
    }
}

/// How many players the game takes (LaunchBox's MaxPlayers): the number above a controller, at the top left of the
/// game's page.
#[component]
fn PlayersBadge(players: i64) -> Element {
    let t = use_t();
    let text = t.tv(
        "gameDetail.players.upTo",
        translate_vars! { "count" => players },
    );
    rsx! {
        div { class: "gdetail__players", role: "img", aria_label: "{text}", title: "{text}",
            span { class: "gdetail__players-count", "{players}" }
            Gamepad2 { class: "gdetail__players-icon" }
        }
    }
}
