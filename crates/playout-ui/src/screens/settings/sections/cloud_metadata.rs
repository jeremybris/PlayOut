//! Settings › Metadata › Cloud metadata: the port of CloudMetadata.tsx.

use std::fmt;
use std::future::Future;

use dioxus::prelude::*;
use playout_shared::api::{ApiResult, MetadataSuggestionAction};
use playout_shared::metadata_cloud::{
    MetadataCloudConfigPatch, MetadataSuggestion, METADATA_REPO_URL,
};
use playout_shared::translate_vars;

use super::super::common::{fk, LOG};
use super::alive::{use_alive, Alive};
use super::metadata_cloud_text::{cloud_sync_text, edits_go_text};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::text_field::{TextField, TextFieldType};
use crate::components::toggle::Toggle;
use crate::i18n::use_t;
use crate::icons::{Check, CloudDownload, ExternalLink, Link2, RefreshCw, Send, X};
use crate::input::focus::set_focus;
use crate::lib::format::{format_date, DateStyle};
use crate::lib::ipc_error::ipc_error_message;
use crate::react::*;
use crate::rt;
use crate::state::metadata_cloud::{use_metadata_cloud_store, METADATA_CLOUD_STORE};
use crate::state::ui::{SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::Metadata;

/// What is under way (its button turns). PORT-NOTE: the original's type also had 'suggestions', which nothing set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Busy {
    Sync,
    Relay,
    Share,
    Approve(i64),
    Reject(i64),
}

impl Busy {
    fn resolving(action: MetadataSuggestionAction, number: i64) -> Self {
        match action {
            MetadataSuggestionAction::Approve => Busy::Approve(number),
            MetadataSuggestionAction::Reject => Busy::Reject(number),
        }
    }
}

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Busy::Sync => f.write_str("sync"),
            Busy::Relay => f.write_str("relay"),
            Busy::Share => f.write_str("share"),
            Busy::Approve(number) => write!(f, "approve:{number}"),
            Busy::Reject(number) => write!(f, "reject:{number}"),
        }
    }
}

/// `busy ? <Spinner size="sm" /> : icon`.
fn busy_icon(busy: bool, icon: Element) -> Element {
    if busy {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        icon
    }
}

/// `new Date(iso).toLocaleDateString()`.
fn locale_date(iso: &str) -> String {
    let date = format_date(Some(iso), Some(DateStyle::Short), None);
    if date.is_empty() {
        "Invalid Date".to_string()
    } else {
        date
    }
}

/// One open suggestion: its game, each field's cloud value -> suggested value, Approve / Reject.
#[component]
fn SuggestionCard(
    item: MetadataSuggestion,
    busy: Option<Busy>,
    on_resolve: EventHandler<(MetadataSuggestion, MetadataSuggestionAction)>,
    on_open: EventHandler<String>,
) -> Element {
    let t = use_t();
    let number = item.number;
    let approving = busy == Some(Busy::Approve(number));
    let rejecting = busy == Some(Busy::Reject(number));
    let working = approving || rejecting;
    let error = item.error.clone().filter(|error| !error.is_empty());
    let mut desc = format!("#{number} · {}", locale_date(&item.created_at));
    if let Some(key) = item.key.as_deref().filter(|key| !key.is_empty()) {
        desc.push_str(&format!(" · {key}"));
    }
    let resolve = {
        let item = item.clone();
        move |action: MetadataSuggestionAction| on_resolve.call((item.clone(), action))
    };
    let approve = {
        let resolve = resolve.clone();
        move |_: ()| resolve(MetadataSuggestionAction::Approve)
    };
    let reject = move |_: ()| resolve(MetadataSuggestionAction::Reject);
    let url = item.url.clone();
    rsx! {
        div { class: "settings-card cloud-suggestion",
            div { class: "settings-row",
                div { class: "settings-row__text",
                    span { class: "settings-row__label", "{item.game_title}" }
                    span { class: "settings-row__desc", "{desc}" }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, &format!("cloud:approve:{number}")),
                        variant: ButtonVariant::Primary,
                        icon: busy_icon(approving, rsx! { Check {} }),
                        disabled: working || error.is_some(),
                        on_press: approve,
                        {t.t("settingsCloud.suggestions.approve")}
                    }
                    Button {
                        focus_key: fk(SECTION, &format!("cloud:reject:{number}")),
                        icon: busy_icon(rejecting, rsx! { X {} }),
                        disabled: working,
                        on_press: reject,
                        {t.t("settingsCloud.suggestions.reject")}
                    }
                    Button {
                        focus_key: fk(SECTION, &format!("cloud:open:{number}")),
                        variant: ButtonVariant::Ghost,
                        icon_right: rsx! { ExternalLink {} },
                        on_press: move |_: ()| on_open.call(url.clone()),
                        aria_label: t.tv("settingsCloud.suggestions.openLabel", translate_vars! { "number" => number }),
                        "GitHub"
                    }
                }
            }
            if let Some(error) = error {
                p { class: "settings-note settings-note--missing", "{error}" }
            } else {
                ul { class: "cloud-suggestion__changes",
                    for change in item.changes.iter() {
                        li { key: "{change.field.as_str()}",
                            span { class: "cloud-suggestion__field", "{change.label}" }
                            span { class: "cloud-suggestion__before", "{change.before}" }
                            span { aria_hidden: "true", "→" }
                            span { class: "cloud-suggestion__after", "{change.after}" }
                        }
                    }
                    if item.changes.is_empty() {
                        li { {t.t("settingsCloud.suggestions.noChange")} }
                    }
                }
            }
        }
    }
}

