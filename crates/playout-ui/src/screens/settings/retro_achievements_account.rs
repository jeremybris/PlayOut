//! The RetroAchievements account of Settings > Emulators: the port of RetroAchievementsAccount.tsx.

use dioxus::prelude::*;
use futures::channel::oneshot;
use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_locale_core::Locale;
use playout_shared::translate_vars;
use playout_shared::types::{
    RetroAchievementsStatus, RetroAchievementsStatusState, RetroachievementsCredentials,
    ScrapersSettingsPatch, SettingsPatch,
};

use super::common::{fk, use_debounced_patch, LOG};
use super::secret_field::SecretField;
use crate::api::client::api;
use crate::assets::media_url;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::i18n::{use_t, T};
use crate::icons::{ExternalLink, LogOut, RefreshCw, Trophy};
use crate::input::focus::{set_focus, Direction};
use crate::lib::format::intl::system_locale;
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::state::retroachievements::{
    announce, announce_next_retro_answer, claim_retro_answer, retro_signed_in,
    use_retro_achievements_status,
};
use crate::state::ui::{SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::Emulators;
const KEY_URL: &str = "https://retroachievements.org/settings";

fn link_key() -> String {
    fk(SECTION, "ra:link")
}

fn sign_out_key() -> String {
    fk(SECTION, "ra:signout")
}

type Credentials = RetroachievementsCredentials;

/// What the main process compares.
fn trimmed(c: &Credentials) -> (String, String) {
    (
        c.username.trim().to_lowercase(),
        c.api_key.trim().to_string(),
    )
}

/// The patch that saves both fields.
fn credentials_patch(credentials: Credentials) -> SettingsPatch {
    SettingsPatch {
        scrapers: Some(ScrapersSettingsPatch {
            retroachievements: Some(credentials),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// `value.toLocaleString()`: the number grouped as the system's language writes it.
fn to_locale_string(value: i64) -> String {
    system_locale()
        .parse::<Locale>()
        .ok()
        .and_then(|locale| DecimalFormatter::try_new(locale.into(), Default::default()).ok())
        .map_or_else(
            || value.to_string(),
            |formatter| formatter.format(&Decimal::from(value)).to_string(),
        )
}

fn describe(status: Option<&RetroAchievementsStatus>, t: &T) -> String {
    use RetroAchievementsStatusState as State;
    let Some(status) = status else {
        return t.t("settings.retroAchievements.checking");
    };
    match status.state {
        State::SignedOut => t.t("settings.retroAchievements.signedOut"),
        State::Checking => match status.user.as_deref().filter(|user| !user.is_empty()) {
            Some(user) => t.tv(
                "settings.retroAchievements.syncing",
                translate_vars! { "user" => user },
            ),
            None => t.t("settings.retroAchievements.checking"),
        },
        State::Invalid | State::Error => status
            .message
            .clone()
            .unwrap_or_else(|| t.t("settings.retroAchievements.notSignedIn")),
        State::SignedIn => {
            let mut parts = vec![t.tv(
                "settings.retroAchievements.signedInAs",
                translate_vars! { "user" => status.user.as_deref().unwrap_or("") },
            )];
            if let Some(points) = status.points {
                parts.push(t.tv(
                    "settings.retroAchievements.points",
                    translate_vars! { "points" => to_locale_string(points) },
                ));
            }
            if let Some(roms) = status.roms {
                parts.push(t.tv(
                    "settings.retroAchievements.recognised",
                    translate_vars! { "matched" => status.matched.unwrap_or(0), "count" => roms },
                ));
            }
            // The status message is main's own sentence (main translates it): appended after the facts.
            let mut text = parts.join(" · ");
            if let Some(message) = status.message.as_deref().filter(|m| !m.is_empty()) {
                text.push_str(". ");
                text.push_str(message);
            }
            text
        }
    }
}

fn open_key_page(t: &T) {
    let t = t.clone();
    rt::spawn_detached(async move {
        if let Err(err) = api().open_external(KEY_URL).await {
            LOG.error(format_args!("openExternal failed: {err}"));
            let text = t.t("settings.retroAchievements.openLinkFailed");
            UI_STORE.toast(&text, Some(ToastKind::Error), None);
        }
    });
}

/// Sync every ROM's counts and tell the player how it went.
async fn sync_account(t: T) {
    match api().sync_retro_achievements().await {
        Ok(result) => {
            let noted = result.message.as_deref().is_some_and(|m| !m.is_empty());
            if result.state == RetroAchievementsStatusState::SignedIn && !noted {
                let text = t.tv(
                    "settings.retroAchievements.synced",
                    translate_vars! {
                        "matched" => result.matched.unwrap_or(0),
                        "count" => result.roms.unwrap_or(0),
                    },
                );
                UI_STORE.toast(&text, Some(ToastKind::Success), None);
            } else {
                announce(&result);
            }
        }
        Err(err) => {
            LOG.error(format_args!("syncRetroAchievements failed: {err}"));
            let text = t.t("settings.retroAchievements.syncFailed");
            UI_STORE.toast(&text, Some(ToastKind::Error), None);
        }
    }
}

/// RetroAchievements sign-in for Settings > Emulators: username + Web API key, the account's state, Sync now and
/// Sign out. The main process checks the account once the typing settles and syncs every ROM's counts; the
/// answer to an edit shows as a notification (state/retroachievements.rs), like the key checks in Settings >
/// Metadata, even when the section has closed by then.
#[component]
pub fn RetroAchievementsAccount(credentials: Credentials) -> Element {
    let t = use_t();
    let debounced = use_debounced_patch(None);
    let status = use_retro_achievements_status();
    // One draft for both fields, so two edits inside the debounce window both survive. Adopted by value: another
    // section's save hands back an equal but new object, which must not undo a field typed a moment ago.
    let mut draft = use_ref({
        let credentials = credentials.clone();
        move || credentials
    });
    use_effect_with(credentials.clone(), move |credentials| {
        draft.set(credentials.clone());
    });
    let mut syncing = use_signal(|| false);

    let edit = use_callback(move |next: Credentials| {
        let changed = trimmed(&next) != trimmed(&draft.read());
        draft.set(next.clone());
        // Only a change the main process will see (it compares trimmed values) gets an answer to announce.
        if changed && !next.username.trim().is_empty() && !next.api_key.trim().is_empty() {
            announce_next_retro_answer();
        }
        debounced.call(credentials_patch(next));
    });

    // PORT-NOTE: the sync and what it tells go on when the section closes (the original's promise did); the button's
    // state is a task of the component.
    let sync_now = {
        let t = t.clone();
        move |_: ()| {
            syncing.set(true);
            claim_retro_answer();
            let (tell, told) = oneshot::channel::<()>();
            let t = t.clone();
            rt::spawn_detached(async move {
                sync_account(t).await;
                let _ = tell.send(());
            });
            spawn(async move {
                let _ = told.await;
                syncing.set(false);
            });
        }
    };

    let sign_out = {
        let t = t.clone();
        move |_: ()| {
            let empty = Credentials {
                username: String::new(),
                api_key: String::new(),
            };
            draft.set(empty.clone());
            debounced.call(credentials_patch(empty));
            let text = t.t("settings.retroAchievements.signedOutToast");
            UI_STORE.toast(&text, Some(ToastKind::Info), None);
        }
    };

    let signed_in = retro_signed_in(status.as_ref());
    let state = status.as_ref().map(|status| status.state);
    let avatar = status
        .as_ref()
        .and_then(|status| status.avatar.clone())
        .filter(|avatar| signed_in && !avatar.is_empty());
    let has_credentials =
        !credentials.username.trim().is_empty() || !credentials.api_key.trim().is_empty();
    // Up from a field: the account row's Sign out when it can take focus, else the narrow key link, which the focus
    // engine would not find on its own.
    let up_from_field = use_callback(move |direction: Direction| {
        if direction != Direction::Up {
            return true;
        }
        set_focus(&if has_credentials {
            sign_out_key()
        } else {
            link_key()
        });
        false
    });

    rsx! {
        div { class: "section",
            div { class: "credential-title",
                div { class: "section__title", "RetroAchievements" }
                Button {
                    focus_key: link_key(),
                    variant: ButtonVariant::Ghost,
                    icon_right: rsx! { ExternalLink {} },
                    on_press: {
                        let t = t.clone();
                        move |_| open_key_page(&t)
                    },
                    aria_label: t.t("settings.retroAchievements.keyLinkLabel"),
                    {t.t("settings.retroAchievements.keyLink")}
                }
            }
            p { class: "settings-note", {t.t("settings.retroAchievements.note")} }
            div { class: "settings-card",
                div { class: "settings-row",
                    if let Some(avatar) = avatar {
                        img { class: "ra-account__avatar", src: media_url(&avatar), alt: "" }
                    } else {
                        span { class: "control__icon", Trophy {} }
                    }
                    div { class: "settings-row__text",
                        span { class: "settings-row__label",
                            {t.t("settings.retroAchievements.account")}
                            if signed_in {
                                Chip { accent: true, class: "settings-row__chip",
                                    {t.t("settings.retroAchievements.signedIn")}
                                }
                            } else if state == Some(RetroAchievementsStatusState::Invalid) {
                                Chip { class: "settings-row__chip settings-row__chip--warn",
                                    {t.t("settings.retroAchievements.notWorking")}
                                }
                            }
                        }
                        span { class: "settings-row__value", aria_live: "polite",
                            {describe(status.as_ref(), &t)}
                        }
                    }
                    div { class: "settings-row__actions",
                        Button {
                            focus_key: fk(SECTION, "ra:sync"),
                            icon: rsx! { RefreshCw {} },
                            disabled: !signed_in || syncing()
                                || state == Some(RetroAchievementsStatusState::Checking),
                            on_press: sync_now,
                            {t.t("settings.retroAchievements.syncNow")}
                        }
                        Button {
                            focus_key: sign_out_key(),
                            variant: ButtonVariant::Ghost,
                            icon: rsx! { LogOut {} },
                            disabled: !has_credentials,
                            on_press: sign_out,
                            {t.t("settings.retroAchievements.signOut")}
                        }
                    }
                }
            }
            div { class: "settings-grid",
                SecretField {
                    focus_key: fk(SECTION, "ra:user"),
                    on_arrow_press: up_from_field,
                    label: t.t("settings.retroAchievements.username"),
                    plain: true,
                    value: credentials.username.clone(),
                    on_change: move |username: String| {
                        let api_key = draft.read().api_key.clone();
                        edit.call(Credentials { username, api_key });
                    },
                }
                SecretField {
                    focus_key: fk(SECTION, "ra:key"),
                    on_arrow_press: up_from_field,
                    label: t.t("settings.retroAchievements.apiKey"),
                    value: credentials.api_key.clone(),
                    on_change: move |api_key: String| {
                        let username = draft.read().username.clone();
                        edit.call(Credentials { username, api_key });
                    },
                }
            }
        }
    }
}
