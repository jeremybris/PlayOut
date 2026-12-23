//! Settings › Emulators: the port of Emulators.tsx.

use std::collections::HashSet;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::api::{ChooseFileOptions, FileFilter};
use playout_shared::emulators::find_emulator_command;
use playout_shared::translate_vars;
use playout_shared::types::{
    EmulatorSetupItemState, EmulatorSetupProgressStage, EmulatorSetupStatus, EmulatorStatus,
    EmulatorStatusFoundBy, EmulatorsSettingsPatch, SettingsPatch, SystemInfo,
};

use super::super::common::{fk, short_path, SectionProps, LOG};
use super::super::path_row::PathRow;
use super::super::retro_achievements_account::RetroAchievementsAccount;
use super::alive::{use_alive, Alive};
use super::emulator_update_text::{update_report_lines, update_summary, UpdateReportTone};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::toggle::Toggle;
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::{
    ChevronDown, ChevronUp, Cpu, Download, FolderOpen, Gamepad2, HardDrive, KeyRound, Layers,
    PackagePlus, RefreshCw, RefreshCwOff, X,
};
use crate::lib::emulator_order::{order_choices, order_emulators, order_systems};
use crate::lib::host::{host, IS_ANDROID};
use crate::lib::scan_bars::emulator_setup_bar;
use crate::react::*;
use crate::rt::{self, Timer};
use crate::state::library::use_library_store;
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::Emulators;

/// `log.error(what, err); toast(text, 'error')`.
fn failed(what: &str, err: &impl std::fmt::Display, text: String) {
    LOG.error(format_args!("{what} failed: {err}"));
    UI_STORE.toast(&text, Some(ToastKind::Error), None);
}

/// `{ emulators: { ... } }`.
fn emulators_patch(emulators: EmulatorsSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        emulators: Some(emulators),
        ..Default::default()
    }
}

/// The section's `patch`, for what is saved after an answer came: the section may be gone by then.
#[derive(Clone)]
struct Saver {
    alive: Alive,
    patch: EventHandler<SettingsPatch>,
}

impl Saver {
    fn save(&self, changes: EmulatorsSettingsPatch) {
        let changes = emulators_patch(changes);
        if self.alive.get() {
            self.patch.call(changes);
        } else {
            // PORT-NOTE: the handler went with the section; the original's `patch` was the settings store's update,
            // which still worked.
            rt::spawn_detached(async move {
                SETTINGS_STORE.update(changes).await;
            });
        }
    }
}

/// `setPath`: gives an emulator its program's path (`None`: the override goes), then the settings follow.
#[derive(Clone)]
struct PathSetter {
    saver: Saver,
    emulators: Signal<Option<Vec<EmulatorStatus>>>,
    overrides: IndexMap<String, String>,
    t: T,
}

impl PathSetter {
    async fn set(self, id: String, name: String, path: Option<String>) {
        let Self {
            saver,
            emulators,
            mut overrides,
            t,
        } = self;
        match api().set_emulator_path(&id, path.as_deref()).await {
            Ok(next) => {
                saver.alive.set(emulators, Some(next));
                let text = match path {
                    Some(path) => {
                        let shown = short_path(&path, Some(48));
                        overrides.insert(id, path);
                        t.tv(
                            "settingsEmulators.toasts.pathSet",
                            translate_vars! { "name" => name, "path" => shown },
                        )
                    }
                    None => {
                        overrides.shift_remove(&id);
                        t.tv(
                            "settingsEmulators.toasts.overrideCleared",
                            translate_vars! { "name" => name },
                        )
                    }
                };
                saver.save(EmulatorsSettingsPatch {
                    overrides: Some(overrides),
                    ..Default::default()
                });
                UI_STORE.toast(&text, Some(ToastKind::Success), None);
            }
            Err(err) => failed(
                "setEmulatorPath",
                &err,
                t.tv(
                    "settingsEmulators.toasts.pathFailed",
                    translate_vars! { "name" => name },
                ),
            ),
        }
    }

