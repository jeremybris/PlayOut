//! Port of `src/main/recomp/service-add.test.ts`: the browser's Add in the recompilation service: checking and adding
//! a GitHub repository, how an add shows (and is sent through a fake metadata cloud), PlayOut's own list, Remove (with
//! or without uninstalling), and that the adds never count as loaded catalogs. Temp folders and fakes only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::DateTime;
use futures::future::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::recomp::{
    AddedRecomp, AddedRecompState, CloudRecomp, InstalledRecomp, RecompAddInput, RecompBrowseEntry,
    RecompEntry, RecompSendResult, RecompSource, RecompTitle,
};
use serde_json::json;

use super::added::read_added;
use super::assets::ReleaseAsset;
use super::catalog::RecompCatalog;
use super::http_cache::{Fetch, FetchRequest, FetchResponse};
use super::releases::GhRelease;
use super::service::{
    create_recomp_service, stub_entry, LoadCatalogFn, RecompCloudLink, RecompDeliveredListener,
    RecompService, RecompServiceDeps, RecompSubmitInput,
};
use super::service_tests::{
    assert_matches, catalog_fn, err_of, exists, fetched_at, installed_record, key, mkdir, s,
    sleep_ms, until, until_eq, write, FakeDialogs, FakeLauncher, FakeLibrary, GAME_NAME, ZELDA,
};
use super::state::create_recomp_state;
use crate::events::EventBus;
use crate::logger::Logger;

const MINE: &str = "github:someone/mmport";

fn catalog() -> RecompCatalog {
    let zelda = RecompEntry {
        name: "Zelda 64: Recompiled".to_string(),
        game: GAME_NAME.to_string(),
        system_id: "n64".to_string(),
        console: "Nintendo 64".to_string(),
        sources: vec![RecompSource::DecompBuddy],
        ..stub_entry(ZELDA, None)
    };
    let title = RecompTitle {
        key: key(),
        game: GAME_NAME.to_string(),
        system_id: "n64".to_string(),
        console: "Nintendo 64".to_string(),
        aliases: None,
        entries: vec![ZELDA.to_string()],
    };
    RecompCatalog {
        entries: IndexMap::from([(ZELDA.to_string(), zelda)]),
        titles: IndexMap::from([(key(), title)]),
        by_repo: IndexMap::from([(ZELDA.to_string(), vec![ZELDA.to_string()])]),
        by_rl: None,
        fetched_at: fetched_at(Some("2026-11-01T00:00:00.000Z")),
        offline: Vec::new(),
    }
}

/// No catalog could be loaded.
fn empty_catalog() -> RecompCatalog {
    RecompCatalog {
        entries: IndexMap::new(),
        titles: IndexMap::new(),
        by_repo: IndexMap::new(),
        by_rl: None,
        fetched_at: fetched_at(None),
        offline: vec!["decomp-buddy".to_string(), "recomplauncher".to_string()],
    }
}

/// GitHub's GET /repos for someone/MMPort (public).
fn github() -> Fetch {
    Arc::new(|request: FetchRequest| {
        let known = request.url.to_lowercase() == "https://api.github.com/repos/someone/mmport";
        async move {
            if !known {
                return Ok(FetchResponse::from_bytes(404, "{}"));
            }
            let body = json!({
                "full_name": "someone/MMPort",
                "private": false,
                "visibility": "public",
                "description": "Majora’s Mask on PC.",
                "stargazers_count": 7,
                "license": { "spdx_id": "MIT" },
                "archived": false,
                "fork": true
            });
            Ok(FetchResponse::from_bytes(200, body.to_string())
                .with_header("Content-Type", "application/json"))
        }
        .boxed()
    })
}

fn releases() -> Vec<GhRelease> {
    vec![GhRelease {
        tag_name: "v0.3.0".to_string(),
        name: Some("v0.3.0".to_string()),
        published_at: Some("2026-11-01T00:00:00Z".to_string()),
        prerelease: false,
        draft: false,
        body: Some(String::new()),
        html_url: "https://github.com/someone/MMPort/releases/tag/v0.3.0".to_string(),
        assets: vec![ReleaseAsset {
            name: "MMPort-v0.3.0-windows-x64.zip".to_string(),
            size: 1000,
            browser_download_url:
                "https://github.com/someone/MMPort/releases/download/v0.3.0/x.zip".to_string(),
            digest: None,
        }],
    }]
}

