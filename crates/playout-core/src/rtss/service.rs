//! RivaTuner Statistics Server for the overlay's extras (docs/home-overlay.md): its state, the game's live frame rate
//! from its shared memory, the per-game frame rate limit (written by the power helper, which runs as SYSTEM, because
//! RTSS's Profiles folder is admin-only) and PlayOut's performance overlay slot. The global profile is never written.
//!
//! The profile reload after a limit is written happens here, in PlayOut's own session (the SYSTEM helper cannot see
//! the session's shared memory): native.rtss_request_profile_update does what RTSSHooks64.dll's UpdateProfiles does.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::overlay_extras::{RtssStatus, RtssStatusState, FRAME_LIMIT_MAX};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::memory::{app_fps, exe_base_name, is_profile_exe, pick_game_entry, RtssSnapshot};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::native_host::native_ops::NativeOps;
use crate::system::registry::{
    read_registry_key, ReadRegistryKeyOptions, RegistryHive, RegistryView,
};
use crate::util::text::js_trim;

// PORT-NOTE: TS spelled the helper's answers inline (`{ exe, fps, created }`, `{ changed }`, `{ restored }`); they
// are the helper client's own types here, so the client's methods serve as this trait's without a conversion.
pub use crate::performance::helper::protocol::RtssLimitResult;
pub use crate::performance::helper_client::{RtssRestoreResult, RtssSelfResult};

/// PlayOut's OSD slot owner (szOSDOwner).
pub const RTSS_OSD_OWNER: &str = "PlayOut";

pub fn no_rtss_message() -> String {
    t_main("mainOverlay.rtss.missing", None)
}

pub fn no_helper_message() -> String {
    t_main("mainOverlay.rtss.noHelper", None)
}

#[async_trait]
pub trait RtssHelper: Send + Sync {
    async fn rtss_limit(&self, exe: &str, fps: i64) -> anyhow::Result<RtssLimitResult>;
    async fn rtss_self(&self, exe: &str) -> anyhow::Result<RtssSelfResult>;
    async fn rtss_restore(&self) -> anyhow::Result<RtssRestoreResult>;
}

/// RTSS's install as its registry key gives it (InstallDir, ProductVersion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtssInstall {
    pub install_dir: String,
    pub version: Option<String>,
}

pub type RtssHelperFn =
    Arc<dyn Fn() -> BoxFuture<'static, Option<Arc<dyn RtssHelper>>> + Send + Sync>;
