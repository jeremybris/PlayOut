//! The port of accountStatus.test.ts.

use playout_shared::types::{AccountStatus, StoreSourceId};

use super::account_status::{account_status_text, AccountStatusTextOptions};
use crate::testing::ui_test;

fn account() -> AccountStatus {
    AccountStatus {
        source: StoreSourceId::Epic,
        supported: true,
        reason: None,
        signed_in: false,
        display_name: None,
        last_import_at: None,
        last_import_count: None,
        importing: false,
        via_settings: None,
        error: None,
        error_kind: None,
    }
}

fn text(name: &str, account: Option<&AccountStatus>, pending: bool) -> String {
    account_status_text(AccountStatusTextOptions {
        name,
        account,
        pending,
    })
}

#[test]
fn says_what_the_account_on_a_library_import_card_is() {
    ui_test(async {
        assert_eq!(text("Epic Games", None, false), "Checking your account…");
        assert_eq!(text("Epic Games", Some(&account()), false), "Not signed in");
        assert_eq!(
            text("Epic Games", Some(&account()), true),
            "Finish signing in in the window that opened…"
        );
        let signed_in = AccountStatus {
            signed_in: true,
            display_name: Some("Jeremy".to_string()),
            last_import_count: Some(3),
            ..account()
        };
        assert_eq!(
            text("Epic Games", Some(&signed_in), false),
            "Signed in as Jeremy · 3 games"
        );
        let importing = AccountStatus {
            signed_in: true,
            display_name: Some("Jeremy".to_string()),
            importing: true,
            ..account()
        };
        assert_eq!(
            text("Epic Games", Some(&importing), false),
            "Signed in as Jeremy · importing your library…"
        );
        let unsupported = AccountStatus {
            supported: false,
            reason: Some("no sign-in".to_string()),
            ..account()
        };
        assert_eq!(
            text("Ubisoft Connect", Some(&unsupported), false),
            "Installed games only — no sign-in"
        );
    });
}
