//! One installed recompilation of Settings › Recompilations (`RecompCard` of Recompilations.tsx).

use std::future::Future;

use dioxus::prelude::*;
use futures::stream::{FuturesUnordered, StreamExt};
use playout_shared::api::{ApiResult, RecompFolderKind, SaveConflictKeep};
use playout_shared::recomp::{RecompProgress, RecompProgressPhase, RecompRow};
use playout_shared::translate_vars;

use super::super::recomp_text::{
    can_remove_save, cloud_status_text, kept_save_text, progress_text, row_detail,
    save_source_text, version_options,
};
use super::{SectionLink, SECTION};
use crate::api::client::api;
use crate::assets::media_url;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::select_field::SelectField;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::toggle::Toggle;
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::{
    ArrowBigUp, ChevronDown, ChevronUp, Copy, ExternalLink, FolderInput, FolderOpen, FolderPlus,
    HardDrive, History, Plus, RefreshCw, Repeat, Save, ScanSearch, Trash2, TriangleAlert, X,
};
use crate::lib::format::format_bytes;
use crate::lib::format::intl::js_round;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::media::cover_url;
use crate::rt;
use crate::screens::recomp::original_image_delete::{
    OriginalImageDelete, OriginalImageDeleteFocusKeys,
};
use crate::screens::recomp::recomp_versions::{back_to_latest, Entry, FailHandler};
use crate::screens::recomp::recomp_view::host_name;
use crate::screens::recomp::version_manager::{VersionManager, VersionManagerLayout};
use crate::screens::settings::common::{fk, short_path, LOG};
use crate::state::library::use_library_store;
use crate::state::recomp::{recomp_busy, when_recomp_finished, RECOMP_STORE};
use crate::state::recomp_image::original_image_lines;
use crate::state::ui::{ToastKind, UI_STORE};
use crate::store::Shared;

/// The actions of a card, with what they read of the render they were made in (the original's closures).
#[derive(Clone)]
struct Card {
    row: Shared<RecompRow>,
    t: T,
    /// The recompilation is installed or updated now.
    busy: bool,
    /// A save action of the row runs.
    save_busy: bool,
    game_name: String,
    /// The version its game uses.
    in_use: String,
    section: SectionLink,
    fail: FailHandler,
}

impl Card {
    fn id(&self) -> String {
        self.row.entry.id.clone()
    }

