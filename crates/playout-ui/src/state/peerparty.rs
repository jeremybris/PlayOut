//! PeerParty (LAN play and split-screen, the core's peerparty) in the UI: which games the game page offers it for,
//! PeerParty's download / check / start progress, the game running through it now and the games Filters > L.A.N. Party
//! and Split-screen show (the same list). The core sends 'peerparty:status', 'peerparty:progress', 'peerparty:session'
//! and 'peerparty:compatible'. The port of state/peerparty.ts.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use crate::rt::spawn;
use indexmap::IndexMap;
use playout_shared::peerparty::{
    PeerPartyCompatible, PeerPartyMode, PeerPartyPlayOptions, PeerPartyProgress,
    PeerPartyProgressPhase, PeerPartyService, PeerPartySession, PeerPartySessionMode,
    PeerPartyStatus,
};
use playout_shared::translate_vars;
use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName};
use playout_shared::upgrades::{upgrade_running_message, UpgradeProgressState};

use super::settings::use_settings_store;
use super::ui::{ToastKind, UI_STORE};
use super::upgrades::UPGRADES_STORE;
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::{t, tv, LANGUAGE_STORE};
use crate::lib::format::intl::js_round;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::library::display_title;
use crate::lib::local_multiplayer::is_peer_party_choice;
use crate::lib::log::{create_log, Log};
use crate::lib::pad_count::{
    connected_pad_ids, count_controllers, wait_for_pads, WaitForPadsOptions,
};
use crate::react::{cleanup, no_cleanup, use_effect_with, use_mount};
use crate::rt;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("peerparty");

/// The progress key of a download that is not tied to one game.
const ANY_GAME: &str = "*";

/// Filters > L.A.N. Party ([`PeerPartyState::lan_party`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LanParty {
    pub ids: Shared<HashSet<String>>,
    pub scanning: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeerPartyState {
    /// The latest status per game id.
    pub status: Shared<IndexMap<String, PeerPartyStatus>>,
    /// The latest progress per game id (ANY_GAME for a download not tied to one game).
    pub progress: Shared<IndexMap<String, PeerPartyProgress>>,
    /// The game running through PeerParty now.
    pub session: Option<PeerPartySession>,
    /// Filters > L.A.N. Party: the games PeerParty is offered for, `None` until first asked ([`use_lan_party_ids`]).
    pub lan_party: Option<LanParty>,
}

pub static PEER_PARTY_STORE: StoreApi<PeerPartyState> = create(PeerPartyState::default);

/// `usePeerPartyStore(selector)`.
pub fn use_peer_party_store<S: PartialEq + 'static>(
    selector: impl Fn(&PeerPartyState) -> S + 'static,
) -> S {
    PEER_PARTY_STORE.use_select(selector)
}

/// Keep `status` as the game's latest.
fn set_status(s: &mut PeerPartyState, game_id: &str, status: &PeerPartyStatus) {
    s.status = s.status.updated(|all| {
        all.insert(game_id.to_string(), status.clone());
    });
}

/// A game's status changes the L.A.N. Party list once it is known (a status still `checking` says nothing yet).
fn lan_party_with(lan_party: Option<LanParty>, status: &PeerPartyStatus) -> Option<LanParty> {
    let lan_party = lan_party?;
    if status.checking || lan_party.ids.contains(&status.game_id) == status.supported {
        return Some(lan_party);
    }
    Some(LanParty {
        ids: lan_party.ids.updated(|ids| {
            if status.supported {
                ids.insert(status.game_id.clone());
            } else {
                ids.remove(&status.game_id);
            }
        }),
        ..lan_party
    })
}

fn set_lan_party(compatible: &PeerPartyCompatible) {
    PEER_PARTY_STORE.set_state(|s| {
        s.lan_party = Some(LanParty {
            ids: Shared::new(compatible.ids.iter().cloned().collect()),
            scanning: compatible.scanning,
        });
    });
}