pub type RtssReadInstallFn =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Option<RtssInstall>>> + Send + Sync>;
pub type RtssNowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type RtssSleepFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct RtssServiceDeps {
    /// Used: rtss_snapshot, rtss_osd, rtss_request_profile_update.
    pub native: Arc<dyn NativeOps>,
    /// The helper when ready at protocol >= HELPER_RTSS_VERSION, else None (performance.rtss_helper()).
    pub helper: RtssHelperFn,
    pub log: Logger,
    /// Tests: the registry read of HKLM\SOFTWARE\WOW6432Node\Unwinder\RTSS (InstallDir, ProductVersion).
    pub read_install: Option<RtssReadInstallFn>,
    /// Tests: the clock (ms).
    pub now: Option<RtssNowFn>,
    /// Tests: the wait between release tries.
    pub sleep: Option<RtssSleepFn>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameFps {
    pub fps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_time_ms: Option<f64>,
    pub pid: u32,
    pub exe: String,
}

const STATUS_TTL_MS: i64 = 10_000;
/// The install itself changes rarely: read the registry at most once a minute.
const INSTALL_TTL_MS: i64 = 60_000;
/// Snapshots reused by calls in the same moment (the overlay's chips and the OSD tick both ask each second).
const SNAPSHOT_TTL_MS: i64 = 250;
/// A release that found RTSS's lock busy is tried this many times in all, this far apart (ms).
pub const OSD_RELEASE_TRIES: u32 = 3;
pub const OSD_RELEASE_RETRY_MS: u64 = 50;

const RTSS_KEY: &str = "SOFTWARE\\Unwinder\\RTSS";

/// The real registry read: RTSS is a 32-bit program, so its key is under WOW6432Node (the 32-bit view).
async fn default_read_install() -> anyhow::Result<Option<RtssInstall>> {
    let key = read_registry_key(
        RegistryHive::Hklm,
        RTSS_KEY,
        ReadRegistryKeyOptions {
            view: Some(RegistryView::X86),
            depth: Some(0),
            ..Default::default()
        },
    )
    .await;
    let Some(key) = key else {
        return Ok(None);
    };
    // `typeof value === 'string' && value.trim()`: read through the value's JSON form (a number, a list and null are
    // no text).
    let text = |name: &str| -> Option<String> {
        let value = serde_json::to_value(key.values.get(name)?).ok()?;
        let value = js_trim(value.as_str()?);
        (!value.is_empty()).then(|| value.to_string())
    };
    let Some(install_dir) = text("InstallDir") else {
        return Ok(None);
    };
    Ok(Some(RtssInstall {
        install_dir,
        version: text("ProductVersion"),
    }))
}

type SharedSnapshot = Shared<BoxFuture<'static, Option<RtssSnapshot>>>;
type SharedRun = Shared<BoxFuture<'static, ()>>;

struct State {
    install: Option<(Option<RtssInstall>, i64)>,
    cached: Option<(RtssStatus, i64)>,
    snap: Option<(SharedSnapshot, i64)>,
    self_done: bool,
    self_run: Option<SharedRun>,
    /// OSD writes and the release run one after another, so a late write never re-claims a released slot.
    osd_chain: SharedRun,
}

struct Inner {
    native: Arc<dyn NativeOps>,
    helper: RtssHelperFn,
    log: Logger,
    read_install: RtssReadInstallFn,
    now: RtssNowFn,
    sleep: RtssSleepFn,
    state: Mutex<State>,
    /// Unknown at start: a PlayOut that crashed may have left its slot (and text) behind, so the first release asks
    /// RTSS.
    claimed: AtomicBool,
    disposed: AtomicBool,
}

/// What `create_rtss_service` answers (TS: the `RtssService` interface; its one implementation).
#[derive(Clone)]
pub struct RtssService {
    inner: Arc<Inner>,
}

pub fn create_rtss_service(deps: RtssServiceDeps) -> RtssService {
    let now = deps
        .now
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let read_install = deps
        .read_install
        .unwrap_or_else(|| Arc::new(|| default_read_install().boxed()));
    let sleep = deps.sleep.unwrap_or_else(|| {
        Arc::new(|ms: u64| tokio::time::sleep(Duration::from_millis(ms)).boxed())
    });
    RtssService {
        inner: Arc::new(Inner {
            native: deps.native,
            helper: deps.helper,
            log: deps.log,
            read_install,
            now,
            sleep,
            state: Mutex::new(State {
                install: None,
                cached: None,
                snap: None,
                self_done: false,
                self_run: None,
                osd_chain: futures::future::ready(()).boxed().shared(),
            }),
            claimed: AtomicBool::new(true),
            disposed: AtomicBool::new(false),
        }),
    }
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    async fn install_info(&self, fresh: bool) -> Option<RtssInstall> {
        if !fresh {
            let now = self.now();
            if let Some((value, at)) = &self.state.lock().install {
                if now - at < INSTALL_TTL_MS {
                    return value.clone();
                }
            }
        }
        let value = match (self.read_install)().await {
            Ok(value) => value,
            Err(err) => {
                self.log
                    .debug(format!("RTSS install could not be read: {err}"));
                None
            }
        };
        let at = self.now();
        self.state.lock().install = Some((value.clone(), at));
        value
    }

    /// One read shared by every caller of the same moment (TS kept the promise).
    fn snapshot(&self) -> SharedSnapshot {
        let now = self.now();
        let mut state = self.state.lock();
        if let Some((value, at)) = &state.snap {
            if now - at < SNAPSHOT_TTL_MS {
                return value.clone();
            }
        }
        let native = self.native.clone();
        // rtss_snapshot never fails (TS: `.catch(() => null)`).
        let value = async move { native.rtss_snapshot().await }.boxed().shared();
        state.snap = Some((value.clone(), now));
        value
    }

    async fn status(&self, fresh: bool) -> RtssStatus {
        if !fresh {
            let now = self.now();
            if let Some((value, at)) = &self.state.lock().cached {
                if now - at < STATUS_TTL_MS {
                    return value.clone();
                }
            }
        }
        let (inst, s) = tokio::join!(self.install_info(fresh), self.snapshot());
        // `inst?.version ? { version } : {}`: an empty version is none.
        let version = inst
            .as_ref()
            .and_then(|i| i.version.clone())
            .filter(|v| !v.is_empty());
        // Running wins: a portable RTSS (no registry key) still draws and limits once its memory answers.
        let value = if s.is_some() {
            RtssStatus {
                state: RtssStatusState::Running,
                version,
            }
        } else if inst.is_some() {
            RtssStatus {
                state: RtssStatusState::Stopped,
                version,
            }
        } else {
            RtssStatus {
                state: RtssStatusState::Missing,
                version: None,
            }
        };
        let at = self.now();
        self.state.lock().cached = Some((value.clone(), at));
        value
    }

    async fn helper_or_throw(&self) -> anyhow::Result<Arc<dyn RtssHelper>> {
        match (self.helper)().await {
            Some(helper) => Ok(helper),
            None => Err(anyhow!(no_helper_message())),
        }
    }

    async fn reload(&self) {
        let n = self.native.rtss_request_profile_update().await;
        self.log.debug(format!(
            "RTSS: asked {n} hooked app(s) to reload their profile"
        ));
    }

    /// Put `op` at the end of the OSD chain; it starts once everything queued before it has ended, whether the
    /// caller waits for its answer or not (as the TS promise chain did). The receiver fails when `op` panicked.
    fn enqueue<T: Send + 'static>(
        &self,
        op: impl Future<Output = T> + Send + 'static,
    ) -> oneshot::Receiver<T> {
        let (tx, rx) = oneshot::channel();
        let mut state = self.state.lock();
        let previous = state.osd_chain.clone();
        let task = crate::main_process::spawn_awaited(async move {
            previous.await;
            let _ = tx.send(op.await);
        });
        state.osd_chain = async move {
            let _ = task.await;
        }
        .boxed()
        .shared();
        rx
    }

    fn osd_release(self: &Arc<Self>) -> BoxFuture<'static, bool> {
        let inner = self.clone();
        let rx = self.enqueue(async move {
            let mut i = 0;
            while inner.claimed.load(Ordering::SeqCst) && i < OSD_RELEASE_TRIES {
                if i > 0 {
                    (inner.sleep)(OSD_RELEASE_RETRY_MS).await;
                }
                let r = inner.native.rtss_osd(RTSS_OSD_OWNER, None).await;
                // RTSS gone: its memory, and our slot with it, is gone too.
                if r.ok || r.error.as_deref() == Some("missing") {
                    inner.claimed.store(false, Ordering::SeqCst);
                } else {
                    inner.log.debug(format!(
                        "RTSS OSD slot not released: {}",
                        r.error.as_deref().unwrap_or("unknown")
                    ));
                    if r.error.as_deref() != Some("busy") {
                        break;
                    }
                }
                i += 1;
            }
            !inner.claimed.load(Ordering::SeqCst)
        });
        let inner = self.clone();
        async move {
            rx.await
                .unwrap_or_else(|_| !inner.claimed.load(Ordering::SeqCst))
        }
        .boxed()
    }

    /// The body of exclude_self's one run (TS: the `try` of its async function).
    async fn exclude_self_run(&self, exe: &str) -> anyhow::Result<()> {
        if !is_profile_exe(exe) {
            self.log.warn(format!(
                "RTSS: {exe} is not a program name; PlayOut is not excluded from hooking"
            ));
            return Ok(());
        }
        let st = self.status(false).await;
        if st.state == RtssStatusState::Missing {
            return Ok(());
        }
        let Some(helper) = (self.helper)().await else {
            return Ok(());
        };
        let RtssSelfResult { changed } = helper.rtss_self(exe).await?;
        self.state.lock().self_done = true;
        if changed {
            self.log.info(format!("RTSS: {exe} excluded from hooking"));
            if st.state == RtssStatusState::Running {
                self.reload().await;
            }
        }
        Ok(())
    }
}

