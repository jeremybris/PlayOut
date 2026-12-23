//! The application shell: the port of App.tsx.
//!
//! [`init`] is what importing App.tsx did: it runs the `init()` of every module App reached that did something when it
//! was imported (UI_PORTING.md 7.4), in the order the bundle evaluated them. `entry` calls it once per window.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;
use std::str::FromStr;

use dioxus::prelude::*;
use playout_shared::emulation_move::{EmulationMoveRequest, EmulationMoveRequestKind};
use playout_shared::recomp_play::playable_here;
use playout_shared::translate_vars;
use playout_shared::types::{Game, LaunchErrorKind, PlayOutEvent, PlayOutEventName, SourceId};

use crate::api::client::api;
use crate::api_ctx;
use crate::components::confirm_dialog::ConfirmDialog;
use crate::components::cover_menu::CoverMenuHost;
use crate::components::launch_chooser::LaunchChooser;
use crate::components::launch_error_dialog::LaunchErrorDialog;
use crate::components::pc_save_conflict_dialog::PcSaveConflictDialog;
use crate::components::scan_bars::ScanBars;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::toast::ToastHost;
use crate::hooks::modal_closing::{
    current_modal_exit_fallback_ms, ModalClosing, ModalClosingContext,
};
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_library_shown::use_library_shown;
use crate::i18n::{tv, use_t};
use crate::input::actions::{
    set_input_frozen, ActionHandler, ActionHandlers, ActionSource, ButtonAction,
};
use crate::input::overlay_pause::pause_gamepad_while_overlay_open;
use crate::input::{init_input, set_gamepad_needs_focus};
use crate::lib::library::{games_by_platform, recent_games, visible_games};
use crate::lib::library_view::{
    library_tabs, sort_library, LibrarySort, LIBRARY_ALL_TAB, LIBRARY_SETTINGS_TAB,
};
use crate::lib::run_flags::shown_this_run;
use crate::lib::startup::isolated_step;
use crate::react::*;
use crate::screens::add_games::AddGamesModal;
use crate::screens::custom_filter::custom_filter_dialog::CustomFilterDialog;
use crate::screens::first_start::first_start_hosts::FirstStartHosts;
use crate::screens::game_detail::GameDetailModal;
use crate::screens::library::LibraryScreen;
use crate::screens::quick_panel::QuickPanel;
use crate::screens::recomp::{RecompBrowser, RecompHeldDialog, RecompImageDialog, RecompPage};
use crate::screens::search::SearchOverlay;
use crate::screens::settings::emulation_move_dialog::EmulationMoveDialog;
use crate::screens::settings::recomp_import_dialog::RecompImportDialog;
use crate::screens::settings::SettingsModal;
use crate::screens::steam_dlc::steam_dlc_dialog::SteamDlcDialog;
use crate::screens::vr_mods::VrBrowser;
use crate::state::downloads::{current_downloading_ids, download_ranks};
use crate::state::event_toasts::{
    install_end_toast, replay_parked_notices, session_ended_toast, title_of,
};
use crate::state::favorite::open_focused_cover_menu;
use crate::state::igdb_login::IGDB_LOGIN_STORE;
use crate::state::install_queue::INSTALL_QUEUE_STORE;
use crate::state::installs::INSTALLS_STORE;
use crate::state::library::{use_library_store, LIBRARY_STORE};
use crate::state::library_tabs::{activate_tab, restore_library_tabs, RestoreLibraryTabsOptions};
use crate::state::park_resume::{mark_shown_when_closed, resume_parked_place};
use crate::state::recomp_image::{
    load_recomp_held_images, load_recomp_image_offers, next_recomp_held, next_recomp_image_offer,
    on_recomp_held_note, recomp_held_note_toast, use_recomp_held_store, use_recomp_image_store,
};
use crate::state::settings::{use_settings_store, SETTINGS_STORE};
use crate::state::streaming::STREAMING_STORE;
use crate::state::system::SYSTEM_STORE;
use crate::state::ui::{
    release_event_toasts, show_event_toast, show_for_notice_event, use_ui_store, Modal, OpenModal,
    ToastKind, UI_STORE,
};
use crate::state::upgrades::start_upgrade_progress;
use crate::store::Shared;
use crate::window_local::WindowLocal;
use crate::{lib as ui_lib, page, rt, state};

/// Once-a-run offers (lib/run_flags.rs).
const FIRST_START_KEY: &str = "first-start-hosts";
const EMULATION_OFFER_KEY: &str = "emulation-folder-offer";