    /// `run().catch(fail(what, fallback))`.
    fn run<V: 'static>(
        &self,
        what: &'static str,
        fallback: String,
        run: impl Future<Output = ApiResult<V>> + 'static,
        done: impl FnOnce(V) + 'static,
    ) {
        let fail = self.fail.clone();
        rt::spawn_detached(async move {
            match run.await {
                Ok(value) => done(value),
                Err(err) => fail.call(what, &fallback, &err),
            }
        });
    }

    fn update(&self) {
        if self.busy {
            return;
        }
        let id = self.id();
        let failed = self.t.tv(
            "settingsRecomp.card.updateFailed",
            translate_vars! { "name" => &self.row.entry.name },
        );
        self.run(
            "updateRecomp",
            failed,
            async move { api().update_recomp(&id).await },
            |()| {},
        );
    }

    fn back_to_latest(&self) {
        if !self.busy {
            back_to_latest(&Entry::from(&self.row.entry), &self.fail);
        }
    }

    /// Every game of the row uses `target` from now on.
    async fn choose(&self, target: &str, name: &str) {
        // Promise.all: every request runs to its end, and the first one to fail is told at once.
        let mut requests: FuturesUnordered<_> = self
            .row
            .game_ids
            .iter()
            .map(|game_id| async move { api().set_preferred_recomp(game_id, target).await })
            .collect();
        let mut failed = false;
        while let Some(answer) = requests.next().await {
            let Err(err) = answer else { continue };
            if !failed {
                failed = true;
                let text = self.t.tv(
                    "settingsRecomp.card.switchFailed",
                    translate_vars! { "name" => name },
                );
                self.fail.call("setPreferredRecomp", &text, &err);
            }
        }
        if !failed {
            let text = self.t.tv(
                "settingsRecomp.card.nowUses",
                translate_vars! { "game" => &self.game_name, "name" => name },
            );
            UI_STORE.toast(&text, Some(ToastKind::Success), None);
        }
    }

    fn swap(&self, target: String) {
        if self.busy || target == self.in_use {
            return;
        }
        let alternative = self.row.alternatives.iter().find(|a| a.id == target);
        let name = alternative
            .map_or(&self.row.entry.name, |a| &a.name)
            .clone();
        let installed = alternative.is_none_or(|a| a.installed);
        let card = self.clone();
        if installed {
            rt::spawn_detached(async move { card.choose(&target, &name).await });
            return;
        }
        // install_recomp only queues the install, so the game keeps the version it uses until the new one is
        // installed; if the install fails, nothing changes.
        let before = RECOMP_STORE.get_state().progress.get(&target).cloned();
        // PORT-NOTE: watched from here on, not from the answer: an install that fails before that with the very message
        // of `before` could not be told from it by value.
        let finished = when_recomp_finished(&target, before.as_ref());
        rt::spawn_detached(async move {
            let t = &card.t;
            if let Err(err) = api().install_recomp(&target, None).await {
                let failed = t.tv(
                    "settingsRecomp.card.installQueueFailed",
                    translate_vars! { "name" => &name },
                );
                card.fail.call("installRecomp", &failed, &err);
                return;
            }
            let installing = t.tv(
                "settingsRecomp.card.installing",
                translate_vars! { "name" => &name, "game" => &card.game_name },
            );
            UI_STORE.toast(&installing, Some(ToastKind::Info), None);
            let Err(err) = finished.await else {
                card.choose(&target, &name).await;
                return;
            };
            LOG.error(format_args!("installRecomp failed: {err}"));
            let why = ipc_error_message(&err);
            let text = if why.is_empty() {
                t.tv(
                    "settingsRecomp.card.installFailed",
                    translate_vars! { "name" => &name, "game" => &card.game_name },
                )
            } else {
                t.tv(
                    "settingsRecomp.card.installFailedWhy",
                    translate_vars! { "name" => &name, "why" => why, "game" => &card.game_name },
                )
            };
            UI_STORE.toast(&text, Some(ToastKind::Error), None);
        });
    }

    fn open_folder(&self, which: RecompFolderKind) {
        let id = self.id();
        self.run(
            "openRecompFolder",
            self.t.t("settingsRecomp.openFolderFailed"),
            async move { api().open_recomp_folder(&id, which).await },
            |()| {},
        );
    }

    fn open_install_folder(&self) {
        self.open_folder(RecompFolderKind::Install);
    }

    fn open_copies(&self) {
        self.open_folder(RecompFolderKind::Copies);
    }

    fn open_saves(&self) {
        if !self.row.resolved_save_paths.is_empty() {
            self.open_folder(RecompFolderKind::Saves);
        }
    }

    fn open_repo(&self) {
        let url = self.row.entry.repo_url.clone();
        let failed = self.t.tv(
            "settingsRecomp.card.openHostFailed",
            translate_vars! { "host" => host_name(self.row.entry.host) },
        );
        self.run(
            "openExternal",
            failed,
            async move { api().open_external(&url).await },
            |()| {},
        );
    }

    fn set_auto_update(&self, on: bool) {
        let id = self.id();
        let section = self.section.clone();
        self.run(
            "setRecompAutoUpdate",
            self.t.t("settingsRecomp.card.autoUpdate.failed"),
            async move { api().set_recomp_auto_update(&id, on).await },
            move |()| section.changed(),
        );
    }

    fn set_cloud(&self, on: bool) {
        let id = self.id();
        let section = self.section.clone();
        self.run(
            "setRecompCloud",
            self.t.t("settingsRecomp.saves.cloud.failed"),
            async move { api().set_recomp_cloud(&id, on).await },
            move |()| section.changed(),
        );
    }

    /// One save action at a time: the row's save buttons wait for it, and the section is read again after it.
    fn save_action<V: 'static>(
        &self,
        what: &'static str,
        fallback: &'static str,
        run: impl Future<Output = ApiResult<V>> + 'static,
        done: impl FnOnce(V) + 'static,
    ) {
        if self.save_busy {
            return;
        }
        let id = self.id();
        let fallback = self.t.t(fallback);
        let section = self.section.clone();
        let fail = self.fail.clone();
        section.set_save_busy(&id, true);
        rt::spawn_detached(async move {
            match run.await {
                Ok(value) => {
                    done(value);
                    section.changed();
                }
                Err(err) => fail.call(what, &fallback, &err),
            }
            section.set_save_busy(&id, false);
        });
    }

    fn remove_save(&self, index: usize) {
        let installed = &self.row.installed;
        if !can_remove_save(installed.save_source, installed.save_paths.len()) {
            return;
        }
        let id = self.id();
        let mut paths = installed.save_paths.clone();
        if index < paths.len() {
            paths.remove(index);
        }
        self.save_action(
            "setRecompSavePaths",
            "settingsRecomp.saves.removeFailed",
            async move { api().set_recomp_save_paths(&id, Some(&paths)).await },
            |_| {},
        );
    }

    /// 'fresh' only to "the saves are gone" (main refuses it once the saves came back); 'cloud' restores them then.
    fn resolve(&self, keep: SaveConflictKeep, gone: bool) {
        let id = self.id();
        let t = self.t.clone();
        self.save_action(
            "resolveRecompConflict",
            "settingsRecomp.saves.keepFailed",
            async move { api().resolve_recomp_conflict(&id, keep).await },
            move |_| {
                let text = match keep {
                    SaveConflictKeep::Fresh => "recomp.page.startedFresh",
                    SaveConflictKeep::Local => "settingsRecomp.saves.keptLocal",
                    SaveConflictKeep::Cloud if gone => "recomp.page.restored",
                    SaveConflictKeep::Cloud => "settingsRecomp.saves.keptCloud",
                };
                UI_STORE.toast(&t.t(text), Some(ToastKind::Success), None);
            },
        );
    }

    /// Use `path` (a suggestion) as a save folder too; None: one picked in a folder picker.
    fn add_save(&self, path: Option<String>) {
        let id = self.id();
        self.save_action(
            "addRecompSaveFolder",
            "settingsRecomp.saves.addFailed",
            async move { api().add_recomp_save_folder(&id, path.as_deref()).await },
            |_| {},
        );
    }

    fn find_saves(&self) {
        let id = self.id();
        let t = self.t.clone();
        self.save_action(
            "findRecompSaveFolders",
            "settingsRecomp.saves.findFailed",
            async move { api().find_recomp_save_folders(&id).await },
            move |saves| {
                let text = if !saves.suggestions.is_empty() {
                    t.tv(
                        "settingsRecomp.saves.found",
                        translate_vars! { "count" => saves.suggestions.len() },
                    )
                } else if !saves.resolved.is_empty() {
                    t.tv(
                        "settingsRecomp.saves.using",
                        translate_vars! { "count" => saves.resolved.len() },
                    )
                } else {
                    t.t("settingsRecomp.saves.notFound")
                };
                UI_STORE.toast(&text, Some(ToastKind::Info), None);
            },
        );
    }

    fn sync_saves(&self) {
        if self.row.installed.save_paths.is_empty() {
            return;
        }
        let id = self.id();
        let t = self.t.clone();
        self.save_action(
            "syncRecompSaves",
            "settingsRecomp.saves.copyFailed",
            async move { api().sync_recomp_saves(&id).await },
            move |state| {
                let error = state.error.filter(|error| !error.is_empty());
                let (text, kind) = match (state.conflict, error) {
                    (Some(_), _) => (t.t("settingsRecomp.saves.bothChanged"), ToastKind::Info),
                    (None, Some(error)) => (error, ToastKind::Info),
                    (None, None) => (t.t("settingsRecomp.saves.copied"), ToastKind::Success),
                };
                UI_STORE.toast(&text, Some(kind), None);
            },
        );
    }
}

