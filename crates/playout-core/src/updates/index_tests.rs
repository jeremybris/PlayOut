//! Port of `src/main/updates/index.test.ts`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::types::{PlayOutEvent, UpdateState, UpdateStatus};
use tokio::sync::Notify;

use super::{create_update_service, UpdateService, UpdateServiceDeps, UpdaterLike, UPDATE_REPO};
use crate::events::EventBus;
use crate::host::updater::{
    GithubFeed, ProgressInfo, UpdateInfo, UpdaterError, UpdaterEvent, UpdaterListener,
};
use crate::host::Unsubscribe;
use crate::logger::Logger;

/// What a call of the fake does (TS `mockImplementation`): send these events, wait for `gate`, then answer.
#[derive(Clone)]
struct Script<T> {
    emits: Vec<UpdaterEvent>,
    gate: Option<Arc<Notify>>,
    result: Result<T, UpdaterError>,
}

struct FakeUpdater {
    auto_download: Mutex<bool>,
    auto_install_on_app_quit: Mutex<bool>,
    feeds: Mutex<Vec<GithubFeed>>,
    listeners: Mutex<Vec<UpdaterListener>>,
    check: Mutex<Script<Option<UpdateInfo>>>,
    checks: AtomicUsize,
    download: Mutex<Script<()>>,
    downloads: AtomicUsize,
    installs: Mutex<Vec<(bool, bool)>>,
}

impl FakeUpdater {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            auto_download: Mutex::new(true),
            auto_install_on_app_quit: Mutex::new(true),
            feeds: Mutex::default(),
            listeners: Mutex::default(),
            check: Mutex::new(Script {
                emits: vec![],
                gate: None,
                result: Ok(Some(info("0.1.0"))),
            }),
            checks: AtomicUsize::new(0),
            download: Mutex::new(Script {
                emits: vec![],
                gate: None,
                result: Ok(()),
            }),
            downloads: AtomicUsize::new(0),
            installs: Mutex::default(),
        })
    }

    fn on_check(&self, emits: Vec<UpdaterEvent>, result: Result<(), UpdaterError>) {
        let mut check = self.check.lock();
        check.emits = emits;
        check.result = result.map(|()| Some(info("0.1.0")));
    }

    fn on_download(&self, emits: Vec<UpdaterEvent>, result: Result<(), UpdaterError>) {
        let mut download = self.download.lock();
        download.emits = emits;
        download.result = result;
    }

    /// The check finds a newer version.
    fn announce(&self) {
        self.on_check(vec![UpdaterEvent::UpdateAvailable(info("0.2.0"))], Ok(()));
    }

    async fn run<T>(&self, script: Script<T>) -> Result<T, UpdaterError> {
        for event in &script.emits {
            let listeners = self.listeners.lock().clone();
            for listener in listeners {
                listener(event);
            }
        }
        if let Some(gate) = &script.gate {
            gate.notified().await;
        }
        script.result
    }
}

#[async_trait]
impl UpdaterLike for FakeUpdater {
    fn set_auto_download(&self, value: bool) {
        *self.auto_download.lock() = value;
    }

    fn set_auto_install_on_app_quit(&self, value: bool) {
        *self.auto_install_on_app_quit.lock() = value;
    }

    fn set_logger(&self, _log: &Logger) {}

    fn set_feed_url(&self, feed: GithubFeed) {
        self.feeds.lock().push(feed);
    }

    fn on(&self, listener: UpdaterListener) -> Unsubscribe {
        self.listeners.lock().push(listener);
        Box::new(|| {})
    }

    async fn check_for_updates(&self) -> Result<Option<UpdateInfo>, UpdaterError> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        let script = self.check.lock().clone();
        self.run(script).await
    }

    async fn download_update(&self) -> Result<(), UpdaterError> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        let script = self.download.lock().clone();
        self.run(script).await
    }

    fn quit_and_install(&self, is_silent: bool, is_force_run_after: bool) {
        self.installs.lock().push((is_silent, is_force_run_after));
    }
}

fn info(version: &str) -> UpdateInfo {
    UpdateInfo {
        version: version.to_string(),
        files: vec![],
        path: String::new(),
        sha512: String::new(),
        release_date: None,
    }
}

type Emitted = Arc<Mutex<Vec<UpdateStatus>>>;

fn service_with(fake: &Arc<FakeUpdater>, portable: bool) -> (UpdateService, Emitted) {
    let emitted: Emitted = Arc::default();
    let events = {
        let emitted = emitted.clone();
        EventBus::with_broadcast(move |_channel, event| {
            if let PlayOutEvent::UpdateStatus(status) = event {
                emitted.lock().push(status.clone());
            }
        })
    };
    let fake = fake.clone();
    let service = create_update_service(UpdateServiceDeps {
        events,
        log: Logger::silent(),
        current_version: "0.1.0".to_string(),
        packaged: true,
        portable,
        updater: Arc::new(move || fake.clone()),
    });
    (service, emitted)
}

