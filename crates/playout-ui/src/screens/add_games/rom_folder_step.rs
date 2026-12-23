//! The ROM folder card of Add Games: the port of AddGames/RomFolderStep.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use futures::future::LocalBoxFuture;
use playout_shared::emulation_move::{EmulationMoveRequest, EmulationMoveRequestKind};
use playout_shared::translate_vars;
use playout_shared::types::{ImportResult, ScanProgress, ScanResult, SourceStatus};

use crate::api::client::api;
use crate::components::button::Button;
use crate::components::chip::Chip;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::{Download, FolderOpen, FolderPlus, RefreshCw};
use crate::lib::host::host;
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::ui::{Modal, ToastKind, UI_STORE};

use super::alive::{use_alive, Alive};
use super::source_card::ScanLiveText;

const LOG: Log = create_log("addgames:rom");

/// `onScan: () => Promise<ScanResult | null>`.
///
/// PORT-NOTE: an `Rc` and not a Dioxus `Callback`: the Emulation folder's dialog calls it when its move is done, which
/// can be after Add Games was closed, when a `Callback` of the closed modal would panic.
#[derive(Clone)]
pub struct ScanRoms(Rc<dyn Fn() -> LocalBoxFuture<'static, Option<ScanResult>>>);

impl ScanRoms {
    pub fn new(scan: impl Fn() -> LocalBoxFuture<'static, Option<ScanResult>> + 'static) -> Self {
        Self(Rc::new(scan))
    }

    pub fn call(&self) -> LocalBoxFuture<'static, Option<ScanResult>> {
        (self.0)()
    }
}

impl PartialEq for ScanRoms {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct RomFolderStepProps {
    /// settings.library.roms_root: always the Emulation folder's roms folder (`None` only before settings load).
    pub roms_root: Option<String>,
    /// The 'rom' entry from api.get_sources(), when loaded.
    #[props(default)]
    pub source: Option<SourceStatus>,
    #[props(default)]
    pub progress: Option<ScanProgress>,
    pub scanning: bool,
    /// ROM games already in the library (enables "Import ES-DE data").
    pub rom_game_count: i64,
    /// Scan the ROM folder (the parent owns scanning state and toasts); resolves `None` when the scan failed.
    pub on_scan: ScanRoms,
}

#[derive(Debug, Clone, PartialEq)]
struct RomSummarySystem {
    id: String,
    name: String,
    count: i64,
}

#[derive(Debug, Clone, PartialEq)]
struct RomSummary {
    systems: Vec<RomSummarySystem>,
    unknown_folders: Vec<String>,
    added: i64,
    updated: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Working {
    Choose,
    Import,
}

/// The card's state and what its buttons do with it (the `useCallback`s of the original).
#[derive(Clone)]
struct RomActions {
    alive: Alive,
    working: Signal<Option<Working>>,
    summary: Signal<Option<RomSummary>>,
    imported: Signal<Option<ImportResult>>,
    error: Signal<Option<String>>,
    on_scan: ScanRoms,
    t: T,
}

impl RomActions {
    /// What choosing a folder and importing start with: false while the card is busy already.
    fn start(&self, work: Working, scanning: bool) -> bool {
        if self.working.peek().is_some() || scanning {
            return false;
        }
        self.alive.set(self.working, Some(work));
        self.alive.set(self.error, None);
        true
    }

    async fn rescan(self) {
        let alive = &self.alive;
        alive.set(self.error, None);
        let Some(result) = self.on_scan.call().await else {
            return;
        };
        match api().get_systems().await {
            Ok(systems) => alive.set(
                self.summary,
                Some(RomSummary {
                    systems: systems
                        .into_iter()
                        .filter(|s| s.game_count > 0)
                        .map(|s| RomSummarySystem {
                            id: s.id,
                            name: s.name,
                            count: s.game_count,
                        })
                        .collect(),
                    unknown_folders: result.unknown_folders.unwrap_or_default(),
                    added: result.added,
                    updated: result.updated,
                }),
            ),
            Err(err) => {
                LOG.error(format_args!("getSystems failed: {err}"));
                alive.set(
                    self.error,
                    Some(self.t.tv(
                        "addGames.rom.systemListFailed",
                        translate_vars! { "error" => err.to_string() },
                    )),
                );
            }
        }
    }

