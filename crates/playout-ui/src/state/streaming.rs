//! Streaming in the UI: the host and client status Settings > Streaming shows, the paired hosts' games
//! (host-only games and the hosts that also have one of this PC's games), the running stream and ROM downloads from a
//! host. Kept current by the `streaming:*` events. The port of state/streaming.ts.
//!
//! Importing the module subscribed to those events and 'installs:queue': [`init`].

use std::cell::Cell;
use std::slice;

use indexmap::IndexMap;
use playout_shared::api::ApiError;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, InstallQueueEntry, InstallQueueEntryState, PlayOutEvent, PlayOutEventName,
    RemoteGameInfo, RemoteLibrary, RomDownloadProgress, RomDownloadProgressState, StreamSession,
    StreamSessionState, StreamingIgdbLoginPayload, StreamingLoginsPayload, StreamingStatus,
    StreamingUpdatesPayload,
};

use super::install_queue::rom_download_toast_text;
use super::settings::SETTINGS_STORE;
use super::ui::{show_event_toast, EventToast, Modal, SettingsSection, ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::{t, tv};
use crate::lib::format::format_bytes;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::overlay_page::is_overlay_page;
use crate::lib::streaming::{host_offline_wait, HasRemoteId};
use crate::react::use_memo_with;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("streaming");

#[derive(Debug, Clone, Default)]
pub struct StreamingState {
    pub status: Option<Shared<StreamingStatus>>,
    pub remote: Option<Shared<RemoteLibrary>>,
    /// The last stream event (one stream at a time); the game's page shows "Connecting…" / "Streaming" from it.
    pub session: Option<StreamSession>,
    /// ROM downloads by `remote:` game id; finished and failed ones stay until the next attempt.
    pub downloads: Shared<IndexMap<String, RomDownloadProgress>>,
}

/// The toast of a call that failed: the core's own words, else the text of `fallback`.
fn toast_failure(err: &ApiError, fallback: &str) {
    let message = ipc_error_message(err);
    let text = if message.is_empty() {
        t(fallback)
    } else {
        message
    };
    UI_STORE.toast(&text, Some(ToastKind::Error), None);
}

/// The toast of a game's call that failed: `key` with the game's title and the core's words.
fn toast_game_failure(key: &str, game: &Game, err: &ApiError) {
    let text = tv(
        key,
        translate_vars! {
            "title" => display_title(game),
            "error" => ipc_error_message(err),
        },
    );
    UI_STORE.toast(&text, Some(ToastKind::Error), Some(8000));
}

pub static STREAMING_STORE: StoreApi<StreamingState> = create(StreamingState::default);

/// `useStreamingStore(selector)`.
pub fn use_streaming_store<S: PartialEq + 'static>(
    selector: impl Fn(&StreamingState) -> S + 'static,
) -> S {
    STREAMING_STORE.use_select(selector)
}

impl StoreApi<StreamingState> {
    /// Put a host-only game as the core returned it (an Edit sheet save) in place of its card; 'streaming:library'
    /// follows.
    pub fn apply_remote_game(&'static self, game: Game) {
        self.set_state_if(|s| {
            let Some(remote) = &s.remote else {
                return false;
            };
            if !remote.games.iter().any(|g| g.id == game.id) {
                return false;
            }
            s.remote = Some(remote.updated(|remote| {
                for shown in remote.games.iter_mut().filter(|g| g.id == game.id) {
                    *shown = game.clone();
                }
            }));
            true
        });
    }

    /// Read the status and the remote library (Settings and the library call it once; events keep them current).
    pub async fn load(&'static self) {
        let api = api();
        // The overlay pages show no host games: they never hold a paired host's library (only the main window does).
        let (status, remote) = futures::join!(api.get_streaming_status(), async {
            if is_overlay_page() {
                Ok(None)
            } else {
                api.get_remote_library().await.map(Some)
            }
        });
        match status {
            Ok(status) => self.set_state(|s| s.status = Some(Shared::new(status))),
            Err(err) => LOG.warn(format_args!("getStreamingStatus failed: {err}")),
        }
        match remote {
            Ok(remote) => self.set_state(|s| s.remote = remote.map(Shared::new)),
            Err(err) => LOG.warn(format_args!("getRemoteLibrary failed: {err}")),
        }
    }