/// `run(what, task, done)`: one request at a time turns its button, says `done` when it worked and why when not.
#[derive(Clone)]
struct Runner {
    alive: Alive,
    busy: Signal<Option<Busy>>,
}

impl Runner {
    /// Start `task`; `after` hears whether it worked (the promise's answer), while the section is still there.
    fn run<R: 'static>(
        &self,
        what: Busy,
        done: Option<String>,
        task: impl Future<Output = ApiResult<R>> + 'static,
        after: impl FnOnce(bool) + 'static,
    ) {
        let Runner { alive, busy } = self.clone();
        alive.set(busy, Some(what));
        rt::spawn_detached(async move {
            let ok = match task.await {
                Ok(_) => {
                    if let Some(done) = done {
                        UI_STORE.toast(&done, Some(ToastKind::Success), None);
                    }
                    true
                }
                Err(err) => {
                    LOG.error(format_args!("metadata cloud {what} failed: {err}"));
                    UI_STORE.toast(&ipc_error_message(&err), Some(ToastKind::Error), Some(8000));
                    false
                }
            };
            alive.set(busy, None);
            if alive.get() {
                after(ok);
            }
        });
    }
}

/// `api.setMetadataCloudConfig(patch)`.
async fn set_config(patch: MetadataCloudConfigPatch) -> ApiResult<()> {
    api().set_metadata_cloud_config(patch).await.map(|_| ())
}

/// `api.resolveMetadataSuggestion(..)`, then its card goes away.
async fn resolve_suggestion(
    item: MetadataSuggestion,
    action: MetadataSuggestionAction,
) -> ApiResult<()> {
    api()
        .resolve_metadata_suggestion(item.number, action, &item.head_sha)
        .await?;
    // Its card goes away: the controller moves to the next card's same button (else the previous card's, else
    // Refresh) instead of dropping to the section's first control. A card that cannot be approved gets Reject.
    let state = METADATA_CLOUD_STORE.get_state();
    let near = state.suggestions.as_ref().and_then(|list| {
        let at = list.iter().position(|s| s.number == item.number)?;
        list.get(at + 1)
            .or_else(|| at.checked_sub(1).and_then(|before| list.get(before)))
    });
    let target = match near {
        Some(near) => {
            let cannot_approve = near.error.as_deref().is_some_and(|error| !error.is_empty());
            let button = if action == MetadataSuggestionAction::Approve && cannot_approve {
                MetadataSuggestionAction::Reject
            } else {
                action
            };
            format!("cloud:{}:{}", button.as_str(), near.number)
        }
        None => "cloud:suggestionsRefresh".to_string(),
    };
    set_focus(&fk(SECTION, &target));
    METADATA_CLOUD_STORE.remove_suggestion(item.number);
    Ok(())
}

/// `void useMetadataCloudStore.getState().loadSuggestions()`.
fn load_suggestions() {
    rt::spawn_detached(async { METADATA_CLOUD_STORE.load_suggestions().await });
}