/// What importing App.tsx did in the renderer: the import side effects of the modules it reached (their API listeners
/// and the subscriptions between stores), in the order the bundle evaluated them. Called once per window by `entry`.
///
/// `state::convert` is among them so that Trim Games' toasts are subscribed to at start, not only once
/// Settings › Convert is opened.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    state::ui::init();
    state::settings::init();
    state::installs::init();
    state::library::init();
    state::install_queue::init();
    state::streaming::init();
    ui_lib::store_filters::init();
    ui_lib::platform_filters::init();
    ui_lib::library_tabs::init();
    state::library_tabs::init();
    state::steam_dlc::init();
    state::system::init();
    state::ps3_updates::init();
    state::accounts::init();
    state::recomp::init();
    state::convert::init();
    ui_lib::library_sections::init();
    state::offline_mode::init();
    state::igdb_login::init();
    state::metadata_cloud::init();
    state::recomp_image::init();
    state::vr_mods::init();
    state::ingame_notice::init();
}

/// Source order used to pick the `library` / `detail-install*` screens' greyed game (the stores' tab order).
const STORE_ORDER: &[SourceId] = &[
    SourceId::Steam,
    SourceId::Epic,
    SourceId::Gog,
    SourceId::Ea,
    SourceId::Battlenet,
    SourceId::Ubisoft,
    SourceId::Xbox,
];

/// `STORE_ORDER.indexOf(source)`: -1 for a source that is no store, which sorts it first.
fn store_order_index(source: SourceId) -> i64 {
    STORE_ORDER
        .iter()
        .position(|store| *store == source)
        .map_or(-1, |index| index as i64)
}

/// The first owned, not installed game: Steam first, then by title (the mock's Spider-Man Remastered).
fn first_owned_uninstalled(games: &[Game]) -> Option<Game> {
    let owned: Vec<Game> = games
        .iter()
        .filter(|g| g.owned == Some(true) && !g.installed && !g.hidden)
        .cloned()
        .collect();
    let mut sorted = sort_library(
        &owned,
        LibrarySort::TitleAsc,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    sorted.sort_by_key(|g| store_order_index(g.source));
    sorted.into_iter().next()
}

/// `?screen=` values the shell understands (scripts/screenshot.mjs passes them through --screen).
/// 'library-large' also makes the mock API generate a library of several hundred games; 'library-settings'
/// opens the Library on its Settings tab (the Settings menu); 'detail-install' opens the detail panel of an
/// owned, not installed game and 'detail-installing' the same with a tracked install (the mock seeds one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StartScreen {
    Library,
    LibraryLarge,
    LibrarySettings,
    Detail,
    DetailInstall,
    DetailInstalling,
    Addgames,
    Settings,
    SettingsMetadata,
    SettingsStreaming,
    Search,
    Quickpanel,
    Empty,
}

impl StartScreen {
    const ALL: &'static [StartScreen] = &[
        StartScreen::Library,
        StartScreen::LibraryLarge,
        StartScreen::LibrarySettings,
        StartScreen::Detail,
        StartScreen::DetailInstall,
        StartScreen::DetailInstalling,
        StartScreen::Addgames,
        StartScreen::Settings,
        StartScreen::SettingsMetadata,
        StartScreen::SettingsStreaming,
        StartScreen::Search,
        StartScreen::Quickpanel,
        StartScreen::Empty,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            StartScreen::Library => "library",
            StartScreen::LibraryLarge => "library-large",
            StartScreen::LibrarySettings => "library-settings",
            StartScreen::Detail => "detail",
            StartScreen::DetailInstall => "detail-install",
            StartScreen::DetailInstalling => "detail-installing",
            StartScreen::Addgames => "addgames",
            StartScreen::Settings => "settings",
            StartScreen::SettingsMetadata => "settings-metadata",
            StartScreen::SettingsStreaming => "settings-streaming",
            StartScreen::Search => "search",
            StartScreen::Quickpanel => "quickpanel",
            StartScreen::Empty => "empty",
        }
    }
}

impl FromStr for StartScreen {
    type Err = ();
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        StartScreen::ALL
            .iter()
            .copied()
            .find(|screen| screen.as_str() == value)
            .ok_or(())
    }
}

/// The preset named by `?screen=`. None (no preset, or an unknown one): the Library as the user left it (its saved
/// tab).
fn start_screen() -> Option<StartScreen> {
    page::search_param("screen")?.parse().ok()
}

