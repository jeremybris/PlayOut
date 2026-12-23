//! Managing the version of an installed recompilation: the Version row (the version in use, its label, the pin line,
//! Change version) and the project's release list ("Use this version", after a confirmation). One component for the
//! Recompilation page and Settings › Recompilations; the release list alone also serves a recompilation that is not
//! installed yet (the page's Releases, "Install this one"). The port of VersionManager.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::recomp::{InstalledRecomp, RecompRelease, RecompRowRelease};
use playout_shared::translate_vars;

use super::recomp_versions::{
    use_alive, use_recomp_releases, Entry, FailHandler, RecompReleases, ReleasesState,
};
use super::release_row::{ReleaseRow, ReleaseRowFocusKeys};
use super::version_view::{
    release_info, show_all_focus, switch_confirm, version_action_label, version_chip,
    version_chip_text, version_desc, version_items, version_text, SwitchConfirm, VersionChip,
    VersionChipRow, VersionItem,
};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::cx;
use crate::i18n::use_t;
use crate::icons::{ChevronDown, ChevronUp, History, RotateCcw, Tag};
use crate::input::focus::{does_focusable_exist, set_focus};
use crate::react::{use_effect_with, use_ref};
use crate::rt;
use crate::state::ui::{Modal, ToastKind, UI_STORE};

/// How many releases the list shows before "Show all".
const VERSIONS_SHOWN: usize = 10;

/// `VersionManagerProps.layout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VersionManagerLayout {
    /// A row of a Settings › Recompilations card.
    Settings,
    /// The Recompilation page's Version section.
    Page,
}

