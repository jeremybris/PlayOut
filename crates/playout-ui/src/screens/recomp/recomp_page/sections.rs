//! The sections of the Recompilation page below a version's actions: its game files, the program it starts, the original
//! disc image, its saves, its releases and the README.

use dioxus::prelude::*;
use playout_shared::api::{ApiError, RecompFolderKind};
use playout_shared::recomp::{
    GameFileAccepts, GameFileState, InstalledRecomp, RecompEntry, RecompExecutableSource,
    RecompExecutables, RecompOriginalImage, RecompRelease, RecompSaves,
};
use playout_shared::translate_vars;

use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::{
    AppWindow, ChevronDown, Copy, FolderInput, FolderOpen, History, RotateCcw,
    Settings as SettingsIcon, Trash2, TriangleAlert, X,
};
use crate::lib::format::format_bytes;
use crate::lib::format::intl::js_trim;
use crate::react::{use_effect_with, use_latest, use_ref};
use crate::rt;
use crate::screens::recomp::exe_list::ExeRow;
use crate::screens::recomp::markdown::Markdown;
use crate::screens::recomp::original_image_delete::{
    OriginalImageDelete, OriginalImageDeleteFocusKeys,
};
use crate::screens::recomp::recomp_versions::{
    use_alive, use_recomp_releases, Alive, Entry, FailHandler,
};
use crate::screens::recomp::recomp_view::{
    cloud_status_text, exe_file_name, exe_shown_path, exe_source_text, host_name, need_how_text,
    need_pickable, need_spec_text, save_source_text, source_text, verified_badge, Tone,
};
use crate::screens::recomp::version_manager::{ReleaseList, VersionManager, VersionManagerLayout};
use crate::state::recomp::use_recomp_store;
use crate::state::recomp_image::original_image_lines;
use crate::store::Shared;

use super::{
    error_text, focus, focus_soon, focus_soon_if_there, toast_error, toast_success,
    FileStatesSetter, LOG,
};

// ---- game files -----------------------------------------------------------------------------------------------

/// What the file buttons work with; a clone goes into each call.
#[derive(Clone)]
struct GameFiles {
    game_id: String,
    recomp_id: String,
    t: T,
    file_states: FileStatesSetter,
}

impl GameFiles {
    fn pick(&self, need_id: String) {
        let files = self.clone();
        rt::spawn_detached(async move {
            let picked = api()
                .pick_recomp_game_file(&files.game_id, &files.recomp_id, &need_id)
                .await;
            match picked {
                Ok(states) => files.file_states.set(states),
                Err(err) => {
                    LOG.error(format_args!("pickRecompGameFile failed: {err}"));
                    toast_error(&files.t.tv(
                        "recomp.files.useFailed",
                        translate_vars! { "error" => error_text(&err) },
                    ));
                }
            }
        });
    }

    fn clear(&self, need_id: String) {
        let files = self.clone();
        rt::spawn_detached(async move {
            let cleared = api()
                .set_recomp_game_file(&files.game_id, &files.recomp_id, &need_id, None)
                .await;
            match cleared {
                Ok(states) => {
                    files.file_states.set(states);
                    focus_soon(focus::file_pick(&need_id));
                }
                Err(err) => {
                    LOG.error(format_args!("setRecompGameFile failed: {err}"));
                    toast_error(&files.t.t("recomp.files.clearFailed"));
                }
            }
        });
    }
}