    /// Ask every paired host for its games again.
    pub async fn refresh_remote(&'static self) {
        match api().refresh_remote_library().await {
            Ok(remote) => self.set_state(|s| s.remote = Some(Shared::new(remote))),
            Err(err) => {
                LOG.warn(format_args!("refreshRemoteLibrary failed: {err}"));
                toast_failure(&err, "state.streaming.refreshFailed");
            }
        }
    }

    /// Stream a host-only game, or this PC's game from `host_id` (a game both PCs have). Errors are toasted.
    pub async fn stream_game(&'static self, game: &Game, host_id: Option<&str>) {
        // The 'error' session event says why a stream failed; only a failure without one is shown here.
        self.set_state_if(|s| {
            s.session
                .take_if(|session| session.game_id == game.id)
                .is_some()
        });
        let connecting = tv(
            "state.streaming.connecting",
            translate_vars! { "title" => display_title(game) },
        );
        UI_STORE.toast(&connecting, None, None);
        if let Err(err) = api().stream_game(&game.id, host_id).await {
            LOG.warn(format_args!("streamGame failed: {err}"));
            let said = self.with(|s| {
                s.session.as_ref().is_some_and(|session| {
                    session.game_id == game.id && session.state == StreamSessionState::Error
                })
            });
            if !said {
                toast_game_failure("state.streaming.streamFailed", game, &err);
            }
        }
    }

    pub async fn stop_stream(&'static self) {
        if let Err(err) = api().stop_stream().await {
            LOG.warn(format_args!("stopStream failed: {err}"));
            toast_failure(&err, "state.streaming.stopFailed");
        }
    }

    /// Download a host-only ROM game into this PC's ROM folder.
    pub async fn download_rom(&'static self, game: &Game) {
        // No ROM folder yet (the core would refuse): Settings > Library, where it is chosen, instead of an error.
        if rom_folder_missing() {
            UI_STORE.toast(&no_rom_folder_text(), Some(ToastKind::Error), None);
            UI_STORE.open_modal(Modal::Settings {
                section: Some(SettingsSection::Library.as_str().to_string()),
            });
            return;
        }
        self.set_state(|s| s.downloads = without_key(&s.downloads, &game.id));
        match api().download_remote_rom(&game.id).await {
            Ok(()) => {
                // Started from a cover the menu closes at once: say what happened, from the queue as the call left it
                // (its 'installs:queue' event arrives first): it began (the card then shows its progress), it waits
                // for its host to come back online, or it waits in the install queue behind another game. The
                // host-offline news may already be on screen from the download's own event: not said twice.
                let text = rom_download_toast_text(
                    &display_title(game),
                    &game.id,
                    game.remote.as_ref().map(|remote| remote.host_name.as_str()),
                );
                if !UI_STORE.with(|s| s.toasts.iter().any(|toast| toast.text == text)) {
                    UI_STORE.toast(&text, None, None);
                }
            }
            Err(err) => {
                LOG.warn(format_args!("downloadRemoteRom failed: {err}"));
                let said = self.with(|s| {
                    s.downloads
                        .get(&game.id)
                        .is_some_and(|download| download.state == RomDownloadProgressState::Failed)
                });
                if !said {
                    toast_game_failure("state.streaming.downloadFailed", game, &err);
                }
            }
        }
    }

    pub async fn cancel_download(&'static self, game_id: &str) {
        if let Err(err) = api().cancel_remote_rom_download(game_id).await {
            LOG.warn(format_args!("cancelRemoteRomDownload failed: {err}"));
            toast_failure(&err, "state.streaming.cancelFailed");
        }
    }
}

/// What the Download slot says while no ROM folder is set (a ROM download has nowhere to go), in the language shown.
///
/// PORT-NOTE: NO_ROM_FOLDER_TEXT, a variable the original wrote again on every language change; built when it is
/// asked for here, so it needs no listener.
pub fn no_rom_folder_text() -> String {
    t("state.streaming.noRomFolder")
}

