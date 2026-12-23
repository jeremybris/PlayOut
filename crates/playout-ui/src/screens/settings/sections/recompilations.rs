//! Settings › Recompilations: the port of sections/Recompilations.tsx. This file has the section itself; `card` has one
//! installed recompilation.

use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::recomp::{RecompCatalogStatus, RecompRow, RecompSettingsView};
use playout_shared::recomp_play::recomp_only_key;
use playout_shared::translate_vars;

use super::alive::{use_alive, Alive};
use super::recomp_text::{browse_text, catalog_fetched, catalog_lead, update_all_label};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::i18n::{use_t, T};
use crate::icons::{
    ArrowBigUp, Compass, Copy, Download, FolderInput, FolderOpen, HardDrive, LibraryBig, RefreshCw,
    RotateCcw,
};
use crate::lib::ipc_error::ipc_error_message;
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::screens::recomp::recomp_versions::FailHandler;
use crate::screens::recomp::version_view::installed_version_unknown;
use crate::screens::settings::common::{fk, short_path, LOG};
use crate::state::library::LIBRARY_STORE;
use crate::state::recomp::{clear_recomp_progress, recomp_busy, use_recomp_store};
use crate::state::recomp_image::use_recomp_image_store;
use crate::state::ui::{Modal, SettingsSection, ToastKind, UI_STORE};
use crate::store::Shared;

mod card;

use card::RecompCard;

const SECTION: SettingsSection = SettingsSection::Recompilations;

/// The game of these ids is a recompilation's own card with this one recompilation installed: deleting it removes it.
fn leaves_library(game_ids: &[String]) -> bool {
    let library = LIBRARY_STORE.get_state();
    game_ids.iter().any(|id| {
        library.by_id.get(id).is_some_and(|game| {
            let installed = game.metadata.recomp.as_ref().map(|r| r.installed.len());
            recomp_only_key(game).is_some_and(|key| !key.is_empty()) && installed.unwrap_or(0) <= 1
        })
    })
}

/// The core's answer as the section keeps it: each row shared, so a render copies no row.
#[derive(Clone, PartialEq)]
struct View {
    catalog: RecompCatalogStatus,
    root: String,
    saves_dir: String,
    rows: Vec<Shared<RecompRow>>,
}

impl From<RecompSettingsView> for View {
    fn from(view: RecompSettingsView) -> Self {
        Self {
            catalog: view.catalog,
            root: view.root,
            saves_dir: view.saves_dir,
            rows: view.rows.into_iter().map(Shared::new).collect(),
        }
    }
}

/// `onChanged` and `onSaveBusy` of a card. A value rather than two handlers: a request answered after its card went
/// (uninstalled meanwhile) still reports to the section, as it did in the original, and a handler would be gone.
#[derive(Clone)]
struct SectionLink {
    alive: Alive,
    load: Callback<()>,
    save_busy: Signal<HashSet<String>>,
}

impl PartialEq for SectionLink {
    fn eq(&self, other: &Self) -> bool {
        self.load == other.load && self.save_busy == other.save_busy
    }
}

impl SectionLink {
    /// Something of a row changed: read the section's data again.
    fn changed(&self) {
        if self.alive.get() {
            self.load.call(());
        }
    }

    /// The row's save buttons show that a save action runs.
    fn set_save_busy(&self, id: &str, busy: bool) {
        self.alive.update(self.save_busy, |ids| {
            if busy {
                ids.insert(id.to_string());
            } else {
                ids.remove(id);
            }
        });
    }
}

/// `api.openPath(path).catch(fail(...))`.
fn open_path(path: &str, t: &T, fail: &FailHandler) {
    let path = path.to_string();
    let failed = t.t("settingsRecomp.openFolderFailed");
    let fail = fail.clone();
    rt::spawn_detached(async move {
        if let Err(err) = api().open_path(&path).await {
            fail.call("openPath", &failed, &err);
        }
    });
}