#[component]
pub(super) fn GameFilesSection(
    game_id: String,
    entry: Shared<RecompEntry>,
    installed: bool,
    needs: Vec<GameFileState>,
    on_file_states: FileStatesSetter,
) -> Element {
    let t = use_t();
    let files = use_latest(GameFiles {
        game_id,
        recomp_id: entry.id.clone(),
        t: t.clone(),
        file_states: on_file_states,
    });
    let lead = if installed {
        "recomp.files.leadInstalled"
    } else {
        "recomp.files.lead"
    };
    let row = |need: &GameFileState| -> Element {
        let id = need.need.id.clone();
        let badge = verified_badge(need);
        let mismatch = badge.as_ref().is_some_and(|badge| badge.tone == Tone::Warn);
        let can_pick = need_pickable(&need.need);
        let how = need_how_text(&need.need, &entry.name);
        let spec = need_spec_text(&need.need);
        let path = need.path.clone().filter(|path| !path.is_empty());
        let source = need.source.filter(|_| path.is_some());
        let shown_path = need
            .path
            .clone()
            .unwrap_or_else(|| t.t("recomp.files.notSet"));
        let pick_label = t.t(match need.need.accepts {
            GameFileAccepts::Folder => "recomp.files.pickFolder",
            GameFileAccepts::File => "recomp.files.pickFile",
            GameFileAccepts::Either => "recomp.files.pick",
        });
        let clear_id = path.is_some().then(|| id.clone());
        rsx! {
            div {
                key: "{id}",
                class: cx!(
                    "recomp-file", (!need.ready && installed).then_some("recomp-file--missing")
                ),
                div { class: "recomp-file__text",
                    span { class: "recomp-file__label",
                        "{need.need.label}"
                        if need.need.optional {
                            Chip { {t.t("recomp.files.optional")} }
                        }
                        if let Some(badge) = badge {
                            Chip {
                                accent: badge.tone == Tone::Accent,
                                class: cx!((badge.tone == Tone::Warn).then_some("recomp-chip--warn")),
                                "{badge.label}"
                            }
                        }
                    }
                    if !need.need.description.is_empty() {
                        span { class: "recomp-file__desc", "{need.need.description}" }
                    }
                    if !spec.is_empty() {
                        span { class: "recomp-file__spec", "{spec}" }
                    }
                    if can_pick {
                        span {
                            class: cx!(
                                "recomp-file__path", path.is_none().then_some("recomp-file__path--empty")
                            ),
                            title: need.path.clone(),
                            "{shown_path}"
                            if source.is_some() {
                                span { class: "recomp-file__source", " · {source_text(source)}" }
                            }
                        }
                    }
                    if !how.is_empty() {
                        span { class: "recomp-file__how", "{how}" }
                    }
                    if mismatch {
                        span { class: "recomp-file__warn", {t.t("recomp.files.mismatch")} }
                    }
                }
                if can_pick && installed {
                    div { class: "recomp-file__actions",
                        Button {
                            focus_key: focus::file_pick(&id),
                            icon: rsx! {
                                FolderOpen {}
                            },
                            on_press: {
                                let id = id.clone();
                                move |_: ()| files.cloned().pick(id.clone())
                            },
                            "{pick_label}"
                        }
                        if let Some(id) = clear_id {
                            Button {
                                focus_key: focus::file_clear(&id),
                                variant: ButtonVariant::Ghost,
                                icon: rsx! {
                                    X {}
                                },
                                on_press: move |_: ()| files.cloned().clear(id.clone()),
                                {t.t("recomp.files.clear")}
                            }
                        }
                    }
                }
            }
        }
    };
    rsx! {
        section { class: "recomp__section", aria_label: t.t("recomp.files.title"),
            h2 { class: "recomp__section-title", {t.t("recomp.files.title")} }
            p { class: "recomp__lead",
                {t.tv(lead, translate_vars! { "name" => &entry.name })}
            }
            div { class: "recomp-files", {needs.iter().map(row)} }
        }
    }
}

// ---- the program it starts ------------------------------------------------------------------------------------

/// What the program's buttons work with; a clone goes into each call.
#[derive(Clone)]
struct Program {
    entry: Shared<RecompEntry>,
    t: T,
    alive: Alive,
    view: Signal<Option<RecompExecutables>>,
    open: Signal<bool>,
    /// The row to focus once the list that was just opened is there.
    focus_row: CopyValue<Option<String>>,
}

impl Program {
    fn done(&self, next: RecompExecutables, before: Option<RecompExecutables>) {
        let changed = before
            .is_none_or(|before| next.current != before.current || next.source != before.source);
        if changed {
            let current = next.current.as_deref().filter(|path| !path.is_empty());
            toast_success(&match current {
                Some(path) => self.t.tv(
                    "recomp.program.nowStarts",
                    translate_vars! { "name" => &self.entry.name, "file" => exe_file_name(path) },
                ),
                None => self.t.tv(
                    "recomp.program.noProgram",
                    translate_vars! { "name" => &self.entry.name },
                ),
            });
        }
        self.alive.set(self.view, Some(next));
        self.alive.set(self.open, false);
        focus_soon_if_there(focus::EXE_CHANGE, 0);
    }

