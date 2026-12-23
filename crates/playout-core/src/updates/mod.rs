//! App self-update from GitHub releases (ARCHITECTURE.md §4.9; port of `src/main/updates/index.ts`). The updater
//! ([`AppUpdater`], electron-updater's counterpart) reads `latest.yml` from the newest release of [`UPDATE_REPO`],
//! downloads the installer and checks its sha512. Nothing happens on its own: the user starts the check, the download
//! and the install from Settings > About.

// <generated-mods> (keep this block; module list is generated)
#[cfg(test)]
mod index_tests;
// </generated-mods>

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::{PlayOutEvent, UpdateState, UpdateStatus};
use regex::Regex;

use crate::events::EventBus;
use crate::host::updater::{
    AppUpdater, GithubFeed, UpdateInfo, UpdaterError, UpdaterEvent, UpdaterListener,
};
use crate::host::Unsubscribe;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::text::js_trim;

/// The type of [`UPDATE_REPO`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateRepo {
    pub owner: &'static str,
    pub repo: &'static str,
}

/// Keep in step with `publish:` in electron-builder.yml (updates/index_tests.rs compares them).
pub const UPDATE_REPO: UpdateRepo = UpdateRepo {
    owner: "jeremybris",
    repo: "PlayOut",
};

static RELEASES_URL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "https://github.com/{}/{}/releases/latest",
        UPDATE_REPO.owner, UPDATE_REPO.repo
    )
});

/// The part of electron-updater's AppUpdater this service uses.
#[async_trait]
pub trait UpdaterLike: Send + Sync {
    /// `autoDownload = value`.
    fn set_auto_download(&self, value: bool);
    /// `autoInstallOnAppQuit = value`.
    fn set_auto_install_on_app_quit(&self, value: bool);
    /// `logger = log`.
    fn set_logger(&self, log: &Logger);
    /// `setFeedURL({ provider: 'github', owner, repo })`.
    fn set_feed_url(&self, feed: GithubFeed);
    /// `on(event, listener)`: one listener for every event, which the [`UpdaterEvent`] variant tells apart.
    fn on(&self, listener: UpdaterListener) -> Unsubscribe;
    /// `Ok(None)`: the updater decided it cannot update this copy (no event follows).
    async fn check_for_updates(&self) -> Result<Option<UpdateInfo>, UpdaterError>;
    async fn download_update(&self) -> Result<(), UpdaterError>;
    fn quit_and_install(&self, is_silent: bool, is_force_run_after: bool);
}

#[async_trait]
impl UpdaterLike for AppUpdater {
    /// Nothing to switch off: [`AppUpdater`] never downloads by itself.
    fn set_auto_download(&self, _value: bool) {}

    /// Nothing to switch off: [`AppUpdater`] never installs by itself.
    fn set_auto_install_on_app_quit(&self, _value: bool) {}

    /// [`AppUpdater`] logs through `tracing`, which ends in the same log.
    fn set_logger(&self, _log: &Logger) {}

    fn set_feed_url(&self, feed: GithubFeed) {
        AppUpdater::set_feed_url(self, feed)
    }

    fn on(&self, listener: UpdaterListener) -> Unsubscribe {
        AppUpdater::on(self, listener)
    }

    async fn check_for_updates(&self) -> Result<Option<UpdateInfo>, UpdaterError> {
        AppUpdater::check_for_updates(self).await
    }

    async fn download_update(&self) -> Result<(), UpdaterError> {
        AppUpdater::download_update(self).await.map(|_| ())
    }

    fn quit_and_install(&self, is_silent: bool, is_force_run_after: bool) {
        AppUpdater::quit_and_install(self, is_silent, is_force_run_after)
    }
}

pub struct UpdateServiceDeps {
    pub events: EventBus,
    pub log: Logger,
    pub current_version: String,
    /// Development runs have no installer to replace.
    pub packaged: bool,
    /// The portable exe has no installed copy to update: the user downloads the new version.
    pub portable: bool,
    /// Lazy: the updater is only asked for once a check needs it.
    pub updater: Arc<dyn Fn() -> Arc<dyn UpdaterLike> + Send + Sync>,
}

static HTTP_404: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)404(?-u:\b)").expect("static regex"));

/// A repository not created yet (404 on the feed) or with no release (an empty feed: ERR_XML_MISSED_ELEMENT): nothing
/// to update to, not a failure. ERR_UPDATER_LATEST_VERSION_NOT_FOUND also wraps outages of /releases/latest, so only
/// its 404 counts: an outage must not read as "no updates".
fn has_no_release(err: &UpdaterError) -> bool {
    if err.status_code == Some(404) {
        return true;
    }
    match err.code.as_str() {
        "ERR_XML_MISSED_ELEMENT" | "ERR_UPDATER_NO_PUBLISHED_VERSIONS" => true,
        "ERR_UPDATER_LATEST_VERSION_NOT_FOUND" => HTTP_404.is_match(&err.message),
        _ => false,
    }
}

