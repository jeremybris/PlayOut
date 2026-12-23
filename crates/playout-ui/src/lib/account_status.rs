//! A store account's status line: the port of lib/accountStatus.ts.

use playout_shared::translate_vars;
use playout_shared::types::AccountStatus;

use crate::i18n::{t, tv};
use crate::lib::format::{days_since, format_date, DateStyle};

/// The argument of [`account_status_text`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AccountStatusTextOptions<'a> {
    /// The store's name ("Epic Games").
    pub name: &'a str,
    /// `None` until the account's status is known.
    pub account: Option<&'a AccountStatus>,
    /// The sign-in window is open.
    pub pending: bool,
}

/// A store account's status line on its Library Import (Add Games) card: "Signed in as … · N games · imported
/// today", "Not signed in", "Installed games only — <reason>", or that the sign-in window is open.
pub fn account_status_text(options: AccountStatusTextOptions<'_>) -> String {
    let AccountStatusTextOptions {
        name,
        account,
        pending,
    } = options;
    if pending {
        return t("lib.account.finishSignIn");
    }
    let Some(account) = account else {
        return t("lib.account.checking");
    };
    if !account.supported {
        return match filled(&account.reason) {
            Some(reason) => tv(
                "lib.account.installedOnly",
                translate_vars! { "reason" => reason },
            ),
            None => tv(
                "lib.account.installedOnlyNoSignIn",
                translate_vars! { "store" => name },
            ),
        };
    }
    if !account.signed_in {
        return t("lib.account.notSignedIn");
    }
    let mut parts = vec![match filled(&account.display_name) {
        Some(name) => tv("lib.account.signedInAs", translate_vars! { "name" => name }),
        None => t("lib.account.signedInAsYou"),
    }];
    if account.importing {
        parts.push(t("lib.account.importing"));
    } else {
        if let Some(count) = account.last_import_count {
            parts.push(tv(
                "lib.account.games",
                translate_vars! { "count" => count },
            ));
        }
        if let Some(at) = filled(&account.last_import_at) {
            parts.push(imported_text(at));
        }
    }
    parts.join(" · ")
}

/// A text that is there and not empty (JS truthiness).
fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// "imported today", "imported yesterday", "imported 3 days ago", else "imported" and the date.
fn imported_text(at: &str) -> String {
    let Some(days) = days_since(Some(at), None) else {
        return tv("lib.account.importedOn", translate_vars! { "date" => "" });
    };
    if days <= 0 {
        return t("lib.account.importedToday");
    }
    if days == 1 {
        return t("lib.account.importedYesterday");
    }
    if days < 7 {
        return tv(
            "lib.account.importedDaysAgo",
            translate_vars! { "count" => days },
        );
    }
    tv(
        "lib.account.importedOn",
        translate_vars! { "date" => format_date(Some(at), Some(DateStyle::Short), None) },
    )
}