    fn failed(&self, what: &str, err: &ApiError) {
        LOG.error(format_args!("{what} failed: {err}"));
        toast_error(&self.t.tv(
            "recomp.exeChooser.useFailed",
            translate_vars! { "error" => error_text(err) },
        ));
    }

    /// Start `path` from now on; `None` = PlayOut's own pick.
    fn choose(&self, path: Option<String>) {
        let program = self.clone();
        let before = self.view.peek().clone();
        rt::spawn_detached(async move {
            let chosen = api()
                .set_recomp_executable(&program.entry.id, path.as_deref())
                .await;
            match chosen {
                Ok(next) => program.done(next, before),
                Err(err) => program.failed("setRecompExecutable", &err),
            }
        });
    }

    fn browse(&self) {
        let program = self.clone();
        let before = self.view.peek().clone();
        rt::spawn_detached(async move {
            match api().pick_recomp_executable(&program.entry.id).await {
                Ok(next) => program.done(next, before),
                Err(err) => program.failed("pickRecompExecutable", &err),
            }
        });
    }

    fn toggle(&self) {
        let (mut open, mut focus_row) = (self.open, self.focus_row);
        let next = !*open.peek();
        let first = self.view.peek().as_ref().and_then(|view| {
            view.candidates
                .iter()
                .find(|candidate| candidate.current)
                .or_else(|| view.candidates.first())
                .map(|candidate| focus::exe_option(&candidate.path))
        });
        focus_row.set(first.filter(|_| next));
        open.set(next);
    }
}

