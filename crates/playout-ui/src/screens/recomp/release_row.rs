//! One release of a recompilation: tag, name, date, size, pre-release / current chips, expandable notes and one action.
//! Shared by the Recompilation page's Releases list and Settings › Recompilations' Change version list. The port of
//! ReleaseRow.tsx.

use dioxus::prelude::*;
use playout_shared::recomp::RecompRelease;

use super::markdown::Markdown;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::cx;
use crate::i18n::use_t;
use crate::icons::{ChevronDown, Download};
use crate::lib::format::intl::js_trim;
use crate::lib::format::{format_bytes, format_date, DateStyle};

/// `ReleaseRowProps.focusKeys`: the focus keys of the row's two buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRowFocusKeys {
    pub notes: String,
    pub action: String,
}

#[derive(Props, Clone, PartialEq)]
pub struct ReleaseRowProps {
    pub release: RecompRelease,
    /// The release in use (outlined, with `current_label`; no action).
    pub current: bool,
    /// The current release's chip ('Installed', 'In use').
    #[props(default, into)]
    pub current_label: Option<String>,
    /// An extra chip after it ('Pinned' for a pinned version).
    #[props(default, into)]
    pub current_note: Option<String>,
    /// Why a release without a Windows file cannot be installed (default 'No Windows download').
    #[props(default, into)]
    pub unavailable: Option<String>,
    #[props(into)]
    pub action_label: String,
    #[props(default)]
    pub action_icon: Option<Element>,
    pub busy: bool,
    pub on_action: EventHandler<()>,
    #[props(into)]
    pub repo_url: String,
    pub focus_keys: ReleaseRowFocusKeys,
}

#[component]
pub fn ReleaseRow(props: ReleaseRowProps) -> Element {
    let ReleaseRowProps {
        release,
        current,
        current_label,
        current_note,
        unavailable: reason,
        action_label,
        action_icon,
        busy,
        on_action,
        repo_url,
        focus_keys,
    } = props;
    let t = use_t();
    let mut open = use_signal(|| false);
    let is_open = open();
    let notes = js_trim(&release.notes).to_string();
    let has_notes = !notes.is_empty();
    // A release with no Windows file cannot be installed: it is shown dimmed, with the reason.
    let unavailable = release.asset.is_none();
    let name =
        (!release.name.is_empty() && release.name != release.tag).then(|| release.name.clone());
    let meta = [
        format_date(
            release.published_at.as_deref(),
            Some(DateStyle::Medium),
            None,
        ),
        match &release.asset {
            Some(asset) => format_bytes(i64::try_from(asset.size).unwrap_or(i64::MAX)),
            None => reason.unwrap_or_else(|| t.t("recomp.releases.noWindowsDownload")),
        },
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let current_note = current_note.filter(|note| current && !note.is_empty());
    rsx! {
        div {
            class: cx!(
                "recomp-release",
                current.then_some("recomp-release--current"),
                (unavailable && !current).then_some("recomp-release--unavailable")
            ),
            div { class: "recomp-release__head",
                div { class: "recomp-release__text",
                    span { class: "recomp-release__tag",
                        "{release.tag}"
                        if let Some(name) = name {
                            span { class: "recomp-release__name", " · {name}" }
                        }
                    }
                    span { class: "recomp-release__meta",
                        "{meta}"
                        if release.prerelease {
                            Chip { {t.t("recomp.releases.prerelease")} }
                        }
                        if current {
                            Chip { accent: true,
                                {current_label.unwrap_or_else(|| t.t("recomp.releases.installed"))}
                            }
                        }
                        if let Some(note) = current_note {
                            Chip { "{note}" }
                        }
                    }
                }
                div { class: "recomp-release__actions",
                    if has_notes {
                        Button {
                            focus_key: focus_keys.notes,
                            variant: ButtonVariant::Ghost,
                            icon_right: rsx! {
                                ChevronDown {
                                    class: cx!(
                                        "recomp__chevron",
                                        is_open.then_some("recomp__chevron--open")
                                    ),
                                }
                            },
                            on_press: move |_| open.toggle(),
                            {
                                if is_open {
                                    t.t("recomp.releases.hideNotes")
                                } else {
                                    t.t("recomp.releases.notes")
                                }
                            }
                        }
                    }
                    if !current && !unavailable {
                        Button {
                            focus_key: focus_keys.action,
                            icon: action_icon.unwrap_or_else(|| rsx! { Download {} }),
                            disabled: busy,
                            on_press: on_action,
                            "{action_label}"
                        }
                    }
                }
            }
            if is_open && has_notes {
                Markdown { class: "recomp-release__notes", text: notes, base_url: repo_url }
            }
        }
    }
}