impl RtssService {
    /// missing / stopped / running (+ version). Cached 10 s; `fresh` re-reads.
    pub async fn status(&self, fresh: bool) -> RtssStatus {
        self.inner.status(fresh).await
    }

    /// The game's live frame rate from the shared memory (pick_game_entry); None when none.
    pub async fn game_fps(&self, pids: &[u32]) -> Option<GameFps> {
        let s = self.inner.snapshot().await?;
        let e = pick_game_entry(&s, pids)?;
        let fps = app_fps(e, s.tick)?;
        Some(GameFps {
            fps,
            // Math.round(us / 100) / 10: halves go up.
            frame_time_ms: (e.frame_time_us > 0 && e.frame_time_us < 10_000_000)
                .then(|| (f64::from(e.frame_time_us) / 100.0 + 0.5).floor() / 10.0),
            pid: e.pid,
            exe: exe_base_name(&e.name),
        })
    }

    /// The exe RTSS has hooked for these pids (its profile name), or None (not hooked yet).
    pub async fn hooked_exe(&self, pids: &[u32]) -> Option<String> {
        if pids.is_empty() {
            return None;
        }
        let s = self.inner.snapshot().await?;
        let ours = RtssSnapshot {
            version: s.version,
            foreground_pid: s.foreground_pid,
            apps: s
                .apps
                .iter()
                .filter(|a| pids.contains(&a.pid))
                .filter(|a| is_profile_exe(&exe_base_name(&a.name)))
                .cloned()
                .collect(),
            tick: s.tick,
        };
        if ours.apps.is_empty() {
            return None;
        }
        // An entry that is drawing frames first (the foreground one among them): a launcher RTSS hooked before the
        // game, or one left idle behind it, must not win over the game itself. Then the foreground entry, then any.
        let pick = pick_game_entry(&ours, pids)
            .or_else(|| {
                let foreground = ours.foreground_pid.filter(|&pid| pid != 0)?;
                ours.apps.iter().find(|a| a.pid == foreground)
            })
            .or_else(|| ours.apps.first())?;
        Some(exe_base_name(&pick.name))
    }