type Listener = Arc<dyn Fn() + Send + Sync>;

fn send_result(
    state: Option<AddedRecompState>,
    pr_url: Option<&str>,
    refused: Option<&str>,
) -> RecompSendResult {
    RecompSendResult {
        state,
        pr_url: pr_url.map(str::to_string),
        refused: refused.map(str::to_string),
    }
}

/// A metadata cloud that records what it was asked and answers `answer`.
struct FakeCloud {
    list: Mutex<Vec<CloudRecomp>>,
    sent: Mutex<Vec<String>>,
    withdrawn: Mutex<Vec<String>>,
    answer: Mutex<RecompSendResult>,
    /// Told while a submit is under way (a flush delivering the same add meanwhile): the state and pull request.
    during: Option<(AddedRecompState, &'static str)>,
    sending: AtomicBool,
    listeners: Mutex<Vec<Listener>>,
    delivered: Mutex<Vec<RecompDeliveredListener>>,
    sending_on: Mutex<Vec<Listener>>,
}

impl FakeCloud {
    fn new(answer: RecompSendResult) -> Arc<Self> {
        Arc::new(Self::made(answer, true))
    }
    /// One that does not send adds.
    fn off() -> Arc<Self> {
        let queued = send_result(Some(AddedRecompState::Queued), None, None);
        Arc::new(Self::made(queued, false))
    }
    fn made(answer: RecompSendResult, sending: bool) -> Self {
        FakeCloud {
            list: Mutex::default(),
            sent: Mutex::default(),
            withdrawn: Mutex::default(),
            answer: Mutex::new(answer),
            during: None,
            sending: AtomicBool::new(sending),
            listeners: Mutex::default(),
            delivered: Mutex::default(),
            sending_on: Mutex::default(),
        }
    }
    fn set_list(&self, list: Vec<CloudRecomp>) {
        *self.list.lock() = list;
        let listeners = self.listeners.lock().clone();
        listeners.iter().for_each(|l| l());
    }
    fn deliver(&self, id: &str, state: AddedRecompState, pr_url: Option<&str>) {
        let delivered = self.delivered.lock().clone();
        delivered.iter().for_each(|l| l(id, state, pr_url, None));
    }
    fn turn_sending_on(&self) {
        self.sending.store(true, Ordering::SeqCst);
        let listeners = self.sending_on.lock().clone();
        listeners.iter().for_each(|l| l());
    }
    fn sent(&self) -> Vec<String> {
        self.sent.lock().clone()
    }
}

/// `{ state: 'queued' }`, a fake cloud's answer unless a test gives another.
fn queued() -> RecompSendResult {
    send_result(Some(AddedRecompState::Queued), None, None)
}

#[async_trait]
impl RecompCloudLink for FakeCloud {
    fn cloud_recomps(&self) -> Vec<CloudRecomp> {
        self.list.lock().clone()
    }
    fn on_cloud_recomps(&self, listener: Listener) -> Unsubscribe {
        self.listeners.lock().push(listener);
        Box::new(|| {})
    }
    async fn submit_recomp(&self, input: RecompSubmitInput) -> anyhow::Result<RecompSendResult> {
        self.sent.lock().push(input.id);
        if let Some((state, pr_url)) = self.during {
            self.deliver(MINE, state, Some(pr_url));
        }
        sleep_ms(20).await;
        Ok(self.answer.lock().clone())
    }
    fn withdraw_recomp(&self, id: &str) {
        self.withdrawn.lock().push(id.to_string());
    }
    fn on_recomp_delivered(&self, listener: RecompDeliveredListener) -> Unsubscribe {
        self.delivered.lock().push(listener);
        Box::new(|| {})
    }
    fn on_sending_recomps(&self, listener: Listener) -> Option<Unsubscribe> {
        self.sending_on.lock().push(listener);
        Some(Box::new(|| {}))
    }
    fn sends_recomps(&self) -> bool {
        self.sending.load(Ordering::SeqCst)
    }
    fn queued_recomp_ids(&self) -> Vec<String> {
        Vec::new()
    }
}

/// One test's temp folder and the services to dispose at the end.
struct Env {
    tmp: tempfile::TempDir,
    services: Mutex<Vec<Arc<RecompService>>>,
    trashed: Arc<Mutex<Vec<String>>>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.services.lock().iter().for_each(|s| s.dispose());
    }
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-recomp-add-")
            .tempdir()
            .expect("a temp folder");
        Env {
            tmp,
            services: Mutex::default(),
            trashed: Arc::default(),
        }
    }
    fn tmp(&self) -> &Path {
        self.tmp.path()
    }
    fn user_data(&self) -> PathBuf {
        self.tmp().join("userData")
    }
    fn root(&self) -> PathBuf {
        self.tmp().join("Recompilations")
    }
    async fn stored(&self) -> Vec<AddedRecomp> {
        read_added(&self.user_data()).await
    }
    /// How far the first stored add got.
    async fn stored_state(&self) -> Option<AddedRecompState> {
        self.stored().await.first().map(|a| a.state)
    }
    fn trashed(&self) -> Vec<String> {
        self.trashed.lock().clone()
    }
    fn plain(&self) -> Arc<RecompService> {
        self.service(|_| {})
    }
    fn with_cloud(&self, cloud: &Arc<FakeCloud>) -> Arc<RecompService> {
        let cloud = cloud.clone();
        self.service(move |d| d.cloud = Some(cloud))
    }
    fn service(&self, over: impl FnOnce(&mut RecompServiceDeps)) -> Arc<RecompService> {
        let tmp = self.tmp().to_path_buf();
        let trashed = self.trashed.clone();
        let emulation = tmp.join("Emulation");
        let mut deps = RecompServiceDeps {
            user_data: self.user_data(),
            exe_dir: tmp,
            library: Arc::new(FakeLibrary::default()),
            launcher: FakeLauncher::idle(),
            events: Arc::new(EventBus::default()),
            dialog: Arc::new(FakeDialogs::default()),
            open_path: Arc::new(|_: &Path| async { Ok(()) }.boxed()),
            after_played: None,
            original_image: None,
            recomp_games: None,
            cloud: None,
            trash: Some(Arc::new(move |path: &Path| {
                trashed.lock().push(s(path));
                let path = path.to_path_buf();
                async move {
                    std::fs::remove_dir_all(path)?;
                    Ok(())
                }
                .boxed()
            })),
            clipboard_text: None,
            log: Logger::silent(),
            processes: None,
            documents: None,
            emulation_dir: Some(Arc::new(move || emulation.clone())),
            root: Some(self.root()),
            fetch: Some(github()),
            load_catalog: Some(catalog_fn(catalog)),
            fetch_releases: Some(Arc::new(|_, _, _| async { Ok(releases()) }.boxed())),
            fetch_readme: Some(Arc::new(|_, _| async { Ok(String::new()) }.boxed())),
            install: None,
            uninstall: Some(Arc::new(|_, _| {
                async {
                    Err(anyhow!(
                        "uninstall is not used when the Recycle Bin is there"
                    ))
                }
                .boxed()
            })),
            run: None,
            spawn: None,
            known_folders: None,
            machine: Some("TEST-PC".to_string()),
            machine_id: None,
            now: None,
            is_online: None,
            start_delay_ms: Some(60_000),
            refresh_every_ms: None,
            online_retry_ms: None,
            session_poll_ms: None,
            match_debounce_ms: None,
            image_test_ms: None,
            image_test_poll_ms: None,
            xbox_helper: None,
            homedir: None,
            extract_xbox_image: None,
            unpacked_game_setups: None,
        };
        over(&mut deps);
        let service = Arc::new(create_recomp_service(deps));
        self.services.lock().push(service.clone());
        service
    }
    /// MMPort installed before the service reads its state (it keeps what it read).
    async fn install_mine(&self) -> PathBuf {
        let dir = self.root().join("MMPort");
        let record = installed(&dir);
        create_recomp_state(self.root())
            .update(move |m| {
                m.installed.insert(MINE.to_string(), record);
            })
            .await
            .unwrap();
        dir
    }
}

