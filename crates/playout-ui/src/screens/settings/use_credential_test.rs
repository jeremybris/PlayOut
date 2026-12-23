//! The check of a metadata service's credentials as they are typed: the port of useCredentialTest.ts.

use std::cell::RefCell;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::translate_vars;
use playout_shared::types::{CredentialCheckStatus, CredentialService, ServiceCredentials};

use super::common::LOG;
use crate::api::client::api;
use crate::i18n::tv;
use crate::lib::credentials::{credentials_ready, credentials_signature, CREDENTIAL_SERVICE_NAMES};
use crate::react::*;
use crate::rt::{self, Timer};
use crate::state::ui::{ToastKind, UI_STORE};
use crate::window_local::WindowLocal;

/// Pause after the last keystroke before the service is asked; a paste is one keystroke.
const TEST_DELAY_MS: u64 = 800;

/// A test that waits for the typing to pause (what the closure `run` of the original held).
struct PendingTest {
    credentials: ServiceCredentials,
    signature: String,
    /// The edit it belongs to (`GroupState::seq` then).
    seq: u64,
}

#[derive(Default)]
struct GroupState {
    timer: Option<Timer>,
    /// Bumped by every edit; a result for an older edit is dropped.
    seq: u64,
    /// The values whose last answer was definite (works / doesn't work): not asked again until they change.
    answered: Option<String>,
    run: Option<PendingTest>,
}

/// Per service, shared by every mount of the Metadata section: Settings shows one section at a time, so a test
/// flushed when the section closes can still be answering when it reopens, and an edit there must overtake it.
static GROUPS: WindowLocal<RefCell<IndexMap<CredentialService, GroupState>>> =
    WindowLocal::new(|| RefCell::new(IndexMap::new()));

/// Change a service's state (made on first use). Nothing may call back into this module from `change`.
fn with_group<R>(service: CredentialService, change: impl FnOnce(&mut GroupState) -> R) -> R {
    GROUPS.with_mut(|groups| change(groups.entry(service).or_default()))
}

/// Whether the edit `seq` of `service` is still its newest one.
fn is_newest(service: CredentialService, seq: u64) -> bool {
    with_group(service, |group| group.seq == seq)
}

/// `group.run?.()`: ask the service about the waiting values, if there are any, and show the answer as a toast.
fn run_pending(service: CredentialService) {
    let Some(PendingTest {
        credentials,
        signature,
        seq,
    }) = with_group(service, |group| group.run.take())
    else {
        return;
    };
    rt::spawn_detached(async move {
        match api().test_credentials(service, credentials).await {
            Ok(result) => {
                if !is_newest(service, seq) {
                    return;
                }
                if result.status != CredentialCheckStatus::Unchecked {
                    with_group(service, |group| group.answered = Some(signature));
                }
                let kind = match result.status {
                    CredentialCheckStatus::Valid => ToastKind::Success,
                    CredentialCheckStatus::Invalid => ToastKind::Error,
                    CredentialCheckStatus::Unchecked => ToastKind::Info,
                };
                UI_STORE.toast(&result.message, Some(kind), None);
            }
            Err(err) => {
                LOG.error(format_args!(
                    "testCredentials({}) failed: {err}",
                    service.as_str()
                ));
                if is_newest(service, seq) {
                    let failed = tv(
                        "settings.credentials.checkFailed",
                        translate_vars! { "service" => CREDENTIAL_SERVICE_NAMES[&service] },
                    );
                    UI_STORE.toast(&failed, Some(ToastKind::Info), None);
                }
            }
        }
    });
}

/// An edit of a service's fields: forget the test that waited and start the pause for these values.
fn credentials_edited(service: CredentialService, credentials: ServiceCredentials) {
    rt::clear_timeout(with_group(service, |group| {
        group.seq += 1;
        group.run = None;
        group.timer.take()
    }));
    if !credentials_ready(service, &credentials) {
        // Cleared or half typed: entering the same values again is a fresh request for an answer.
        with_group(service, |group| group.answered = None);
        return;
    }
    let signature = credentials_signature(&credentials);
    if with_group(service, |group| {
        group.answered.as_deref() == Some(signature.as_str())
    }) {
        return;
    }
    let timer = rt::set_timeout(TEST_DELAY_MS, move || {
        with_group(service, |group| group.timer = None);
        run_pending(service);
    });
    with_group(service, |group| {
        group.run = Some(PendingTest {
            credentials,
            signature,
            seq: group.seq,
        });
        group.timer = Some(timer);
    });
}

/// Test a metadata service's credentials shortly after they are typed or pasted, and show the answer as a toast.
/// Call the returned handler with every edit of a service's fields (`test.call((service, credentials))`); it waits
/// until the fields are complete, asks once per pause, and drops answers that an edit made since has overtaken.
/// Pending tests still run when the Metadata section closes, so a key pasted just before leaving is checked too.
pub fn use_credential_test() -> EventHandler<(CredentialService, ServiceCredentials)> {
    use_unmount(|| {
        let services: Vec<CredentialService> =
            GROUPS.with_ref(|groups| groups.keys().copied().collect());
        for service in services {
            rt::clear_timeout(with_group(service, |group| group.timer.take()));
            run_pending(service);
        }
    });
    use_callback(
        |(service, credentials): (CredentialService, ServiceCredentials)| {
            credentials_edited(service, credentials)
        },
    )
}
