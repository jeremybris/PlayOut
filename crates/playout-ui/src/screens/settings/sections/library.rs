//! Settings › Library: the sources with their toggles and Scan buttons, the ES-DE and Emulation folders, Offline Mode,
//! the cover size, what the Library shows, and its tabs. The port of sections/Library.tsx.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::emulation_move::{EmulationMoveRequest, EmulationMoveRequestKind};
use playout_shared::host_platform::{HostCaps, HostPlatform};
use playout_shared::translate_vars;
use playout_shared::types::{
    EnabledSetting, LibrarySettingsPatch, Platform, PlayOutEvent, PlayOutEventName, ScanProgress,
    ScanProgressPhase, Settings, SettingsPatch, SourceId, SourceStatus, UiSettingsPatch,
};

use super::alive::{use_alive, Alive};
use super::tabs::LibraryTabsSettings;
use crate::api::client::api;
use crate::api_ctx::use_api_event;
use crate::components::button::{Button, ButtonVariant};
use crate::components::platform_badge::{PlatformBadge, PlatformBadgeSize};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::toggle::Toggle;
use crate::i18n::{use_t, T};
use crate::icons::{Copy, Download, Eye, FolderTree, Package, RefreshCw, Save, WifiOff};
use crate::lib::format::format_relative_day;
use crate::lib::host::host;
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::screens::settings::common::{fk, SectionProps, LOG};
use crate::screens::settings::cover_size_row::CoverSizeRow;
use crate::screens::settings::path_row::PathRow;
use crate::state::library::use_library_store;
use crate::state::offline_mode::{
    retry_offline_download, use_offline_mode_status, use_offline_mode_store,
};
use crate::state::peerparty::{peer_party_busy, peer_party_progress_text};
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{Modal, SettingsSection, ToastKind, UI_STORE};
use crate::window_local::WindowLocal;

const SECTION: SettingsSection = SettingsSection::Library;

/// What this system can do. A test puts another one's here (what the mocked `lib/host` was).
pub(super) static HOST: WindowLocal<Cell<fn() -> &'static HostCaps>> =
    WindowLocal::new(|| Cell::new(host));

/// `patch({ library })`.
fn library_patch(library: LibrarySettingsPatch) -> SettingsPatch {
    SettingsPatch {
        library: Some(library),
        ..Default::default()
    }
}

/// A button's icon: a small spinner while it is busy.
pub(super) fn busy_icon(busy: bool, icon: Element) -> Element {
    if busy {
        rsx! {
            Spinner { size: SpinnerSize::Sm }
        }
    } else {
        icon
    }
}

/// Two Windows paths name the same folder (case, slashes and a trailing separator ignored).
fn same_path(a: Option<&str>, b: Option<&str>) -> bool {
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    match (a, b) {
        (Some(a), Some(b)) => !a.is_empty() && !b.is_empty() && norm(a) == norm(b),
        _ => false,
    }
}

/// A source's line under its toggle: scan under way, error, or its games, client version and last scan.
fn status_text(t: &T, source: &SourceStatus, progress: Option<&ScanProgress>) -> String {
    match progress {
        Some(progress) if progress.phase == ScanProgressPhase::Detecting => {
            return t.t("settingsLibrary.sources.status.detecting");
        }
        Some(progress) if progress.phase == ScanProgressPhase::Scanning => {
            return t.tv(
                "settingsLibrary.sources.status.scanning",
                translate_vars! { "count" => progress.found },
            );
        }
        _ => {}
    }
    if let Some(error) = source.error.as_deref().filter(|error| !error.is_empty()) {
        return t.tv(
            "settingsLibrary.sources.status.error",
            translate_vars! { "error" => error },
        );
    }
    let games = || {
        t.tv(
            "settingsLibrary.sources.status.games",
            translate_vars! { "count" => source.game_count },
        )
    };
    let mut parts: Vec<String> = Vec::new();
    if matches!(source.id, SourceId::Rom | SourceId::Manual) {
        parts.push(games());
    } else if source.client.installed {
        let version = source.client.version.as_deref().filter(|v| !v.is_empty());
        parts.push(match version {
            Some(version) => t.tv(
                "settingsLibrary.sources.status.detectedVersion",
                translate_vars! { "version" => version },
            ),
            None => t.t("settingsLibrary.sources.status.detected"),
        });
        parts.push(games());
    } else {
        parts.push(t.t("settingsLibrary.sources.status.notInstalled"));
    }
    if let Some(at) = source.last_scan_at.as_deref().filter(|at| !at.is_empty()) {
        parts.push(t.tv(
            "settingsLibrary.sources.status.lastScan",
            translate_vars! { "when" => format_relative_day(Some(at), None, None) },
        ));
    }
    parts.join(" · ")
}