/// The text when there is some: an empty one counts as missing, as it was falsy in the original.
fn given(text: &Option<String>) -> Option<&String> {
    text.as_ref().filter(|text| !text.is_empty())
}

#[derive(Props, Clone, PartialEq)]
pub(super) struct RecompCardProps {
    pub(super) row: Shared<RecompRow>,
    #[props(!optional)]
    pub(super) progress: Option<RecompProgress>,
    pub(super) open: bool,
    pub(super) save_busy: bool,
    pub(super) on_toggle_open: EventHandler<()>,
    /// The original's `onSaveBusy` and `onChanged`.
    pub(super) section: SectionLink,
    pub(super) on_uninstall: EventHandler<()>,
    pub(super) fail: FailHandler,
}

/// One installed recompilation: its update, the version its game uses, folders, and (expanded) its saves.
#[component]
pub(super) fn RecompCard(props: RecompCardProps) -> Element {
    let RecompCardProps {
        row,
        progress,
        open,
        save_busy,
        on_toggle_open,
        section,
        on_uninstall,
        fail,
    } = props;
    let t = use_t();
    let games = use_library_store(|s| s.by_id.clone());
    let entry = &row.entry;
    let installed = &row.installed;
    let id = entry.id.clone();
    let version_key = use_callback({
        let id = id.clone();
        move |name: String| fk(SECTION, &format!("{id}:{name}"))
    });
    let key = |name: &str| fk(SECTION, &format!("{id}:{name}"));
    let pinned = given(&installed.pinned_tag);
    let update = given(&row.update);
    let game = row.game_ids.iter().find_map(|id| games.get(id));
    let game_name = match game {
        Some(game) => given(&game.user.title_override)
            .unwrap_or(&game.title)
            .clone(),
        None => entry.game.clone(),
    };
    let art = entry
        .cover_url
        .clone()
        .or_else(|| game.and_then(|game| cover_url(game)))
        .or_else(|| entry.icon_url.clone())
        .filter(|url| !url.is_empty());
    let busy = recomp_busy(progress.as_ref());
    let shown_progress = progress
        .filter(|p| busy || p.phase == RecompProgressPhase::Failed || given(&p.warning).is_some());
    let in_use = game
        .and_then(|game| game.metadata.recomp.as_ref())
        .map_or_else(|| id.clone(), |recomp| recomp.preferred.clone());
    let cloud = &installed.cloud;
    let conflict = cloud.conflict.as_ref().filter(|_| cloud.enabled);
    let has_saves = !installed.save_paths.is_empty();
    // False for the one folder from the catalog or the developer's file: main falls back to it again.
    let removable = can_remove_save(installed.save_source, installed.save_paths.len());
    let kept_note = kept_save_text(installed.save_source, installed.save_paths.len());
    let host = host_name(entry.host);

    let card = Card {
        row: row.clone(),
        t: t.clone(),
        busy,
        save_busy,
        game_name: game_name.clone(),
        in_use: in_use.clone(),
        section,
        fail: fail.clone(),
    };
    let press = |action: fn(&Card)| {
        let card = card.clone();
        move |_: ()| action(&card)
    };

    let progress_lines = shown_progress.map(|progress| {
        let failed = progress.phase == RecompProgressPhase::Failed;
        let downloading = progress.phase == RecompProgressPhase::Downloading;
        let percent = js_round(progress.progress.unwrap_or(0.0) * 100.0);
        rsx! {
            span {
                class: cx!("settings-row__desc", failed.then_some("settings-recomp-card__error")),
                aria_live: "polite",
                {progress_text(&progress)}
            }
            if busy {
                span {
                    class: cx!(
                        "update-progress", (!downloading).then_some("update-progress--indeterminate")
                    ),
                    style: "--p: {percent};",
                }
            }
            if let Some(warning) = given(&progress.warning) {
                span { class: "settings-row__desc settings-recomp-card__warning",
                    TriangleAlert { aria_hidden: "true" }
                    "{warning}"
                }
            }
        }
    });

    let update_button = if update.is_some() || busy {
        Some(rsx! {
            Button {
                focus_key: key("update"),
                variant: ButtonVariant::Primary,
                icon: rsx! {
                    if busy {
                        Spinner { size: SpinnerSize::Sm }
                    } else {
                        ArrowBigUp {}
                    }
                },
                on_press: press(Card::update),
                aria_disabled: busy,
                {
                    if busy {
                        t.t("settingsRecomp.card.updating")
                    } else {
                        t.tv(
                            "settingsRecomp.card.updateTo",
                            translate_vars! { "version" => row.update.as_deref().unwrap_or_default() },
                        )
                    }
                }
            }
        })
    } else {
        pinned.map(|_| {
            rsx! {
                Button {
                    focus_key: key("update"),
                    variant: ButtonVariant::Primary,
                    icon: rsx! {
                        ArrowBigUp {}
                    },
                    on_press: press(Card::back_to_latest),
                    {t.t("settingsRecomp.card.backToLatest")}
                }
            }
        })
    };

    let original_image = row.original_image.as_ref().map(|original| {
        let folder_size = original
            .image
            .folder
            .as_ref()
            .and_then(|folder| folder.total_bytes)
            .map(|bytes| format_bytes(i64::try_from(bytes).unwrap_or(i64::MAX)));
        let lines = original_image_lines(&entry.name, &original.image, folder_size.as_deref());
        rsx! {
            div {
                class: "settings-recomp-delete",
                role: "group",
                aria_label: t
                    .tv(
                        "settingsRecomp.card.deleteGroup",
                        translate_vars! { "name" => &entry.name },
                    ),
                Trash2 { class: "settings-recomp-delete__icon", aria_hidden: "true" }
                div { class: "settings-recomp-delete__text",
                    for line in lines {
                        span { key: "{line}", "{line}" }
                    }
                }
                OriginalImageDelete {
                    game_id: original.game_id.clone(),
                    recomp_id: id.clone(),
                    image: original.image.clone(),
                    focus_keys: OriginalImageDeleteFocusKeys {
                        what: key("original-image:what"),
                        delete: key("original-image"),
                    },
                    class: "settings-recomp-delete__actions",
                }
            }
        }
    });

    let conflict_box = conflict.map(|conflict| {
        let resolve = |keep: SaveConflictKeep, gone: bool| {
            let card = card.clone();
            move |_: ()| card.resolve(keep, gone)
        };
        rsx! {
            div { class: "settings-recomp-conflict", role: "alert",
                TriangleAlert {
                    class: "settings-recomp-conflict__icon",
                    aria_hidden: "true",
                }
                span { class: "settings-recomp-conflict__text", {cloud_status_text(cloud, None)} }
                if conflict.gone == Some(true) {
                    // The saves are gone from this PC: Restore first, as on the recompilation's page and Play's
                    // question.
                    div { class: "settings-row__actions",
                        Button {
                            focus_key: key("keep-cloud"),
                            icon: rsx! {
                                Copy {}
                            },
                            on_press: resolve(SaveConflictKeep::Cloud, true),
                            aria_disabled: save_busy,
                            {t.t("recomp.conflict.restore")}
                        }
                        Button {
                            focus_key: key("keep-local"),
                            icon: rsx! {
                                HardDrive {}
                            },
                            on_press: resolve(SaveConflictKeep::Fresh, true),
                            aria_disabled: save_busy,
                            {t.t("recomp.conflict.startFresh")}
                        }
                    }
                } else {
                    div { class: "settings-row__actions",
                        Button {
                            focus_key: key("keep-local"),
                            icon: rsx! {
                                HardDrive {}
                            },
                            on_press: resolve(SaveConflictKeep::Local, false),
                            aria_disabled: save_busy,
                            {t.t("settingsRecomp.card.keepLocal")}
                        }
                        Button {
                            focus_key: key("keep-cloud"),
                            icon: rsx! {
                                Copy {}
                            },
                            on_press: resolve(SaveConflictKeep::Cloud, false),
                            aria_disabled: save_busy,
                            {t.t("settingsRecomp.card.keepCloud")}
                        }
                    }
                }
            }
        }
    });

    let save_folders = installed
        .save_paths
        .iter()
        .enumerate()
        .map(|(i, template)| {
            let real = row.resolved_save_paths.get(i).unwrap_or(template);
            let remove = {
                let card = card.clone();
                move |_: ()| card.remove_save(i)
            };
            rsx! {
                div { key: "{template}", class: "settings-recomp-saves__folder",
                    span { class: "settings-paths__item", title: "{template}", "{real}" }
                    if removable {
                        Button {
                            focus_key: key(&format!("save:{i}:remove")),
                            variant: ButtonVariant::Ghost,
                            icon: rsx! {
                                X {}
                            },
                            on_press: remove,
                            aria_disabled: save_busy,
                            aria_label: t
                                .tv(
                                    "settingsRecomp.saves.stopUsing",
                                    translate_vars! { "path" => real },
                                ),
                            {t.t("settingsRecomp.saves.remove")}
                        }
                    }
                }
            }
        });
    let suggestions = row.save_suggestions.iter().enumerate().map(|(i, path)| {
        let add = {
            let (card, path) = (card.clone(), path.clone());
            move |_: ()| card.add_save(Some(path.clone()))
        };
        rsx! {
            div { key: "{path}", class: "settings-recomp-saves__folder",
                span { class: "settings-paths__item settings-recomp-saves__suggestion", "{path}" }
                Button {
                    focus_key: key(&format!("save:suggest:{i}")),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! {
                        Plus {}
                    },
                    on_press: add,
                    aria_disabled: save_busy,
                    aria_label: t
                        .tv("settingsRecomp.saves.use", translate_vars! { "path" => path }),
                    {t.t("settingsRecomp.saves.add")}
                }
            }
        }
    });
    let copies_in = t.tv(
        "settingsRecomp.saves.copiesIn",
        translate_vars! { "path" => short_path(&row.saves_dir, Some(64)) },
    );

    rsx! {
        div {
            class: cx!(
                "settings-card",
                "settings-recomp-card",
                conflict.map(|_| "settings-recomp-card--conflict")
            ),
            div { class: "settings-row",
                if let Some(art) = &art {
                    img {
                        class: "settings-recomp-card__art",
                        src: media_url(art),
                        alt: "",
                        loading: "lazy",
                        draggable: "false",
                    }
                } else {
                    span { class: "control__icon", ArrowBigUp {} }
                }
                div { class: "settings-row__text",
                    span { class: "settings-row__label",
                        "{entry.name}"
                        if let Some(version) = update.filter(|_| !busy) {
                            Chip { accent: true, class: "settings-row__chip",
                                {
                                    t.tv(
                                        "settingsRecomp.card.available",
                                        translate_vars! { "version" => version },
                                    )
                                }
                            }
                        }
                        if let Some(version) = pinned.filter(|_| !busy) {
                            Chip { class: "settings-row__chip",
                                {
                                    t.tv(
                                        "settingsRecomp.card.pinnedTo",
                                        translate_vars! { "version" => version },
                                    )
                                }
                            }
                        }
                        if conflict.is_some() {
                            Chip { class: "settings-row__chip settings-row__chip--warn",
                                {t.t("settingsRecomp.card.conflict")}
                            }
                        }
                    }
                    span { class: "settings-row__value", {row_detail(&row, Some(&game_name))} }
                    {progress_lines}
                }
                div { class: "settings-row__actions",
                    {update_button}
                    Button {
                        focus_key: key("folder"),
                        icon: rsx! {
                            FolderOpen {}
                        },
                        on_press: press(Card::open_install_folder),
                        {t.t("settingsRecomp.card.openFolder")}
                    }
                    Button {
                        focus_key: key("repo"),
                        icon: rsx! {
                            ExternalLink {}
                        },
                        on_press: press(Card::open_repo),
                        aria_label: t
                            .tv(
                                "settingsRecomp.card.openHostLabel",
                                translate_vars! { "host" => &host, "name" => &entry.name },
                            ),
                        "{host}"
                    }
                    Button {
                        focus_key: key("saves"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! {
                            Save {}
                        },
                        icon_right: rsx! {
                            if open {
                                ChevronUp {}
                            } else {
                                ChevronDown {}
                            }
                        },
                        on_press: on_toggle_open,
                        aria_label: t
                            .tv(
                                if open {
                                    "settingsRecomp.card.hideSaves"
                                } else {
                                    "settingsRecomp.card.showSaves"
                                },
                                translate_vars! { "name" => &entry.name },
                            ),
                        {t.t("settingsRecomp.card.saves")}
                    }
                    Button {
                        focus_key: key("uninstall"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! {
                            Trash2 {}
                        },
                        on_press: on_uninstall,
                        aria_disabled: busy,
                        {t.t("settingsRecomp.card.uninstall")}
                    }
                }
            }

            VersionManager {
                layout: VersionManagerLayout::Settings,
                entry: Entry::from(entry),
                installed: installed.clone(),
                update: row.update.clone(),
                release: row.release.clone(),
                busy,
                focus_key: version_key,
                fail,
            }

            Toggle {
                focus_key: key("auto"),
                class: "settings-recomp-card__control",
                icon: rsx! {
                    History {}
                },
                label: t.t("settingsRecomp.card.autoUpdate.label"),
                description: match pinned {
                    Some(version) => {
                        t.tv(
                            "settingsRecomp.card.autoUpdate.paused",
                            translate_vars! { "name" => &entry.name, "version" => version },
                        )
                    }
                    None => t.t("settingsRecomp.card.autoUpdate.description"),
                },
                checked: installed.auto_update,
                on_change: {
                    let card = card.clone();
                    move |on: bool| card.set_auto_update(on)
                },
            }

            if !row.alternatives.is_empty() {
                SelectField {
                    focus_key: key("version"),
                    class: "settings-recomp-card__control".to_string(),
                    icon: rsx! {
                        Repeat {}
                    },
                    label: t
                        .tv(
                            "settingsRecomp.card.version.label",
                            translate_vars! { "game" => &game_name },
                        ),
                    description: t
                        .tv(
                            "settingsRecomp.card.version.description",
                            translate_vars! { "count" => row.alternatives.len() + 1 },
                        ),
                    value: in_use,
                    options: version_options(&row),
                    on_change: {
                        let card = card.clone();
                        move |target: String| card.swap(target)
                    },
                    disabled: busy,
                }
            }

            {original_image}

            {conflict_box}

            if open {
                div { class: "settings-recomp-saves",
                    span { class: "settings-paths__title", {t.t("settingsRecomp.saves.folders")} }
                    span { class: "settings-recomp-saves__source",
                        {save_source_text(installed.save_source, installed.save_paths.len())}
                    }
                    {save_folders}
                    if let Some(note) = kept_note {
                        span { class: "settings-recomp-saves__source", "{note}" }
                    }
                    if !row.save_suggestions.is_empty() {
                        span { class: "settings-paths__title",
                            {t.t("settingsRecomp.saves.suggestions")}
                        }
                        {suggestions}
                    }
                    div { class: "settings-recomp-saves__actions",
                        Button {
                            focus_key: key("save:add"),
                            icon: rsx! {
                                FolderPlus {}
                            },
                            on_press: press(|card| card.add_save(None)),
                            aria_disabled: save_busy,
                            {t.t("settingsRecomp.saves.addFolder")}
                        }
                        Button {
                            focus_key: key("save:detect"),
                            variant: ButtonVariant::Ghost,
                            icon: rsx! {
                                if save_busy {
                                    Spinner { size: SpinnerSize::Sm }
                                } else {
                                    ScanSearch {}
                                }
                            },
                            on_press: press(Card::find_saves),
                            aria_disabled: save_busy,
                            {t.t("settingsRecomp.saves.find")}
                        }
                        Button {
                            focus_key: key("save:open"),
                            variant: ButtonVariant::Ghost,
                            icon: rsx! {
                                FolderOpen {}
                            },
                            on_press: press(Card::open_saves),
                            aria_disabled: row.resolved_save_paths.is_empty(),
                            {t.t("settingsRecomp.open")}
                        }
                    }
                    Toggle {
                        focus_key: key("cloud"),
                        class: "settings-recomp-saves__cloud",
                        icon: rsx! {
                            Copy {}
                        },
                        label: t.t("settingsRecomp.saves.cloud.label"),
                        description: if conflict.is_some() {
                            t.t("settingsRecomp.saves.cloud.conflict")
                        } else {
                            cloud_status_text(cloud, None)
                        },
                        checked: cloud.enabled,
                        on_change: {
                            let card = card.clone();
                            move |on: bool| card.set_cloud(on)
                        },
                    }
                    div { class: "settings-recomp-saves__folder",
                        span { class: "settings-paths__item", title: "{row.saves_dir}", "{copies_in}" }
                        Button {
                            focus_key: key("copies:open"),
                            variant: ButtonVariant::Ghost,
                            icon: rsx! {
                                FolderInput {}
                            },
                            on_press: press(Card::open_copies),
                            {t.t("settingsRecomp.open")}
                        }
                    }
                    if cloud.enabled && conflict.is_none() {
                        div { class: "settings-recomp-saves__actions",
                            Button {
                                focus_key: key("sync"),
                                icon: rsx! {
                                    if save_busy {
                                        Spinner { size: SpinnerSize::Sm }
                                    } else {
                                        RefreshCw {}
                                    }
                                },
                                on_press: press(Card::sync_saves),
                                aria_disabled: save_busy || !has_saves,
                                {t.t("settingsRecomp.saves.copyNow")}
                            }
                        }
                    }
                }
            }
        }
    }
}