/// True once settings are loaded and no ROM folder is set.
pub fn rom_folder_missing() -> bool {
    SETTINGS_STORE.with(|s| {
        s.settings.as_ref().is_some_and(|settings| {
            settings
                .library
                .roms_root
                .as_deref()
                .is_none_or(str::is_empty)
        })
    })
}

fn without_key<T: Clone>(
    record: &Shared<IndexMap<String, T>>,
    key: &str,
) -> Shared<IndexMap<String, T>> {
    if !record.contains_key(key) {
        return record.clone();
    }
    record.updated(|record| {
        record.shift_remove(key);
    })
}

/// A paired host's logins filled the ones this PC had none of (the core's streaming host logins).
pub fn streaming_logins_toast(filled: &StreamingLoginsPayload) -> EventToast {
    EventToast {
        text: tv(
            "state.streaming.logins",
            translate_vars! {
                "host" => &filled.host_name,
                "services" => filled.services.join(", "),
            },
        ),
        kind: Some(ToastKind::Success),
        duration_ms: None,
    }
}

/// A paired PC's IGDB login replaced this PC's (it works, or it is the newest: the core's IGDB login sync).
pub fn streaming_igdb_login_toast(login: &StreamingIgdbLoginPayload) -> EventToast {
    EventToast {
        text: tv(
            "state.streaming.igdbLogin",
            translate_vars! { "pc" => &login.pc_name },
        ),
        kind: Some(ToastKind::Success),
        duration_ms: None,
    }
}

/// A game already on this PC got its missing updates and DLC from a host (the core's background catch-up).
pub fn streaming_updates_toast(updates: &StreamingUpdatesPayload) -> EventToast {
    let error = updates.error.as_deref().filter(|error| !error.is_empty());
    let (text, kind) = match error {
        Some(error) => (
            tv(
                "state.streaming.updatesFailed",
                translate_vars! {
                    "title" => &updates.title,
                    "host" => &updates.host_name,
                    "error" => error,
                },
            ),
            ToastKind::Error,
        ),
        None => (
            tv(
                "state.streaming.updatesFetched",
                translate_vars! {
                    "title" => &updates.title,
                    "host" => &updates.host_name,
                    "count" => updates.files,
                    "size" => format_bytes(updates.bytes),
                },
            ),
            ToastKind::Success,
        ),
    };
    EventToast {
        text,
        kind: Some(kind),
        duration_ms: None,
    }
}

/// `message`, unless there is none or it is empty.
fn message_or(message: Option<&String>, fallback: impl FnOnce() -> String) -> String {
    message
        .filter(|message| !message.is_empty())
        .cloned()
        .unwrap_or_else(fallback)
}

/// A stream that failed on this PC.
pub fn streaming_session_toast(session: &StreamSession) -> Option<EventToast> {
    if session.state != StreamSessionState::Error {
        return None;
    }
    Some(EventToast {
        text: message_or(session.message.as_ref(), || {
            tv(
                "state.streaming.sessionFailed",
                translate_vars! { "host" => &session.host_name },
            )
        }),
        kind: Some(ToastKind::Error),
        duration_ms: Some(8000),
    })
}

/// A ROM download from a host that ended, or waits for its host.
pub fn streaming_download_toast(progress: &RomDownloadProgress) -> Option<EventToast> {
    // A host that went offline mid-download keeps its turn in the install queue ("Waiting for <host>…", retried when
    // it is back): said as news, not as an error.
    if let Some(offline) = host_offline_wait(Some(progress)) {
        return Some(EventToast {
            text: offline,
            kind: Some(ToastKind::Info),
            duration_ms: None,
        });
    }
    let message = progress.message.as_ref();
    match progress.state {
        RomDownloadProgressState::Failed => Some(EventToast {
            text: message_or(message, || t("state.streaming.hostDownloadFailed")),
            kind: Some(ToastKind::Error),
            duration_ms: Some(8000),
        }),
        RomDownloadProgressState::Done => Some(EventToast {
            text: message_or(message, || t("state.streaming.downloaded")),
            kind: Some(ToastKind::Success),
            duration_ms: None,
        }),
        _ => None,
    }
}