static STARTED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// Listen once for the window's lifetime (the main window and the overlay each start their own); later calls do nothing.
pub fn start_peer_party_events() {
    if STARTED.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::PeerpartyStatus, |event| {
        let PlayOutEvent::PeerpartyStatus(status) = event else {
            return;
        };
        PEER_PARTY_STORE.set_state(|s| {
            set_status(s, &status.game_id, status);
            s.lan_party = lan_party_with(s.lan_party.take(), status);
        });
    });
    let _ = api_ctx::on(PlayOutEventName::PeerpartyCompatible, |event| {
        let PlayOutEvent::PeerpartyCompatible(compatible) = event else {
            return;
        };
        set_lan_party(compatible);
    });
    let _ = api_ctx::on(PlayOutEventName::PeerpartyProgress, |event| {
        let PlayOutEvent::PeerpartyProgress(progress) = event else {
            return;
        };
        let key = progress.game_id.as_deref().unwrap_or(ANY_GAME);
        PEER_PARTY_STORE.set_state(|s| {
            s.progress = s.progress.updated(|all| {
                all.insert(key.to_string(), progress.clone());
            });
        });
    });
    let _ = api_ctx::on(PlayOutEventName::PeerpartySession, |event| {
        let PlayOutEvent::PeerpartySession(payload) = event else {
            return;
        };
        PEER_PARTY_STORE.set_state(|s| s.session = payload.session.clone());
    });
    // A session event may come before the answer: it is newer.
    ask_session(None);
}

/// Ask the core for the session; the answer is kept only while the store still holds `asked`.
// PORT-NOTE: the original compared the sessions by object identity. By value it is the same: a session event that
// repeats the session shown says nothing newer than the answer.
fn ask_session(asked: Option<PeerPartySession>) {
    rt::spawn_detached(async move {
        match api().peer_party_session().await {
            Ok(session) => PEER_PARTY_STORE.set_state_if(|s| {
                if s.session != asked {
                    return false;
                }
                s.session = session;
                true
            }),
            Err(err) => LOG.warn(format_args!("peerPartySession failed: {err}")),
        }
    });
}

/// Ask the core for the session again (the overlay, at each open: a 'peerparty:session' sent while its page was still
/// loading would otherwise be missed). Starts listening first, so an event newer than the answer is not overwritten.
pub fn refresh_peer_party_session() {
    start_peer_party_events();
    // A session event may come while asking: it is newer.
    ask_session(PEER_PARTY_STORE.with(|s| s.session.clone()));
}

/// Whether a progress means PeerParty is still at work (downloading, checking, starting).
pub fn peer_party_busy(progress: Option<&PeerPartyProgress>) -> bool {
    progress.is_some_and(|p| {
        !matches!(
            p.phase,
            PeerPartyProgressPhase::Done | PeerPartyProgressPhase::Failed
        )
    })
}

/// What the PeerParty square says while busy: "Downloading PeerParty… 42%", "Checking PeerParty…", and so on.
pub fn peer_party_progress_text(progress: &PeerPartyProgress) -> String {
    match progress.phase {
        PeerPartyProgressPhase::Downloading => {
            match progress.percent.filter(|percent| percent.is_finite()) {
                Some(percent) => tv(
                    "state.peerparty.downloadingPercent",
                    translate_vars! { "percent" => js_round(percent) as i64 },
                ),
                None => t("state.peerparty.downloading"),
            }
        }
        PeerPartyProgressPhase::Checking | PeerPartyProgressPhase::Verifying => {
            t("state.peerparty.checking")
        }
        PeerPartyProgressPhase::Installing => t("state.peerparty.installing"),
        PeerPartyProgressPhase::Starting => t("state.peerparty.starting"),
        PeerPartyProgressPhase::Done | PeerPartyProgressPhase::Failed => progress
            .message
            .clone()
            .unwrap_or_else(|| "PeerParty".to_string()),
    }
}

/// The PeerParty square's tooltip when it is not busy: the multiplayer services found in the game.
pub fn peer_party_title(status: &PeerPartyStatus) -> String {
    let services: Vec<&str> = status
        .services
        .iter()
        .map(PeerPartyService::label)
        .collect();
    if services.is_empty() {
        t("state.peerparty.title")
    } else {
        tv(
            "state.peerparty.titleServices",
            translate_vars! { "services" => services.join(", ") },
        )
    }
}