fn input(game: &str, system_id: &str) -> RecompAddInput {
    RecompAddInput {
        id: MINE.to_string(),
        game: game.to_string(),
        system_id: system_id.to_string(),
    }
}

/// Check and add someone/MMPort: its id and title key.
async fn add_mine(service: &RecompService) -> (String, String) {
    let check = service
        .check_recomp_repo("https://github.com/someone/mmport")
        .await;
    assert_matches(
        &check.unwrap(),
        json!({ "ok": true, "repo": "someone/MMPort", "fork": true }),
    );
    let added = service.add_recomp(input(GAME_NAME, "n64")).await.unwrap();
    (added.id, added.title_key)
}

fn installed(dir: &Path) -> InstalledRecomp {
    let at = "2026-11-01T00:00:00.000Z".to_string();
    InstalledRecomp {
        asset: "x.zip".to_string(),
        sha256: "ab".repeat(32),
        exe: Some("MMPort.exe".to_string()),
        installed_at: at.clone(),
        updated_at: at,
        release_files: vec!["mmport.exe".to_string()],
        ..installed_record(MINE, dir, "v0.3.0")
    }
}

/// Every entry the browser shows.
async fn entries(service: &RecompService) -> Vec<RecompBrowseEntry> {
    let view = service.browse_recomps().await.unwrap();
    view.titles.into_iter().flat_map(|t| t.entries).collect()
}