/// The uninstall question of a row, and the uninstall.
fn ask_uninstall(row: &Shared<RecompRow>, t: &T, fail: &FailHandler) {
    let name = row.entry.name.clone();
    // Whole sentences: what happens to the folder and saves, then (when it does) the library.
    let mut message = t.t(if row.installed.cloud.enabled {
        "settingsRecomp.uninstall.messageCloud"
    } else {
        "settingsRecomp.uninstall.message"
    });
    if leaves_library(&row.game_ids) {
        message.push(' ');
        message.push_str(&t.t("settingsRecomp.uninstall.leavesLibrary"));
    }
    let id = row.entry.id.clone();
    let title = t.tv(
        "settingsRecomp.uninstall.title",
        translate_vars! { "name" => &name },
    );
    let confirm_label = t.t("settingsRecomp.uninstall.confirm");
    let t = t.clone();
    let fail = fail.clone();
    UI_STORE.open_modal(Modal::Confirm {
        title,
        message,
        confirm_label: Some(confirm_label),
        cancel_label: None,
        danger: Some(true),
        option: None,
        on_confirm: Rc::new(move |_checked| {
            let id = id.clone();
            let name = name.clone();
            let t = t.clone();
            let fail = fail.clone();
            rt::spawn_detached(async move {
                match api().uninstall_recomp(&id).await {
                    Ok(()) => {
                        clear_recomp_progress(&id);
                        let done = t.tv(
                            "settingsRecomp.uninstall.done",
                            translate_vars! { "name" => &name },
                        );
                        UI_STORE.toast(&done, Some(ToastKind::Success), None);
                    }
                    Err(err) => {
                        let failed = t.tv(
                            "settingsRecomp.uninstall.failed",
                            translate_vars! { "name" => &name },
                        );
                        fail.call("uninstallRecomp", &failed, &err);
                    }
                }
            });
        }),
    });
}