/// Settings › Metadata › Cloud metadata: the PlayOut metadata cloud's status, the relay that turns edits into
/// suggestions and, on a PC that already has the owner's GitHub token saved, the open suggestions to approve or
/// reject (the token field is no longer shown: every PC suggests its edits).
#[component]
pub fn CloudMetadata(on_open: EventHandler<String>) -> Element {
    let t = use_t();
    let status = use_metadata_cloud_store(|s| s.status.clone());
    let suggestions = use_metadata_cloud_store(|s| s.suggestions.clone());
    let suggestions_error = use_metadata_cloud_store(|s| s.suggestions_error.clone());
    let loading_suggestions = use_metadata_cloud_store(|s| s.loading_suggestions);
    let alive = use_alive();
    let busy = use_signal(|| None::<Busy>);
    let mut relay_draft = use_signal(|| None::<String>);
    let owner = status.as_ref().is_some_and(|status| status.owner);

    use_mount(|| {
        rt::spawn_detached(async { METADATA_CLOUD_STORE.load().await });
    });
    use_effect_with(owner, |owner| {
        if *owner {
            load_suggestions();
        }
    });

    let runner = Runner { alive, busy };

    let save_relay = use_callback({
        let runner = runner.clone();
        let t = t.clone();
        move |_: ()| {
            let Some(relay_url) = relay_draft.peek().clone() else {
                return;
            };
            runner.run(
                Busy::Relay,
                Some(t.t("settingsCloud.toasts.relaySaved")),
                set_config(MetadataCloudConfigPatch {
                    relay_url: Some(relay_url),
                    ..Default::default()
                }),
                move |ok| {
                    if ok {
                        relay_draft.set(None);
                    }
                },
            );
        }
    });

    let on_resolve = use_callback({
        let runner = runner.clone();
        let t = t.clone();
        move |(item, action): (MetadataSuggestion, MetadataSuggestionAction)| {
            let done = t.tv(
                match action {
                    MetadataSuggestionAction::Approve => "settingsCloud.toasts.approved",
                    MetadataSuggestionAction::Reject => "settingsCloud.toasts.rejected",
                },
                translate_vars! { "game" => &item.game_title },
            );
            runner.run(
                Busy::resolving(action, item.number),
                Some(done),
                resolve_suggestion(item, action),
                |_| {},
            );
        }
    });

    let Some(status) = status else {
        return rsx! {
            div { class: "section",
                div { class: "section__title", {t.t("settingsCloud.title")} }
                div { class: "settings-spinner", Spinner {} }
            }
        };
    };

    let busy = busy();
    let has_draft = relay_draft.read().is_some();
    let relay_value = relay_draft().unwrap_or_else(|| status.relay_url.clone());
    let syncing = busy == Some(Busy::Sync) || status.syncing;
    let last_error = status.last_error.clone().filter(|error| !error.is_empty());
    let placeholder = if status.shared_relay_url.is_empty() {
        t.t("settingsCloud.relay.placeholder")
    } else {
        status.shared_relay_url.clone()
    };
    let can_share =
        owner && !status.relay_url.is_empty() && status.relay_url != status.shared_relay_url;
    let relay_note = if !status.shared_relay_url.is_empty() && status.relay_url.is_empty() {
        t.tv(
            "settingsCloud.relay.usingShared",
            translate_vars! { "url" => &status.shared_relay_url },
        )
    } else {
        t.t("settingsCloud.relay.note")
    };
    let suggestions_title = match &suggestions {
        Some(list) => t.tv(
            "settingsCloud.suggestions.titleCount",
            translate_vars! { "number" => list.len() },
        ),
        None => t.t("settingsCloud.suggestions.title"),
    };
    let suggestions_error = suggestions_error.filter(|error| !error.is_empty());
    let sync = {
        let runner = runner.clone();
        move |_: ()| {
            runner.run(
                Busy::Sync,
                None,
                async { api().sync_metadata_cloud().await },
                |_| {},
            )
        }
    };
    let set_suggest = {
        let runner = runner.clone();
        move |v: bool| {
            runner.run(
                Busy::Relay,
                None,
                set_config(MetadataCloudConfigPatch {
                    suggest_edits: Some(v),
                    ..Default::default()
                }),
                |_| {},
            )
        }
    };
    let share = {
        let done = t.t("settingsCloud.toasts.relayShared");
        move |_: ()| {
            runner.run(
                Busy::Share,
                Some(done.clone()),
                async { api().share_metadata_relay_url().await },
                |_| {},
            )
        }
    };

    rsx! {
        div { class: "section",
            div { class: "credential-title",
                div { class: "section__title", {t.t("settingsCloud.title")} }
                Button {
                    focus_key: fk(SECTION, "cloud:repo"),
                    variant: ButtonVariant::Ghost,
                    icon_right: rsx! { ExternalLink {} },
                    on_press: move |_: ()| on_open.call(METADATA_REPO_URL.to_string()),
                    aria_label: t.t("settingsCloud.repositoryLabel"),
                    {t.t("settingsCloud.repository")}
                }
            }
            p { class: "settings-note", {t.t("settingsCloud.note")} }

            div { class: "settings-row",
                span { class: "control__icon", CloudDownload {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsCloud.cloud.label")} }
                    span { class: "settings-row__desc", aria_live: "polite", {cloud_sync_text(&status, None)} }
                    if let Some(error) = last_error {
                        span { class: "settings-row__desc",
                            {t.tv("settingsCloud.cloud.lastError", translate_vars! { "error" => error })}
                        }
                    }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "cloud:sync"),
                        icon: busy_icon(syncing, rsx! { RefreshCw {} }),
                        disabled: syncing,
                        on_press: sync,
                        {t.t("settingsCloud.cloud.checkNow")}
                    }
                }
            }

            if !owner {
                Toggle {
                    focus_key: fk(SECTION, "cloud:suggest"),
                    icon: rsx! { Send {} },
                    label: t.t("settingsCloud.suggest.label"),
                    description: edits_go_text(&status),
                    checked: status.suggest_edits,
                    on_change: set_suggest,
                }
            } else {
                p { class: "settings-note", {edits_go_text(&status)} }
            }

            div { class: "cloud-field",
                TextField {
                    class: "cloud-field__input",
                    focus_key: fk(SECTION, "cloud:relay"),
                    label: t.t("settingsCloud.relay.label"),
                    r#type: TextFieldType::Url,
                    value: relay_value,
                    placeholder,
                    clearable: true,
                    on_change: move |value: String| relay_draft.set(Some(value)),
                    on_submit: move |_: String| save_relay.call(()),
                }
                Button {
                    focus_key: fk(SECTION, "cloud:relaySave"),
                    icon: busy_icon(busy == Some(Busy::Relay), rsx! { Check {} }),
                    disabled: !has_draft || busy == Some(Busy::Relay),
                    on_press: save_relay,
                    {t.t("settingsCloud.relay.save")}
                }
                if can_share {
                    Button {
                        focus_key: fk(SECTION, "cloud:relayShare"),
                        icon: busy_icon(busy == Some(Busy::Share), rsx! { Link2 {} }),
                        disabled: busy == Some(Busy::Share),
                        on_press: share,
                        {t.t("settingsCloud.relay.share")}
                    }
                }
            }
            p { class: "settings-note", "{relay_note}" }

            if owner {
                div { class: "credential-title",
                    div { class: "section__title", "{suggestions_title}" }
                    Button {
                        focus_key: fk(SECTION, "cloud:suggestionsRefresh"),
                        variant: ButtonVariant::Ghost,
                        icon: busy_icon(loading_suggestions, rsx! { RefreshCw {} }),
                        disabled: loading_suggestions,
                        on_press: |_: ()| load_suggestions(),
                        {t.t("settingsCloud.suggestions.refresh")}
                    }
                }
                if let Some(error) = suggestions_error {
                    p { class: "settings-note settings-note--missing", role: "status", "{error}" }
                }
                if let Some(list) = suggestions {
                    if list.is_empty() {
                        p { class: "settings-note", {t.t("settingsCloud.suggestions.none")} }
                    }
                    for item in list.iter() {
                        SuggestionCard {
                            key: "{item.number}",
                            item: item.clone(),
                            busy,
                            on_resolve,
                            on_open,
                        }
                    }
                }
            }
        }
    }
}