/// The section's sources and the scans it started (`loadSources` and `scan` of the original).
///
/// PORT-NOTE: a scan or a load that outlives the section still ends with its toast, as the promises did; only the
/// section's own state is left alone then (`Alive`).
#[derive(Clone)]
struct Scanner {
    t: T,
    alive: Alive,
    sources: Signal<Option<Vec<SourceStatus>>>,
    progress: Signal<HashMap<SourceId, ScanProgress>>,
    /// What is being scanned: a source's id (several: joined with commas), or 'all'.
    scanning: Signal<HashSet<String>>,
}

impl Scanner {
    /// The sources' status, read again.
    fn load(&self) {
        let this = self.clone();
        rt::spawn_detached(async move {
            match api().get_sources().await {
                Ok(sources) => this.alive.set(this.sources, Some(sources)),
                Err(err) => {
                    LOG.error(format_args!("getSources failed: {err}"));
                    UI_STORE.toast(
                        &this.t.t("settingsLibrary.toasts.sourcesFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            }
        });
    }

    /// Scan `ids` (every enabled source when `None`).
    fn scan(&self, ids: Option<Vec<SourceId>>) {
        let key = match &ids {
            Some(ids) => ids
                .iter()
                .map(SourceId::as_str)
                .collect::<Vec<_>>()
                .join(","),
            None => "all".to_string(),
        };
        self.alive.update(self.scanning, |scanning| {
            scanning.insert(key.clone());
        });
        let this = self.clone();
        rt::spawn_detached(async move {
            match api().scan_sources(ids.as_deref()).await {
                Ok(result) => {
                    UI_STORE.toast(
                        &this.t.tv(
                            "settingsLibrary.toasts.scanFinished",
                            translate_vars! {
                                "added" => result.added,
                                "updated" => result.updated,
                                "removed" => result.removed,
                            },
                        ),
                        Some(ToastKind::Success),
                        None,
                    );
                    this.alive.set(this.sources, Some(result.sources));
                }
                Err(err) => {
                    LOG.error(format_args!("scanSources failed: {err}"));
                    UI_STORE.toast(
                        &this.t.t("settingsLibrary.toasts.scanFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                    this.load();
                }
            }
            this.alive.update(this.scanning, |scanning| {
                scanning.remove(&key);
            });
            this.alive.set(this.progress, HashMap::new());
        });
    }

    /// Changing the Emulation folder moves it (EmulationMoveDialog: what moves, its size, then the move). The ROM
    /// folder is its roms folder (main keeps it so): once it changed, the ROMs are scanned again.
    fn move_emulation(&self, kind: EmulationMoveRequestKind, picked: Option<String>) {
        let this = self.clone();
        UI_STORE.open_modal(Modal::EmulationMove {
            request: EmulationMoveRequest { kind, picked },
            offer: None,
            on_done: Some(Rc::new(move |_dir| this.scan(Some(vec![SourceId::Rom])))),
        });
    }
}

/// Ask for a folder and hand it to `then`; nothing when the picker was cancelled, a toast when it failed.
fn pick_folder(t: &T, title: &str, then: impl FnOnce(String) + 'static) {
    let t = t.clone();
    let title = t.t(title);
    rt::spawn_detached(async move {
        match api().choose_folder(Some(&title)).await {
            Ok(folder) => {
                if let Some(folder) = folder.filter(|folder| !folder.is_empty()) {
                    then(folder);
                }
            }
            Err(err) => {
                LOG.error(format_args!("chooseFolder failed: {err}"));
                UI_STORE.toast(
                    &t.t("settingsLibrary.toasts.folderPickerFailed"),
                    Some(ToastKind::Error),
                    None,
                );
            }
        }
    });
}

/// Import the ES-DE game lists and art; the toast says how much came.
async fn import_esde(t: T) {
    match api().import_esde().await {
        Ok(result) => {
            // Two counts, each with its own plural, joined into one summary.
            let summary = t.tv(
                "settingsLibrary.toasts.esdeSummary",
                translate_vars! {
                    "games" => t.tv(
                        "settingsLibrary.toasts.esdeGamesUpdated",
                        translate_vars! { "count" => result.games_updated },
                    ),
                    "images" => t.tv(
                        "settingsLibrary.toasts.esdeImagesCopied",
                        translate_vars! { "count" => result.media_copied },
                    ),
                },
            );
            let text = match result.message.filter(|message| !message.is_empty()) {
                Some(message) => t.tv(
                    "settingsLibrary.toasts.esdeMessage",
                    translate_vars! { "message" => message, "summary" => summary },
                ),
                None => t.tv(
                    "settingsLibrary.toasts.esdeDone",
                    translate_vars! { "summary" => summary },
                ),
            };
            let kind = if result.games_updated > 0 || result.media_copied > 0 {
                ToastKind::Success
            } else {
                ToastKind::Info
            };
            UI_STORE.toast(&text, Some(kind), None);
        }
        Err(err) => {
            LOG.error(format_args!("importEsde failed: {err}"));
            UI_STORE.toast(
                &t.t("settingsLibrary.toasts.esdeFailed"),
                Some(ToastKind::Error),
                None,
            );
        }
    }
}

/// Whether `source` is switched on (a source the settings do not name yet is).
fn source_enabled(settings: &Settings, source: SourceId) -> bool {
    settings
        .library
        .sources
        .get(&source)
        .map_or(true, |setting| setting.enabled)
}

/// Sources with enable toggles and Scan buttons, ROM / ES-DE folders, visibility toggles.
#[component]
pub fn LibrarySection(props: SectionProps) -> Element {
    let patch = props.patch;
    let settings = &props.settings;
    let library = &settings.library;
    let host = HOST.get()();
    let t = use_t();
    let platforms_by_id = use_library_store(|s| s.platforms_by_id.clone());
    let sources = use_signal(|| None::<Vec<SourceStatus>>);
    let mut progress = use_signal(HashMap::<SourceId, ScanProgress>::new);
    let scanning = use_signal(HashSet::<String>::new);
    let mut importing = use_signal(|| false);
    let alive = use_alive();
    let scanner = Scanner {
        t: t.clone(),
        alive: alive.clone(),
        sources,
        progress,
        scanning,
    };

    // Again when the language changes, as in the original (`loadSources` depended on `t`).
    use_effect_with(t.clone(), {
        let scanner = scanner.clone();
        move |_| scanner.load()
    });

    use_api_event(PlayOutEventName::ScanProgress, move |event| {
        if let PlayOutEvent::ScanProgress(next) = event {
            progress.write().insert(next.source_id, next.clone());
        }
    });

    let choose_esde = {
        let (t, alive) = (t.clone(), alive.clone());
        move |_: ()| {
            let alive = alive.clone();
            pick_folder(&t, "settingsLibrary.folders.esde.picker", move |folder| {
                let next = library_patch(LibrarySettingsPatch {
                    esde_home: Some(Some(folder)),
                    ..Default::default()
                });
                if alive.get() {
                    patch.call(next);
                } else {
                    // PORT-NOTE: the section closed while the picker was open, and its `patch` with it: the same save,
                    // straight to the store.
                    rt::spawn_detached(async move {
                        SETTINGS_STORE.update(next).await;
                    });
                }
            });
        }
    };

    let choose_emulation = {
        let scanner = scanner.clone();
        move |_: ()| {
            let mover = scanner.clone();
            pick_folder(
                &scanner.t,
                "settingsLibrary.folders.emulation.picker",
                move |folder| mover.move_emulation(EmulationMoveRequestKind::Choose, Some(folder)),
            );
        }
    };

    // PlayOut's own Emulation folder, shown while no other is chosen (an older install's, in its data folder), and the
    // default Documents\Emulation, which the Default button moves the folder to.
    let mut default_emulation_dir = use_signal(|| None::<String>);
    let mut documents_emulation_dir = use_signal(|| None::<String>);
    use_mount(move || {
        let task = spawn(async move {
            // A failure leaves both unknown.
            let Ok(info) = api().get_app_info().await else {
                return;
            };
            let sep = if info.user_data_path.contains('\\') {
                '\\'
            } else {
                '/'
            };
            default_emulation_dir.set(Some(format!("{}{sep}Emulation", info.user_data_path)));
            if !info.documents_path.is_empty() {
                let documents = info.documents_path.trim_end_matches(['\\', '/']);
                documents_emulation_dir.set(Some(format!("{documents}{sep}Emulation")));
            }
        });
        move || task.cancel()
    });

    // Generate: an Emulation folder inside the folder the user picks; the one in use moves there (with every folder of
    // the layout it lacks made afterwards).
    let generate = use_callback({
        let scanner = scanner.clone();
        move |_: ()| {
            let mover = scanner.clone();
            pick_folder(
                &scanner.t,
                "settingsLibrary.folders.emulation.generatePicker",
                move |folder| {
                    mover.move_emulation(EmulationMoveRequestKind::Generate, Some(folder))
                },
            );
        }
    });

    let on_import_esde = {
        let (t, alive) = (t.clone(), alive.clone());
        move |_: ()| {
            importing.set(true);
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                import_esde(t).await;
                alive.set(importing, false);
            });
        }
    };

    let scanning_all = scanning.read().contains("all");
    let default_dir = default_emulation_dir();
    let documents_dir = documents_emulation_dir();
    let emulation_in_use = library
        .emulation_dir
        .as_deref()
        .filter(|dir| !dir.is_empty())
        .or(default_dir.as_deref());
    // Default moves the folder in use (the setting's, else the older default) to Documents\Emulation: offered whenever
    // that is not the folder in use already.
    let can_move_to_default =
        documents_dir.is_some() && !same_path(emulation_in_use, documents_dir.as_deref());
    let emulation_placeholder = match &default_dir {
        Some(path) => t.tv(
            "settingsLibrary.folders.emulation.placeholderPath",
            translate_vars! { "path" => path },
        ),
        None => t.t("settingsLibrary.folders.emulation.placeholder"),
    };
    let scan_all = {
        let scanner = scanner.clone();
        move |_: ()| scanner.scan(None)
    };
    let move_to_default = {
        let scanner = scanner.clone();
        move |_: ()| scanner.move_emulation(EmulationMoveRequestKind::Default, None)
    };
    let sources = sources();

    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsLibrary.title")} }
                p { class: "settings-section__lead", {t.t("settingsLibrary.lead")} }
            }
            Button {
                focus_key: fk(SECTION, "scanAll"),
                variant: ButtonVariant::Primary,
                icon: busy_icon(scanning_all, rsx! { RefreshCw {} }),
                disabled: scanning_all,
                on_press: scan_all,
                {t.t("settingsLibrary.scanAll")}
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsLibrary.sources.title")} }
            if let Some(sources) = sources {
                for source in sources {
                    SourceRow {
                        key: "{source.id}",
                        platform: platforms_by_id.get(source.id.as_str()).cloned(),
                        description: status_text(&t, &source, progress.read().get(&source.id)),
                        enabled: source_enabled(settings, source.id),
                        busy: scanning_all || scanning.read().contains(source.id.as_str()),
                        on_change: {
                            let sources = library.sources.clone();
                            let id = source.id;
                            move |enabled: bool| {
                                let mut sources = sources.clone();
                                sources.insert(id, EnabledSetting { enabled });
                                patch.call(library_patch(LibrarySettingsPatch {
                                    sources: Some(sources),
                                    ..Default::default()
                                }));
                            }
                        },
                        on_scan: {
                            let scanner = scanner.clone();
                            let id = source.id;
                            move |_: ()| scanner.scan(Some(vec![id]))
                        },
                        source,
                    }
                }
            } else {
                Spinner {
                    label: t.t("settingsLibrary.sources.detecting"),
                    class: "settings-spinner",
                }
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsLibrary.folders.title")} }
            if host.metadata_services {
                PathRow {
                    focus_key: fk(SECTION, "esde"),
                    icon: rsx! { Package {} },
                    label: t.t("settingsLibrary.folders.esde.label"),
                    description: t.t("settingsLibrary.folders.esde.description"),
                    value: library.esde_home.clone(),
                    placeholder: t.t("settingsLibrary.folders.esde.placeholder"),
                    clear_label: t.t("settingsLibrary.folders.esde.clear"),
                    on_choose: choose_esde,
                    on_clear: move |_: ()| patch.call(library_patch(LibrarySettingsPatch {
                        esde_home: Some(None),
                        ..Default::default()
                    })),
                    extra: rsx! {
                        Button {
                            focus_key: fk(SECTION, "importEsde"),
                            icon: busy_icon(importing(), rsx! { Download {} }),
                            disabled: importing(),
                            on_press: on_import_esde,
                            {t.t("settingsLibrary.folders.esde.import")}
                        }
                    },
                }
            }
            PathRow {
                focus_key: fk(SECTION, "emulation"),
                icon: rsx! { FolderTree {} },
                label: t.t("settingsLibrary.folders.emulation.label"),
                description: t.t("settingsLibrary.folders.emulation.description"),
                value: library.emulation_dir.clone(),
                placeholder: emulation_placeholder,
                clear_label: t.t("settingsLibrary.folders.emulation.clear"),
                on_generate: (host.platform != HostPlatform::Android).then_some(generate),
                on_choose: choose_emulation,
                on_clear: move_to_default,
                clear_enabled: can_move_to_default,
            }
            // PC Saves (main/pc-saves): each added game's save folder is chosen in its Edit sheet.
            if host.pc_saves {
                Toggle {
                    focus_key: fk(SECTION, "copyPcSaves"),
                    icon: rsx! { Save {} },
                    label: t.t("settingsLibrary.folders.copyPcSaves.label"),
                    description: t.t("settingsLibrary.folders.copyPcSaves.description"),
                    checked: library.copy_pc_saves,
                    on_change: move |v: bool| patch.call(library_patch(LibrarySettingsPatch {
                        copy_pc_saves: Some(v),
                        ..Default::default()
                    })),
                }
            }
        }

        // Offline Mode (the core's peerparty::offline_release): Windows and Linux only (host caps).
        if host.offline_mode {
            OfflineModeSection {
                on: library.offline_mode,
                on_change: move |v: bool| patch.call(library_patch(LibrarySettingsPatch {
                    offline_mode: Some(v),
                    ..Default::default()
                })),
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsLibrary.coverSize.title")} }
            // Every Library tab draws its covers at this size (library_grid.rs).
            CoverSizeRow {
                focus_key: fk(SECTION, "coverSize"),
                value: settings.ui.library_cover_scale,
                on_change: move |scale: f64| patch.call(SettingsPatch {
                    ui: Some(UiSettingsPatch {
                        library_cover_scale: Some(scale),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsLibrary.visibility.title")} }
            Toggle {
                focus_key: fk(SECTION, "showHidden"),
                icon: rsx! { Eye {} },
                label: t.t("settingsLibrary.visibility.showHidden.label"),
                description: t.t("settingsLibrary.visibility.showHidden.description"),
                checked: library.show_hidden,
                on_change: move |v: bool| patch.call(library_patch(LibrarySettingsPatch {
                    show_hidden: Some(v),
                    ..Default::default()
                })),
            }
            Toggle {
                focus_key: fk(SECTION, "showUninstalled"),
                icon: rsx! { Package {} },
                label: t.t("settingsLibrary.visibility.showUninstalled.label"),
                description: t.t("settingsLibrary.visibility.showUninstalled.description"),
                checked: library.show_uninstalled,
                on_change: move |v: bool| patch.call(library_patch(LibrarySettingsPatch {
                    show_uninstalled: Some(v),
                    ..Default::default()
                })),
            }
            Toggle {
                focus_key: fk(SECTION, "showDuplicates"),
                icon: rsx! { Copy {} },
                label: t.t("settingsLibrary.visibility.showDuplicates.label"),
                description: t.t("settingsLibrary.visibility.showDuplicates.description"),
                checked: library.show_duplicates,
                on_change: move |v: bool| patch.call(library_patch(LibrarySettingsPatch {
                    show_duplicates: Some(v),
                    ..Default::default()
                })),
            }
        }

        LibraryTabsSettings { settings: settings.clone() }
    }
}

/// One source: its badge, its toggle with the status line, and its Scan button (inline in the original's `map`).
#[component]
fn SourceRow(
    source: SourceStatus,
    platform: Option<Platform>,
    description: String,
    enabled: bool,
    busy: bool,
    on_change: EventHandler<bool>,
    on_scan: EventHandler<()>,
) -> Element {
    let t = use_t();
    let id = source.id;
    let icon = platform.is_none().then(|| id.to_string());
    rsx! {
        div { class: "settings-row settings-row--source",
            PlatformBadge {
                platform,
                icon,
                name: source.name.clone(),
                size: PlatformBadgeSize::Md,
            }
            Toggle {
                class: "settings-row__toggle",
                focus_key: fk(SECTION, &format!("source:{id}")),
                label: source.name,
                description,
                checked: enabled,
                on_change,
            }
            Button {
                focus_key: fk(SECTION, &format!("scan:{id}")),
                icon: busy_icon(busy, rsx! { RefreshCw {} }),
                disabled: busy || !enabled,
                on_press: on_scan,
                {t.t("settingsLibrary.sources.scan")}
            }
        }
    }
}

/// Settings › Library › Offline Mode: the toggle, what it does (anti-cheat games start normally, cloud saves may not
/// sync, internet play is off) and, while it is on, the state of its PeerParty download with Try again after a failure.
#[component]
fn OfflineModeSection(on: bool, on_change: EventHandler<bool>) -> Element {
    let t = use_t();
    let status = use_offline_mode_status(on);
    let retrying = use_offline_mode_store(|s| s.retrying);
    let progress = status
        .as_ref()
        .and_then(|status| status.progress.as_ref())
        .filter(|progress| peer_party_busy(Some(*progress)));
    let error = status
        .as_ref()
        .and_then(|status| status.error.as_deref())
        .filter(|error| !error.is_empty());
    let line = match &status {
        _ if !on => None,
        None => None,
        Some(status) => Some(if let Some(progress) = progress {
            peer_party_progress_text(progress)
        } else if let Some(error) = error {
            t.tv(
                "settingsLibrary.offlineMode.status.failed",
                translate_vars! { "error" => error },
            )
        } else if status.installed {
            t.tv(
                "settingsLibrary.offlineMode.status.ready",
                translate_vars! { "name" => status.name.as_deref().unwrap_or("PeerParty") },
            )
        } else {
            t.t("settingsLibrary.offlineMode.status.notDownloaded")
        }),
    };
    let can_retry = error.is_some() && progress.is_none();
    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsLibrary.offlineMode.title")} }
            Toggle {
                focus_key: fk(SECTION, "offlineMode"),
                icon: rsx! { WifiOff {} },
                label: t.t("settingsLibrary.offlineMode.label"),
                description: t.t("settingsLibrary.offlineMode.description"),
                checked: on,
                on_change,
            }
            if let Some(line) = line {
                div { class: "settings-row",
                    div { class: "settings-row__text",
                        span { class: "settings-row__desc", role: "status", "{line}" }
                    }
                    if can_retry {
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: fk(SECTION, "offlineModeRetry"),
                                icon: busy_icon(retrying, rsx! { RefreshCw {} }),
                                disabled: retrying,
                                on_press: move |_: ()| retry_offline_download(),
                                {t.t("settingsLibrary.offlineMode.retry")}
                            }
                        }
                    }
                }
            }
        }
    }
}
