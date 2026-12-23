//! Store accounts (ARCHITECTURE.md §4.8): the account line per store shown on the Library Import (Add Games) cards. Fed
//! by get_accounts() on first use and by 'accounts:changed' afterwards. Sign-in, sign-out and import go through here
//! so every screen sees the same pending state ("Finish signing in in the window that opened…"). The port of
//! state/accounts.ts.
//!
//! Importing the module subscribed to 'accounts:changed': [`init`].

use std::cell::Cell;

use playout_shared::api::ApiError;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::translate_vars;
use playout_shared::types::{
    AccountStatus, AccountStatusErrorKind, PlayOutEvent, PlayOutEventName, StoreSourceId,
};

use super::ui::{EventToast, ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::tv;
use crate::lib::log::{create_log, Log};
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("accounts");

#[derive(Debug, Clone, Default)]
pub struct AccountsState {
    /// In STORE_SOURCES order; empty until the first refresh resolved.
    pub accounts: Shared<Vec<AccountStatus>>,
    pub loaded: bool,
    pub error: Option<String>,
    /// The store whose sign-in window is open right now (one at a time).
    pub pending_sign_in: Option<StoreSourceId>,
}

pub static ACCOUNTS_STORE: StoreApi<AccountsState> = create(AccountsState::default);

/// `useAccountsStore(selector)`.
pub fn use_accounts_store<S: PartialEq + 'static>(
    selector: impl Fn(&AccountsState) -> S + 'static,
) -> S {
    ACCOUNTS_STORE.use_select(selector)
}

/// The error toast of a call for `source` that failed.
fn toast_failure(key: &str, source: StoreSourceId, err: &ApiError) {
    UI_STORE.toast(
        &tv(
            key,
            translate_vars! { "store" => store_name(source), "error" => &err.message },
        ),
        Some(ToastKind::Error),
        None,
    );
}

impl StoreApi<AccountsState> {
    pub async fn refresh(&'static self) {
        match api().get_accounts().await {
            Ok(accounts) => self.set_state(|s| {
                s.accounts = Shared::new(accounts);
                s.loaded = true;
                s.error = None;
            }),
            Err(err) => {
                LOG.error(format_args!("getAccounts failed: {err}"));
                let error = err.to_string();
                self.set_state(|s| {
                    s.loaded = true;
                    s.error = Some(error);
                });
            }
        }
    }

    /// Open the store's sign-in window; resolves when it closes. Errors are logged and toasted.
    pub async fn sign_in(&'static self, source: StoreSourceId) {
        if self.with(|s| s.pending_sign_in.is_some()) {
            return;
        }
        self.set_state(|s| s.pending_sign_in = Some(source));
        match api().sign_in(source).await {
            Ok(status) => {
                if status.signed_in {
                    let text = match status.display_name.filter(|name| !name.is_empty()) {
                        Some(name) => tv(
                            "state.accounts.signedInAs",
                            translate_vars! { "store" => store_name(source), "name" => name },
                        ),
                        None => tv(
                            "state.accounts.signedIn",
                            translate_vars! { "store" => store_name(source) },
                        ),
                    };
                    UI_STORE.toast(&text, Some(ToastKind::Success), None);
                }
            }
            Err(err) => {
                LOG.error(format_args!("signIn({source}) failed: {err}"));
                toast_failure("state.accounts.signInFailed", source, &err);
            }
        }
        self.set_state(|s| s.pending_sign_in = None);
    }

    pub async fn sign_out(&'static self, source: StoreSourceId) {
        match api().sign_out(source).await {
            Ok(_) => {
                UI_STORE.toast(
                    &tv(
                        "state.accounts.signedOut",
                        translate_vars! { "store" => store_name(source) },
                    ),
                    None,
                    None,
                );
            }
            Err(err) => {
                LOG.error(format_args!("signOut({source}) failed: {err}"));
                toast_failure("state.accounts.signOutFailed", source, &err);
            }
        }
    }

    /// Re-import the owned library of one signed-in store (the result arrives through 'accounts:changed').
    pub async fn import_owned(&'static self, source: StoreSourceId) {
        match api().import_owned(Some(&[source])).await {
            Ok(result) => {
                // A failure toast comes from the importing -> idle transition below (sign-in imports too); success is
                // silent.
                let failed = result
                    .sources
                    .iter()
                    .filter(|s| s.id == source)
                    .find_map(|s| s.error.as_ref().filter(|error| !error.is_empty()));
                if let Some(error) = failed {
                    LOG.warn(format_args!("import of {source} failed: {error}"));
                }
            }
            Err(err) => {
                LOG.error(format_args!("importOwned({source}) failed: {err}"));
                toast_failure("state.accounts.importFailed", source, &err);
            }
        }
    }
}

/// The store's display name ('Epic Games', 'Battle.net').
pub fn store_name(source: StoreSourceId) -> String {
    STORE_PLATFORMS[&source].name.clone()
}

/// What importing the module did: every account list from the core replaces ours. An import that just ended raises a
/// toast only when it failed: the imports at every start (and after each sign-in or scan) would otherwise announce
/// "Imported N games" for every store each time; the counts show on the store rows of Library > Settings instead. Runs
/// once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::AccountsChanged, |event| {
        let PlayOutEvent::AccountsChanged(accounts) = event else {
            return;
        };
        let previous = ACCOUNTS_STORE.get_state();
        ACCOUNTS_STORE.set_state(|s| {
            s.accounts = Shared::new(accounts.clone());
            s.loaded = true;
            s.error = None;
        });
        for account in accounts {
            // The last row of a store is the one that counts.
            let was_importing = previous
                .accounts
                .iter()
                .rev()
                .find(|before| before.source == account.source)
                .is_some_and(|before| before.importing);
            if !was_importing || account.importing {
                continue;
            }
            if let Some(notice) = import_end_toast(account) {
                UI_STORE.toast(&notice.text, notice.kind, notice.duration_ms);
            }
        }
    });
}

/// The toast for an import that just ended with an error. A store-side problem (its servers are down or limiting
/// requests) is a warning that already names the store and says PlayOut is not at fault; anything else is an
/// "import failed" error.
pub fn import_end_toast(account: &AccountStatus) -> Option<EventToast> {
    let error = account.error.as_ref().filter(|error| !error.is_empty())?;
    if account.error_kind == Some(AccountStatusErrorKind::Store) {
        return Some(EventToast {
            text: error.clone(),
            kind: Some(ToastKind::Warning),
            duration_ms: Some(10_000),
        });
    }
    Some(EventToast {
        text: tv(
            "state.accounts.importEnded",
            translate_vars! { "store" => store_name(account.source), "error" => error },
        ),
        kind: Some(ToastKind::Error),
        duration_ms: None,
    })
}

/// Hook: one store's account status (`None` until loaded).
pub fn use_account(source: StoreSourceId) -> Option<AccountStatus> {
    use_accounts_store(move |s| s.accounts.iter().find(|a| a.source == source).cloned())
}