/// The program Play and the UP button start (list_recomp_executables): which one and who chose it, Change (the
/// programs in its folder, the most likely game first; uninstallers, crash reporters and setup programs marked and
/// last), Browse… (a file picker: it may be outside the folder, for a setup program that put the game elsewhere) and
/// Automatic (PlayOut's pick again). Re-read on every 'recomp:changed'.
#[component]
pub(super) fn ProgramSection(entry: Shared<RecompEntry>, installed: InstalledRecomp) -> Element {
    let t = use_t();
    let alive = use_alive();
    let version = use_recomp_store(|s| s.version);
    let mut view = use_signal(|| None::<RecompExecutables>);
    let mut failed = use_signal(|| false);
    let open = use_signal(|| false);
    let mut focus_row = use_ref(|| None::<String>);
    use_effect_with(
        (
            entry.id.clone(),
            version,
            installed.tag.clone(),
            installed.exe.clone(),
        ),
        move |(id, _version, _tag, _exe)| {
            let id = id.clone();
            let task = rt::spawn_detached(async move {
                match api().list_recomp_executables(&id).await {
                    Ok(next) => {
                        view.set(Some(next));
                        failed.set(false);
                    }
                    Err(err) => {
                        LOG.error(format_args!("listRecompExecutables failed: {err}"));
                        failed.set(true);
                    }
                }
            });
            move || task.cancel()
        },
    );
    let program = use_latest(Program {
        entry: entry.clone(),
        t: t.clone(),
        alive,
        view,
        open,
        focus_row,
    });
    let is_open = open();
    // Change moves on to the program in use, else to the first one.
    // PORT-NOTE: the original did it in a zero timeout of the press. Here it starts in an effect of the render the press
    // caused, whose other effects register the rows.
    use_effect_with(is_open, move |_open| {
        if let Some(key) = focus_row.take() {
            focus_soon_if_there(key, 0);
        }
    });

    let body = if let Some(view) = view() {
        let current = view.current.as_deref().filter(|path| !path.is_empty());
        let current_name = current.map_or_else(|| t.t("recomp.program.noneFound"), exe_file_name);
        let toggle_label = t.t(if is_open {
            "recomp.program.hide"
        } else {
            "recomp.program.change"
        });
        let by_user = view.source == RecompExecutableSource::User;
        rsx! {
            div { class: cx!("recomp-file", view.missing.then_some("recomp-file--missing")),
                div { class: "recomp-file__text",
                    span { class: "recomp-file__label",
                        "{current_name}"
                        Chip { accent: by_user, {exe_source_text(view.source)} }
                        if view.outside {
                            Chip { {t.t("recomp.program.outside")} }
                        }
                    }
                    span {
                        class: cx!(
                            "recomp-file__path", current.is_none().then_some("recomp-file__path--empty")
                        ),
                        title: view.current_full.clone(),
                        {exe_shown_path(&view)}
                    }
                    if view.missing {
                        span { class: "recomp-file__warn", {t.t("recomp.program.missing")} }
                    }
                }
                div { class: "recomp-file__actions",
                    Button {
                        focus_key: focus::EXE_CHANGE,
                        icon_right: rsx! {
                            ChevronDown { class: cx!("recomp__chevron", is_open.then_some("recomp__chevron--open")) }
                        },
                        on_press: move |_: ()| program.cloned().toggle(),
                        "{toggle_label}"
                    }
                    Button {
                        focus_key: focus::EXE_BROWSE,
                        icon: rsx! {
                            FolderOpen {}
                        },
                        on_press: move |_: ()| program.cloned().browse(),
                        {t.t("recomp.exeChooser.browse")}
                    }
                    if by_user {
                        Button {
                            focus_key: focus::EXE_AUTO,
                            variant: ButtonVariant::Ghost,
                            icon: rsx! {
                                RotateCcw {}
                            },
                            on_press: move |_: ()| program.cloned().choose(None),
                            {t.t("recomp.program.automatic")}
                        }
                    }
                }
            }
            if is_open {
                if view.candidates.is_empty() {
                    p { class: "recomp__lead", {t.t("recomp.program.none")} }
                } else {
                    div {
                        class: "recomp-exes",
                        role: "listbox",
                        aria_label: t.tv(
                            "recomp.program.listLabel",
                            translate_vars! { "name" => &entry.name },
                        ),
                        for exe in view.candidates.iter().cloned() {
                            ExeRow {
                                key: "{exe.path}",
                                focus_key: focus::exe_option(&exe.path),
                                on_choose: {
                                    let path = exe.path.clone();
                                    move |_: ()| program.cloned().choose(Some(path.clone()))
                                },
                                exe,
                            }
                        }
                        if view.truncated {
                            p { class: "recomp__lead", {t.t("recomp.program.truncated")} }
                        }
                    }
                }
            }
        }
    } else if failed() {
        rsx! {
            p { class: "recomp__lead", {t.t("recomp.program.readFailed")} }
        }
    } else {
        rsx! {
            Spinner { size: SpinnerSize::Sm, label: t.t("recomp.program.looking") }
        }
    };

    rsx! {
        section { class: "recomp__section", aria_label: t.t("recomp.program.title"),
            h2 { class: "recomp__section-title",
                AppWindow { aria_hidden: "true" }
                {t.t("recomp.program.title")}
            }
            p { class: "recomp__lead",
                {t.tv("recomp.program.lead", translate_vars! { "name" => &entry.name })}
            }
            {body}
        }
    }
}

// ---- saves ----------------------------------------------------------------------------------------------------

/// "Delete the original disc image…" (the core's recomp image_offer): this recompilation no longer reads the game's
/// disc image, and/or no longer uses the game folder PlayOut unpacked for its setup program, so the player may move
/// them to the Recycle Bin. The Delete dropdown (shown when both may go) picks the image, the folder or both; the
/// button asks through the same question PlayOut asks on its own, opened with that choice. Offered again after Keep it.
#[component]
pub(super) fn OriginalImageSection(
    game_id: String,
    entry: Shared<RecompEntry>,
    image: RecompOriginalImage,
) -> Element {
    let t = use_t();
    let folder_size = image
        .folder
        .as_ref()
        .and_then(|folder| folder.total_bytes)
        .map(|bytes| format_bytes(bytes as i64));
    let lines = original_image_lines(&entry.name, &image, folder_size.as_deref());
    let has_image = image
        .file_name
        .as_deref()
        .is_some_and(|name| !name.is_empty());
    let title = t.t(if has_image {
        "recomp.image.sectionImage"
    } else {
        "recomp.image.sectionFolder"
    });
    rsx! {
        section { class: "recomp__section", aria_label: t.t("recomp.image.sectionImage"),
            h2 { class: "recomp__section-title",
                Trash2 { aria_hidden: "true" }
                "{title}"
            }
            for line in lines {
                p { key: "{line}", class: "recomp__lead", "{line}" }
            }
            OriginalImageDelete {
                game_id,
                recomp_id: entry.id.clone(),
                image,
                focus_keys: OriginalImageDeleteFocusKeys {
                    what: focus::ORIGINAL_IMAGE_WHAT.to_string(),
                    delete: focus::ORIGINAL_IMAGE.to_string(),
                },
            }
        }
    }
}