async fn entry(service: &RecompService, id: &str) -> RecompBrowseEntry {
    let mut all = entries(service).await.into_iter();
    all.find(|e| e.id == id).expect("an entry of the browser")
}

/// The ids of what Settings › Recompilations lists.
async fn installed_ids(service: &RecompService) -> Vec<String> {
    let view = service.get_recomp_settings().await.unwrap();
    view.rows.into_iter().map(|r| r.installed.id).collect()
}

/// PlayOut's list carrying MMPort.
fn listed(blurb: &str, added_at: &str) -> CloudRecomp {
    CloudRecomp {
        id: MINE.to_string(),
        repo: "someone/MMPort".to_string(),
        repo_url: "https://github.com/someone/MMPort".to_string(),
        game: GAME_NAME.to_string(),
        system_id: "n64".to_string(),
        blurb: blurb.to_string(),
        added_at: Some(added_at.to_string()),
    }
}

// --- adding a recompilation in the browser -----------------------------------------------------------------------

#[tokio::test]
async fn adds_a_checked_repository_to_its_game_shown_as_added_by_you_and_never_as_new() {
    let env = Env::new();
    let service = env.plain();
    err_of(service.add_recomp(input(GAME_NAME, "n64")).await);
    let added = add_mine(&service).await;
    assert_eq!(added, (MINE.to_string(), key()));
    let view = service.browse_recomps().await.unwrap();
    let title = view.titles.iter().find(|t| t.key == key()).unwrap();
    let mine = title.entries.iter().find(|e| e.id == MINE).unwrap();
    assert_matches(
        mine,
        json!({
            "name": "MMPort",
            "repo": "someone/MMPort",
            "added": "local",
            "awaiting": false,
            "isNew": false,
            "installed": false,
            "blurb": "Majora’s Mask on PC."
        }),
    );
    assert_eq!(view.new_count, 0);
    assert_matches(
        &env.stored().await,
        json!([{
            "id": MINE,
            "repo": "someone/MMPort",
            "game": GAME_NAME,
            "systemId": "n64",
            "state": "local",
            "fork": true
        }]),
    );
    // Listed now: a second check says so, with the recompilation to show.
    let check = service.check_recomp_repo("someone/MMPort").await.unwrap();
    assert_matches(
        &check,
        json!({ "ok": false, "reason": "alreadyListed", "existingId": MINE }),
    );
}

#[tokio::test]
async fn refuses_a_repository_a_catalog_lists_and_bad_input() {
    let env = Env::new();
    let service = env.service(|d| {
        d.fetch = Some(Arc::new(|_| {
            let body = json!({
                "full_name": "Zelda64/Zelda64Recomp",
                "private": false,
                "visibility": "public"
            });
            async move { Ok(FetchResponse::from_bytes(200, body.to_string())) }.boxed()
        }))
    });
    let check = service.check_recomp_repo("zelda64/zelda64recomp").await;
    assert_matches(
        &check.unwrap(),
        json!({ "reason": "alreadyListed", "existingId": ZELDA }),
    );
    let second = env.plain();
    second.check_recomp_repo("someone/mmport").await.unwrap();
    err_of(second.add_recomp(input("  ", "n64")).await);
    err_of(second.add_recomp(input("x", "nope")).await);
}