/// Settings › Recompilations: native PC ports of the library's console games (the core's recomp module). The catalogs
/// and Refresh; Check for updates / Update all; one card per installed recompilation (Update, Update automatically, the
/// version a game uses, Open folder, Uninstall, and its saves: folders, suggestions, Find automatically, the copy in the
/// Emulation folder and conflicts); where the save copies live (<Emulation folder>/Recompilations Saves).
#[component]
pub fn RecompilationsSection() -> Element {
    let t = use_t();
    let alive = use_alive();
    let version = use_recomp_store(|s| s.version);
    let progress = use_recomp_store(|s| s.progress.clone());
    let mut view = use_signal(|| None::<View>);
    let mut failed = use_signal(|| false);
    let mut refreshing = use_signal(|| false);
    let mut checking = use_signal(|| false);
    let mut expanded = use_signal(HashSet::<String>::new);
    // Rows with a save action running (sync, detect, add), so their buttons show it.
    let save_busy = use_signal(HashSet::<String>::new);

    let load = use_callback(move |_: ()| {
        spawn(async move {
            match api().get_recomp_settings().await {
                Ok(next) => {
                    view.set(Some(View::from(next)));
                    set_if_changed(&mut failed, false);
                }
                Err(err) => {
                    LOG.error(format_args!("getRecompSettings failed: {err}"));
                    set_if_changed(&mut failed, true);
                }
            }
        });
    });
    // A delete question answered (Keep it) changes what a card's Delete… says.
    let image_offers = use_recomp_image_store(|s| s.offers.clone());
    // Read again whenever main says something changed (installs, swaps, saves, the catalog, the delete questions).
    use_effect_with((version, image_offers), move |_| load.call(()));

    let fail = use_hook(|| {
        FailHandler::new(|what, fallback, err| {
            LOG.error(format_args!("{what} failed: {err}"));
            let message = ipc_error_message(err);
            let text = if message.is_empty() {
                fallback
            } else {
                &message
            };
            UI_STORE.toast(text, Some(ToastKind::Error), None);
        })
    });
    let link = SectionLink {
        alive: alive.clone(),
        load,
        save_busy,
    };

    let refresh = {
        let (t, alive, fail) = (t.clone(), alive.clone(), fail.clone());
        move |_: ()| {
            if refreshing() {
                return;
            }
            refreshing.set(true);
            let (t, alive, fail) = (t.clone(), alive.clone(), fail.clone());
            rt::spawn_detached(async move {
                match api().refresh_recomp_catalog().await {
                    Ok(catalog) => {
                        let some_offline = !catalog.offline.is_empty();
                        alive.update(view, |view| {
                            if let Some(view) = view {
                                view.catalog = catalog;
                            }
                        });
                        let (text, kind) = if some_offline {
                            ("settingsRecomp.catalog.someOffline", ToastKind::Info)
                        } else {
                            ("settingsRecomp.catalog.updated", ToastKind::Success)
                        };
                        UI_STORE.toast(&t.t(text), Some(kind), None);
                    }
                    Err(err) => fail.call(
                        "refreshRecompCatalog",
                        &t.t("settingsRecomp.catalog.updateFailed"),
                        &err,
                    ),
                }
                alive.set(refreshing, false);
            });
        }
    };

    let shown = view();
    let rows = shown
        .as_ref()
        .map(|view| view.rows.clone())
        .unwrap_or_default();
    let updates = rows
        .iter()
        .filter(|r| {
            r.update.as_deref().is_some_and(|tag| !tag.is_empty())
                && !installed_version_unknown(&r.installed)
                && !recomp_busy(progress.get(&r.entry.id))
        })
        .count();

    let check_updates = {
        let (t, link, fail, rows) = (t.clone(), link.clone(), fail.clone(), rows.clone());
        move |_: ()| {
            if checking() {
                return;
            }
            checking.set(true);
            let (t, link, fail, rows) = (t.clone(), link.clone(), fail.clone(), rows.clone());
            rt::spawn_detached(async move {
                match api().check_recomp_updates().await {
                    Ok(updates) => {
                        // An import of an unknown version is offered the newest release on its own row, not counted
                        // here.
                        let unknown: HashSet<&str> = rows
                            .iter()
                            .filter(|r| installed_version_unknown(&r.installed))
                            .map(|r| r.entry.id.as_str())
                            .collect();
                        let n = updates
                            .keys()
                            .filter(|id| !unknown.contains(id.as_str()))
                            .count();
                        let text = if n > 0 {
                            t.tv(
                                "settingsRecomp.installed.updatesAvailable",
                                translate_vars! { "count" => n },
                            )
                        } else {
                            t.t("settingsRecomp.installed.upToDate")
                        };
                        UI_STORE.toast(&text, Some(ToastKind::Info), None);
                        link.changed();
                    }
                    Err(err) => fail.call(
                        "checkRecompUpdates",
                        &t.t("settingsRecomp.installed.checkFailed"),
                        &err,
                    ),
                }
                link.alive.set(checking, false);
            });
        }
    };

    let update_all = {
        let (t, fail) = (t.clone(), fail.clone());
        move |_: ()| {
            if updates == 0 {
                return;
            }
            let failed = t.t("settingsRecomp.installed.updatesFailed");
            let fail = fail.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().update_all_recomps().await {
                    fail.call("updateAllRecomps", &failed, &err);
                }
            });
        }
    };

    let lead = match &shown {
        Some(view) => catalog_lead(&view.catalog),
        None => t.t("settingsRecomp.lead"),
    };
    let body = match shown {
        None if failed() => rsx! {
            p { class: "settings-note settings-note--missing", role: "status",
                {t.t("settingsRecomp.readFailed")}
                " "
                Button {
                    focus_key: fk(SECTION, "retry"),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! {
                        RotateCcw {}
                    },
                    on_press: load,
                    {t.t("settingsRecomp.tryAgain")}
                }
            }
        },
        None => rsx! {
            Spinner { label: t.t("settingsRecomp.reading"), class: "settings-spinner" }
        },
        Some(view) => {
            let catalog = &view.catalog;
            let catalog_busy = refreshing() || catalog.refreshing;
            let checking = checking();
            let new_entries = catalog.new_entries.unwrap_or(0);
            let open_root = {
                let (root, t, fail) = (view.root.clone(), t.clone(), fail.clone());
                move |_: ()| open_path(&root, &t, &fail)
            };
            rsx! {
                div { class: "section",
                    div { class: "section__title", {t.t("settingsRecomp.catalog.title")} }
                    p { class: "settings-note", {t.t("settingsRecomp.catalog.note")} }
                    div { class: "settings-row",
                        span { class: "control__icon", LibraryBig {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label",
                                {
                                    t.tv(
                                        "settingsRecomp.catalog.titles",
                                        translate_vars! { "count" => catalog.titles },
                                    )
                                }
                            }
                            span { class: "settings-row__desc", {catalog_fetched(catalog, None)} }
                        }
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: fk(SECTION, "refresh"),
                                icon: rsx! {
                                    if catalog_busy {
                                        Spinner { size: SpinnerSize::Sm }
                                    } else {
                                        RefreshCw {}
                                    }
                                },
                                on_press: refresh,
                                aria_disabled: catalog_busy,
                                {
                                    t.t(
                                        if catalog_busy {
                                            "settingsRecomp.catalog.refreshing"
                                        } else {
                                            "settingsRecomp.catalog.refresh"
                                        },
                                    )
                                }
                            }
                        }
                    }
                    div { class: "settings-row",
                        span { class: "control__icon", Compass {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label",
                                {t.t("settingsRecomp.catalog.browser")}
                            }
                            span { class: "settings-row__desc",
                                {browse_text(catalog.entries, new_entries)}
                            }
                        }
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: fk(SECTION, "browse"),
                                variant: ButtonVariant::Primary,
                                icon: rsx! {
                                    Compass {}
                                },
                                on_press: move |_: ()| {
                                    UI_STORE.open_modal(Modal::RecompBrowser);
                                },
                                {
                                    if new_entries > 0 {
                                        t.tv(
                                            "settingsRecomp.catalog.browseNew",
                                            translate_vars! { "count" => new_entries },
                                        )
                                    } else {
                                        t.t("settingsRecomp.catalog.browse")
                                    }
                                }
                            }
                        }
                    }
                    div { class: "settings-row",
                        span { class: "control__icon", HardDrive {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label",
                                {t.t("settingsRecomp.catalog.installedIn")}
                            }
                            span { class: "settings-row__value", title: "{view.root}",
                                {short_path(&view.root, None)}
                            }
                        }
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: fk(SECTION, "root"),
                                icon: rsx! {
                                    FolderOpen {}
                                },
                                on_press: open_root,
                                {t.t("settingsRecomp.open")}
                            }
                        }
                    }
                    div { class: "settings-row",
                        span { class: "control__icon", FolderInput {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label", {t.t("settingsRecomp.import.label")} }
                            span { class: "settings-row__desc", {t.t("settingsRecomp.import.desc")} }
                        }
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: fk(SECTION, "import"),
                                icon: rsx! {
                                    FolderInput {}
                                },
                                on_press: move |_: ()| {
                                    UI_STORE.open_modal(Modal::RecompImport);
                                },
                                {t.t("settingsRecomp.import.button")}
                            }
                        }
                    }
                }

                div { class: "section",
                    div { class: "section__title", {t.t("settingsRecomp.installed.title")} }
                    if rows.is_empty() {
                        p { class: "settings-note", {t.t("settingsRecomp.installed.none")} }
                    } else {
                        div { class: "settings-row",
                            span { class: "control__icon", Download {} }
                            div { class: "settings-row__text",
                                span { class: "settings-row__label",
                                    {
                                        if updates > 0 {
                                            t.tv(
                                                "settingsRecomp.installed.updatesAvailable",
                                                translate_vars! { "count" => updates },
                                            )
                                        } else {
                                            t.t("settingsRecomp.installed.updates")
                                        }
                                    }
                                }
                                span { class: "settings-row__desc",
                                    {t.t("settingsRecomp.installed.updatesNote")}
                                }
                            }
                            div { class: "settings-row__actions",
                                Button {
                                    focus_key: fk(SECTION, "check"),
                                    icon: rsx! {
                                        if checking {
                                            Spinner { size: SpinnerSize::Sm }
                                        } else {
                                            RefreshCw {}
                                        }
                                    },
                                    on_press: check_updates,
                                    aria_disabled: checking,
                                    {t.t("settingsRecomp.installed.check")}
                                }
                                Button {
                                    focus_key: fk(SECTION, "update-all"),
                                    variant: if updates > 0 { ButtonVariant::Primary } else { ButtonVariant::Secondary },
                                    icon: rsx! {
                                        ArrowBigUp {}
                                    },
                                    on_press: update_all,
                                    aria_disabled: updates == 0,
                                    {update_all_label(updates)}
                                }
                            }
                        }
                    }
                    for row in rows.iter().cloned() {
                        RecompCard {
                            key: "{row.entry.id}",
                            row: row.clone(),
                            progress: progress.get(&row.entry.id).cloned(),
                            open: expanded.read().contains(&row.entry.id),
                            save_busy: save_busy.read().contains(&row.entry.id),
                            on_toggle_open: {
                                let id = row.entry.id.clone();
                                move |_: ()| {
                                    let mut ids = expanded.write();
                                    if !ids.remove(&id) {
                                        ids.insert(id.clone());
                                    }
                                }
                            },
                            section: link.clone(),
                            on_uninstall: {
                                let busy = recomp_busy(progress.get(&row.entry.id));
                                let (row, t, fail) = (row.clone(), t.clone(), fail.clone());
                                move |_: ()| {
                                    if !busy {
                                        ask_uninstall(&row, &t, &fail);
                                    }
                                }
                            },
                            fail: fail.clone(),
                        }
                    }
                }

                SaveCopies { saves_dir: view.saves_dir.clone(), fail: fail.clone() }
            }
        }
    };

    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsRecomp.title")} }
                p { class: "settings-section__lead", "{lead}" }
            }
        }
        {body}
    }
}

/// Where the save copies live: <Emulation folder>/Recompilations Saves, following Settings › Library's Emulation
/// folder. That folder is what PlayOut's streaming sync shares with your other PCs (and it can sit in a cloud app's
/// folder), so that is how saves reach them.
#[component]
fn SaveCopies(saves_dir: String, fail: FailHandler) -> Element {
    let t = use_t();
    let open = {
        let (saves_dir, t) = (saves_dir.clone(), t.clone());
        move |_: ()| open_path(&saves_dir, &t, &fail)
    };
    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsRecomp.copies.title")} }
            p { class: "settings-note", {t.t("settingsRecomp.copies.note")} }
            div { class: "settings-row",
                span { class: "control__icon", Copy {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsRecomp.copies.copiedTo")} }
                    span { class: "settings-row__value", title: "{saves_dir}",
                        {short_path(&saves_dir, None)}
                    }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "copies-open"),
                        icon: rsx! {
                            FolderOpen {}
                        },
                        on_press: open,
                        {t.t("settingsRecomp.open")}
                    }
                }
            }
        }
    }
}