fn service(fake: &Arc<FakeUpdater>) -> (UpdateService, Emitted) {
    service_with(fake, false)
}

#[tokio::test]
async fn reports_the_check_the_download_with_its_progress_and_the_install() {
    let fake = FakeUpdater::new();
    fake.announce();
    fake.on_download(
        vec![
            UpdaterEvent::DownloadProgress(ProgressInfo {
                percent: 42.5,
                transferred: 425,
                total: 1000,
                bytes_per_second: 10.0,
            }),
            UpdaterEvent::UpdateDownloaded(info("0.2.0")),
        ],
        Ok(()),
    );
    let (updates, emitted) = service(&fake);
    assert_eq!(updates.status().state, UpdateState::Idle);

    let checked = updates.check().await;
    assert_eq!(checked.state, UpdateState::Available);
    assert_eq!(checked.version.as_deref(), Some("0.2.0"));
    assert!(!*fake.auto_download.lock());
    assert!(!*fake.auto_install_on_app_quit.lock());
    assert_eq!(
        *fake.feeds.lock(),
        vec![GithubFeed {
            owner: UPDATE_REPO.owner.to_string(),
            repo: UPDATE_REPO.repo.to_string(),
        }]
    );

    let downloaded = updates.download().await;
    assert_eq!(downloaded.state, UpdateState::Downloaded);
    assert_eq!(downloaded.percent, Some(100.0));
    let emitted = emitted.lock().clone();
    assert_eq!(
        emitted.iter().map(|s| s.state).collect::<Vec<_>>(),
        vec![
            UpdateState::Checking,
            UpdateState::Available,
            UpdateState::Downloading,
            UpdateState::Downloading,
            UpdateState::Downloaded,
        ]
    );
    assert_eq!(emitted[3].percent, Some(42.5));
    assert_eq!(emitted[3].bytes_done, Some(425));
    assert_eq!(emitted[3].bytes_total, Some(1000));

    assert_eq!(updates.install().state, UpdateState::Installing);
    assert_eq!(*fake.installs.lock(), vec![(true, true)]);
}

#[tokio::test]
async fn says_so_when_this_is_the_latest_version() {
    let fake = FakeUpdater::new();
    fake.on_check(
        vec![UpdaterEvent::UpdateNotAvailable(info("0.1.0"))],
        Ok(()),
    );
    let (updates, _) = service(&fake);
    assert_eq!(updates.check().await.state, UpdateState::UpToDate);
}

/// `it.each`: treats a repository without releases as nothing to update to.
async fn treats_as_nothing_to_update_to(err: UpdaterError) {
    let fake = FakeUpdater::new();
    fake.on_check(vec![], Err(err));
    let (updates, _) = service(&fake);
    let status = updates.check().await;
    assert_eq!(status.state, UpdateState::UpToDate);
    assert_eq!(
        status.message.as_deref(),
        Some("No updates have been published yet.")
    );
}

#[tokio::test]
async fn treats_a_repository_without_releases_as_nothing_to_update_to_empty_feed() {
    treats_as_nothing_to_update_to(UpdaterError::new("ERR_XML_MISSED_ELEMENT", "nope")).await;
}

#[tokio::test]
async fn treats_a_repository_without_releases_as_nothing_to_update_to_no_published_versions() {
    treats_as_nothing_to_update_to(UpdaterError::new(
        "ERR_UPDATER_NO_PUBLISHED_VERSIONS",
        "nope",
    ))
    .await;
}

#[tokio::test]
async fn treats_a_repository_without_releases_as_nothing_to_update_to_latest_version_404() {
    treats_as_nothing_to_update_to(UpdaterError::new(
        "ERR_UPDATER_LATEST_VERSION_NOT_FOUND",
        "HttpError: 404 Not Found",
    ))
    .await;
}

#[tokio::test]
async fn treats_a_repository_without_releases_as_nothing_to_update_to_status_404() {
    treats_as_nothing_to_update_to(UpdaterError {
        code: String::new(),
        status_code: Some(404),
        message: "nope".to_string(),
    })
    .await;
}

#[tokio::test]
async fn reports_an_outage_of_the_latest_release_lookup_as_an_error_not_as_no_updates() {
    let fake = FakeUpdater::new();
    fake.on_check(
        vec![],
        Err(UpdaterError::new(
            "ERR_UPDATER_LATEST_VERSION_NOT_FOUND",
            "Unable to find latest version: 503 Service Unavailable",
        )),
    );
    let (updates, _) = service(&fake);
    assert_eq!(updates.check().await.state, UpdateState::Error);
}