#[tokio::test]
async fn sends_the_add_through_the_metadata_cloud_and_notes_how_far_it_got() {
    const PR: &str = "https://github.com/jeremybris/PlayOut-metadata/pull/5";
    let env = Env::new();
    let suggested = AddedRecompState::Suggested;
    let cloud = FakeCloud::new(send_result(Some(suggested), Some(PR), None));
    let service = env.with_cloud(&cloud);
    service.start();
    add_mine(&service).await;
    until_eq(Some((suggested, Some(PR.to_string()))), || async {
        let stored = env.stored().await.into_iter().next();
        stored.map(|a| (a.state, a.pr_url))
    })
    .await;
    assert_eq!(cloud.sent(), [MINE]);
    assert_matches(
        &entry(&service, MINE).await,
        json!({ "added": "suggested", "awaiting": true }),
    );
    // A flush later publishes it (the owner, or an approval seen as 409).
    let published = AddedRecompState::Published;
    cloud.deliver(MINE, published, None);
    until_eq(Some(published), || env.stored_state()).await;
}

#[tokio::test]
async fn shows_playouts_list_and_tidies_an_add_away_once_the_list_carries_it_an_install_keeps_its_id(
) {
    let env = Env::new();
    let cloud = FakeCloud::off();
    let service = env.with_cloud(&cloud);
    service.start();
    add_mine(&service).await;
    assert_eq!(env.stored_state().await, Some(AddedRecompState::Local));
    cloud.set_list(vec![
        listed("Approved.", "2026-11-27T00:00:00.000Z"),
        CloudRecomp {
            id: "github:other/sonic".to_string(),
            repo: "other/Sonic".to_string(),
            repo_url: "https://github.com/other/Sonic".to_string(),
            game: "Sonic the Hedgehog".to_string(),
            system_id: "genesis".to_string(),
            blurb: String::new(),
            added_at: None,
        },
    ]);
    until_eq(Vec::new(), || env.stored()).await;
    let mine = entry(&service, MINE).await;
    assert_eq!(mine.added, None);
    assert_matches(&mine, json!({ "blurb": "Approved." }));
    let view = service.browse_recomps().await.unwrap();
    assert!(view.titles.iter().any(|t| t.game == "Sonic the Hedgehog"));
}

#[tokio::test]
async fn still_retries_the_catalogs_when_they_could_not_be_loaded_whatever_was_added() {
    let env = Env::new();
    let empty = Arc::new(AtomicBool::new(true));
    let loads = Arc::new(AtomicUsize::new(0));
    let load: LoadCatalogFn = {
        let (empty, loads) = (empty.clone(), loads.clone());
        catalog_fn(move || {
            loads.fetch_add(1, Ordering::SeqCst);
            if empty.load(Ordering::SeqCst) {
                empty_catalog()
            } else {
                catalog()
            }
        })
    };
    let service = env.service(move |d| d.load_catalog = Some(load));
    let count = || loads.load(Ordering::SeqCst);
    add_mine(&service).await;
    let before = count();
    service.browse_recomps().await.unwrap();
    assert!(count() > before);
    // The add shows meanwhile, in a title of its own.
    entry(&service, MINE).await;
    empty.store(false, Ordering::SeqCst);
    service.browse_recomps().await.unwrap();
    let settled = count();
    service.browse_recomps().await.unwrap();
    assert_eq!(count(), settled);
}

#[tokio::test]
async fn removes_an_add_an_installed_one_goes_to_the_recycle_bin_when_asked_else_it_stays_installed(
) {
    let env = Env::new();
    let dir = env.install_mine().await;
    write(dir.join("MMPort.exe"), "MZ");
    let cloud = FakeCloud::new(queued());
    let service = env.with_cloud(&cloud);
    add_mine(&service).await;
    // Keep it installed.
    service.remove_added_recomp(MINE, false).await.unwrap();
    assert_eq!(env.trashed(), Vec::<String>::new());
    assert_eq!(*cloud.withdrawn.lock(), [MINE]);
    assert_eq!(installed_ids(&service).await, [MINE]);
    err_of(service.remove_added_recomp(MINE, true).await);
    // Added again, then removed with its install.
    add_mine(&service).await;
    service.remove_added_recomp(MINE, true).await.unwrap();
    assert_eq!(env.trashed(), [s(&dir)]);
    assert_eq!(installed_ids(&service).await, Vec::<String>::new());
    assert_eq!(env.stored().await, vec![]);
}