/// The game's PeerParty status, asked of the core when the page opens and again when the game is installed, uninstalled
/// or moved, and when Offline Mode is turned on or off. The core may answer `checking` first (its folder is being
/// scanned) and send 'peerparty:status' when done.
pub fn use_peer_party_status(game: Option<&Game>) -> Option<PeerPartyStatus> {
    let id = game.map(|game| game.id.clone()).filter(|id| !id.is_empty());
    let installed = game.is_some_and(|game| game.installed);
    let install_dir = game.and_then(|game| game.install_dir.clone());
    let remote = game.is_some_and(|game| game.remote.is_some());
    // Offline Mode turned on or off: whether Play starts the game through it is asked again.
    let offline_mode = use_settings_store(|s| {
        s.settings
            .as_ref()
            .is_some_and(|settings| settings.library.offline_mode)
    });
    use_effect_with(
        (id.clone(), installed, install_dir, remote, offline_mode),
        |(id, _, _, remote, _)| {
            start_peer_party_events();
            let Some(id) = id.clone().filter(|_| !*remote) else {
                return no_cleanup();
            };
            let task = spawn(async move {
                match api().peer_party_status(&id).await {
                    Ok(status) => PEER_PARTY_STORE.set_state(|s| set_status(s, &id, &status)),
                    Err(err) => LOG.warn(format_args!("peerPartyStatus failed: {err}")),
                }
            });
            cleanup(move || task.cancel())
        },
    );
    use_peer_party_store(move |s| id.as_ref().and_then(|id| s.status.get(id).cloned()))
}

/// Filters > L.A.N. Party: the ids of the games PeerParty is offered for, while `active` (the tab has the choice on).
/// Asked of the core when it turns on and when the number of installed games changes; the core then checks the folders
/// it has never scanned in the background, and the list grows as their answers come ('peerparty:status').
pub fn use_lan_party_ids(active: bool, installed_count: usize) -> Option<Shared<HashSet<String>>> {
    use_effect_with((active, installed_count), |&(active, _)| {
        start_peer_party_events();
        if !active {
            return no_cleanup();
        }
        let task = spawn(async move {
            match api().peer_party_compatible().await {
                Ok(compatible) => {
                    set_lan_party(&compatible);
                    if compatible.scanning {
                        UI_STORE.toast(&t("state.peerparty.scanning"), None, None);
                    }
                }
                Err(err) => LOG.warn(format_args!("peerPartyCompatible failed: {err}")),
            }
        });
        cleanup(move || task.cancel())
    });
    use_peer_party_store(|s| s.lan_party.as_ref().map(|lan_party| lan_party.ids.clone()))
}

/// The L.A.N. Party (and Split-screen) ids for a check made outside the Library (state/library_shown.rs): the core's
/// list once asked for, else the games whose status is known to offer PeerParty, while the list is asked of the core for
/// next time.
pub fn lan_party_ids_now(players: &[String]) -> Option<Shared<HashSet<String>>> {
    let state = PEER_PARTY_STORE.get_state();
    if let Some(lan_party) = &state.lan_party {
        return Some(lan_party.ids.clone());
    }
    if !players.iter().any(|id| is_peer_party_choice(id)) {
        return None;
    }
    start_peer_party_events();
    rt::spawn_detached(async move {
        match api().peer_party_compatible().await {
            Ok(compatible) => {
                if PEER_PARTY_STORE.with(|s| s.lan_party.is_none()) {
                    set_lan_party(&compatible);
                }
            }
            Err(err) => LOG.warn(format_args!("peerPartyCompatible failed: {err}")),
        }
    });
    Some(Shared::new(
        state
            .status
            .values()
            .filter(|s| s.supported)
            .map(|s| s.game_id.clone())
            .collect(),
    ))
}

/// PeerParty's progress for the game (or a download of PeerParty not tied to any game) while it is at work. With `mode`,
/// only a start in that mode counts (the LAN square does not pulse while split-screen starts); a progress that names no
/// mode counts for both.
pub fn use_peer_party_progress(
    game_id: &str,
    mode: Option<PeerPartySessionMode>,
) -> Option<PeerPartyProgress> {
    let game_id = game_id.to_string();
    use_peer_party_store(move |s| {
        let fits = |p: &&PeerPartyProgress| {
            peer_party_busy(Some(p)) && (mode.is_none() || p.mode.is_none() || p.mode == mode)
        };
        s.progress
            .get(&game_id)
            .filter(fits)
            .or_else(|| s.progress.get(ANY_GAME).filter(fits))
            .cloned()
    })
}

/// The mode of a session (one from before split-screen has none: LAN).
pub fn session_mode(session: Option<&PeerPartySession>) -> PeerPartySessionMode {
    session
        .and_then(|session| session.mode)
        .unwrap_or(PeerPartySessionMode::Lan)
}

/// The game running through PeerParty now, or `None`.
pub fn use_peer_party_session() -> Option<PeerPartySession> {
    use_mount(start_peer_party_events);
    use_peer_party_store(|s| s.session.clone())
}