/// electron-updater appended response headers and bodies to its messages: the first line is the useful one.
fn short_message(err: &UpdaterError) -> String {
    let first = js_trim(err.message.split('\n').next().unwrap_or_default());
    // JS `slice(0, 200)` counts UTF-16 units.
    let units: Vec<u16> = first.encode_utf16().take(200).collect();
    String::from_utf16_lossy(&units)
}

/// What a step changes beside the state: TS `Partial<UpdateStatus>`. A field left out is gone from the new status,
/// but for `version`, which stays as it was.
#[derive(Default)]
struct StatusPatch {
    /// `None`: keep the version; `Some(None)`: clear it (TS `{ version: undefined }`).
    version: Option<Option<String>>,
    percent: Option<f64>,
    bytes_done: Option<i64>,
    bytes_total: Option<i64>,
    bytes_per_second: Option<f64>,
    message: Option<String>,
}

impl StatusPatch {
    fn version(version: Option<String>) -> Self {
        Self {
            version: Some(version),
            ..Self::default()
        }
    }

    fn message(message: String) -> Self {
        Self {
            message: Some(message),
            ..Self::default()
        }
    }
}

struct Inner {
    events: EventBus,
    log: Logger,
    status: Mutex<UpdateStatus>,
}

impl Inner {
    fn status(&self) -> UpdateStatus {
        self.status.lock().clone()
    }

    fn set(&self, state: UpdateState, patch: StatusPatch) {
        self.set_if(|_| true, state, patch);
    }

    /// Go to `state` if `allowed` says so of the present status; whether it did.
    ///
    /// PORT-NOTE: the TS looked at the status and then set it, which nothing could interrupt. Here two calls can run
    /// at once, so both happen under one lock. The event is sent after it: a listener may ask for the status.
    fn set_if(
        &self,
        allowed: impl FnOnce(&UpdateStatus) -> bool,
        state: UpdateState,
        patch: StatusPatch,
    ) -> bool {
        let next = {
            let mut status = self.status.lock();
            if !allowed(&status) {
                return false;
            }
            *status = UpdateStatus {
                state,
                current_version: status.current_version.clone(),
                version: patch.version.unwrap_or_else(|| status.version.clone()),
                manual: status.manual,
                release_url: status.release_url.clone(),
                percent: patch.percent,
                bytes_done: patch.bytes_done,
                bytes_total: patch.bytes_total,
                bytes_per_second: patch.bytes_per_second,
                message: patch.message,
            };
            status.clone()
        };
        self.events.emit(PlayOutEvent::UpdateStatus(next));
        true
    }

    /// Both the returned error and the 'error' event report a failure; only the first finds a step in progress.
    fn fail(&self, err: &UpdaterError) {
        let step = self.status.lock().state;
        let error = short_message(err);
        // Installing: the installer could not be started. The original quit even so; this one stays open and says it.
        if !matches!(
            step,
            UpdateState::Checking | UpdateState::Downloading | UpdateState::Installing
        ) {
            self.log.warn(format!(
                "updater error outside a check, download or install: {error}"
            ));
            return;
        }
        if step == UpdateState::Checking && has_no_release(err) {
            self.set_if(
                |status| status.state == step,
                UpdateState::UpToDate,
                StatusPatch::message(t_main("mainApp.updates.nonePublished", None)),
            );
            return;
        }
        self.log
            .warn(format!("update {} failed: {error}", step.as_str()));
        let key = match step {
            UpdateState::Checking => "mainApp.updates.checkFailed",
            UpdateState::Installing => "mainApp.updates.installFailed",
            _ => "mainApp.updates.downloadFailed",
        };
        self.set_if(
            |status| status.state == step,
            UpdateState::Error,
            StatusPatch::message(t_main(
                key,
                Some(&translate_vars! { "error" => error.as_str() }),
            )),
        );
    }

    fn on_updater_event(&self, event: &UpdaterEvent) {
        match event {
            UpdaterEvent::CheckingForUpdate => {}
            UpdaterEvent::UpdateAvailable(info) => self.set(
                UpdateState::Available,
                StatusPatch::version(Some(info.version.clone())),
            ),
            UpdaterEvent::UpdateNotAvailable(_) => {
                self.set(UpdateState::UpToDate, StatusPatch::version(None))
            }
            UpdaterEvent::DownloadProgress(progress) => {
                self.set_if(
                    |status| status.state == UpdateState::Downloading,
                    UpdateState::Downloading,
                    StatusPatch {
                        percent: Some(progress.percent.clamp(0.0, 100.0)),
                        bytes_done: Some(progress.transferred as i64),
                        bytes_total: Some(progress.total as i64),
                        bytes_per_second: Some(progress.bytes_per_second),
                        ..StatusPatch::default()
                    },
                );
            }
            UpdaterEvent::UpdateDownloaded(info) => self.set(
                UpdateState::Downloaded,
                StatusPatch {
                    version: Some(Some(info.version.clone())),
                    percent: Some(100.0),
                    ..StatusPatch::default()
                },
            ),
            UpdaterEvent::Error(err) => self.fail(err),
        }
    }
}