#[tokio::test]
async fn moves_an_install_to_the_catalog_entry_once_a_catalog_lists_the_repository_under_one_game_id(
) {
    let env = Env::new();
    let slug = format!("{MINE}#majoras-mask");
    env.install_mine().await;
    let in_catalog = Arc::new(AtomicBool::new(false));
    let load = {
        let (in_catalog, slug) = (in_catalog.clone(), slug.clone());
        catalog_fn(move || {
            let mut c = catalog();
            if in_catalog.load(Ordering::SeqCst) {
                let e = RecompEntry {
                    game: GAME_NAME.to_string(),
                    system_id: "n64".to_string(),
                    sources: vec![RecompSource::DecompBuddy],
                    ..stub_entry(&slug, None)
                };
                c.entries.insert(slug.clone(), e);
                c.titles.get_mut(&key()).unwrap().entries.push(slug.clone());
                c.by_repo.insert(MINE.to_string(), vec![slug.clone()]);
            }
            c
        })
    };
    let service = env.service(move |d| d.load_catalog = Some(load));
    add_mine(&service).await;
    in_catalog.store(true, Ordering::SeqCst);
    service.refresh_recomp_catalog().await.unwrap();
    let m = create_recomp_state(env.root()).read().await.unwrap();
    let ids: Vec<&String> = m.installed.keys().collect();
    assert_eq!(ids, [&slug]);
    assert_eq!(m.installed[&slug].id, slug);
}

#[tokio::test]
async fn refuses_a_game_name_with_html_or_a_script_link_never_stored_never_sent() {
    let env = Env::new();
    let cloud = FakeCloud::new(queued());
    let service = env.with_cloud(&cloud);
    service.check_recomp_repo("someone/mmport").await.unwrap();
    for game in [
        "<b>Zelda</b>",
        "<img src=x onerror=alert(1)> Zelda",
        "javascript:alert(1)",
    ] {
        let added = service.add_recomp(input(game, "n64")).await;
        assert!(added.is_err(), "{game}");
    }
    assert_eq!(env.stored().await, vec![]);
    assert_eq!(cloud.sent(), Vec::<String>::new());
}

#[tokio::test]
async fn keeps_what_a_flush_noted_while_the_add_was_being_sent_never_back_to_local() {
    const PR: &str = "https://github.com/o/r/pull/9";
    let suggested = AddedRecompState::Suggested;
    for state in [
        None,
        Some(AddedRecompState::Local),
        Some(AddedRecompState::Queued),
    ] {
        let env = Env::new();
        // A flush delivers the same add meanwhile and tells the listeners; submit's own answer comes later.
        let cloud = Arc::new(FakeCloud {
            during: Some((suggested, PR)),
            ..FakeCloud::made(send_result(state, None, None), true)
        });
        let service = env.with_cloud(&cloud);
        service.start();
        add_mine(&service).await;
        until(&format!("suggested (answer {state:?})"), || async {
            env.stored_state().await == Some(suggested)
        })
        .await;
        sleep_ms(60).await;
        let stored = env.stored().await.remove(0);
        assert_eq!(stored.state, suggested, "{state:?}");
        assert_eq!(stored.pr_url.as_deref(), Some(PR), "{state:?}");
    }
}