/// 'installs:queue': the downloads that no longer wait for anything leave the store.
fn drop_gone_downloads(entries: &[InstallQueueEntry]) {
    // A ROM waiting for its offline host that left the queue (removed by the user, its host unpaired) is no longer
    // waiting: its "Waiting for <host>…" goes, so the game offers Download again rather than a stale failure + Retry.
    // Nor is one the core still lists but no longer holds back (no waiting_for: its host answered again): it just
    // waits its turn, and the old "Waiting for <host>…" must not stay on screen while another game downloads.
    let is_gone = |id: &str, download: &RomDownloadProgress| {
        // The last entry of an id counts, as in the original's Map.
        let entry = entries.iter().rfind(|entry| entry.game_id == id);
        // A paused download whose game left the queue (removed by the user, its host unpaired) is gone too.
        if download.state == RomDownloadProgressState::Paused {
            return entry.is_none();
        }
        if host_offline_wait(Some(download)).is_none() {
            return false;
        }
        entry.is_none_or(|entry| {
            entry.state == InstallQueueEntryState::Waiting
                && entry.waiting_for.as_deref().is_none_or(str::is_empty)
        })
    };
    STREAMING_STORE.set_state_if(|s| {
        if !s.downloads.iter().any(|(id, d)| is_gone(id, d)) {
            return false;
        }
        s.downloads = s
            .downloads
            .updated(|downloads| downloads.retain(|id, d| !is_gone(id, d)));
        true
    });
}

/// What importing the module did: the core's streaming events go into the store and are toasted. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::StreamingLogins, |event| {
        let PlayOutEvent::StreamingLogins(filled) = event else {
            return;
        };
        show_event_toast(Some(streaming_logins_toast(filled)));
    });
    let _ = api_ctx::on(PlayOutEventName::StreamingIgdbLogin, |event| {
        let PlayOutEvent::StreamingIgdbLogin(login) = event else {
            return;
        };
        show_event_toast(Some(streaming_igdb_login_toast(login)));
    });
    let _ = api_ctx::on(PlayOutEventName::StreamingUpdates, |event| {
        let PlayOutEvent::StreamingUpdates(updates) = event else {
            return;
        };
        show_event_toast(Some(streaming_updates_toast(updates)));
    });
    let _ = api_ctx::on(PlayOutEventName::StreamingStatus, |event| {
        let PlayOutEvent::StreamingStatus(status) = event else {
            return;
        };
        let before = STREAMING_STORE.get_state().status.clone();
        STREAMING_STORE.set_state(|s| s.status = Some(Shared::new(status.clone())));
        // The host side: the PIN just disappears when the other PC pairs, and the new row may be off-screen.
        let Some(before) = before else {
            return;
        };
        for client in &status.host.clients {
            if !before.host.clients.iter().any(|c| c.id == client.id) {
                let text = tv(
                    "state.streaming.paired",
                    translate_vars! { "name" => &client.name },
                );
                UI_STORE.toast(&text, Some(ToastKind::Success), None);
            }
        }
    });
    // Not on the overlay pages (the overlay window, the in-game page): this module runs there too, and a paired host's
    // whole library would otherwise be kept again in each of them.
    let _ = api_ctx::on(PlayOutEventName::StreamingLibrary, |event| {
        let PlayOutEvent::StreamingLibrary(remote) = event else {
            return;
        };
        if is_overlay_page() {
            return;
        }
        STREAMING_STORE.set_state(|s| s.remote = Some(Shared::new(remote.clone())));
    });
    let _ = api_ctx::on(PlayOutEventName::StreamingSession, |event| {
        let PlayOutEvent::StreamingSession(session) = event else {
            return;
        };
        STREAMING_STORE.set_state(|s| s.session = Some(session.clone()));
        show_event_toast(streaming_session_toast(session));
    });
    let _ = api_ctx::on(PlayOutEventName::StreamingDownload, |event| {
        let PlayOutEvent::StreamingDownload(progress) = event else {
            return;
        };
        // A paused one (pause_install) stays with what it reached, said by the queue (no toast): it continues when
        // resumed.
        STREAMING_STORE.set_state(|s| {
            // A cancelled download leaves nothing to show; the game offers Download again.
            s.downloads = if progress.state == RomDownloadProgressState::Cancelled {
                without_key(&s.downloads, &progress.game_id)
            } else {
                s.downloads.updated(|downloads| {
                    downloads.insert(progress.game_id.clone(), progress.clone());
                })
            };
        });
        show_event_toast(streaming_download_toast(progress));
    });
    let _ = api_ctx::on(PlayOutEventName::InstallsQueue, |event| {
        let PlayOutEvent::InstallsQueue(entries) = event else {
            return;
        };
        drop_gone_downloads(entries);
    });
}