/// A check that would interrupt one of these is not started.
const BUSY: [UpdateState; 4] = [
    UpdateState::Checking,
    UpdateState::Downloading,
    UpdateState::Downloaded,
    UpdateState::Installing,
];

/// The update of PlayOut itself: where it stands, and its three steps. Every change is sent as `update:status`.
pub struct UpdateService {
    inner: Arc<Inner>,
    packaged: bool,
    make_updater: Arc<dyn Fn() -> Arc<dyn UpdaterLike> + Send + Sync>,
    updater: Mutex<Option<Arc<dyn UpdaterLike>>>,
}

impl UpdateService {
    pub fn status(&self) -> UpdateStatus {
        self.inner.status()
    }

    /// Look for a newer release. Does nothing while another step is under way or an update waits to be installed.
    pub async fn check(&self) -> UpdateStatus {
        let idle = |status: &UpdateStatus| !BUSY.contains(&status.state);
        if !self.packaged {
            self.inner.set_if(
                idle,
                UpdateState::Unsupported,
                StatusPatch::message(t_main("mainApp.updates.installedOnly", None)),
            );
            return self.status();
        }
        if !self
            .inner
            .set_if(idle, UpdateState::Checking, StatusPatch::version(None))
        {
            return self.status();
        }
        match self.get_updater().check_for_updates().await {
            // The updater decided it cannot update this copy, and no event follows.
            Ok(None) => {
                self.inner.set_if(
                    |status| status.state == UpdateState::Checking,
                    UpdateState::UpToDate,
                    StatusPatch::default(),
                );
            }
            Ok(Some(_)) => {}
            Err(err) => self.inner.fail(&err),
        }
        self.status()
    }

    /// Download the update the last check found. Does nothing without one, or in the portable build.
    pub async fn download(&self) -> UpdateStatus {
        let Some(updater) = self.current_updater() else {
            return self.status();
        };
        let started = self.inner.set_if(
            |status| status.state == UpdateState::Available && !status.manual,
            UpdateState::Downloading,
            StatusPatch {
                percent: Some(0.0),
                ..StatusPatch::default()
            },
        );
        if started {
            if let Err(err) = updater.download_update().await {
                self.inner.fail(&err);
            }
        }
        self.status()
    }

    /// Install the downloaded update: PlayOut closes and starts again. Does nothing without one.
    pub fn install(&self) -> UpdateStatus {
        let Some(updater) = self.current_updater() else {
            return self.status();
        };
        let started = self.inner.set_if(
            |status| status.state == UpdateState::Downloaded,
            UpdateState::Installing,
            StatusPatch::default(),
        );
        if started {
            // Silent, and restart afterwards: the user already chose this, and PlayOut may be running full screen.
            updater.quit_and_install(true, true);
        }
        self.status()
    }

    fn current_updater(&self) -> Option<Arc<dyn UpdaterLike>> {
        self.updater.lock().clone()
    }

    fn get_updater(&self) -> Arc<dyn UpdaterLike> {
        let mut updater = self.updater.lock();
        if let Some(updater) = &*updater {
            return updater.clone();
        }
        let u = (self.make_updater)();
        u.set_auto_download(false);
        u.set_auto_install_on_app_quit(false);
        u.set_logger(&self.inner.log);
        u.set_feed_url(GithubFeed {
            owner: UPDATE_REPO.owner.to_string(),
            repo: UPDATE_REPO.repo.to_string(),
        });
        // Weak: the service owns the updater, which owns this listener. Kept for as long as the updater lives, so
        // the returned unsubscribe is dropped uncalled.
        let inner = Arc::downgrade(&self.inner);
        let _ = u.on(Arc::new(move |event: &UpdaterEvent| {
            if let Some(inner) = inner.upgrade() {
                inner.on_updater_event(event);
            }
        }));
        *updater = Some(u.clone());
        u
    }
}

pub fn create_update_service(deps: UpdateServiceDeps) -> UpdateService {
    UpdateService {
        inner: Arc::new(Inner {
            events: deps.events,
            log: deps.log,
            status: Mutex::new(UpdateStatus {
                state: UpdateState::Idle,
                current_version: deps.current_version,
                version: None,
                manual: deps.portable,
                release_url: RELEASES_URL.clone(),
                percent: None,
                bytes_done: None,
                bytes_total: None,
                bytes_per_second: None,
                message: None,
            }),
        }),
        packaged: deps.packaged,
        make_updater: deps.updater,
        updater: Mutex::new(None),
    }
}