#[tokio::test]
async fn shows_an_add_that_was_refused_or_not_sent_while_sending_was_off_and_sends_the_latter_once_it_is_on(
) {
    const REFUSED: &str = "the repository has no release with a download";
    let local = AddedRecompState::Local;
    // Refused by the suggestion service: kept, marked, never sent again.
    let env = Env::new();
    let refusing = FakeCloud::new(send_result(Some(local), None, Some(REFUSED)));
    let one = env.with_cloud(&refusing);
    one.start();
    add_mine(&one).await;
    until_eq(Some(REFUSED.to_string()), || async {
        let stored = env.stored().await.into_iter().next();
        stored.and_then(|a| a.refused)
    })
    .await;
    assert_matches(
        &entry(&one, MINE).await,
        json!({ "added": "local", "notSent": "refused", "refusedReason": REFUSED }),
    );
    one.dispose();
    // Restarted with sending on: a refused add is not sent again.
    let again = FakeCloud::new(queued());
    let two = env.with_cloud(&again);
    two.start();
    sleep_ms(60).await;
    assert_eq!(again.sent(), Vec::<String>::new());
    two.dispose();

    // Sending off: 'local' without a reason, sent once sending is switched on.
    let env = Env::new();
    let off = FakeCloud::off();
    let three = env.with_cloud(&off);
    three.start();
    add_mine(&three).await;
    assert_matches(
        &entry(&three, MINE).await,
        json!({ "added": "local", "notSent": "off" }),
    );
    assert_eq!(off.sent(), Vec::<String>::new());
    let suggested = AddedRecompState::Suggested;
    let pr = "https://github.com/o/r/pull/3";
    *off.answer.lock() = send_result(Some(suggested), Some(pr), None);
    off.turn_sending_on();
    until_eq(Some(suggested), || env.stored_state()).await;
    assert_eq!(off.sent(), [MINE]);
    assert_eq!(entry(&three, MINE).await.not_sent, None);
}

#[tokio::test]
async fn marks_an_added_recompilation_as_never_scanned_and_a_catalog_one_not() {
    let env = Env::new();
    let service = env.plain();
    add_mine(&service).await;
    assert_eq!(entry(&service, MINE).await.unscanned, Some(true));
    assert_eq!(entry(&service, ZELDA).await.unscanned, None);
}

#[tokio::test]
async fn never_marks_a_recompilation_this_pc_added_as_new_once_playouts_list_carries_it() {
    const HOUR_MS: i64 = 3_600_000;
    let env = Env::new();
    let start = DateTime::parse_from_rfc3339("2026-11-20T00:00:00.000Z").unwrap();
    let clock = Arc::new(AtomicI64::new(start.timestamp_millis()));
    let cloud = FakeCloud::off();
    let service = env.service(|d| {
        d.cloud = Some(cloud.clone());
        let clock = clock.clone();
        d.now = Some(Arc::new(move || {
            DateTime::from_timestamp_millis(clock.load(Ordering::SeqCst)).unwrap()
        }));
    });
    service.start();
    // The first complete catalog check sets the baseline.
    add_mine(&service).await;
    clock.fetch_add(HOUR_MS, Ordering::SeqCst);
    cloud.set_list(vec![listed("", "2026-11-20T01:00:00.000Z")]);
    until_eq(Vec::new(), || env.stored()).await;
    clock.fetch_add(HOUR_MS, Ordering::SeqCst);
    service.refresh_recomp_catalog().await.unwrap();
    assert!(!entry(&service, MINE).await.is_new);
    assert_eq!(service.browse_recomps().await.unwrap().new_count, 0);
}

#[tokio::test]
async fn remove_with_uninstall_clears_what_uninstall_clears_a_half_done_update_the_cached_download()
{
    let env = Env::new();
    let dir = env.install_mine().await;
    let staging = PathBuf::from(format!("{}.staging", s(&dir)));
    let downloads = env.root().join(".playout").join("cache").join("downloads");
    let cache = downloads.join("someone-mmport");
    mkdir(&dir);
    mkdir(&staging);
    write(cache.join("x.zip"), "zip");
    let service = env.plain();
    add_mine(&service).await;
    service.remove_added_recomp(MINE, true).await.unwrap();
    assert_eq!(env.trashed(), [s(&dir)]);
    assert!(!exists(&staging));
    assert!(!exists(&cache));
}

#[tokio::test]
async fn reads_the_clipboard_for_paste_trimmed_and_capped() {
    let env = Env::new();
    let service = env.service(|d| {
        d.clipboard_text = Some(Arc::new(|| {
            async { format!("  {}  ", "x".repeat(5000)) }.boxed()
        }))
    });
    let text = service.read_recomp_clipboard().await.unwrap();
    assert_eq!(text.len(), 2048);
}
