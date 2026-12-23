//! Twitch refused the saved IGDB credentials (the core's scrapers/igdb_login): Settings › Metadata's IGDB row shows it
//! until working ones are saved, and the main window says it once per run (a toast), wherever the user is. Loaded at
//! start (App, after the settings, so the toast is in the user's language) and kept current by 'igdb:login'. The
//! overlay pages load the same bundle and skip the event. The port of state/igdbLogin.ts.

use std::cell::Cell;

use playout_shared::types::{IgdbLoginStatus, PlayOutEvent, PlayOutEventName};

use super::ui::{ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::t;
use crate::lib::log::{create_log, Log};
use crate::lib::overlay_page::is_overlay_page;
use crate::lib::run_flags::{mark_shown_this_run, reset_run_flags, shown_this_run};
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("igdb-login");

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgdbLoginState {
    /// Whether Twitch refused the saved credentials; false until the status arrives.
    pub rejected: bool,
}

pub static IGDB_LOGIN_STORE: StoreApi<IgdbLoginState> = create(IgdbLoginState::default);

/// `useIgdbLoginStore(selector)`.
pub fn use_igdb_login_store<S: PartialEq + 'static>(
    selector: impl Fn(&IgdbLoginState) -> S + 'static,
) -> S {
    IGDB_LOGIN_STORE.use_select(selector)
}

impl StoreApi<IgdbLoginState> {
    pub async fn load(&'static self) {
        match api().get_igdb_login_status().await {
            Ok(status) => apply_igdb_login_status(&status),
            Err(err) => LOG.error(format_args!("getIgdbLoginStatus failed: {err}")),
        }
    }
}

/// This run's toast was shown already (said once per run, not at every refusal, also after the page loaded again).
const NOTICE_KEY: &str = "igdb-rejected";

/// Take a status: store it and, the first time in this run it says "rejected", show the toast.
pub fn apply_igdb_login_status(status: &IgdbLoginStatus) {
    IGDB_LOGIN_STORE.set_state(|s| s.rejected = status.rejected);
    if !status.rejected || shown_this_run(NOTICE_KEY) {
        return;
    }
    mark_shown_this_run(NOTICE_KEY);
    UI_STORE.toast(
        &t("settingsMetadata.igdb.rejectedNotice"),
        Some(ToastKind::Error),
        Some(12_000),
    );
}

/// Tests: forget that the toast was shown.
pub fn reset_igdb_login_notice() {
    reset_run_flags();
}

/// What importing the module did: the main window follows 'igdb:login'. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) || is_overlay_page() {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::IgdbLogin, |event| {
        let PlayOutEvent::IgdbLogin(status) = event else {
            return;
        };
        apply_igdb_login_status(status);
    });
}
