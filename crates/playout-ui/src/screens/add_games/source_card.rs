//! One store's card in the Add Games grid: the port of AddGames/SourceCard.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::{
    AccountStatus, AccountStatusErrorKind, Platform, ScanProgress, ScanProgressPhase, SourceStatus,
};

use crate::components::button::{Button, ButtonVariant};
use crate::components::platform_badge::{PlatformBadge, PlatformBadgeSize};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::{ExternalLink, LogIn, LogOut, RefreshCw};
use crate::lib::account_status::{account_status_text, AccountStatusTextOptions};
use crate::lib::format::format_relative_day;

use super::keys::{account_focus_key, AccountControl};

#[derive(Props, Clone, PartialEq)]
pub struct SourceCardProps {
    pub source: SourceStatus,
    /// Platform row for the badge (falls back to the source id's glyph).
    #[props(default)]
    pub platform: Option<Platform>,
    /// Latest 'scan:progress' event for this source while a scan runs.
    #[props(default)]
    pub progress: Option<ScanProgress>,
    /// This source is being scanned right now.
    pub scanning: bool,
    /// Last error from scanning this source (shown inline under the status).
    #[props(default)]
    pub error: Option<String>,
    pub on_scan: EventHandler<()>,
    /// Open the store client's download page (shown instead of Scan when the client is missing).
    pub on_install: EventHandler<()>,
    /// The store's account (ARCHITECTURE.md §6.1): its status line and a Sign in or Sign out button on the card.
    /// `None` for a store PlayOut has no account support for, or while the account list loads.
    #[props(default)]
    pub account: Option<AccountStatus>,
    /// The sign-in window for this store is open.
    #[props(default)]
    pub signing_in: bool,
    #[props(default)]
    pub on_sign_in: Option<EventHandler<()>>,
    #[props(default)]
    pub on_sign_out: Option<EventHandler<()>>,
}

/// A text that is there and not empty (JS truthiness).
fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// Live status text for a scan in flight.
fn progress_text(progress: &ScanProgress, t: &T) -> String {
    let found = progress.found;
    match progress.phase {
        ScanProgressPhase::Detecting => t.t("addGames.source.detectingClient"),
        ScanProgressPhase::Scanning => match filled(&progress.message) {
            Some(message) => t.tv(
                "addGames.source.foundWithMessage",
                translate_vars! { "found" => found, "message" => message },
            ),
            None => t.tv(
                "addGames.source.foundRunning",
                translate_vars! { "found" => found },
            ),
        },
        ScanProgressPhase::Done => progress.message.clone().unwrap_or_else(|| {
            t.tv(
                "addGames.source.found",
                translate_vars! { "found" => found },
            )
        }),
        ScanProgressPhase::Error => progress
            .message
            .clone()
            .unwrap_or_else(|| t.t("addGames.source.scanFailed")),
    }
}

/// The live "N found · Title" line shown on a card while its scan runs.
#[component]
pub fn ScanLiveText(#[props(default)] progress: Option<ScanProgress>) -> Element {
    let t = use_t();
    let failed = progress
        .as_ref()
        .is_some_and(|progress| progress.phase == ScanProgressPhase::Error);
    let text = match &progress {
        Some(progress) => progress_text(progress, &t),
        None => t.t("addGames.source.startingScan"),
    };
    rsx! {
        span {
            class: cx!("srccard__live", failed.then_some("srccard__live--error")),
            aria_live: "polite",
            "{text}"
        }
    }
}