/// Games whose split-screen start waits for a controller press now (a second press of the square does nothing).
static WAITING_FOR_PADS: WindowLocal<RefCell<HashSet<String>>> =
    WindowLocal::new(|| RefCell::new(HashSet::new()));

/// The connected pads, for the tests (`vi.stubGlobal('navigator', { getGamepads })`).
#[cfg(test)]
pub(super) static TEST_PADS: WindowLocal<
    RefCell<Option<Vec<Option<crate::dom::GamepadSnapshot>>>>,
> = WindowLocal::new(|| RefCell::new(None));

/// The ids of the pads the page shows now.
async fn shown_pad_ids() -> Vec<String> {
    #[cfg(test)]
    if let Some(pads) = TEST_PADS.cloned() {
        return connected_pad_ids(Some(&pads)).await;
    }
    connected_pad_ids(None).await
}

/// Start the game through PeerParty now, with `pads` controllers (split-screen).
fn start(game_id: String, title: String, mode: PeerPartyMode, pads: usize) {
    let split = mode == PeerPartyMode::Split;
    let starting = if split {
        "state.peerparty.startingSplit"
    } else {
        "state.peerparty.startingGame"
    };
    UI_STORE.toast(
        &tv(starting, translate_vars! { "title" => &title }),
        None,
        None,
    );
    if split {
        LOG.info(format_args!(
            "split-screen for {title}: {pads} controller(s) connected"
        ));
    }
    rt::spawn_detached(async move {
        let options = PeerPartyPlayOptions {
            mode,
            pads: split.then_some(pads as i64),
        };
        let message = match api().play_with_peer_party(&game_id, Some(options)).await {
            Ok(result) if result.ok => return,
            Ok(result) => result.error.map(|error| error.message).unwrap_or_default(),
            Err(err) => {
                LOG.error(format_args!("playWithPeerParty failed: {err}"));
                ipc_error_message(&err)
            }
        };
        let text = if message.is_empty() {
            tv(
                "state.peerparty.startFailed",
                translate_vars! { "title" => &title },
            )
        } else {
            message
        };
        UI_STORE.toast(&text, Some(ToastKind::Error), Some(8000));
    });
}

/// Start the game through PeerParty (the core downloads or updates PeerParty first, then starts the game with it): LAN
/// play, or split-screen with one player per controller connected now (the core makes it 2 at least and the game's
/// maximum at most, and keeps the keyboard and mouse for player 1 when a player has no controller). Chromium shows no
/// pad until a controller button was pressed in this window, so with none shown split-screen first asks for a press
/// ([`wait_for_pads`]).
// PORT-NOTE: the pads are read from the page, which takes a turn, so a split-screen start says so and starts just after
// this returns; LAN play starts at once.
pub fn start_peer_party(game: &Game, mode: Option<PeerPartyMode>) {
    let mode = mode.unwrap_or(PeerPartyMode::Lan);
    if UPGRADES_STORE.with(|s| {
        s.progress
            .get(&game.id)
            .is_some_and(|p| p.state == UpgradeProgressState::Running)
    }) {
        UI_STORE.toast(
            &upgrade_running_message(&LANGUAGE_STORE.get_state().t),
            Some(ToastKind::Error),
            None,
        );
        return;
    }
    let title = display_title(game);
    let game_id = game.id.clone();
    if mode != PeerPartyMode::Split {
        start(game_id, title, mode, 0);
        return;
    }
    rt::spawn_detached(async move {
        let ids = shown_pad_ids().await;
        if !ids.is_empty() {
            start(game_id, title, mode, count_controllers(&ids));
            return;
        }
        if !WAITING_FOR_PADS.with_mut(|waiting| waiting.insert(game_id.clone())) {
            return;
        }
        UI_STORE.toast(
            &t("state.peerparty.pressController"),
            Some(ToastKind::Info),
            Some(6000),
        );
        LOG.info(format_args!(
            "split-screen for {title}: no controller shown yet, waiting for a press"
        ));
        let found = wait_for_pads(WaitForPadsOptions {
            read: Some(Box::new(|| Box::pin(shown_pad_ids()))),
            ..Default::default()
        })
        .await;
        start(game_id.clone(), title, mode, count_controllers(&found));
        WAITING_FOR_PADS.with_mut(|waiting| waiting.remove(&game_id));
    });
}