    /// `browse`: the program picked in a file dialog.
    async fn browse(self, id: String, name: String) {
        let options = ChooseFileOptions {
            title: Some(self.t.tv(
                "settingsEmulators.pickers.locate",
                translate_vars! { "name" => &name },
            )),
            filters: Some(vec![FileFilter {
                name: self.t.t("settingsEmulators.pickers.programs"),
                extensions: vec!["exe".to_string()],
            }]),
            ..Default::default()
        };
        match api().choose_file(Some(options)).await {
            Ok(file) => {
                if let Some(file) = file.filter(|file| !file.is_empty()) {
                    self.set(id, name, Some(file)).await;
                }
            }
            Err(err) => failed(
                "chooseFile",
                &err,
                self.t.t("settingsEmulators.toasts.filePickerFailed"),
            ),
        }
    }
}

/// The path of an emulator PlayOut knows the program of.
fn path_of(emulator: &EmulatorStatus) -> Option<&str> {
    emulator.path.as_deref().filter(|path| !path.is_empty())
}

/// The RetroAchievements account, PlayOut's own emulators (where they are installed, the BIOS folder, Set up
/// emulators), emulator detection with Browse / Clear / Install / Download, the RetroArch cores folder and per-system
/// choices.
#[component]
pub fn EmulatorsSection(props: SectionProps) -> Element {
    let SectionProps { settings, patch } = props;
    let t = use_t();
    let alive = use_alive();
    let emulators = use_signal(|| None::<Vec<EmulatorStatus>>);
    let systems = use_signal(|| None::<Vec<SystemInfo>>);
    let mut expanded = use_signal(HashSet::<String>::new);

    let load = use_callback({
        let alive = alive.clone();
        let t = t.clone();
        move |_: ()| {
            let (alive2, t2) = (alive.clone(), t.clone());
            rt::spawn_detached(async move {
                match api().get_emulators().await {
                    Ok(list) => alive2.set(emulators, Some(list)),
                    Err(err) => failed(
                        "getEmulators",
                        &err,
                        t2.t("settingsEmulators.toasts.listFailed"),
                    ),
                }
            });
            let (alive, t) = (alive.clone(), t.clone());
            rt::spawn_detached(async move {
                match api().get_systems().await {
                    Ok(list) => alive.set(systems, Some(list)),
                    Err(err) => failed(
                        "getSystems",
                        &err,
                        t.t("settingsEmulators.toasts.systemsFailed"),
                    ),
                }
            });
        }
    });
    // Read again in a new language (the original's `load` was a new function then).
    use_effect_with(t.clone(), move |_| load.call(()));

    // PlayOut's own emulators (docs/emulator-setup.md). The progress comes from 'emulator-setup:progress'; each time
    // an emulator finishes (progress.done changes, at most once a second) and when a run ends, the status and the
    // emulator list are read again.
    let setup = use_signal(|| None::<EmulatorSetupStatus>);
    let progress = use_library_store(|s| s.emulator_setup.clone());
    let running = progress.total > 0;
    let load_setup = use_callback({
        let alive = alive.clone();
        let t = t.clone();
        move |_: ()| {
            let (alive, t) = (alive.clone(), t.clone());
            rt::spawn_detached(async move {
                match api().get_emulator_setup().await {
                    Ok(next) => alive.set(setup, Some(next)),
                    Err(err) => failed(
                        "getEmulatorSetup",
                        &err,
                        t.t("settingsEmulators.toasts.setupReadFailed"),
                    ),
                }
            });
        }
    });
    use_effect_with(t.clone(), move |_| load_setup.call(()));
    let mut was_running = use_ref(|| running);
    use_effect_with(running, move |running| {
        if was_running() && !*running {
            load_setup.call(());
            load.call(());
        }
        was_running.set(*running);
    });

    // While a run is going, an emulator that finished turns from 'Installing…' to installed: re-read both lists when
    // progress.done changes, throttled to once a second with a trailing read so the last change is not lost.
    let mut last_done = use_ref(|| progress.done);
    let mut last_refresh = use_ref(|| 0_i64);
    let mut refresh_timer = use_ref(|| None::<Timer>);
    use_effect_with((running, progress.done), move |(running, done)| {
        if !*running || *done == last_done() {
            last_done.set(*done);
            return;
        }
        last_done.set(*done);
        if refresh_timer().is_some() {
            return;
        }
        let mut refresh = move || {
            refresh_timer.set(None);
            last_refresh.set(rt::date_now());
            load_setup.call(());
            load.call(());
        };
        let wait = last_refresh() + 1000 - rt::date_now();
        match u64::try_from(wait) {
            Ok(wait) if wait > 0 => refresh_timer.set(Some(rt::set_timeout(wait, refresh))),
            _ => refresh(),
        }
    });
    use_unmount(move || rt::clear_timeout(refresh_timer.replace(None)));

    let start_setup = use_callback({
        let alive = alive.clone();
        let t = t.clone();
        move |ids: Option<Vec<String>>| {
            let (alive, t) = (alive.clone(), t.clone());
            rt::spawn_detached(async move {
                match api().setup_emulators(ids.as_deref()).await {
                    Ok(next) => {
                        // Nothing to do: no progress event will say the run ended.
                        let nothing_to_do = next.progress.total == 0;
                        alive.set(setup, Some(next));
                        if nothing_to_do && alive.get() {
                            load.call(());
                        }
                    }
                    Err(err) => failed(
                        "setupEmulators",
                        &err,
                        t.t("settingsEmulators.toasts.setupFailed"),
                    ),
                }
            });
        }
    });

    // Update all emulators: the call resolves when the run has ended (even one with nothing to update, which sends no
    // progress), with its report.
    let mut update_pending = use_signal(|| false);
    let start_update = {
        let alive = alive.clone();
        let t = t.clone();
        move |_: ()| {
            update_pending.set(true);
            let (alive, t) = (alive.clone(), t.clone());
            rt::spawn_detached(async move {
                match api().update_emulators().await {
                    Ok(next) => {
                        let summary = next.last_update.as_ref().map(update_summary);
                        alive.set(setup, Some(next));
                        if let Some(summary) = summary {
                            UI_STORE.toast(&summary.text, Some(summary.tone), None);
                        }
                        if alive.get() {
                            load.call(());
                        }
                    }
                    Err(err) => failed(
                        "updateEmulators",
                        &err,
                        t.t("settingsEmulators.toasts.updateFailed"),
                    ),
                }
                alive.set(update_pending, false);
            });
        }
    };

    let open_folder = {
        let t = t.clone();
        move |path: String| {
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().open_path(&path).await {
                    failed(
                        "openPath",
                        &err,
                        t.t("settingsEmulators.toasts.folderFailed"),
                    );
                }
            });
        }
    };

    let saver = Saver {
        alive: alive.clone(),
        patch,
    };
    let path_setter = PathSetter {
        saver: saver.clone(),
        emulators,
        overrides: settings.emulators.overrides.clone(),
        t: t.clone(),
    };
    let browse = use_callback({
        let path_setter = path_setter.clone();
        move |(id, name): (String, String)| {
            rt::spawn_detached(path_setter.clone().browse(id, name));
        }
    });
    let clear_path = use_callback(move |(id, name): (String, String)| {
        rt::spawn_detached(path_setter.clone().set(id, name, None));
    });

    let download = use_callback({
        let t = t.clone();
        move |url: String| {
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().open_external(&url).await {
                    failed(
                        "openExternal",
                        &err,
                        t.t("settingsEmulators.toasts.downloadFailed"),
                    );
                }
            });
        }
    });

    let choose_cores_dir = {
        let t = t.clone();
        move |_: ()| {
            let (saver, t) = (saver.clone(), t.clone());
            rt::spawn_detached(async move {
                let title = t.t("settingsEmulators.pickers.cores");
                match api().choose_folder(Some(&title)).await {
                    Ok(folder) => {
                        if let Some(folder) = folder.filter(|folder| !folder.is_empty()) {
                            saver.save(EmulatorsSettingsPatch {
                                cores_dir: Some(Some(folder)),
                                ..Default::default()
                            });
                        }
                    }
                    Err(err) => failed(
                        "chooseFolder",
                        &err,
                        t.t("settingsEmulators.toasts.folderPickerFailed"),
                    ),
                }
            });
        }
    };

    let mut toggle_expanded = move |id: &str| {
        expanded.with_mut(|expanded| {
            if !expanded.remove(id) {
                expanded.insert(id.to_string());
            }
        });
    };

    let setup = setup();
    let setup_running = running || setup.as_ref().is_some_and(|setup| setup.progress.total > 0);
    let update_pending = update_pending();
    let stage = if progress.total > 0 {
        progress.stage
    } else {
        setup.as_ref().and_then(|setup| setup.progress.stage)
    };
    let updating =
        update_pending || (setup_running && stage == Some(EmulatorSetupProgressStage::Updates));

    let emulators = emulators();
    let lead = match &emulators {
        Some(list) => t.tv(
            "settingsEmulators.lead",
            translate_vars! {
                "found" => list.iter().filter(|e| path_of(e).is_some()).count(),
                "total" => list.len(),
            },
        ),
        None => t.t("settingsEmulators.leadLoading"),
    };
    // RetroArch's own cores folder, when it was found.
    let detected_cores = emulators
        .iter()
        .flatten()
        .find(|e| e.id == "RETROARCH")
        .and_then(|e| e.cores_dir.clone())
        .filter(|dir| !dir.is_empty());
    let cores_dir = settings.emulators.cores_dir.clone();
    let cores_dir_set = cores_dir.as_deref().is_some_and(|dir| !dir.is_empty());
    let cores_description = match &detected_cores {
        Some(dir) if !cores_dir_set => t.tv(
            "settingsEmulators.cores.detected",
            translate_vars! { "path" => short_path(dir, None) },
        ),
        _ => t.t("settingsEmulators.cores.description"),
    };
    let cores_placeholder = if detected_cores.is_some() {
        t.t("settingsEmulators.cores.autoDetect")
    } else {
        t.t("settingsEmulators.cores.notSet")
    };
    let systems = systems();

    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsEmulators.title")} }
                p { class: "settings-section__lead", "{lead}" }
            }
        }

        if host().metadata_services && host().retro_achievements {
            RetroAchievementsAccount { credentials: settings.scrapers.retroachievements.clone() }
        }

        if host().emulator_setup {
            PlayOutEmulators {
                status: setup.clone(),
                running: setup_running || update_pending,
                updating,
                progress_label: emulator_setup_bar(&progress).map(|bar| bar.label),
                on_setup: move |_: ()| start_setup.call(None),
                on_update: start_update,
                on_open: open_folder,
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsEmulators.detected.title")} }
            if let Some(emulators) = emulators {
                {order_emulators(&emulators).into_iter().map(|emulator| {
                        let EmulatorStatus { id, name, found_by, searched_paths, download_url, .. } = emulator.clone();
                        let path = path_of(&emulator).map(str::to_string);
                        let is_found = path.is_some();
                        let open = expanded.read().contains(&id);
                        let installing = setup_running
                            && setup.as_ref().is_some_and(|setup| {
                                setup
                                    .items
                                    .iter()
                                    .any(|i| i.id == id && i.state == EmulatorSetupItemState::Installing)
                            });
                        let installable = emulator.installable == Some(true) && !is_found;
                        let download_url = download_url.filter(|url| !url.is_empty() && !installable);
                        let path_text = path
                            .as_deref()
                            .map_or_else(|| t.t("settingsEmulators.detected.notFound"), |path| short_path(path, None));
                        let install_icon = if installing {
                            rsx! { Spinner { size: SpinnerSize::Sm } }
                        } else {
                            rsx! { PackagePlus {} }
                        };
                        let install_text = if installing {
                            t.t("settingsEmulators.detected.installing")
                        } else {
                            t.t("settingsEmulators.detected.install")
                        };
                        let paths_icon = if open {
                            rsx! { ChevronUp {} }
                        } else {
                            rsx! { ChevronDown {} }
                        };
                        let paths_label = t.tv(
                            if open {
                                "settingsEmulators.detected.hidePathsLabel"
                            } else {
                                "settingsEmulators.detected.showPathsLabel"
                            },
                            translate_vars! { "name" => &name },
                        );
                        let paths_text = t.t(if open {
                            "settingsEmulators.detected.hidePaths"
                        } else {
                            "settingsEmulators.detected.searchedPaths"
                        });
                        let on_browse = {
                            let named = (id.clone(), name.clone());
                            move |_: ()| browse.call(named.clone())
                        };
                        let on_clear = {
                            let named = (id.clone(), name.clone());
                            move |_: ()| clear_path.call(named.clone())
                        };
                        let on_install = {
                            let id = id.clone();
                            move |_: ()| start_setup.call(Some(vec![id.clone()]))
                        };
                        let on_paths = {
                            let id = id.clone();
                            move |_: ()| toggle_expanded(&id)
                        };
                        rsx! {
                            div {
                                key: "{id}",
                                class: cx!("settings-card", (!is_found).then_some("settings-card--missing")),
                                div { class: "settings-row",
                                    span { class: "control__icon", Gamepad2 {} }
                                    div { class: "settings-row__text",
                                        span { class: "settings-row__label",
                                            "{name}"
                                            if found_by == Some(EmulatorStatusFoundBy::Override) {
                                                Chip { accent: true, class: "settings-row__chip",
                                                    {t.t("settingsEmulators.detected.customPath")}
                                                }
                                            } else if found_by == Some(EmulatorStatusFoundBy::Playout) {
                                                Chip { accent: true, class: "settings-row__chip",
                                                    {t.t("settingsEmulators.detected.installedByPlayOut")}
                                                }
                                            } else if is_found {
                                                Chip { class: "settings-row__chip",
                                                    {t.t("settingsEmulators.detected.detected")}
                                                }
                                            } else {
                                                Chip { class: "settings-row__chip settings-row__chip--warn",
                                                    {t.t("settingsEmulators.detected.notFound")}
                                                }
                                            }
                                        }
                                        span {
                                            class: cx!(
                                                "settings-row__value",
                                                (!is_found).then_some("settings-row__value--empty")
                                            ),
                                            title: emulator.path.clone(),
                                            "{path_text}"
                                        }
                                    }
                                    div { class: "settings-row__actions",
                                        // An Android emulator is an installed app, not a file to point at.
                                        if !IS_ANDROID {
                                            Button {
                                                focus_key: fk(SECTION, &format!("{id}:browse")),
                                                icon: rsx! { FolderOpen {} },
                                                on_press: on_browse,
                                                {t.t("settingsEmulators.detected.browse")}
                                            }
                                        }
                                        if found_by == Some(EmulatorStatusFoundBy::Override) {
                                            Button {
                                                focus_key: fk(SECTION, &format!("{id}:clear")),
                                                variant: ButtonVariant::Ghost,
                                                icon: rsx! { X {} },
                                                on_press: on_clear,
                                                {t.t("settingsEmulators.detected.clearOverride")}
                                            }
                                        }
                                        if installable {
                                            Button {
                                                focus_key: fk(SECTION, &format!("{id}:install")),
                                                variant: ButtonVariant::Secondary,
                                                icon: install_icon,
                                                disabled: setup_running,
                                                on_press: on_install,
                                                "{install_text}"
                                            }
                                        }
                                        if let Some(url) = download_url {
                                            Button {
                                                focus_key: fk(SECTION, &format!("{id}:download")),
                                                variant: if is_found { ButtonVariant::Ghost } else { ButtonVariant::Secondary },
                                                icon: rsx! { Download {} },
                                                on_press: move |_: ()| download.call(url.clone()),
                                                {t.t("settingsEmulators.detected.download")}
                                            }
                                        }
                                        Button {
                                            focus_key: fk(SECTION, &format!("{id}:paths")),
                                            variant: ButtonVariant::Ghost,
                                            icon_right: paths_icon,
                                            on_press: on_paths,
                                            aria_label: paths_label,
                                            "{paths_text}"
                                        }
                                    }
                                }
                                if open {
                                    div { class: "settings-paths",
                                        span { class: "settings-paths__title",
                                            {t.tv(
                                                "settingsEmulators.detected.locationsSearched",
                                                translate_vars! { "count" => searched_paths.len() },
                                            )}
                                        }
                                        if searched_paths.is_empty() {
                                            span { class: "settings-paths__item",
                                                {t.t("settingsEmulators.detected.noFindRules")}
                                            }
                                        }
                                        // PORT-NOTE: keyed by place too. A path can be searched twice (a folder listed twice in
                                        // PATH, an override the rules find again): React only warned about the repeated key,
                                        // Dioxus' diff needs each one once.
                                        for (at , path) in searched_paths.iter().enumerate() {
                                            span { key: "{at}:{path}", class: "settings-paths__item", "{path}" }
                                        }
                                    }
                                }
                            }
                        }
                    })}
            } else {
                Spinner { label: t.t("settingsEmulators.detected.searching"), class: "settings-spinner" }
            }
        }

        div { class: "section",
            div { class: "section__title", "RetroArch" }
            PathRow {
                focus_key: fk(SECTION, "cores"),
                icon: rsx! { Layers {} },
                label: t.t("settingsEmulators.cores.label"),
                description: cores_description,
                value: cores_dir,
                placeholder: cores_placeholder,
                on_choose: choose_cores_dir,
                on_clear: move |_: ()| {
                    patch.call(emulators_patch(EmulatorsSettingsPatch {
                        cores_dir: Some(None),
                        ..Default::default()
                    }))
                },
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsEmulators.ps3.title")} }
            Toggle {
                focus_key: fk(SECTION, "ps3AutoUpdate"),
                icon: rsx! { RefreshCw {} },
                label: t.t("settingsEmulators.ps3.label"),
                description: t.t("settingsEmulators.ps3.description"),
                checked: settings.emulators.ps3_auto_update,
                on_change: move |v: bool| {
                    patch.call(emulators_patch(EmulatorsSettingsPatch {
                        ps3_auto_update: Some(v),
                        ..Default::default()
                    }))
                },
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsEmulators.preferred.title")} }
            if let Some(systems) = systems {
                if systems.is_empty() {
                    p { class: "settings-note", {t.t("settingsEmulators.preferred.noSystems")} }
                }
                {order_systems(&systems).into_iter().filter(|system| !system.emulators.is_empty()).map(|system| {
                        let preferred = settings.emulators.preferred.clone();
                        let current = preferred
                            .get(&system.id)
                            .and_then(|name| find_emulator_command(&system.definition(), Some(name)))
                            .map(|command| command.id)
                            .unwrap_or_else(|| system.emulators[0].id.clone());
                        let (available, total) = (system.available_emulators.len(), system.emulators.len());
                        let description = if system.game_count > 0 {
                            t.tv(
                                "settingsEmulators.preferred.withGames",
                                translate_vars! {
                                    "count" => system.game_count,
                                    "available" => available,
                                    "total" => total,
                                },
                            )
                        } else {
                            t.tv(
                                "settingsEmulators.preferred.available",
                                translate_vars! { "available" => available, "total" => total },
                            )
                        };
                        let system_id = system.id.clone();
                        rsx! {
                            SelectField {
                                key: "{system.id}",
                                focus_key: fk(SECTION, &format!("preferred:{}", system.id)),
                                icon: rsx! { Cpu {} },
                                label: system.name.clone(),
                                description,
                                value: current,
                                options: emulator_options(&system, &t),
                                on_change: move |value: String| {
                                    let mut preferred = preferred.clone();
                                    preferred.insert(system_id.clone(), value);
                                    patch.call(emulators_patch(EmulatorsSettingsPatch {
                                        preferred: Some(preferred),
                                        ..Default::default()
                                    }))
                                },
                            }
                        }
                    })}
            } else {
                Spinner { label: t.t("settingsEmulators.preferred.loading"), class: "settings-spinner" }
            }
        }
    }
}

/// A system's emulator choices: the ones this PC has first, the others marked "(not found)".
fn emulator_options(system: &SystemInfo, t: &T) -> Vec<SelectOption> {
    let available: HashSet<String> = system.available_emulators.iter().cloned().collect();
    order_choices(&system.emulators, &available)
        .into_iter()
        .map(|command| {
            let label = if available.contains(&command.id) {
                command.label
            } else {
                t.tv(
                    "settingsEmulators.preferred.notFound",
                    translate_vars! { "label" => command.label },
                )
            };
            SelectOption::new(command.id, label)
        })
        .collect()
}

#[derive(Props, Clone, PartialEq)]
struct PlayOutEmulatorsProps {
    // `!optional`: passed as an Option, like the original's `EmulatorSetupStatus | null`.
    #[props(!optional)]
    status: Option<EmulatorSetupStatus>,
    running: bool,
    /// The run going on is Update all emulators.
    updating: bool,
    /// What the setup is doing right now (the bottom bar's text); None when idle.
    #[props(!optional)]
    progress_label: Option<String>,
    on_setup: EventHandler<()>,
    /// Update all emulators.
    on_update: EventHandler<()>,
    on_open: EventHandler<String>,
}

/// Where PlayOut installs its own emulators, the BIOS folder they all read, and the Set up emulators button.
#[component]
fn PlayOutEmulators(props: PlayOutEmulatorsProps) -> Element {
    let PlayOutEmulatorsProps {
        status,
        running,
        updating,
        progress_label,
        on_setup,
        on_update,
        on_open,
    } = props;
    let t = use_t();
    let Some(status) = status else {
        return rsx! {
            div { class: "section",
                div { class: "section__title", {t.t("settingsEmulators.playout.title")} }
                Spinner { label: t.t("settingsEmulators.playout.reading"), class: "settings-spinner" }
            }
        };
    };
    let count =
        |state: EmulatorSetupItemState| status.items.iter().filter(move |i| i.state == state);
    let installed = count(EmulatorSetupItemState::Installed).count();
    let is_pending = count(EmulatorSetupItemState::Missing).next().is_some()
        || count(EmulatorSetupItemState::Failed).next().is_some();
    // Said once the run is over.
    let failures: Vec<(String, String)> = if running {
        Vec::new()
    } else {
        count(EmulatorSetupItemState::Failed)
            .map(|item| {
                let text = match item.error.as_deref().filter(|error| !error.is_empty()) {
                    Some(error) => t.tv(
                        "settingsEmulators.playout.failedWithError",
                        translate_vars! { "name" => &item.name, "error" => error },
                    ),
                    None => t.tv(
                        "settingsEmulators.playout.failed",
                        translate_vars! { "name" => &item.name },
                    ),
                };
                (item.id.clone(), text)
            })
            .collect()
    };
    let report = status
        .last_update
        .as_ref()
        .filter(|_| !running)
        .map(update_report_lines)
        .unwrap_or_default();
    let state_text = if running {
        progress_label.unwrap_or_else(|| t.t("settingsEmulators.playout.settingUp"))
    } else {
        t.tv(
            "settingsEmulators.playout.installedCount",
            translate_vars! { "installed" => installed, "total" => status.items.len() },
        )
    };
    let shows_setup = if running { !updating } else { is_pending };
    let setup_icon = if running {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { Download {} }
    };
    let setup_text = t.t(if running {
        "settingsEmulators.playout.setupRunning"
    } else {
        "settingsEmulators.playout.setup"
    });
    let update_desc = t.t(if installed == 0 {
        "settingsEmulators.playout.update.first"
    } else {
        "settingsEmulators.playout.update.description"
    });
    let update_icon = if updating {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else if installed == 0 {
        rsx! { RefreshCwOff {} }
    } else {
        rsx! { RefreshCw {} }
    };
    let update_text = t.t(if updating {
        "settingsEmulators.playout.update.running"
    } else {
        "settingsEmulators.playout.update.button"
    });
    let open_root = {
        let root = status.root.clone();
        move |_: ()| on_open.call(root.clone())
    };
    let open_bios = {
        let bios_dir = status.bios_dir.clone();
        move |_: ()| on_open.call(bios_dir.clone())
    };
    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsEmulators.playout.title")} }
            div { class: "settings-row",
                span { class: "control__icon", HardDrive {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsEmulators.playout.installedIn")} }
                    span { class: "settings-row__value", title: "{status.root}", {short_path(&status.root, None)} }
                    span { class: "settings-row__desc", "{state_text}" }
                }
                div { class: "settings-row__actions",
                    if shows_setup {
                        Button {
                            focus_key: fk(SECTION, "setup"),
                            variant: ButtonVariant::Primary,
                            icon: setup_icon,
                            disabled: running,
                            on_press: on_setup,
                            "{setup_text}"
                        }
                    }
                    Button {
                        focus_key: fk(SECTION, "setup-root"),
                        icon: rsx! { FolderOpen {} },
                        on_press: open_root,
                        {t.t("settingsEmulators.playout.open")}
                    }
                }
            }
            div { class: "settings-row",
                span { class: "control__icon", KeyRound {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsEmulators.playout.bios.label")} }
                    span { class: "settings-row__value", title: "{status.bios_dir}",
                        {short_path(&status.bios_dir, None)}
                    }
                    span { class: "settings-row__desc", {t.t("settingsEmulators.playout.bios.description")} }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "setup-bios"),
                        icon: rsx! { FolderOpen {} },
                        on_press: open_bios,
                        {t.t("settingsEmulators.playout.open")}
                    }
                }
            }
            div { class: "settings-row",
                span { class: "control__icon", RefreshCw {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsEmulators.playout.update.label")} }
                    span { class: "settings-row__desc", "{update_desc}" }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "update-all"),
                        variant: ButtonVariant::Secondary,
                        icon: update_icon,
                        disabled: running || installed == 0,
                        on_press: on_update,
                        "{update_text}"
                    }
                }
            }
            if !report.is_empty() {
                ul {
                    class: "settings-update-report",
                    aria_label: t.t("settingsEmulators.playout.update.reportLabel"),
                    for line in report {
                        li {
                            key: "{line.id}",
                            class: cx!(
                                "settings-update-report__item",
                                (line.tone == UpdateReportTone::Warn).then_some("settings-update-report__item--warn")
                            ),
                            span { class: "settings-update-report__name", "{line.name}" }
                            span { class: "settings-update-report__text", "{line.text}" }
                        }
                    }
                }
            }
            for (id, text) in failures {
                p { key: "{id}", class: "settings-note settings-note--missing", role: "status", "{text}" }
            }
            for notice in status.notices.iter() {
                p { key: "{notice}", class: "settings-note settings-note--missing", role: "status", "{notice}" }
            }
        }
    }
}