/// One isolated step of the initial load (lib/startup.rs): one that fails is logged and the later ones still run.
async fn step<T, Fut>(label: &'static str, run: impl FnOnce() -> Fut) -> Option<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    isolated_step(label, run, |failed, err| {
        tracing::error!("[playout:app] initial load: {failed} failed: {err}")
    })
    .await
}

/// Everything App loads once it is mounted. A detached task: nothing cancels it, as nothing cancelled the promise
/// chain of the original.
async fn initial_load() {
    // Asked first, before any state below: the core keeps the notice events as notices until this call (it sent this
    // page no events while it was parked), so none is lost while the page's listeners were not there yet. Shown once
    // the library is there (their toasts name games).
    let parked_notices = async {
        let notices = match api().take_parked_notices().await {
            Ok(notices) => notices,
            Err(err) => {
                tracing::warn!("[playout:app] takeParkedNotices failed: {err}");
                Vec::new()
            }
        };
        // The event toasts held since the window's first task (entry): the core kept none (not a return from parking),
        // so they are shown; else they are among the notices, shown below.
        release_event_toasts(notices.is_empty());
        notices
    };
    // Settings first: the stores and the input engine read them, and the library view depends on them.
    // The tracked installs and the install queue come along so a reloaded window restores its progress bars.
    let load_state = async {
        step("settings", || async {
            SETTINGS_STORE.load().await;
            Ok(())
        })
        .await;
        // The paired hosts' games (Streaming) join the library pools once they arrive.
        futures::join!(
            step("library", || async {
                LIBRARY_STORE.refresh().await;
                Ok(())
            }),
            step("system status", || async {
                SYSTEM_STORE.refresh().await;
                Ok(())
            }),
            step("installs", || async {
                INSTALLS_STORE.refresh().await;
                Ok(())
            }),
            step("install queue", || async {
                INSTALL_QUEUE_STORE.refresh().await;
                Ok(())
            }),
            step("streaming", || async {
                STREAMING_STORE.load().await;
                Ok(())
            }),
            // Twitch refusing the IGDB login: the toast (once a run) and Settings' IGDB row.
            step("igdb login", || async {
                IGDB_LOGIN_STORE.load().await;
                Ok(())
            }),
        );
    };
    // `join!` polls its futures in order: the notices are asked for before anything else.
    let (notices, ()) = futures::join!(parked_notices, load_state);
    // What happened while the page was parked: the last few notices, as toasts.
    replay_parked_notices(&notices);

    // "Delete the original disc image?" questions left from before (asked one at a time by App).
    step("disc image questions", || async {
        load_recomp_image_offers().await;
        Ok(())
    })
    .await;
    // A disc image still kept aside from a check PlayOut did not finish (it closed) is asked about again.
    step("held disc images", || async {
        load_recomp_held_images().await;
        Ok(())
    })
    .await;

    // PlayOut's first start on this PC: a PlayOut host on the network is offered for pairing. Once a run (also after a
    // return from parking, or a reload), counted once it is answered or closed: a park that unloaded it open (or
    // before the chain got here) asks again on the return.
    if !shown_this_run(FIRST_START_KEY) {
        let hosts = step("first-start hosts", || async {
            Ok(api().first_start_hosts().await?)
        })
        .await
        .unwrap_or_default();
        if !hosts.is_empty() {
            let id = UI_STORE.open_modal(Modal::FirstStartHosts { hosts });
            mark_shown_when_closed(id, FIRST_START_KEY);
        }
    }

    // An Emulation folder inside PlayOut's install folder (an older setup): offered once to move it to Documents.
    if !shown_this_run(EMULATION_OFFER_KEY) {
        let offer = step("emulation folder offer", || async {
            Ok(api().get_emulation_folder_offer().await?)
        })
        .await
        .flatten();
        if offer.is_some() {
            let id = UI_STORE.open_modal(Modal::EmulationMove {
                request: EmulationMoveRequest {
                    kind: EmulationMoveRequestKind::Default,
                    picked: None,
                },
                offer: Some(true),
                // The ROM folder followed: its games are found again under the new path.
                on_done: Some(Rc::new(|_dir| {
                    rt::spawn_detached(async {
                        if let Err(err) = api().scan_sources(Some(&[SourceId::Rom])).await {
                            tracing::error!("[playout:app] rom rescan failed: {err}");
                        }
                    });
                })),
            });
            mark_shown_when_closed(id, EMULATION_OFFER_KEY);
        }
    }
}

