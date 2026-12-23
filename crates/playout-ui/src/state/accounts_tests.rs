//! The port of accounts.test.ts.

use playout_shared::types::{AccountStatus, AccountStatusErrorKind, PlayOutEvent, StoreSourceId};

use super::accounts::{self, import_end_toast};
use super::install_queue_tests::api::TestApi;
use super::ui::{EventToast, ToastKind, UI_STORE};
use crate::testing::ui_test;

const OUTAGE: &str = "Steam's servers are not responding right now (HTTP 502 Bad Gateway). This is a problem on Steam's side, not in PlayOut. Your Steam games are unchanged; PlayOut will try again in 10 minutes.";

fn row() -> AccountStatus {
    AccountStatus {
        source: StoreSourceId::Steam,
        supported: true,
        reason: None,
        signed_in: true,
        display_name: None,
        last_import_at: None,
        last_import_count: None,
        importing: false,
        via_settings: None,
        error: None,
        error_kind: None,
    }
}

fn outage() -> AccountStatus {
    AccountStatus {
        error: Some(OUTAGE.to_string()),
        error_kind: Some(AccountStatusErrorKind::Store),
        ..row()
    }
}

// describe('importEndToast')

#[test]
fn shows_a_store_side_failure_as_a_warning_in_its_own_words() {
    ui_test(async {
        assert_eq!(
            import_end_toast(&outage()),
            Some(EventToast {
                text: OUTAGE.to_string(),
                kind: Some(ToastKind::Warning),
                duration_ms: Some(10_000),
            })
        );
    });
}

#[test]
fn keeps_import_failed_errors_for_everything_else() {
    ui_test(async {
        assert_eq!(
            import_end_toast(&AccountStatus {
                error: Some("Import failed: invalid JSON from x".to_string()),
                ..row()
            }),
            Some(EventToast {
                text: "Steam import failed: Import failed: invalid JSON from x".to_string(),
                kind: Some(ToastKind::Error),
                duration_ms: None,
            })
        );
        assert_eq!(import_end_toast(&row()), None);
    });
}

// describe('accounts:changed')

#[test]
fn raises_the_outage_notice_once_the_import_ends() {
    ui_test(async {
        let api = TestApi::provide();
        accounts::init();
        api.emit(PlayOutEvent::AccountsChanged(vec![AccountStatus {
            importing: true,
            ..row()
        }]));
        api.emit(PlayOutEvent::AccountsChanged(vec![outage()]));
        let toasts = &UI_STORE.get_state().toasts;
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].text, OUTAGE);
        assert_eq!(toasts[0].kind, ToastKind::Warning);
        assert!(!toasts[0].text.to_lowercase().contains("import failed"));
    });
}