    /// Write <exe>.cfg [Framerate] Limit=fps through the helper (0 puts back what was there), then ask RTSS to reload
    /// profiles. Fails with a user-readable error: no RTSS, no helper (no_helper_message), helper error.
    pub async fn set_frame_limit(&self, exe: &str, fps: i64) -> anyhow::Result<()> {
        let inner = &self.inner;
        if !is_profile_exe(exe) {
            return Err(anyhow!("Not a program name: {exe}"));
        }
        // `Number.isInteger(fps)` is the type's here.
        if !(0..=FRAME_LIMIT_MAX).contains(&fps) {
            return Err(anyhow!("Not a frame rate limit: {fps}"));
        }
        let st = inner.status(true).await;
        if st.state == RtssStatusState::Missing {
            return Err(anyhow!(no_rtss_message()));
        }
        let helper = inner.helper_or_throw().await?;
        helper.rtss_limit(exe, fps).await?;
        inner.log.info(format!(
            "RTSS: {exe} frame rate limit {}",
            if fps != 0 {
                format!("{fps} FPS")
            } else {
                "put back".to_string()
            }
        ));
        // Stopped: RTSS reads the profile when it starts, nothing to reload.
        if st.state == RtssStatusState::Running {
            inner.reload().await;
        }
        Ok(())
    }