/// Application shell: loads settings, library and system status, starts the input engine, renders the Library
/// (PlayOut's only full-screen view: it opens on the tab the user was on last, behind a loading screen until its tabs
/// are restored), the modal stack, toasts, and wires main-process events to toasts and dialogs.
#[component]
pub fn App() -> Element {
    // "Delete the original disc image?" (the core's image offers): one question at a time, over whatever is open.
    let image_offers = use_recomp_image_store(|s| s.offers.clone());
    let image_dismissed = use_recomp_image_store(|s| s.dismissed.clone());
    // A disc image moved aside for the recompilation's check, with a verdict (a crash: Restore?), comes first.
    let held_items = use_recomp_held_store(|s| s.items.clone());
    let held_dismissed = use_recomp_held_store(|s| s.dismissed.clone());
    let asking_image = use_ui_store(|s| {
        s.modals.iter().any(|m| {
            matches!(
                m.modal,
                Modal::RecompImage { .. } | Modal::RecompHeld { .. }
            )
        })
    });
    use_effect_with(
        (
            held_items,
            held_dismissed,
            image_offers,
            image_dismissed,
            asking_image,
        ),
        |(held_items, held_dismissed, image_offers, image_dismissed, asking_image)| {
            if *asking_image {
                return;
            }
            if let Some(item) = next_recomp_held(held_items, held_dismissed) {
                UI_STORE.open_modal(Modal::RecompHeld { item });
                return;
            }
            if let Some(offer) = next_recomp_image_offer(image_offers, image_dismissed) {
                UI_STORE.open_modal(Modal::RecompImage { offer });
            }
        },
    );
    // The check passed: the image went to the Recycle Bin.
    use_mount(|| on_recomp_held_note(|note| show_event_toast(recomp_held_note_toast(Some(note)))));

    use_mount(|| {
        // Upgrade toasts from the start, not only once an Upgrade menu was opened: Compress games automatically runs
        // without one.
        start_upgrade_progress();
        let stop_input = init_input();
        // Only while PlayOut is the active window: a game in front (or on the other screen) gets the pads to itself.
        set_gamepad_needs_focus(true);
        // The overlay window drives the pads while it is open over this window (both see the same pads).
        let stop_overlay_pause = pause_gamepad_while_overlay_open(api());
        rt::spawn_detached(async {
            // The chain's last `.catch`: what goes wrong between the isolated steps is logged, never raised.
            isolated_step(
                "initial load",
                || async {
                    initial_load().await;
                    Ok(())
                },
                |label, err| tracing::error!("[playout:app] {label} failed: {err}"),
            )
            .await;
        });
        move || {
            stop_overlay_pause();
            set_gamepad_needs_focus(false);
            stop_input();
        }
    });

    use_mount(|| {
        // The toasts' text is built when each event arrives (tv() reads the language shown at that moment), by the same
        // formatters that show the notices kept while the page was parked (state/event_toasts.rs).
        unsubscribe_all(vec![
            api_ctx::on(PlayOutEventName::LaunchError, |event| {
                let PlayOutEvent::LaunchError(payload) = event else {
                    return;
                };
                let payload = payload.clone();
                tracing::warn!(
                    "[playout:app] launch failed for {}: {} {}",
                    payload.game_id,
                    payload.error.kind,
                    payload.error.message
                );
                // Kept as a notice too when it came while the page loaded back from parking: then its toast says it.
                show_for_notice_event(move || {
                    UI_STORE.open_modal(Modal::LaunchError {
                        game_id: payload.game_id,
                        error: payload.error,
                        // An empty id counts as none, as in the original.
                        launch_option_id: payload.launch_option_id.filter(|id| !id.is_empty()),
                    });
                });
            }),
            api_ctx::on(PlayOutEventName::SessionStarted, |event| {
                let PlayOutEvent::SessionStarted(payload) = event else {
                    return;
                };
                let text = tv(
                    "app.sessionStarted",
                    translate_vars! { "title" => title_of(&payload.game_id) },
                );
                UI_STORE.toast(&text, Some(ToastKind::Success), None);
            }),
            api_ctx::on(PlayOutEventName::SessionEnded, |event| {
                let PlayOutEvent::SessionEnded(payload) = event else {
                    return;
                };
                show_event_toast(Some(session_ended_toast(payload)));
            }),
            // Background installs (§4.8): the end of a tracked install, good or bad, next to the session toasts.
            api_ctx::on(PlayOutEventName::InstallProgress, |event| {
                let PlayOutEvent::InstallProgress(progress) = event else {
                    return;
                };
                show_event_toast(install_end_toast(progress));
            }),
        ])
    });

    // Global buttons on the root layer: View / '/' F1 search, Start / F10 settings, Y / Menu key the focused
    // cover's options. The Library view takes View itself (it focuses its own search field). The Quick Panel is
    // reached from the Library's Power button (right of the X).
    let on_y: ActionHandler =
        Rc::new(|_action: ButtonAction, _source: ActionSource| open_focused_cover_menu());
    let on_start: ActionHandler = Rc::new(|_action: ButtonAction, _source: ActionSource| {
        UI_STORE.open_modal(Modal::Settings { section: None });
        true
    });
    let on_select: ActionHandler = Rc::new(|_action: ButtonAction, _source: ActionSource| {
        UI_STORE.open_modal(Modal::Search);
        true
    });
    use_action_handlers(
        [
            (ButtonAction::Y, on_y),
            (ButtonAction::Start, on_start),
            (ButtonAction::Select, on_select),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );

    use_restore_library_tabs();
    use_park_resume();
    use_start_screen();
    let library_shown = use_library_shown();

    rsx! {
        if library_shown {
            LibraryScreen {}
        } else {
            StartupScreen {}
        }
        ModalHost {}
        CoverMenuHost {}
        ScanBars {}
        ToastHost {}
    }
}

/// What shows while the settings and the library load: the page colour and a spinner, never another tab.
#[component]
fn StartupScreen() -> Element {
    let t = use_t();
    rsx! {
        div { class: "startup-screen",
            Spinner { size: SpinnerSize::Lg, label: t.t("library.loading") }
        }
    }
}

/// The Library's saved tabs, once settings and the library are loaded: the first run makes them from the platform tabs
/// earlier versions showed; then the tab of the last session is shown again with each tab's saved card.
fn use_restore_library_tabs() {
    let loaded = use_library_store(|s| s.loaded);
    let settings_loaded = use_settings_store(|s| s.loaded);
    // Settings that failed to load are the defaults: the tabs are made for this session but never written (they would
    // replace the saved ones). A library that failed to load has no games to make the first run's tabs from: that waits
    // for a refresh that works; saved tabs do not need it.
    let library_failed =
        use_library_store(|s| s.error.as_deref().is_some_and(|err| !err.is_empty()));
    let settings_failed = use_settings_store(|s| s.load_failed);
    use_effect_with(
        (loaded, settings_loaded, library_failed, settings_failed),
        |&(loaded, settings_loaded, library_failed, settings_failed)| {
            if !loaded || !settings_loaded {
                return;
            }
            let settings_state = SETTINGS_STORE.get_state();
            let settings = settings_state.settings.as_deref();
            let has_saved_tabs = settings
                .and_then(|s| s.ui.library_tabs.as_ref())
                .is_some_and(|tabs| !tabs.is_empty());
            if library_failed && !has_saved_tabs {
                return;
            }
            let library = LIBRARY_STORE.get_state();
            let groups =
                games_by_platform(&visible_games(&library.games, settings), &library.platforms);
            restore_library_tabs(
                &library_tabs(&groups),
                RestoreLibraryTabsOptions {
                    save: Some(!settings_failed),
                },
            );
        },
    );
}

/// After a return from parking (the core's window park): once the Library's tab is restored, the pages that were open
/// open again and the search comes back. Only from then on is the place kept current in the core
/// (state/park_resume.rs).
fn use_park_resume() {
    let loaded = use_library_store(|s| s.loaded);
    let settings_loaded = use_settings_store(|s| s.loaded);
    let mut applied = use_ref(|| false);
    let mut stop = use_ref(|| None::<Unsubscribe>);
    use_unmount(move || {
        let stop = stop.take();
        if let Some(stop) = stop {
            stop();
        }
    });
    use_effect_with(
        (loaded, settings_loaded),
        move |&(loaded, settings_loaded)| {
            if applied() || !loaded || !settings_loaded {
                return;
            }
            applied.set(true);
            stop.set(Some(resume_parked_place()));
        },
    );
}

/// Open the modal (or view) named by ?screen= once the data it needs is loaded.
fn use_start_screen() {
    let loaded = use_library_store(|s| s.loaded);
    let settings_loaded = use_settings_store(|s| s.loaded);
    let mut applied = use_ref(|| false);
    use_effect_with(
        (loaded, settings_loaded),
        move |&(loaded, settings_loaded)| {
            if applied() || !loaded || !settings_loaded {
                return;
            }
            applied.set(true);
            if let Some(screen) = start_screen() {
                open_start_screen(screen);
            }
        },
    );
}

/// The body of `use_start_screen`'s effect: shows one `?screen=` preset.
fn open_start_screen(screen: StartScreen) {
    match screen {
        StartScreen::Library => {
            // Opened on the first greyed (owned, not installed) card when there is one, so the capture shows the
            // greyed cards among the installed ones (the playable-first button puts them after the installed ones).
            let greyed = first_owned_uninstalled(&LIBRARY_STORE.get_state().games);
            activate_tab(LIBRARY_ALL_TAB);
            if let Some(greyed) = greyed {
                let ui = UI_STORE.get_state();
                UI_STORE.remember_library_focus(&ui.library.tab, &greyed.id);
            }
        }
        StartScreen::LibraryLarge => {
            // The mock's generated library (several hundred games), opened on a card half-way down so the
            // grid's windowing (spacers, pinned row, scroll position) is exercised in the capture.
            let library = LIBRARY_STORE.get_state();
            let settings = SETTINGS_STORE.get_state();
            activate_tab(LIBRARY_ALL_TAB);
            let ui = UI_STORE.get_state();
            let view = &ui.library;
            // The same Downloads part the Library puts first (a ?queue=1 capture's install).
            let downloading = view
                .playable_first
                .then(|| download_ranks(&current_downloading_ids()));
            let shown = sort_library(
                &visible_games(&library.games, settings.settings.as_deref()),
                view.sort,
                Some(view.sort_reversed),
                None,
                None,
                Some(view.playable_first),
                None,
                None,
                None,
                None,
                downloading.as_ref(),
            );
            if let Some(middle) = shown.get(shown.len() / 2) {
                UI_STORE.remember_library_focus(&view.tab, &middle.id);
            }
        }
        StartScreen::LibrarySettings => activate_tab(LIBRARY_SETTINGS_TAB),
        StartScreen::Detail => {
            // The most recently played game this PC can play (else the most recently added one).
            let library = LIBRARY_STORE.get_state();
            let settings = SETTINGS_STORE.get_state();
            let mut playable = visible_games(&library.games, settings.settings.as_deref());
            playable.retain(playable_here);
            match recent_games(&playable, 1).into_iter().next() {
                Some(first) => {
                    UI_STORE.open_modal(Modal::Detail { game_id: first.id });
                }
                None => tracing::warn!("[playout:app] ?screen=detail: the library is empty"),
            }
        }
        StartScreen::DetailInstall | StartScreen::DetailInstalling => {
            // The first owned, not installed game (Steam first, then by title): the mock seeds its install for
            // 'detail-installing' before the UI asks for the library.
            match first_owned_uninstalled(&LIBRARY_STORE.get_state().games) {
                Some(first) => {
                    UI_STORE.open_modal(Modal::Detail { game_id: first.id });
                }
                None => tracing::warn!(
                    "[playout:app] ?screen={}: no owned, uninstalled game in the library",
                    screen.as_str()
                ),
            }
        }
        StartScreen::Addgames => {
            UI_STORE.open_modal(Modal::Addgames);
        }
        StartScreen::Settings => {
            UI_STORE.open_modal(Modal::Settings { section: None });
        }
        StartScreen::SettingsMetadata => {
            UI_STORE.open_modal(Modal::Settings {
                section: Some("metadata".to_string()),
            });
        }
        StartScreen::SettingsStreaming => {
            UI_STORE.open_modal(Modal::Settings {
                section: Some("streaming".to_string()),
            });
        }
        StartScreen::Search => {
            UI_STORE.open_modal(Modal::Search);
        }
        StartScreen::Quickpanel => {
            UI_STORE.open_modal(Modal::Quickpanel { focus: None });
        }
        StartScreen::Empty => {}
    }
}

#[derive(Clone)]
struct HostedModal {
    /// `Shared`: a modal is compared by identity, as the stack's objects were (it may hold callbacks).
    modal: Shared<OpenModal>,
    /// Left the store's stack; stays mounted until its exit animation ends.
    closing: bool,
}

/// Renders the ui store's modal stack in order; the topmost one owns the action layer. A modal that left
/// the stack is kept mounted as `closing` until its Modal reports the end of its exit animation (or the
/// fallback timer fires), so closing animates instead of vanishing.
#[component]
fn ModalHost() -> Element {
    let modals = use_ui_store(|s| s.modals.clone());
    // PORT-NOTE: `hosted` and `seen` were React state set during render ("previous props" pattern). Writing a signal
    // during render re-renders forever in Dioxus, so both are refs: a render that changes them shows the change itself,
    // and the writes made outside a render ask for one (`update`).
    let mut hosted = use_ref(Vec::<HostedModal>::new);
    let mut seen = use_ref(|| modals.clone());
    let update = use_force_update();

    // Derive the hosted list from the store during render: open modals in stack order, with every one that just left
    // the stack kept in place and marked closing.
    if *seen.read() != modals {
        seen.set(modals.clone());
        let next = merge_hosted(&hosted.read(), &modals);
        hosted.set(next);
    }

    // While any modal is closing, directions and A are frozen (its fading controls are still focusables of the
    // engine; a quick B then A must not activate them). Fallback: a closing modal whose animationend never arrives is
    // removed just after the real exit duration (--dur-modal), so the freeze stays short.
    let closing_ids: Vec<_> = hosted
        .read()
        .iter()
        .filter(|h| h.closing)
        .map(|h| h.modal.id)
        .collect();
    use_effect_with(closing_ids, {
        let update = update.clone();
        move |ids| {
            if ids.is_empty() {
                return no_cleanup();
            }
            set_input_frozen(true);
            let ids = ids.clone();
            // The duration is read from the page, so the wait is a task: cancelling it is the clearTimeout.
            // PORT-NOTE: `rt::spawn_detached`, not `spawn`: Dioxus runs a queued effect outside any scope, where
            // `spawn` panics. The cleanup cancels the task at unmount too, so it never outlives the component.
            let timer = rt::spawn_detached(async move {
                let wait_ms = current_modal_exit_fallback_ms().await;
                rt::sleep_ms(wait_ms).await;
                hosted.with_mut(|list| list.retain(|h| !(h.closing && ids.contains(&h.modal.id))));
                update();
            });
            cleanup(move || {
                timer.cancel();
                set_input_frozen(false);
            })
        }
    });

    let list = hosted.cloned();
    rsx! {
        for HostedModal { modal, closing } in list {
            HostedModalView {
                key: "{modal.id}",
                modal: modal.clone(),
                closing,
                on_closed: {
                    let update = update.clone();
                    let modal = modal.clone();
                    move |_: ()| {
                        hosted.with_mut(|list| list.retain(|h| h.modal.id != modal.id));
                        update();
                    }
                },
            }
        }
    }
}

/// One hosted modal under its `<ModalClosingContext.Provider>`: a component of its own, because a Dioxus context
/// belongs to the component that provides it.
#[component]
fn HostedModalView(
    modal: Shared<OpenModal>,
    closing: bool,
    on_closed: EventHandler<()>,
) -> Element {
    let value = ModalClosing { closing, on_closed };
    let mut context = use_context_provider(|| Signal::new(ModalClosingContext(value.clone())));
    set_if_changed(&mut context, ModalClosingContext(value));
    let id = modal.id;
    rsx! {
        ModalView { modal, on_close: move |_: ()| UI_STORE.close_modal(Some(id)) }
    }
}

/// Open modals in stack order; modals that vanished from the stack stay where they were, marked closing.
fn merge_hosted(previous: &[HostedModal], modals: &[OpenModal]) -> Vec<HostedModal> {
    let mut out: Vec<HostedModal> = previous
        .iter()
        .map(|entry| HostedModal {
            // An open modal never changes under its id (the store only adds and removes them), so the hosted one is
            // still the current one and keeps its identity.
            modal: entry.modal.clone(),
            closing: !modals.iter().any(|m| m.id == entry.modal.id),
        })
        .collect();
    for modal in modals {
        if !previous.iter().any(|entry| entry.modal.id == modal.id) {
            out.push(HostedModal {
                modal: Shared::new(modal.clone()),
                closing: false,
            });
        }
    }
    out
}

#[component]
fn ModalView(modal: Shared<OpenModal>, on_close: EventHandler<()>) -> Element {
    // A hook, so before the match: the Emulation folder's dialog gets a stable handler.
    let on_emulation_done = use_callback({
        let modal = modal.clone();
        move |dir: String| {
            if let Modal::EmulationMove {
                on_done: Some(on_done),
                ..
            } = &modal.modal
            {
                on_done(dir);
            }
        }
    });

    match modal.modal.clone() {
        Modal::Detail { game_id } => rsx! {
            GameDetailModal { game_id, on_close }
        },
        Modal::Addgames => rsx! {
            AddGamesModal { on_close }
        },
        Modal::Settings { section } => rsx! {
            SettingsModal { section, on_close }
        },
        Modal::Search => rsx! {
            SearchOverlay { on_close }
        },
        Modal::Quickpanel { focus } => rsx! {
            QuickPanel { focus, on_close }
        },
        // A game the user added with a saves question open: the question itself (PC Saves).
        Modal::LaunchError {
            game_id,
            error,
            launch_option_id,
        } if error.kind == LaunchErrorKind::SaveConflict => rsx! {
            PcSaveConflictDialog { game_id, error, launch_option_id, on_close }
        },
        Modal::LaunchError { game_id, error, .. } => rsx! {
            LaunchErrorDialog { game_id, error, on_close }
        },
        Modal::LaunchChooser { game_id } => rsx! {
            LaunchChooser { game_id, on_close }
        },
        Modal::Recomp {
            game_id,
            focus,
            recomp_id,
        } => rsx! {
            RecompPage { game_id, focus, recomp_id, on_close }
        },
        Modal::RecompImage { offer } => rsx! {
            RecompImageDialog { offer, on_close }
        },
        Modal::RecompHeld { item } => rsx! {
            RecompHeldDialog { item, on_close }
        },
        Modal::RecompBrowser => rsx! {
            RecompBrowser { on_close }
        },
        Modal::RecompImport => rsx! {
            RecompImportDialog { on_close }
        },
        Modal::VrBrowser => rsx! {
            VrBrowser { on_close }
        },
        Modal::FirstStartHosts { hosts } => rsx! {
            FirstStartHosts { hosts, on_close }
        },
        Modal::EmulationMove {
            request,
            offer,
            on_done,
        } => rsx! {
            EmulationMoveDialog {
                request,
                offer: offer.unwrap_or(false),
                on_done: on_done.is_some().then_some(on_emulation_done),
                on_close,
            }
        },
        Modal::SteamDlc { game_id, mode } => rsx! {
            SteamDlcDialog { game_id, mode, on_close }
        },
        Modal::CustomFilter {
            game_id,
            filter_id,
            focus,
        } => rsx! {
            CustomFilterDialog {
                game_id,
                filter_id,
                focus: focus.unwrap_or_default(),
                on_close,
            }
        },
        Modal::Confirm {
            title,
            message,
            confirm_label,
            cancel_label,
            danger,
            option,
            on_confirm,
        } => rsx! {
            ConfirmDialog {
                title,
                message,
                confirm_label,
                cancel_label,
                danger: danger.unwrap_or(false),
                option,
                on_confirm: move |checked: bool| on_confirm(checked),
                on_close,
            }
        },
    }
}

// PORT-NOTE: App.tsx has no test file; these check its pure helpers.
#[cfg(test)]
mod tests {
    use super::*;

    fn open(id: u32) -> OpenModal {
        OpenModal {
            id: id.into(),
            modal: Modal::Search,
        }
    }

    fn ids(hosted: &[HostedModal]) -> Vec<(String, bool)> {
        hosted
            .iter()
            .map(|h| (h.modal.id.to_string(), h.closing))
            .collect()
    }

    #[test]
    fn a_modal_that_left_the_stack_stays_in_place_as_closing() {
        let first = merge_hosted(&[], &[open(1), open(2)]);
        assert_eq!(ids(&first), [("1".into(), false), ("2".into(), false)]);
        // 1 closed and 3 opened: 1 keeps its place, 3 goes on top.
        let second = merge_hosted(&first, &[open(2), open(3)]);
        assert_eq!(
            ids(&second),
            [("1".into(), true), ("2".into(), false), ("3".into(), false)]
        );
        assert!(second[1].modal == first[1].modal, "keeps its identity");
    }

    #[test]
    fn start_screens_parse_from_their_names() {
        for screen in StartScreen::ALL {
            assert_eq!(screen.as_str().parse(), Ok(*screen));
        }
        assert_eq!("Library".parse::<StartScreen>(), Err(()));
        assert_eq!("".parse::<StartScreen>(), Err(()));
    }

    #[test]
    fn a_source_that_is_no_store_sorts_before_steam() {
        assert_eq!(store_order_index(SourceId::Rom), -1);
        assert_eq!(store_order_index(SourceId::Steam), 0);
        assert_eq!(store_order_index(SourceId::Xbox), 6);
    }
}