/// Where the recompilation saves (read-only here): its save folders, where the copies live in the Emulation folder
/// (Open), and the copy state. Choosing, adding and finding save folders is in Settings › Recompilations (Manage).
/// Read with get_recomp_saves, again on every 'recomp:changed'.
#[component]
pub(super) fn SavesSection(
    entry: Shared<RecompEntry>,
    installed: InstalledRecomp,
    on_open_folder: EventHandler<RecompFolderKind>,
    on_manage: EventHandler<()>,
) -> Element {
    let t = use_t();
    let version = use_recomp_store(|s| s.version);
    let mut saves = use_signal(|| None::<RecompSaves>);
    use_effect_with((entry.id.clone(), version), move |(id, _version)| {
        let id = id.clone();
        let task = rt::spawn_detached(async move {
            match api().get_recomp_saves(&id).await {
                Ok(next) => saves.set(Some(next)),
                Err(err) => LOG.error(format_args!("getRecompSaves failed: {err}")),
            }
        });
        move || task.cancel()
    });

    let saves = saves();
    let cloud = cloud_status_text(&installed.cloud);
    let warns = cloud.tone == Some(Tone::Warn);
    let templates = saves
        .as_ref()
        .map_or(&installed.save_paths, |saves| &saves.templates);
    let resolved = saves
        .as_ref()
        .map_or(&installed.save_paths, |saves| &saves.resolved);
    let source = save_source_text(
        saves
            .as_ref()
            .and_then(|saves| saves.source)
            .or(installed.save_source),
    );
    let suggestions = saves.as_ref().map_or(0, |saves| saves.suggestions.len());
    rsx! {
        section { class: "recomp__section", aria_label: t.t("recomp.saves.title"),
            h2 { class: "recomp__section-title", {t.t("recomp.saves.title")} }
            if !resolved.is_empty() {
                ul { class: "recomp-saves",
                    for (i , path) in resolved.iter().enumerate() {
                        li { key: "{path}", class: "recomp-saves__row",
                            span {
                                class: "recomp-saves__path",
                                title: templates.get(i).unwrap_or(path).clone(),
                                "{path}"
                            }
                        }
                    }
                }
                if !source.is_empty() {
                    p { class: "recomp__lead", "{source}" }
                }
            } else {
                p { class: "recomp__lead",
                    {t.tv("recomp.saves.notFound", translate_vars! { "name" => &entry.name })}
                }
            }
            if suggestions > 0 {
                p { class: "recomp__lead",
                    {t.tv("recomp.saves.suggestions", translate_vars! { "count" => suggestions as i64 })}
                }
            }
            p { class: cx!("recomp__note", warns.then_some("recomp__note--warn")),
                if warns {
                    TriangleAlert { aria_hidden: "true" }
                } else {
                    Copy { aria_hidden: "true" }
                }
                "{cloud.text}"
            }
            if let Some(saves) = &saves {
                p {
                    class: "recomp__lead recomp-saves__copies",
                    title: saves.saves_dir.clone(),
                    {t.tv("recomp.saves.copiesIn", translate_vars! { "dir" => &saves.saves_dir })}
                }
            }
            div { class: "recomp__row-actions",
                if !resolved.is_empty() {
                    Button {
                        focus_key: focus::SAVES_OPEN,
                        icon: rsx! {
                            FolderOpen {}
                        },
                        on_press: move |_: ()| on_open_folder.call(RecompFolderKind::Saves),
                        {t.t("recomp.saves.openSaves")}
                    }
                }
                Button {
                    focus_key: focus::SAVES_COPIES,
                    icon: rsx! {
                        FolderInput {}
                    },
                    on_press: move |_: ()| on_open_folder.call(RecompFolderKind::Copies),
                    {t.t("recomp.saves.openCopies")}
                }
                Button {
                    focus_key: focus::SAVES_SETTINGS,
                    icon: rsx! {
                        SettingsIcon {}
                    },
                    on_press: on_manage,
                    {t.t("recomp.saves.choose")}
                }
            }
        }
    }
}