    /// PlayOut's own exe excluded from hooking (helper rtss_self), at most once per run unless it failed. Callers of
    /// the same moment share one run.
    pub async fn exclude_self(&self, exe: &str) {
        let run = {
            let mut state = self.inner.state.lock();
            if state.self_done {
                return;
            }
            match &state.self_run {
                Some(run) => run.clone(),
                None => {
                    let inner = self.inner.clone();
                    let exe = exe.to_string();
                    let run = async move {
                        let excluded = crate::main_process::caught(inner.exclude_self_run(&exe));
                        if let Err(err) = excluded.await {
                            inner
                                .log
                                .warn(format!("RTSS: could not exclude {exe} from hooking: {err}"));
                        }
                        inner.state.lock().self_run = None;
                    }
                    .boxed()
                    .shared();
                    state.self_run = Some(run.clone());
                    run
                }
            }
        };
        run.await
    }

    /// Before the power helper is removed: every limit and hooking exclusion PlayOut wrote is put back (helper
    /// rtss_restore), then RTSS reloads. Fails with the helper's error, or no_helper_message() without a helper.
    pub async fn restore_all(&self) -> anyhow::Result<i64> {
        let inner = &self.inner;
        let helper = inner.helper_or_throw().await?;
        let RtssRestoreResult { restored } = helper.rtss_restore().await?;
        // PlayOut.exe is hooked again: a helper installed later must exclude it again.
        inner.state.lock().self_done = false;
        inner
            .log
            .info(format!("RTSS: {restored} profile(s) put back"));
        let st = inner.status(true).await;
        if st.state == RtssStatusState::Running && restored > 0 {
            inner.reload().await;
        }
        Ok(restored)
    }

    /// Write the OSD text into PlayOut's slot (claims one when needed); false when RTSS is absent/busy/full.
    ///
    /// PORT-NOTE: queued when called, not when first awaited (as in TS, where the call itself joined the chain), so
    /// writes and the release keep the order they were asked in. Needs a tokio runtime.
    pub fn osd_write(&self, text: &str) -> BoxFuture<'static, bool> {
        let inner = self.inner.clone();
        let text = text.to_string();
        let rx = self.inner.enqueue(async move {
            if inner.disposed.load(Ordering::SeqCst) {
                return false;
            }
            let r = inner.native.rtss_osd(RTSS_OSD_OWNER, Some(&text)).await;
            let busy = r.error.as_deref() == Some("busy");
            // 'busy' may come after the slot was claimed (the owner is written before the lock): release it later
            // too.
            if r.ok || busy {
                inner.claimed.store(true, Ordering::SeqCst);
            }
            if !r.ok && !busy {
                inner.log.debug(format!(
                    "RTSS OSD not written: {}",
                    r.error.as_deref().unwrap_or("unknown")
                ));
            }
            r.ok
        });
        async move { rx.await.unwrap_or(false) }.boxed()
    }

    /// Clear and release PlayOut's slot (no-op when none was claimed); a busy lock is tried again a few times. True
    /// when no slot of PlayOut's is left (released, none held, or RTSS gone); false when it is still held. Queued
    /// when called, as osd_write.
    pub fn osd_release(&self) -> BoxFuture<'static, bool> {
        self.inner.osd_release()
    }

    /// Releases the OSD slot. The release is queued when called, as osd_write, and runs whether the caller waits or
    /// not.
    ///
    /// PORT-NOTE: TS set `disposed` after the release had answered, so a write asked for while dispose was under way
    /// still ran and claimed the slot again. The flag is set in the queue itself here, right behind the release.
    pub fn dispose(&self) -> BoxFuture<'static, ()> {
        drop(self.inner.osd_release());
        let inner = self.inner.clone();
        let done = self.inner.enqueue(async move {
            inner.disposed.store(true, Ordering::SeqCst);
        });
        async move {
            let _ = done.await;
        }
        .boxed()
    }
}
