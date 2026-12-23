//! The Add Games modal and its PC games card: the port of AddGames/AddGames.tsx.

use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use playout_shared::api::{AddManualGameInput, ApiResult, ChooseFileOptions, FileFilter};
use playout_shared::translate_vars;
use playout_shared::types::{
    PlayOutEvent, PlayOutEventName, ScanProgress, ScanResult, SourceId, SourceStatus,
    StoreSourceId, STORE_SOURCES,
};

use crate::api::client::api;
use crate::api_ctx::use_api_event;
use crate::components::button::{Button, ButtonVariant};
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::components::chip::Chip;
use crate::components::modal::{Modal, ModalSize};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::hooks::use_park_hold::use_park_hold;
use crate::i18n::{t, tv, use_t, T};
use crate::icons::{FilePlus, FolderSearch, Monitor, RefreshCw};
use crate::input::focus::{does_focusable_exist, get_current_focus_key, set_focus};
use crate::lib::host::host;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::state::accounts::{use_accounts_store, ACCOUNTS_STORE};
use crate::state::library::use_library_store;
use crate::state::settings::use_settings_store;
use crate::state::ui::{ToastKind, UI_STORE};
use crate::{dom, rt};

use super::alive::{use_alive, Alive};
use super::keys::{account_focus_key, AccountControl};
use super::rom_folder_step::{RomFolderStep, ScanRoms};
use super::source_card::SourceCard;

const LOG: Log = create_log("addgames");

const MODAL_FOCUS_KEY: &str = "addgames";

