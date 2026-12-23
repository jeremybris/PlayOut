//! The port of IgdbRejected.test.tsx.
//!
//! Twitch refused the saved IGDB login: the IGDB row of Settings › Metadata says so (red, with "Check again") until
//! working credentials are saved, and the main window's toast is shown once per run.

#[path = "convert_toggles_tests/api.rs"]
mod api;
#[allow(dead_code)]
#[path = "../../game_detail/game_edit_sheet_tests/page.rs"]
mod page;

use std::sync::Arc;

use dioxus::prelude::*;
use parking_lot::{Mutex, MutexGuard};
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    CredentialService, IgdbCredentials, IgdbLoginStatus, ServiceCredentials, SettingsPatch,
};

use self::api::SpyApi;
use self::page::{page_test, El, Page};
use super::metadata::MetadataSection;
use crate::api_ctx::provide_api;
use crate::input::focus::init_focus;
use crate::state::igdb_login::{
    apply_igdb_login_status, reset_igdb_login_notice, IGDB_LOGIN_STORE,
};
use crate::state::ui::{ToastKind, UI_STORE};
use crate::store::Shared;

fn credentials(client_id: &str, client_secret: &str) -> IgdbCredentials {
    IgdbCredentials {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        ..default_settings().scrapers.igdb
    }
}

/// A window with Settings › Metadata, not rendered yet.
struct Opened {
    page: Page,
    api: Arc<SpyApi>,
    /// What was shown in this run is kept for the whole process, so these tests take turns.
    _turn: MutexGuard<'static, ()>,
}

impl Opened {
    /// `beforeEach`, and what `render(clientId, clientSecret)` will show.
    fn new(client_id: &str, client_secret: &str) -> Self {
        static TURN: Mutex<()> = Mutex::new(());
        let turn = TURN.lock();
        let mut settings = default_settings();
        settings.scrapers.igdb = credentials(client_id, client_secret);
        let settings = Shared::new(settings);
        let api = Arc::new(SpyApi::default());
        let page = Page::new(move || {
            rsx! {
                MetadataSection { settings: settings.clone(), patch: |_: SettingsPatch| {} }
            }
        });
        page.run(|| {
            provide_api(api.clone());
            init_focus();
            reset_igdb_login_notice();
        });
        Self {
            page,
            api,
            _turn: turn,
        }
    }

    async fn render(&mut self) {
        self.page.render();
        self.page.settle().await;
    }

    /// `applyIgdbLoginStatus({ rejected })`.
    fn apply(&self, rejected: bool) {
        self.page
            .run(|| apply_igdb_login_status(&IgdbLoginStatus { rejected }));
    }

    /// `host.querySelector('.igdb-rejected')`.
    fn rejected_row(&self) -> Option<El> {
        self.page.host().class("igdb-rejected")
    }

    /// The toasts shown: their kind and text.
    fn toasts(&self) -> Vec<(ToastKind, String)> {
        self.page.run(|| {
            UI_STORE
                .get_state()
                .toasts
                .iter()
                .map(|toast| (toast.kind, toast.text.clone()))
                .collect()
        })
    }
}

#[test]
fn shows_the_red_status_on_the_igdb_row_while_the_login_is_rejected_and_hides_it_once_lifted() {
    page_test(async {
        let mut opened = Opened::new("cid", "csecret");
        opened.render().await;
        assert!(opened.rejected_row().is_none());
        opened.apply(true);
        opened.page.settle().await;
        let text = opened.rejected_row().expect("the status").text();
        assert!(text.contains("IGDB rejected this login"), "{text}");
        assert!(text.contains("dev.twitch.tv"), "{text}");
        opened.apply(false);
        opened.page.settle().await;
        assert!(opened.rejected_row().is_none());
    });
}

#[test]
fn leaves_the_status_out_while_a_field_is_empty_the_needs_both_note_says_what_is_missing() {
    page_test(async {
        let mut opened = Opened::new("cid", "");
        opened.apply(true);
        opened.render().await;
        assert!(opened.rejected_row().is_none());
    });
}

#[test]
fn checks_the_saved_credentials_again_with_check_again() {
    page_test(async {
        let mut opened = Opened::new("cid", "csecret");
        opened.apply(true);
        opened.render().await;
        let button = opened
            .rejected_row()
            .expect("the status")
            .first(|el| el.tag == "button" && el.text().contains("Check again"));
        assert!(button.is_some());
        opened.page.click(button).await;
        assert!(opened.api.credentials_tested.lock().contains(&(
            CredentialService::Igdb,
            ServiceCredentials::Igdb(credentials("cid", "csecret"))
        )));
    });
}

#[test]
fn shows_the_toast_once_per_run_not_at_every_refusal() {
    page_test(async {
        let opened = Opened::new("cid", "csecret");
        opened.apply(true);
        opened.apply(false);
        opened.apply(true);
        let toasts: Vec<_> = opened
            .toasts()
            .into_iter()
            .filter(|(_, text)| text.contains("IGDB rejected your login"))
            .collect();
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].0, ToastKind::Error);
    });
}

#[test]
fn loads_the_status_at_start_a_refusal_from_the_last_run() {
    page_test(async {
        let mut opened = Opened::new("cid", "csecret");
        opened.page.run(|| {
            crate::rt::spawn_detached(async { IGDB_LOGIN_STORE.load().await });
        });
        opened.page.render();
        // PORT-NOTE: a short wait, not `settle`: nothing takes toasts off here, but the test need not depend on it.
        opened.page.run_for(100).await;
        assert!(opened.page.run(|| IGDB_LOGIN_STORE.get_state().rejected));
        assert_eq!(opened.toasts().len(), 1);
    });
}