    /// The ROM folder is the Emulation folder's roms folder (the core keeps it so): another Emulation folder moves the
    /// one in use there (EmulationMoveDialog), then a scan.
    async fn choose_folder(self) {
        let title = self.t.t("addGames.rom.chooseEmulation");
        match api().choose_folder(Some(&title)).await {
            Ok(folder) => {
                if let Some(folder) = folder.filter(|folder| !folder.is_empty()) {
                    let actions = self.clone();
                    UI_STORE.open_modal(Modal::EmulationMove {
                        request: EmulationMoveRequest {
                            kind: EmulationMoveRequestKind::Choose,
                            picked: Some(folder),
                        },
                        offer: None,
                        on_done: Some(Rc::new(move |dir: String| {
                            UI_STORE.toast(
                                &actions.t.tv(
                                    "addGames.rom.folderSet",
                                    translate_vars! { "folder" => dir },
                                ),
                                None,
                                None,
                            );
                            actions.alive.set(actions.imported, None);
                            rt::spawn_detached(actions.clone().rescan());
                        })),
                    });
                }
            }
            Err(err) => {
                LOG.error(format_args!("choosing the Emulation folder failed: {err}"));
                self.alive.set(self.error, Some(err.to_string()));
                UI_STORE.toast(
                    &self.t.t("addGames.rom.setFailed"),
                    Some(ToastKind::Error),
                    None,
                );
            }
        }
        self.alive.set(self.working, None);
    }