/// Download pages opened by a missing store's "Install" button (`STORE_DOWNLOAD_URLS`).
const fn store_download_url(id: SourceId) -> Option<&'static str> {
    match id {
        SourceId::Steam => Some("https://store.steampowered.com/about/"),
        SourceId::Epic => Some("https://store.epicgames.com/download"),
        SourceId::Gog => Some("https://www.gog.com/galaxy"),
        SourceId::Ea => Some("https://www.ea.com/ea-app"),
        SourceId::Battlenet => Some("https://www.blizzard.com/apps/battle.net/desktop"),
        SourceId::Ubisoft => Some("https://ubisoftconnect.com/"),
        SourceId::Xbox => Some("https://www.xbox.com/apps/xbox-app-for-windows-pc"),
        SourceId::Manual | SourceId::Rom => None,
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct AddGamesModalProps {
    pub on_close: EventHandler<()>,
}

/// The modal's scan state and the scan itself (the `scan` callback of the original).
///
/// PORT-NOTE: a scan that outlives the modal still ends with its toast and its account imports, as the promise did;
/// only the modal's own state is left alone then (`Alive`).
#[derive(Clone)]
struct Scanner {
    alive: Alive,
    sources: Signal<Option<Vec<SourceStatus>>>,
    progress: Signal<HashMap<SourceId, ScanProgress>>,
    scanning: Signal<HashSet<SourceId>>,
    scan_errors: Signal<HashMap<SourceId, String>>,
    scan_all: Signal<bool>,
}

impl Scanner {
    /// Scan `ids` (every enabled source when `None`); resolves `None` when a scan runs already or this one failed.
    async fn scan(self, ids: Option<Vec<SourceId>>) -> Option<ScanResult> {
        let alive = &self.alive;
        if alive.get() && !self.scanning.peek().is_empty() {
            return None;
        }
        let targets: Vec<SourceId> = match &ids {
            Some(ids) => ids.clone(),
            None if alive.get() => self
                .sources
                .peek()
                .iter()
                .flatten()
                .filter(|s| s.enabled)
                .map(|s| s.id)
                .collect(),
            None => Vec::new(),
        };
        alive.set(self.scanning, targets.iter().copied().collect());
        alive.set(self.scan_all, ids.is_none());
        alive.update(self.scan_errors, |errors| {
            errors.retain(|id, _| !targets.contains(id));
        });
        let outcome = match api().scan_sources(ids.as_deref()).await {
            Ok(result) => {
                alive.set(self.sources, Some(result.sources.clone()));
                import_owned_without_client(&result, &targets);
                let mut counts =
                    translate_vars! { "added" => result.added, "updated" => result.updated };
                let text = if result.removed > 0 {
                    counts.insert("removed".to_string(), result.removed.into());
                    tv("addGames.scanFinishedRemoved", counts)
                } else {
                    tv("addGames.scanFinished", counts)
                };
                let kind = if result.added > 0 {
                    ToastKind::Success
                } else {
                    ToastKind::Info
                };
                UI_STORE.toast(&text, Some(kind), None);
                Some(result)
            }
            Err(err) => {
                LOG.error(format_args!("scanSources failed: {err}"));
                let message = err.to_string();
                alive.update(self.scan_errors, |errors| {
                    errors.extend(targets.iter().map(|id| (*id, message.clone())));
                });
                UI_STORE.toast(
                    &tv(
                        "addGames.scanFailed",
                        translate_vars! { "error" => message },
                    ),
                    Some(ToastKind::Error),
                    None,
                );
                None
            }
        };
        alive.set(self.scanning, HashSet::new());
        alive.set(self.scan_all, false);
        alive.update(self.progress, |progress| {
            progress.retain(|id, _| !targets.contains(id));
        });
        outcome
    }
}

/// A scan re-imports the owned list of a signed-in store, but no scan reaches a store whose client is not
/// installed: those signed-in accounts are imported here instead (what Import library used to do).
fn import_owned_without_client(result: &ScanResult, targets: &[SourceId]) {
    let accounts = ACCOUNTS_STORE.get_state().accounts.clone();
    for source in &result.sources {
        if !targets.contains(&source.id) || source.client.installed {
            continue;
        }
        let Some(store) = source.id.as_store() else {
            continue;
        };
        let signed_in = accounts
            .iter()
            .find(|a| a.source == store)
            .is_some_and(|a| a.supported && a.signed_in && !a.importing);
        if signed_in {
            rt::spawn_detached(async move {
                ACCOUNTS_STORE.import_owned(store).await;
            });
        }
    }
}

/// Open the download page of a store whose client is missing.
fn install(id: SourceId, name: String) {
    let Some(url) = store_download_url(id) else {
        return;
    };
    rt::spawn_detached(async move {
        if let Err(err) = api().open_external(url).await {
            LOG.error(format_args!("openExternal failed: {err}"));
            UI_STORE.toast(
                &tv(
                    "addGames.downloadPageFailed",
                    translate_vars! { "name" => name },
                ),
                Some(ToastKind::Error),
                None,
            );
        }
    });
}

/// Store accounts are signed in and out on their cards. The button that was pressed is replaced (Sign in by Sign
/// out, and back), so focus follows to the one that replaces it and the D-pad never lands on nothing.
///
/// PORT-NOTE: React had rendered the store's change by the time the promise resolved; here the cards render after this
/// task yields, so it waits for the next frame before it looks which button is there.
async fn focus_account(source: StoreSourceId) {
    dom::next_frame().await;
    let id = source.as_str();
    // The account may have no button left (Steam signed out of the web, still signed in by its Settings API key):
    // the card's own Scan or Get button then.
    let keys = [
        account_focus_key(id, AccountControl::Signout),
        account_focus_key(id, AccountControl::Signin),
        format!("{MODAL_FOCUS_KEY}:scan:{id}"),
        format!("{MODAL_FOCUS_KEY}:install:{id}"),
    ];
    if let Some(key) = keys.iter().find(|key| does_focusable_exist(key)) {
        set_focus(key);
    }
}

fn sign_in(source: StoreSourceId) {
    rt::spawn_detached(async move {
        ACCOUNTS_STORE.sign_in(source).await;
        focus_account(source).await;
    });
}

fn sign_out(source: StoreSourceId) {
    rt::spawn_detached(async move {
        ACCOUNTS_STORE.sign_out(source).await;
        focus_account(source).await;
    });
}

/// Add Games (the Library's "Library Import"): a card per store (detected / not installed, Scan with live progress,
/// the store account's Sign in / Sign out), the ROM folder step
/// and a PC games card (add an .exe, scan a folder), plus Scan all. Every action reports through toasts
/// and inline status; API errors are shown on the card that caused them.
#[component]
pub fn AddGamesModal(props: AddGamesModalProps) -> Element {
    let on_close = props.on_close;
    let t = use_t();
    // A scan's progress and the sign-ins started here are on this page: it is kept while Add games is open.
    use_park_hold(None);
    let platforms = use_library_store(|s| s.platforms.clone());
    let games = use_library_store(|s| s.games.clone());
    let roms_root = use_settings_store(|s| {
        s.settings
            .as_ref()
            .and_then(|settings| settings.library.roms_root.clone())
    });
    let accounts = use_accounts_store(|s| s.accounts.clone());
    let accounts_loaded = use_accounts_store(|s| s.loaded);
    let pending_sign_in = use_accounts_store(|s| s.pending_sign_in);
    use_effect_with(accounts_loaded, |loaded| {
        if !*loaded {
            rt::spawn_detached(async {
                ACCOUNTS_STORE.refresh().await;
            });
        }
    });

    let alive = use_alive();
    let mut sources = use_signal(|| None::<Vec<SourceStatus>>);
    let mut sources_error = use_signal(|| None::<String>);
    let mut progress = use_signal(HashMap::<SourceId, ScanProgress>::new);
    let scanning = use_signal(HashSet::<SourceId>::new);
    let scan_errors = use_signal(HashMap::<SourceId, String>::new);
    let scan_all = use_signal(|| false);

    use_mount(move || {
        // Cancelled by the cleanup (the `cancelled` flag of the original), so it never outlives the component.
        let task = rt::spawn_detached(async move {
            match api().get_sources().await {
                Ok(list) => sources.set(Some(list)),
                Err(err) => {
                    LOG.error(format_args!("getSources failed: {err}"));
                    sources_error.set(Some(err.to_string()));
                }
            }
        });
        move || task.cancel()
    });

    use_api_event(PlayOutEventName::ScanProgress, move |event| {
        if let PlayOutEvent::ScanProgress(event) = event {
            progress.write().insert(event.source_id, event.clone());
        }
    });

    let list = sources();
    let loaded = list.is_some();
    let list = list.unwrap_or_default();
    let rom_source = list.iter().find(|s| s.id == SourceId::Rom).cloned();
    let stores: Vec<SourceStatus> = list
        .into_iter()
        .filter(|s| STORE_SOURCES.contains(&s.id))
        .collect();
    let (rom_game_count, manual_game_count) = use_memo_with(games, |games| {
        let count = |source: SourceId| games.iter().filter(|g| g.source == source).count() as i64;
        (count(SourceId::Rom), count(SourceId::Manual))
    });

    // The sources arrive after the modal focused its first child; move focus onto the first Scan button
    // unless the user already moved somewhere else.
    //
    // PORT-NOTE: `focusedOnce` is gone: the effect depends on whether the sources are there, which turns true once. The
    // engine makes focus changes a few milliseconds later than the original did, so the modal's own first focus is
    // waited for before asking where the focus is.
    let first_installed = stores.iter().find(|s| s.client.installed).map(|s| s.id);
    use_effect_with(loaded, move |loaded| {
        if !*loaded {
            return no_cleanup();
        }
        let task = rt::spawn_detached(async move {
            crate::spatial::idle().await;
            let current = get_current_focus_key().filter(|key| !key.is_empty());
            if current.is_some_and(|key| {
                key != MODAL_FOCUS_KEY && key != format!("{MODAL_FOCUS_KEY}:cancel")
            }) {
                return;
            }
            set_focus(&match first_installed {
                Some(id) => format!("{MODAL_FOCUS_KEY}:scan:{}", id.as_str()),
                None => format!("{MODAL_FOCUS_KEY}:rom:choose"),
            });
        });
        cleanup(move || task.cancel())
    });

    let scanner = use_hook(|| Scanner {
        alive,
        sources,
        progress,
        scanning,
        scan_errors,
        scan_all,
    });
    let scan_roms = use_hook(|| {
        let scanner = scanner.clone();
        ScanRoms::new(move || Box::pin(scanner.clone().scan(Some(vec![SourceId::Rom]))))
    });
    let scan_everything = {
        let scanner = scanner.clone();
        move |_: ()| {
            let scan = scanner.clone().scan(None);
            rt::spawn_detached(async move {
                scan.await;
            });
        }
    };

    let scanning = scanning();
    let progress = progress();
    let scan_errors = scan_errors();
    let scan_all = scan_all();
    let busy = !scanning.is_empty();
    let sources_error = sources_error().filter(|error| !error.is_empty());
    let scan_all_icon = if scan_all {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { RefreshCw {} }
    };
    let scan_all_text = if scan_all {
        t.t("addGames.scanning")
    } else {
        t.t("addGames.scanAll")
    };
    let rom_progress = progress.get(&SourceId::Rom).cloned();
    let rom_scanning = scanning.contains(&SourceId::Rom);

    let cards = stores.into_iter().map(|source| {
        let id = source.id;
        let name = source.name.clone();
        let store = id.as_store();
        let scanner = scanner.clone();
        // A store with no sign-in (Ubisoft) has no account line: its card is about the installed games only.
        let account = store.and_then(|store| {
            accounts
                .iter()
                .find(|a| a.source == store && a.supported)
                .cloned()
        });
        rsx! {
            SourceCard {
                key: "{id.as_str()}",
                platform: platforms.iter().find(|p| p.id == id.as_str()).cloned(),
                progress: progress.get(&id).cloned(),
                scanning: scanning.contains(&id),
                error: scan_errors.get(&id).cloned(),
                source,
                on_scan: move |_: ()| {
                    let scan = scanner.clone().scan(Some(vec![id]));
                    rt::spawn_detached(async move {
                        scan.await;
                    });
                },
                on_install: move |_: ()| install(id, name.clone()),
                account,
                signing_in: store.is_some() && pending_sign_in == store,
                on_sign_in: move |_: ()| {
                    if let Some(store) = store {
                        sign_in(store);
                    }
                },
                on_sign_out: move |_: ()| {
                    if let Some(store) = store {
                        sign_out(store);
                    }
                },
            }
        }
    });

    rsx! {
        Modal {
            size: ModalSize::Panel,
            scrim: true,
            focus_key: MODAL_FOCUS_KEY.to_string(),
            preferred_child_focus_key: format!("{MODAL_FOCUS_KEY}:rom:choose"),
            title: t.t("addGames.title"),
            subtitle: t.t("addGames.subtitle"),
            on_close,
            class: "addgames",
            body_class: "addgames__body",
            footer: rsx! {
                Button { focus_key: format!("{MODAL_FOCUS_KEY}:cancel"), on_press: on_close, {t.t("addGames.close")} }
                Button {
                    focus_key: format!("{MODAL_FOCUS_KEY}:scanall"),
                    variant: ButtonVariant::Primary,
                    icon: scan_all_icon,
                    on_press: scan_everything,
                    aria_label: t.t("addGames.scanAllLabel"),
                    "{scan_all_text}"
                }
            },
            if !host().stores.is_empty() {
                section { class: "addgames__section", aria_label: t.t("addGames.stores"),
                    h2 { class: "addgames__heading", {t.t("addGames.stores")} }
                    if loaded {
                        div { class: "addgames__grid", {cards} }
                    } else if let Some(error) = sources_error {
                        p { class: "addgames__status addgames__status--error",
                            {t.tv("addGames.storeListFailed", translate_vars! { "error" => error })}
                        }
                    } else {
                        Spinner { label: t.t("addGames.detectingStores"), class: "addgames__status" }
                    }
                }
            }
            section { class: "addgames__section", aria_label: t.t("addGames.romsAndPc"),
                h2 { class: "addgames__heading", {t.t("addGames.romsAndPc")} }
                div { class: "addgames__grid addgames__grid--wide",
                    RomFolderStep {
                        roms_root,
                        source: rom_source,
                        progress: rom_progress,
                        scanning: rom_scanning,
                        rom_game_count,
                        on_scan: scan_roms,
                    }
                    if host().manual_games {
                        PcGamesCard { busy, manual_game_count }
                    }
                }
            }
            ButtonHints {
                hints: vec![
                    Hint { button: HintButton::A, label: t.t("addGames.hints.select") },
                    Hint { button: HintButton::B, label: t.t("addGames.hints.close") },
                ],
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PcWork {
    Exe,
    Folder,
}

#[derive(Debug, Clone, PartialEq)]
struct PcResult {
    titles: Vec<String>,
    folder: Option<String>,
}

/// The PC games card's state and what its buttons do with it (the `useCallback`s of the original).
#[derive(Clone)]
struct PcActions {
    alive: Alive,
    working: Signal<Option<PcWork>>,
    result: Signal<Option<PcResult>>,
    error: Signal<Option<String>>,
}

impl PcActions {
    /// False while the card or a scan is busy already.
    fn start(&self, work: PcWork, busy: bool) -> bool {
        if self.working.peek().is_some() || busy {
            return false;
        }
        self.alive.set(self.working, Some(work));
        self.alive.set(self.error, None);
        true
    }

    /// The `catch` and `finally` of both actions.
    fn finish(&self, done: ApiResult<()>, action: &str, failed_key: &str) {
        if let Err(err) = done {
            LOG.error(format_args!("{action} failed: {err}"));
            self.alive.set(self.error, Some(err.to_string()));
            UI_STORE.toast(&t(failed_key), Some(ToastKind::Error), None);
        }
        self.alive.set(self.working, None);
    }

    async fn add_exe(self) {
        let done = self.try_add_exe().await;
        self.finish(done, "addManualGame", "addGames.pc.addFailed");
    }

    async fn try_add_exe(&self) -> ApiResult<()> {
        let options = ChooseFileOptions {
            title: Some(t("addGames.pc.chooseExe")),
            filters: Some(vec![FileFilter {
                name: t("addGames.pc.programs"),
                extensions: vec!["exe".to_string()],
            }]),
            ..Default::default()
        };
        let file = api().choose_file(Some(options)).await?;
        let Some(file) = file.filter(|file| !file.is_empty()) else {
            return Ok(());
        };
        let game = api()
            .add_manual_game(AddManualGameInput {
                exe_path: file,
                ..Default::default()
            })
            .await?;
        let title = display_title(&game).to_string();
        self.alive.set(
            self.result,
            Some(PcResult {
                titles: vec![title.clone()],
                folder: None,
            }),
        );
        UI_STORE.toast(
            &tv("addGames.pc.added", translate_vars! { "title" => title }),
            Some(ToastKind::Success),
            None,
        );
        Ok(())
    }

    async fn scan_folder(self) {
        let done = self.try_scan_folder().await;
        self.finish(done, "addGamesFromFolder", "addGames.pc.scanFailed");
    }

    async fn try_scan_folder(&self) -> ApiResult<()> {
        let title = t("addGames.pc.chooseFolder");
        let folder = api().choose_folder(Some(&title)).await?;
        let Some(folder) = folder.filter(|folder| !folder.is_empty()) else {
            return Ok(());
        };
        let added = api().add_games_from_folder(&folder).await?;
        self.alive.set(
            self.result,
            Some(PcResult {
                titles: added
                    .iter()
                    .map(|game| display_title(game).to_string())
                    .collect(),
                folder: Some(folder.clone()),
            }),
        );
        if added.is_empty() {
            UI_STORE.toast(
                &tv("addGames.pc.noneIn", translate_vars! { "folder" => folder }),
                Some(ToastKind::Info),
                None,
            );
        } else {
            UI_STORE.toast(
                &tv(
                    "addGames.pc.addedFrom",
                    translate_vars! { "count" => added.len(), "folder" => folder },
                ),
                Some(ToastKind::Success),
                None,
            );
        }
        Ok(())
    }
}

/// "PC games" card: add one executable, or scan a folder for executables that look like games.
#[component]
fn PcGamesCard(busy: bool, manual_game_count: i64) -> Element {
    let t = use_t();
    let alive = use_alive();
    let working = use_signal(|| None::<PcWork>);
    let result = use_signal(|| None::<PcResult>);
    let error = use_signal(|| None::<String>);
    let actions = PcActions {
        alive,
        working,
        result,
        error,
    };
    let add_exe = {
        let actions = actions.clone();
        move |_: ()| {
            if actions.start(PcWork::Exe, busy) {
                rt::spawn_detached(actions.clone().add_exe());
            }
        }
    };
    let scan_folder = move |_: ()| {
        if actions.start(PcWork::Folder, busy) {
            rt::spawn_detached(actions.clone().scan_folder());
        }
    };

    let working = working();
    let exe_icon = if working == Some(PcWork::Exe) {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { FilePlus {} }
    };
    let folder_icon = if working == Some(PcWork::Folder) {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { FolderSearch {} }
    };
    let result_text = result().map(|result| {
        if !result.titles.is_empty() {
            return t.tv(
                "addGames.pc.resultAdded",
                translate_vars! { "titles" => summarize_titles(&result.titles, &t) },
            );
        }
        match result.folder.filter(|folder| !folder.is_empty()) {
            Some(folder) => t.tv(
                "addGames.pc.resultNoneIn",
                translate_vars! { "folder" => folder },
            ),
            None => t.t("addGames.pc.resultNone"),
        }
    });
    let error = error().filter(|error| !error.is_empty());

    rsx! {
        article {
            class: "srccard srccard--wide",
            aria_label: t.t("addGames.pc.label"),
            "aria-busy": working.is_some().then_some("true"),
            header { class: "srccard__head",
                span { class: "srccard__icon", aria_hidden: "true", Monitor {} }
                div { class: "srccard__titles",
                    span { class: "srccard__name", {t.t("addGames.pc.label")} }
                    span { class: "srccard__status", {t.t("addGames.pc.status")} }
                }
                if manual_game_count > 0 {
                    Chip { accent: true,
                        {t.tv("addGames.games", translate_vars! { "count" => manual_game_count })}
                    }
                }
            }
            div { class: "srccard__info",
                span { {t.t("addGames.pc.info")} }
                if let Some(text) = result_text {
                    span { "{text}" }
                }
            }
            footer { class: "srccard__foot",
                Button { focus_key: "addgames:pc:exe", icon: exe_icon, on_press: add_exe,
                    {t.t("addGames.pc.addExe")}
                }
                Button { focus_key: "addgames:pc:folder", icon: folder_icon, on_press: scan_folder,
                    {t.t("addGames.pc.scanFolder")}
                }
            }
            if let Some(error) = error {
                p { class: "srccard__error", "{error}" }
            }
        }
    }
}

/// The first four titles, then how many more (worded when shown, in the current language).
fn summarize_titles(titles: &[String], t: &T) -> String {
    let shown = &titles[..titles.len().min(4)];
    let rest = titles.len() - shown.len();
    if rest > 0 {
        t.tv(
            "addGames.pc.titlesAndMore",
            translate_vars! { "titles" => shown.join(", "), "count" => rest },
        )
    } else {
        shown.join(", ")
    }
}