/// The hosts a game can be streamed (or downloaded) from: for this PC's own game the hosts that also have it, for a
/// host-only game its own host.
pub fn remote_for<'a>(remote: Option<&'a RemoteLibrary>, game_id: &str) -> &'a [RemoteGameInfo] {
    let Some(remote) = remote else {
        return &[];
    };
    if let Some(also) = remote
        .also_on_host
        .get(game_id)
        .filter(|also| !also.is_empty())
    {
        return also;
    }
    remote
        .games
        .iter()
        .find(|game| game.id == game_id)
        .and_then(|game| game.remote.as_ref())
        .map_or(&[], slice::from_ref)
}

/// Hook: [`remote_for`] the library as it is now.
pub fn use_remote_for(game_id: &str) -> Vec<RemoteGameInfo> {
    let remote = use_streaming_store(|s| s.remote.clone());
    // Memoized on the library so it is searched again only when the library changes.
    use_memo_with((remote, game_id.to_string()), |(remote, game_id)| {
        remote_for(remote.as_deref(), game_id).to_vec()
    })
}

/// Hook: the stream of this game (any state, 'ended' and 'error' included), or `None` when another game or none
/// streams.
pub fn use_stream_session(game_id: Option<&str>) -> Option<StreamSession> {
    let game_id = game_id.map(str::to_string);
    use_streaming_store(move |s| {
        s.session
            .as_ref()
            .filter(|session| Some(&session.game_id) == game_id.as_ref())
            .cloned()
    })
}

/// Hook: the ROM download of this game, if any.
pub fn use_rom_download(game_id: Option<&str>) -> Option<RomDownloadProgress> {
    let game_id = game_id.filter(|id| !id.is_empty()).map(str::to_string);
    use_streaming_store(move |s| game_id.as_ref().and_then(|id| s.downloads.get(id)).cloned())
}

/// A recompilation-only game's original on a paired PC ([`use_recomp_sources`]).
#[derive(Debug, Clone, PartialEq)]
pub struct RecompSource {
    /// The `remote:` id its download and queue place go by.
    pub remote_id: String,
    pub info: RemoteGameInfo,
}

impl HasRemoteId for RecompSource {
    fn remote_id(&self) -> &str {
        &self.remote_id
    }
}

/// Hook: a recompilation-only game's original on the paired PCs (RemoteLibrary.recomp_sources), each with the
/// `remote:` id its download and queue place go by. Empty when no paired PC has it.
pub fn use_recomp_sources(game_id: Option<&str>) -> Vec<RecompSource> {
    let game_id = game_id.filter(|id| !id.is_empty()).map(str::to_string);
    let sources = use_streaming_store(move |s| {
        s.remote
            .as_ref()?
            .recomp_sources
            .as_ref()?
            .get(game_id.as_ref()?)
            .cloned()
    });
    sources
        .unwrap_or_default()
        .into_iter()
        .map(|info| RecompSource {
            remote_id: recomp_source_remote_id(&info),
            info,
        })
        .collect()
}

/// The `remote:` id a recompilation source's download and queue place go by.
pub fn recomp_source_remote_id(info: &RemoteGameInfo) -> String {
    format!("remote:{}:{}", info.host_id, info.host_game_id)
}