// ---- releases -------------------------------------------------------------------------------------------------

/// Installed: the Version section (the version in use, its label and pin, Change version with the project's releases:
/// VersionManager, as in Settings › Recompilations). Not installed yet: the releases, to install one.
#[component]
pub(super) fn ReleasesSection(
    entry: Shared<RecompEntry>,
    installed: Option<InstalledRecomp>,
    update: Option<String>,
    busy: bool,
    on_install: EventHandler<String>,
    fail: FailHandler,
) -> Element {
    let t = use_t();
    let read = use_recomp_releases(&entry.id, installed.is_none());
    let title = t.t(if installed.is_some() {
        "recomp.version.label"
    } else {
        "recomp.releases.label"
    });
    rsx! {
        section { class: "recomp__section", aria_label: "{title}",
            h2 { class: "recomp__section-title",
                History { aria_hidden: "true" }
                "{title}"
            }
            if let Some(installed) = installed {
                VersionManager {
                    layout: VersionManagerLayout::Page,
                    entry: Entry::from(&*entry),
                    installed,
                    update,
                    prefetch: true,
                    busy,
                    focus_key: move |name: String| focus::vm(&name),
                    on_switched: move |_: ()| focus_soon(focus::PRIMARY),
                    fail,
                }
            } else {
                ReleaseList {
                    note_class: "recomp__lead",
                    entry: Entry::from(&*entry),
                    installed: None,
                    releases: read.releases,
                    on_retry: read.retry,
                    busy,
                    on_action: move |release: RecompRelease| on_install.call(release.tag),
                    focus_key: move |name: String| focus::vm(&name),
                }
            }
        }
    }
}

// ---- README ---------------------------------------------------------------------------------------------------

/// `Remote<string>`: the README as it is read.
#[derive(Debug, Clone, PartialEq)]
enum Readme {
    Loading,
    Error,
    Ready(String),
}

#[component]
pub(super) fn ReadmeSection(entry: Shared<RecompEntry>) -> Element {
    let t = use_t();
    let mut open = use_signal(|| false);
    let mut readme = use_signal(|| None::<Readme>);
    // Read on the first open (and again after a failure); the page remounts this section per version.
    let alive = use_alive();
    let toggle = use_callback({
        let id = entry.id.clone();
        move |_: ()| {
            let was_open = *open.peek();
            let unread = matches!(*readme.peek(), None | Some(Readme::Error));
            if !was_open && unread {
                readme.set(Some(Readme::Loading));
                let id = id.clone();
                let alive = alive.clone();
                rt::spawn_detached(async move {
                    match api().get_recomp_readme(&id).await {
                        Ok(text) => alive.set(readme, Some(Readme::Ready(text))),
                        Err(err) => {
                            LOG.warn(format_args!("getRecompReadme failed: {err}"));
                            alive.set(readme, Some(Readme::Error));
                        }
                    }
                });
            }
            open.set(!was_open);
        }
    });
    let is_open = open();
    let label = t.t(if is_open {
        "recomp.readme.hide"
    } else {
        "recomp.readme.show"
    });
    let body = match readme().filter(|_| is_open) {
        None => rsx! {},
        Some(Readme::Loading) => rsx! {
            Spinner { size: SpinnerSize::Sm, label: t.t("recomp.readme.reading") }
        },
        Some(Readme::Ready(text)) if !js_trim(&text).is_empty() => rsx! {
            Markdown {
                class: "recomp-readme",
                text,
                base_url: entry.repo_url.clone(),
            }
        },
        Some(Readme::Error | Readme::Ready(_)) => rsx! {
            p { class: "recomp__lead",
                {t.tv("recomp.readme.none", translate_vars! { "host" => host_name(entry.host) })}
            }
        },
    };

    rsx! {
        section { class: "recomp__section", aria_label: "README",
            Button {
                focus_key: focus::README,
                variant: ButtonVariant::Ghost,
                class: "recomp__readme-toggle",
                icon_right: rsx! {
                    ChevronDown { class: cx!("recomp__chevron", is_open.then_some("recomp__chevron--open")) }
                },
                on_press: toggle,
                "{label}"
            }
            {body}
        }
    }
}