#[tokio::test]
async fn reports_one_short_error_when_the_updater_both_emits_and_rejects() {
    let err = UpdaterError::new("", "net::ERR_INTERNET_DISCONNECTED\nHeaders: a long dump");
    let fake = FakeUpdater::new();
    fake.on_check(vec![UpdaterEvent::Error(err.clone())], Err(err));
    let (updates, emitted) = service(&fake);
    let status = updates.check().await;
    assert_eq!(status.state, UpdateState::Error);
    assert_eq!(
        status.message.as_deref(),
        Some("Could not check for updates: net::ERR_INTERNET_DISCONNECTED")
    );
    let errors = emitted
        .lock()
        .iter()
        .filter(|s| s.state == UpdateState::Error)
        .count();
    assert_eq!(errors, 1);
}

#[tokio::test]
async fn reports_a_failed_download_and_lets_the_user_check_again() {
    let fake = FakeUpdater::new();
    fake.announce();
    fake.on_download(
        vec![],
        Err(UpdaterError::new("", "sha512 checksum mismatch")),
    );
    let (updates, _) = service(&fake);
    updates.check().await;
    let status = updates.download().await;
    assert_eq!(status.state, UpdateState::Error);
    assert_eq!(
        status.message.as_deref(),
        Some("Could not download the update: sha512 checksum mismatch")
    );
    assert_eq!(updates.check().await.state, UpdateState::Available);
}

#[tokio::test]
async fn does_not_touch_the_updater_in_a_development_run() {
    let fake = FakeUpdater::new();
    let asked = Arc::new(AtomicUsize::new(0));
    let updates = create_update_service(UpdateServiceDeps {
        events: EventBus::default(),
        log: Logger::silent(),
        current_version: "0.1.0".to_string(),
        packaged: false,
        portable: false,
        updater: {
            let asked = asked.clone();
            Arc::new(move || {
                asked.fetch_add(1, Ordering::SeqCst);
                fake.clone()
            })
        },
    });
    assert_eq!(updates.check().await.state, UpdateState::Unsupported);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn says_why_the_installer_could_not_be_started_and_checks_again() {
    let fake = FakeUpdater::new();
    fake.announce();
    fake.on_download(vec![UpdaterEvent::UpdateDownloaded(info("0.2.0"))], Ok(()));
    let (updates, _) = service(&fake);
    updates.check().await;
    updates.download().await;
    assert_eq!(updates.install().state, UpdateState::Installing);
    // What the updater reports when the file is gone or blocked.
    let listeners = fake.listeners.lock().clone();
    for listener in listeners {
        listener(&UpdaterEvent::Error(UpdaterError::new(
            "ERR_UPDATER_IO",
            "access denied",
        )));
    }
    let status = updates.status();
    assert_eq!(status.state, UpdateState::Error);
    assert_eq!(
        status.message.as_deref(),
        Some("Could not install the update: access denied")
    );
    assert_eq!(updates.check().await.state, UpdateState::Available);
}

#[tokio::test]
async fn never_downloads_in_the_portable_build() {
    let fake = FakeUpdater::new();
    fake.announce();
    let (updates, _) = service_with(&fake, true);
    let status = updates.check().await;
    assert_eq!(status.state, UpdateState::Available);
    assert!(status.manual);
    assert_eq!(updates.download().await.state, UpdateState::Available);
    assert_eq!(fake.downloads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ignores_steps_out_of_order() {
    let fake = FakeUpdater::new();
    let (updates, _) = service(&fake);
    let updates = Arc::new(updates);
    assert_eq!(updates.download().await.state, UpdateState::Idle);
    assert_eq!(updates.install().state, UpdateState::Idle);
    assert!(fake.installs.lock().is_empty());

    let finish = Arc::new(Notify::new());
    fake.check.lock().gate = Some(finish.clone());
    let first = tokio::spawn({
        let updates = updates.clone();
        async move { updates.check().await }
    });
    // The first check runs up to the updater's answer, as an async function's first part does in JS.
    while fake.checks.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    updates.check().await;
    assert_eq!(fake.checks.load(Ordering::SeqCst), 1);
    finish.notify_one();
    first.await.expect("the first check");
}

#[test]
fn matches_the_repository_electron_builder_publishes_to() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../upstream/electron-builder.yml");
    let yml = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{} could not be read: {err}", path.display()));
    assert!(yml.contains(&format!("owner: {}", UPDATE_REPO.owner)));
    assert!(yml.contains(&format!("repo: {}", UPDATE_REPO.repo)));
}