/// One store in the Add Games grid: badge, name and detection status with the Scan button (or an
/// Install link when the client is missing) in the head row; client path, game count and last scan
/// below. Scan progress streams in through `progress`.
#[component]
pub fn SourceCard(props: SourceCardProps) -> Element {
    let SourceCardProps {
        source,
        platform,
        progress,
        scanning,
        error,
        on_scan,
        on_install,
        account,
        signing_in,
        on_sign_in,
        on_sign_out,
    } = props;
    let t = use_t();
    let installed = source.client.installed;
    let name = source.name.as_str();
    let last_scan = filled(&source.last_scan_at)
        .map(|at| format_relative_day(Some(at), None, None))
        .filter(|when| !when.is_empty());
    let mut summary: Vec<String> = Vec::new();
    if source.game_count > 0 {
        summary.push(t.tv(
            "addGames.games",
            translate_vars! { "count" => source.game_count },
        ));
    }
    summary.push(match last_scan {
        Some(when) => t.tv(
            "addGames.source.lastScan",
            translate_vars! { "when" => when.to_lowercase() },
        ),
        None => t.t("addGames.source.notScanned"),
    });
    if !source.enabled {
        summary.push(t.t("addGames.source.disabled"));
    }
    summary.retain(|part| !part.is_empty());
    let summary = capitalize(&summary.join(" · "));
    let mut client_text = source
        .client
        .path
        .clone()
        .unwrap_or_else(|| t.t("addGames.source.clientDetected"));
    if let Some(version) = filled(&source.client.version) {
        client_text.push_str(&format!(" · v{version}"));
    }

    let badge_icon = platform.is_none().then(|| source.id.as_str().to_string());
    let status = if installed {
        t.t("addGames.source.detected")
    } else {
        t.t("addGames.source.notInstalled")
    };
    let scan_label = if scanning {
        t.t("addGames.source.scanning")
    } else {
        t.t("addGames.source.scan")
    };
    let scan_icon = if scanning {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { RefreshCw {} }
    };
    let error = error.filter(|error| !error.is_empty());
    let last_error = filled(&source.error).filter(|_| error.is_none() && !scanning);

    rsx! {
        article {
            class: cx!(
                "srccard",
                (!installed).then_some("srccard--missing"),
                scanning.then_some("srccard--scanning")
            ),
            aria_label: "{name}",
            "aria-busy": scanning.then_some("true"),
            header { class: "srccard__head",
                PlatformBadge {
                    platform,
                    icon: badge_icon,
                    name: source.name.clone(),
                    size: PlatformBadgeSize::Lg,
                }
                div { class: "srccard__titles",
                    span { class: "srccard__name", "{name}" }
                    span {
                        class: cx!("srccard__status", installed.then_some("srccard__status--ok")),
                        "{status}"
                    }
                }
                if installed {
                    Button {
                        focus_key: format!("addgames:scan:{}", source.id.as_str()),
                        icon: scan_icon,
                        on_press: on_scan,
                        aria_label: t.tv("addGames.source.scanLabel", translate_vars! { "name" => name }),
                        class: "srccard__action",
                        "{scan_label}"
                    }
                } else {
                    Button {
                        focus_key: format!("addgames:install:{}", source.id.as_str()),
                        icon: rsx! { ExternalLink {} },
                        on_press: on_install,
                        aria_label: t.tv("addGames.source.downloadLabel", translate_vars! { "name" => name }),
                        class: "srccard__action",
                        {t.tv("addGames.source.get", translate_vars! { "name" => name })}
                    }
                }
            }
            div { class: "srccard__info",
                // One line: the games and last scan, then the client (its full path is the tooltip), so the card has
                // room for its account line and the store, ROM and PC cards fit the modal without scrolling.
                if installed && scanning {
                    ScanLiveText { progress }
                } else if installed {
                    span { class: "srccard__path", title: "{client_text}", "{summary} · {client_text}" }
                } else {
                    span { {t.tv("addGames.source.installHint", translate_vars! { "name" => name })} }
                }
                if let Some(error) = &error {
                    span { class: "srccard__error", "{error}" }
                }
                if let Some(last_error) = last_error {
                    span { class: "srccard__error",
                        {t.tv("addGames.source.lastScanError", translate_vars! { "error" => last_error })}
                    }
                }
            }
            if let Some(account) = account {
                AccountRow {
                    source_id: source.id.as_str().to_string(),
                    name: source.name.clone(),
                    account,
                    signing_in,
                    on_sign_in,
                    on_sign_out,
                }
            }
        }
    }
}

/// The card's account line: what the account is (signed in as …, not signed in, installed games only) and its Sign in
/// or Sign out button. Signing in imports the games the account owns (they show greyed out until installed), and
/// every scan of the store imports them again, so there is no separate import button. An account signed in through
/// Settings > Metadata (Steam's Web API key) has no Sign out: the line says where the key lives.
#[component]
fn AccountRow(
    source_id: String,
    name: String,
    account: AccountStatus,
    signing_in: bool,
    #[props(default)] on_sign_in: Option<EventHandler<()>>,
    #[props(default)] on_sign_out: Option<EventHandler<()>>,
) -> Element {
    let t = use_t();
    let signed_in = account.supported && account.signed_in;
    let via_settings = account.via_settings == Some(true);
    let status = account_status_text(AccountStatusTextOptions {
        name: &name,
        account: Some(&account),
        pending: signing_in,
    });
    let error = filled(&account.error).filter(|_| !signing_in);
    let sign_in_icon = if signing_in {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { LogIn {} }
    };
    let sign_in_text = if signing_in {
        t.t("addGames.source.signingIn")
    } else {
        t.t("addGames.source.signIn")
    };
    rsx! {
        div {
            class: cx!(
                "srccard__account",
                (!account.supported).then_some("srccard__account--none")
            ),
            span {
                class: cx!("srccard__account-status", signed_in.then_some("srccard__status--ok")),
                title: "{status}",
                aria_live: "polite",
                "{status}"
            }
            if let Some(error) = error {
                span {
                    class: cx!(
                        "srccard__error",
                        (account.error_kind == Some(AccountStatusErrorKind::Store))
                            .then_some("srccard__error--notice")
                    ),
                    "{error}"
                }
            }
            if signed_in && via_settings {
                span { class: "srccard__account-hint", {t.t("addGames.source.keyInSettings")} }
            } else if signed_in {
                Button {
                    focus_key: account_focus_key(&source_id, AccountControl::Signout),
                    icon: rsx! { LogOut {} },
                    disabled: account.importing,
                    on_press: on_sign_out,
                    class: "srccard__account-btn",
                    aria_label: t.tv("addGames.source.signOutLabel", translate_vars! { "name" => name.as_str() }),
                    {t.t("addGames.source.signOut")}
                }
            } else if account.supported {
                Button {
                    focus_key: account_focus_key(&source_id, AccountControl::Signin),
                    variant: ButtonVariant::Primary,
                    icon: sign_in_icon,
                    disabled: signing_in,
                    on_press: on_sign_in,
                    class: "srccard__account-btn",
                    aria_label: t.tv("addGames.source.signInLabel", translate_vars! { "name" => name.as_str() }),
                    "{sign_in_text}"
                }
            }
        }
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