    async fn import_esde(self) {
        let t = &self.t;
        match api().import_esde().await {
            Ok(result) => {
                self.alive.set(self.imported, Some(result.clone()));
                if result.games_updated > 0 {
                    let images = t.tv(
                        "addGames.rom.images",
                        translate_vars! { "count" => result.media_copied },
                    );
                    UI_STORE.toast(
                        &t.tv(
                            "addGames.rom.imported",
                            translate_vars! { "count" => result.games_updated, "images" => images },
                        ),
                        Some(ToastKind::Success),
                        None,
                    );
                } else {
                    let text = result
                        .message
                        .unwrap_or_else(|| t.t("addGames.rom.nothingToImport"));
                    UI_STORE.toast(&text, None, None);
                }
            }
            Err(err) => {
                LOG.error(format_args!("importEsde failed: {err}"));
                self.alive.set(self.error, Some(err.to_string()));
                UI_STORE.toast(
                    &t.t("addGames.rom.importFailed"),
                    Some(ToastKind::Error),
                    None,
                );
            }
        }
        self.alive.set(self.working, None);
    }
}

/// The "ROM folder" card: shows the ROM folder (the Emulation folder's roms folder), picks another Emulation folder
/// (choose_folder -> settings -> scan), summarises the systems found and the unknown subfolders, and imports ES-DE
/// gamelists/media.
#[component]
pub fn RomFolderStep(props: RomFolderStepProps) -> Element {
    let RomFolderStepProps {
        roms_root,
        source,
        progress,
        scanning,
        rom_game_count,
        on_scan,
    } = props;
    let t = use_t();
    let alive = use_alive();
    let working = use_signal(|| None::<Working>);
    let summary = use_signal(|| None::<RomSummary>);
    let imported = use_signal(|| None::<ImportResult>);
    let error = use_signal(|| None::<String>);
    let actions = RomActions {
        alive,
        working,
        summary,
        imported,
        error,
        on_scan,
        t: t.clone(),
    };
    let choose_folder = {
        let actions = actions.clone();
        move |_: ()| {
            if actions.start(Working::Choose, scanning) {
                rt::spawn_detached(actions.clone().choose_folder());
            }
        }
    };
    let rescan = {
        let actions = actions.clone();
        move |_: ()| {
            if !scanning && working.peek().is_none() {
                rt::spawn_detached(actions.clone().rescan());
            }
        }
    };
    let import_esde = move |_: ()| {
        if actions.start(Working::Import, scanning) {
            rt::spawn_detached(actions.clone().import_esde());
        }
    };

    let source_count = source.as_ref().map_or(0, |source| source.game_count);
    let has_roms = rom_game_count > 0 || source_count > 0;
    let root = roms_root.as_deref().filter(|root| !root.is_empty());
    let root_text = roms_root
        .clone()
        .unwrap_or_else(|| t.t("addGames.rom.loading"));
    let working = working();
    let choose_icon = if working == Some(Working::Choose) {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { FolderPlus {} }
    };
    let scan_icon = if scanning {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { RefreshCw {} }
    };
    let scan_text = if scanning {
        t.t("addGames.scanning")
    } else {
        t.t("addGames.rom.scan")
    };
    let import_icon = if working == Some(Working::Import) {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { Download {} }
    };
    let imported_text = imported().map(|imported| {
        imported.message.unwrap_or_else(|| {
            let games = t.tv(
                "addGames.games",
                translate_vars! { "count" => imported.games_updated },
            );
            let images = t.tv(
                "addGames.rom.images",
                translate_vars! { "count" => imported.media_copied },
            );
            t.tv(
                "addGames.rom.importSummary",
                translate_vars! { "games" => games, "images" => images },
            )
        })
    });
    let error = error().filter(|error| !error.is_empty());

    rsx! {
        article {
            class: cx!("srccard", "srccard--wide", scanning.then_some("srccard--scanning")),
            aria_label: t.t("addGames.rom.label"),
            "aria-busy": (scanning || working.is_some()).then_some("true"),
            header { class: "srccard__head",
                span { class: "srccard__icon", aria_hidden: "true", FolderOpen {} }
                div { class: "srccard__titles",
                    span { class: "srccard__name", {t.t("addGames.rom.label")} }
                    span {
                        class: cx!("srccard__status", root.map(|_| "srccard__status--ok")),
                        title: roms_root.clone(),
                        "{root_text}"
                    }
                }
                if has_roms {
                    Chip { accent: true,
                        {t.tv("addGames.rom.roms", translate_vars! { "count" => rom_game_count.max(source_count) })}
                    }
                }
            }
            div { class: "srccard__info",
                span { {t.t("addGames.rom.info")} }
                if let Some(summary) = summary() {
                    div { class: "romstep__summary",
                        if !summary.systems.is_empty() {
                            div { class: "romstep__systems",
                                for s in summary.systems.iter() {
                                    Chip { key: "{s.id}", title: s.name.clone(), "{s.name} · {s.count}" }
                                }
                            }
                        } else {
                            span { {t.t("addGames.rom.noRoms")} }
                        }
                        span {
                            {t.tv(
                                "addGames.rom.addedUpdated",
                                translate_vars! { "added" => summary.added, "updated" => summary.updated },
                            )}
                        }
                        if !summary.unknown_folders.is_empty() {
                            span { class: "romstep__unknown",
                                {t.tv(
                                    "addGames.rom.unknownFolders",
                                    translate_vars! { "folders" => summary.unknown_folders.join(", ") },
                                )}
                            }
                        }
                    }
                }
                if let Some(text) = imported_text {
                    span { "{text}" }
                }
            }
            footer { class: "srccard__foot",
                Button { focus_key: "addgames:rom:choose", icon: choose_icon, on_press: choose_folder,
                    {t.t("addGames.rom.change")}
                }
                if root.is_some() {
                    Button { focus_key: "addgames:rom:scan", icon: scan_icon, on_press: rescan, "{scan_text}" }
                }
                if has_roms && host().metadata_services {
                    Button { focus_key: "addgames:rom:import", icon: import_icon, on_press: import_esde,
                        {t.t("addGames.rom.importEsde")}
                    }
                }
                if scanning {
                    ScanLiveText { progress }
                }
            }
            if let Some(error) = error {
                p { class: "srccard__error", "{error}" }
            }
        }
    }
}