impl VersionManagerLayout {
    pub const fn as_str(self) -> &'static str {
        match self {
            VersionManagerLayout::Settings => "settings",
            VersionManagerLayout::Page => "page",
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct VersionManagerProps {
    /// `Settings`: a row of a Settings › Recompilations card; `Page`: the Recompilation page's Version section.
    pub layout: VersionManagerLayout,
    pub entry: Entry,
    pub installed: InstalledRecomp,
    /// The update waiting for it (none while pinned).
    #[props(!optional)]
    pub update: Option<String>,
    /// What the core's last release check knew of the version in use; absent: read from the release list.
    #[props(default)]
    pub release: Option<RecompRowRelease>,
    /// Read the releases straight away (the label and list ready) rather than on Change version.
    #[props(default)]
    pub prefetch: bool,
    /// An install / update / switch is running: the list's buttons wait.
    pub busy: bool,
    /// The focus key of one of its controls ('versions', 'version:<tag>:use', …), unique on its screen.
    pub focus_key: Callback<String, String>,
    /// After a switch starts (the list closes): where focus goes. Absent: Change version (Settings, whose card shows
    /// the progress); the Recompilation page sends it to its progress at the top.
    #[props(default)]
    pub on_switched: Option<EventHandler<()>>,
    pub fail: FailHandler,
}

/// The class names of one layout.
struct Classes {
    row: &'static str,
    text: &'static str,
    label: &'static str,
    chip: Option<&'static str>,
    value: &'static str,
    desc: &'static str,
    actions: &'static str,
    list: &'static str,
    note: &'static str,
}

const SETTINGS_CLASSES: Classes = Classes {
    row: "settings-row settings-recomp-card__control settings-recomp-version",
    text: "settings-row__text",
    label: "settings-row__label",
    chip: Some("settings-row__chip"),
    value: "settings-row__value",
    desc: "settings-row__desc",
    actions: "settings-row__actions",
    list: "settings-recomp-versions",
    note: "settings-note",
};

const PAGE_CLASSES: Classes = Classes {
    row: "recomp-file",
    text: "recomp-file__text",
    label: "recomp-file__label",
    chip: None,
    value: "recomp-file__path",
    desc: "recomp-file__desc",
    actions: "recomp-file__actions",
    list: "recomp-vm__list",
    note: "recomp__lead",
};

/// The Version row of an installed recompilation and, under Change version, its releases: "Use this version" asks
/// first (saying when the choice is kept, pinned), then switches through api.set_recomp_version; the install's progress
/// and failure show where the screen shows its installs (the recompilation's progress in the store).
#[component]
pub fn VersionManager(props: VersionManagerProps) -> Element {
    let VersionManagerProps {
        layout,
        entry,
        installed,
        update,
        release,
        prefetch,
        busy,
        focus_key,
        on_switched,
        fail,
    } = props;
    let t = use_t();
    let alive = use_alive();
    let mut open = use_signal(|| false);
    let is_open = open();
    let RecompReleases { releases, retry } = use_recomp_releases(&entry.id, is_open || prefetch);
    let settings = layout == VersionManagerLayout::Settings;
    let c = if settings {
        &SETTINGS_CLASSES
    } else {
        &PAGE_CLASSES
    };
    let release = release.or_else(|| match &releases {
        ReleasesState::Ready { value } => Some(release_info(value, &installed.tag)),
        ReleasesState::Loading | ReleasesState::Error => None,
    });
    let chip = version_chip(VersionChipRow {
        installed: &installed,
        update: update.as_deref(),
        release: release.as_ref(),
    });

    let use_version = use_callback({
        let t = t.clone();
        let entry = entry.clone();
        move |target: RecompRelease| {
            if busy {
                return;
            }
            let SwitchConfirm { title, message } = switch_confirm(&entry.name, &target);
            let t = t.clone();
            let entry = entry.clone();
            let fail = fail.clone();
            let alive = alive.clone();
            // Asked for now: once confirmed, the screen that names the keys may be gone.
            let versions_key = focus_key.call("versions".to_string());
            let confirm_label = t.t("recomp.version.switch");
            let on_confirm = move |_checked: bool| {
                let t = t.clone();
                let entry = entry.clone();
                let fail = fail.clone();
                let alive = alive.clone();
                let versions_key = versions_key.clone();
                let tag = target.tag.clone();
                // Detached: the switch goes on when the screen closes meanwhile.
                rt::spawn_detached(async move {
                    let result = api().set_recomp_version(&entry.id, Some(&tag)).await;
                    let vars = translate_vars! { "name" => &entry.name, "tag" => &tag };
                    match result {
                        Ok(()) => {
                            // The list closes and its buttons go: focus moves first (not stranded), to Change version
                            // or where the screen shows the progress.
                            set_focus(&versions_key);
                            if alive.get() {
                                open.set(false);
                                if let Some(on_switched) = on_switched {
                                    on_switched.call(());
                                }
                            }
                            UI_STORE.toast(
                                &t.tv("recomp.version.switching", vars),
                                Some(ToastKind::Info),
                                None,
                            );
                        }
                        Err(err) => fail.call(
                            "setRecompVersion",
                            &t.tv("recomp.version.switchFailed", vars),
                            &err,
                        ),
                    }
                });
            };
            UI_STORE.open_modal(Modal::Confirm {
                title,
                message,
                confirm_label: Some(confirm_label),
                cancel_label: None,
                danger: None,
                option: None,
                on_confirm: Rc::new(on_confirm),
            });
        }
    });

    let in_use = version_text(&installed);
    let pinned = installed
        .pinned_tag
        .clone()
        .filter(|tag| !settings && !tag.is_empty());
    let chevron = if is_open {
        rsx! { ChevronUp {} }
    } else {
        rsx! { ChevronDown {} }
    };
    let toggle_label = t.tv(
        if is_open {
            "recomp.version.hideVersions"
        } else {
            "recomp.version.showVersions"
        },
        translate_vars! { "name" => &entry.name },
    );
    rsx! {
        div { class: cx!("recomp-vm", c.row),
            if settings {
                span { class: "control__icon", Tag {} }
            }
            div { class: c.text,
                span { class: c.label,
                    if settings {
                        {t.t("recomp.version.label")}
                    } else {
                        "{in_use}"
                    }
                    if let Some(chip) = chip {
                        Chip {
                            accent: chip == VersionChip::Latest,
                            class: c.chip.map(str::to_string),
                            {version_chip_text(chip)}
                        }
                    }
                    if let Some(tag) = pinned {
                        Chip { {t.tv("recomp.version.pinnedTo", translate_vars! { "tag" => tag })} }
                    }
                }
                if settings {
                    span { class: c.value, "{in_use}" }
                }
                span { class: c.desc, {version_desc(&installed)} }
            }
            div { class: c.actions,
                Button {
                    focus_key: focus_key.call("versions".to_string()),
                    icon: rsx! { History {} },
                    icon_right: chevron,
                    on_press: move |_| open.toggle(),
                    aria_label: toggle_label,
                    {t.t("recomp.version.change")}
                }
            }
        }
        if is_open {
            ReleaseList {
                class: c.list.to_string(),
                note_class: c.note.to_string(),
                entry,
                installed: Some(installed),
                releases,
                on_retry: retry,
                busy,
                on_action: use_version,
                focus_key,
            }
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct ReleaseListProps {
    #[props(default, into)]
    pub class: Option<String>,
    #[props(default, into)]
    pub note_class: Option<String>,
    pub entry: Entry,
    /// Installed: the one in use is marked and the others offer "Use this version"; else "Install this one".
    #[props(!optional)]
    pub installed: Option<InstalledRecomp>,
    pub releases: ReleasesState,
    pub on_retry: EventHandler<()>,
    pub busy: bool,
    pub on_action: EventHandler<RecompRelease>,
    pub focus_key: Callback<String, String>,
}

/// The project's releases, newest first (the first ten, then "Show all"): date, size, pre-release, notes; the one in
/// use marked (pinned or not); releases without a Windows download dimmed, with the reason.
#[component]
pub fn ReleaseList(props: ReleaseListProps) -> Element {
    let ReleaseListProps {
        class,
        note_class,
        entry,
        installed,
        releases,
        on_retry,
        busy,
        on_action,
        focus_key,
    } = props;
    let t = use_t();
    let mut all = use_signal(|| false);
    // The "Show all" button goes once pressed: focus moves to the first newly shown release, not out of the list.
    // PORT-NOTE: the original started its zero timeout in the press, after which React had always shown the new rows.
    // Here the press leaves its keys for the effect of that render, which is there once they are.
    let mut focus_next = use_ref(|| None::<Vec<String>>);
    use_effect_with(all(), move |_all| {
        let Some(keys) = focus_next.take() else {
            return;
        };
        rt::set_timeout(0, move || {
            if let Some(key) = keys.iter().find(|key| does_focusable_exist(key)) {
                set_focus(key);
            }
        });
    });
    let wrap = cx!("recomp-vm__list", class);
    let releases = match releases {
        ReleasesState::Error => {
            return rsx! {
                div { class: wrap,
                    p { class: cx!(note_class, "recomp-vm__failed"),
                        {t.t("recomp.releases.readFailed")}
                    }
                    Button {
                        focus_key: focus_key.call("versions:retry".to_string()),
                        icon: rsx! { RotateCcw {} },
                        on_press: on_retry,
                        {t.t("recomp.tryAgain")}
                    }
                }
            };
        }
        ReleasesState::Loading => {
            return rsx! {
                div { class: wrap,
                    Spinner { size: SpinnerSize::Sm, label: t.t("recomp.releases.reading") }
                }
            };
        }
        ReleasesState::Ready { value } => value,
    };
    let items = version_items(&releases, installed.as_ref());
    let count = items.len();
    let shown = if all() { count } else { VERSIONS_SHOWN };
    let pinned = installed
        .as_ref()
        .and_then(|installed| installed.pinned_tag.as_deref())
        .is_some_and(|tag| !tag.is_empty());
    let current_note = pinned.then(|| t.t("recomp.releases.pinned"));
    let action_label = version_action_label(installed.is_some());
    let after_show_all = show_all_focus(&items, VERSIONS_SHOWN);
    rsx! {
        div {
            class: wrap,
            aria_label: t.tv(
                "recomp.releases.listLabel",
                translate_vars! { "name" => &entry.name },
            ),
            if items.is_empty() {
                p { class: note_class, {t.t("recomp.releases.none")} }
            } else {
                div { class: "recomp-releases",
                    for VersionItem { release , in_use , unavailable } in items.into_iter().take(shown) {
                        ReleaseRow {
                            key: "{release.tag}",
                            current: in_use,
                            current_label: t.t("recomp.releases.inUse"),
                            current_note: current_note.clone(),
                            unavailable,
                            action_label: action_label.clone(),
                            busy,
                            on_action: {
                                let release = release.clone();
                                move |_| on_action.call(release.clone())
                            },
                            repo_url: entry.repo_url.clone(),
                            focus_keys: ReleaseRowFocusKeys {
                                notes: focus_key.call(format!("version:{}:notes", release.tag)),
                                action: focus_key.call(format!("version:{}:use", release.tag)),
                            },
                            release,
                        }
                    }
                }
            }
            if count > shown {
                Button {
                    focus_key: focus_key.call("versions:all".to_string()),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! { ChevronDown {} },
                    on_press: move |_| {
                        let keys: Vec<String> = after_show_all
                            .iter()
                            .map(|name| focus_key.call(name.clone()))
                            .collect();
                        focus_next.set(Some(keys));
                        all.set(true);
                    },
                    {t.tv("recomp.releases.showAll", translate_vars! { "count" => count })}
                }
            }
        }
    }
}
