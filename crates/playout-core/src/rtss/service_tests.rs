use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::overlay::{DisplayMode, MediaAction, MediaSession};
use playout_shared::overlay_extras::{RtssStatus, RtssStatusState};
use tokio::sync::Semaphore;

use super::memory::{RtssAppEntry, RtssSnapshot};
use super::service::{
    create_rtss_service, no_helper_message, no_rtss_message, GameFps, RtssHelper, RtssInstall,
    RtssLimitResult, RtssRestoreResult, RtssSelfResult, RtssServiceDeps, OSD_RELEASE_TRIES,
    RTSS_OSD_OWNER,
};
use crate::logger::Logger;
use crate::native_host::native_ops::{
    DisplayModes, ForegroundWindow, HdrState, NativeOps, OsdResult, PauseResult,
    SetDisplayModeResult,
};
use crate::performance::memory::trim_cs::TrimCounts;

fn app(
    pid: u32,
    name: &str,
    time0: u32,
    time1: u32,
    frames: u32,
    frame_time_us: u32,
) -> RtssAppEntry {
    RtssAppEntry {
        pid,
        name: name.to_string(),
        flags: 0,
        time0,
        time1,
        frames,
        frame_time_us,
    }
}

fn snap() -> RtssSnapshot {
    RtssSnapshot {
        version: 0x20015,
        foreground_pid: Some(200),
        apps: vec![
            app(100, "C:\\Games\\Launcher.exe", 0, 0, 0, 0),
            app(200, "C:\\Games\\JWE3.exe", 5000, 6000, 59, 16950),
            app(300, "C:\\Other\\Tool.exe", 5000, 6000, 30, 33000),
        ],
        tick: None,
    }
}

type Osd = Arc<dyn Fn(&str, Option<&str>) -> OsdResult + Send + Sync>;

fn osd_ok(slot: Option<i64>) -> OsdResult {
    OsdResult {
        ok: true,
        slot,
        error: None,
    }
}

fn osd_error(error: &str) -> OsdResult {
    OsdResult {
        ok: false,
        slot: None,
        error: Some(error.to_string()),
    }
}

#[derive(Default)]
struct FakeHelper {
    calls: Mutex<Vec<String>>,
    /// The error rtss_limit fails with, when set.
    limit_error: Mutex<Option<String>>,
}

impl FakeHelper {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl RtssHelper for FakeHelper {
    async fn rtss_limit(&self, exe: &str, fps: i64) -> anyhow::Result<RtssLimitResult> {
        if let Some(error) = self.limit_error.lock().clone() {
            return Err(anyhow!(error));
        }
        self.calls.lock().push(format!("limit {exe} {fps}"));
        Ok(RtssLimitResult {
            exe: exe.to_string(),
            fps,
            created: true,
        })
    }

    async fn rtss_self(&self, exe: &str) -> anyhow::Result<RtssSelfResult> {
        self.calls.lock().push(format!("self {exe}"));
        Ok(RtssSelfResult { changed: true })
    }

    async fn rtss_restore(&self) -> anyhow::Result<RtssRestoreResult> {
        self.calls.lock().push("restore".to_string());
        Ok(RtssRestoreResult { restored: 2 })
    }
}

struct World {
    snap: Option<RtssSnapshot>,
    install: Option<RtssInstall>,
    helper: Option<Arc<FakeHelper>>,
    osd: Osd,
    osd_calls: Vec<(String, Option<String>)>,
    reloads: u32,
    time: i64,
    /// A write of the text 'slow' waits for a permit here before it reaches RTSS.
    gate: Option<Arc<Semaphore>>,
}

type W = Arc<Mutex<World>>;

struct FakeNative(W);

#[async_trait]
impl NativeOps for FakeNative {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        unreachable!()
    }

    async fn focus(&self, _hwnd: &str) -> bool {
        unreachable!()
    }

    async fn restore(&self, _hwnd: &str) {
        unreachable!()
    }

    async fn display_modes(&self, _device: &str) -> anyhow::Result<DisplayModes> {
        unreachable!()
    }

    async fn set_display_mode(
        &self,
        _device: &str,
        _mode: &DisplayMode,
    ) -> anyhow::Result<SetDisplayModeResult> {
        unreachable!()
    }

    async fn media_session(&self) -> Option<MediaSession> {
        unreachable!()
    }

    async fn media_control(&self, _action: MediaAction) {
        unreachable!()
    }

    async fn pause_process(&self, _pid: i64, _pause: bool, _created: Option<i64>) -> PauseResult {
        unreachable!()
    }

    async fn rtss_snapshot(&self) -> Option<RtssSnapshot> {
        self.0.lock().snap.clone()
    }

    async fn rtss_osd(&self, owner: &str, text: Option<&str>) -> OsdResult {
        let gate = self.0.lock().gate.clone();
        if let (Some("slow"), Some(gate)) = (text, gate) {
            gate.acquire().await.expect("an open gate").forget();
        }
        let osd = {
            let mut w = self.0.lock();
            w.osd_calls
                .push((owner.to_string(), text.map(str::to_string)));
            w.osd.clone()
        };
        osd(owner, text)
    }

    async fn rtss_request_profile_update(&self) -> i64 {
        self.0.lock().reloads += 1;
        2
    }

    async fn hdr_state(&self, _device: &str) -> Option<HdrState> {
        unreachable!()
    }

    async fn trim_working_sets(
        &self,
        _pids: &[i64],
        _shell: bool,
        _created_before: i64,
    ) -> anyhow::Result<TrimCounts> {
        unreachable!()
    }

    fn dispose(&self) {}
}

fn setup_with(over: impl FnOnce(&mut World)) -> (W, RtssServiceDeps) {
    let mut world = World {
        snap: Some(snap()),
        install: Some(RtssInstall {
            install_dir: "C:\\RTSS".to_string(),
            version: Some("7.3.7".to_string()),
        }),
        helper: Some(Arc::new(FakeHelper::default())),
        osd: Arc::new(|_, _| osd_ok(Some(3))),
        osd_calls: Vec::new(),
        reloads: 0,
        time: 1_000_000,
        gate: None,
    };
    over(&mut world);
    let world: W = Arc::new(Mutex::new(world));
    let (for_helper, for_install, for_now) = (world.clone(), world.clone(), world.clone());
    let deps = RtssServiceDeps {
        native: Arc::new(FakeNative(world.clone())),
        helper: Arc::new(move || {
            let helper = for_helper
                .lock()
                .helper
                .clone()
                .map(|h| h as Arc<dyn RtssHelper>);
            async move { helper }.boxed()
        }),
        log: Logger::silent(),
        read_install: Some(Arc::new(move || {
            let install = for_install.lock().install.clone();
            async move { Ok(install) }.boxed()
        })),
        now: Some(Arc::new(move || for_now.lock().time)),
        sleep: Some(Arc::new(|_ms| async {}.boxed())),
    };
    (world, deps)
}

fn setup() -> (W, RtssServiceDeps) {
    setup_with(|_| {})
}

fn helper_of(world: &W) -> Arc<FakeHelper> {
    world.lock().helper.clone().expect("a helper")
}

fn status(state: RtssStatusState, version: Option<&str>) -> RtssStatus {
    RtssStatus {
        state,
        version: version.map(str::to_string),
    }
}

fn owner_call(text: Option<&str>) -> (String, Option<String>) {
    (RTSS_OSD_OWNER.to_string(), text.map(str::to_string))
}

fn message<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err.to_string(),
    }
}

// --- rtss service status ---

#[tokio::test]
async fn is_running_with_the_version_stopped_without_the_memory_missing_without_either() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    assert_eq!(
        s.status(false).await,
        status(RtssStatusState::Running, Some("7.3.7"))
    );
    world.lock().snap = None;
    // Cached for 10 s.
    assert_eq!(s.status(false).await.state, RtssStatusState::Running);
    world.lock().time += 10_001;
    assert_eq!(
        s.status(false).await,
        status(RtssStatusState::Stopped, Some("7.3.7"))
    );
    world.lock().install = None;
    assert_eq!(s.status(true).await, status(RtssStatusState::Missing, None));
    // A portable RTSS (no registry key) whose memory answers is running.
    world.lock().snap = Some(snap());
    world.lock().time += 1000;
    assert_eq!(s.status(true).await, status(RtssStatusState::Running, None));
}

// --- rtss service frame rate ---

#[tokio::test]
async fn reads_the_game_pid_entry_and_its_frame_time() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    assert_eq!(
        s.game_fps(&[100, 200]).await,
        Some(GameFps {
            fps: 59.0,
            frame_time_ms: Some(17.0),
            pid: 200,
            exe: "JWE3.exe".to_string(),
        })
    );
    assert_eq!(s.game_fps(&[100]).await, None);
    world.lock().snap = None;
    world.lock().time += 1000;
    assert_eq!(s.game_fps(&[200]).await, None);
}

#[tokio::test]
async fn names_the_exe_rtss_hooked_for_the_game_even_before_frames_arrive() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    assert_eq!(s.hooked_exe(&[100, 200]).await.as_deref(), Some("JWE3.exe"));
    assert_eq!(s.hooked_exe(&[100]).await.as_deref(), Some("Launcher.exe"));
    assert_eq!(s.hooked_exe(&[999]).await, None);
    assert_eq!(s.hooked_exe(&[]).await, None);
    world.lock().snap = Some(RtssSnapshot {
        foreground_pid: None,
        ..snap()
    });
    world.lock().time += 1000;
    assert_eq!(s.hooked_exe(&[100, 300]).await.as_deref(), Some("Tool.exe"));
}

#[tokio::test]
async fn prefers_the_entry_drawing_frames_over_a_hooked_launcher_in_the_foreground() {
    let (world, deps) = setup();
    world.lock().snap = Some(RtssSnapshot {
        foreground_pid: Some(100),
        ..snap()
    });
    assert_eq!(
        create_rtss_service(deps)
            .hooked_exe(&[100, 200])
            .await
            .as_deref(),
        Some("JWE3.exe")
    );
}

#[tokio::test]
async fn does_not_report_a_frame_rate_for_a_game_that_stopped_presenting() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    // The window ended 1 s before the snapshot: measured.
    world.lock().snap = Some(RtssSnapshot {
        tick: Some(7000),
        ..snap()
    });
    assert_eq!(s.game_fps(&[200]).await.map(|g| g.fps), Some(59.0));
    // 10 s later with no new frames: a hung or paused game, not 59 FPS.
    world.lock().snap = Some(RtssSnapshot {
        tick: Some(16_000),
        ..snap()
    });
    world.lock().time += 1000;
    assert_eq!(s.game_fps(&[200]).await, None);
}

// --- rtss service frame limit ---

#[tokio::test]
async fn writes_through_the_helper_then_asks_rtss_to_reload_profiles() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    s.set_frame_limit("JWE3.exe", 60).await.unwrap();
    s.set_frame_limit("JWE3.exe", 0).await.unwrap();
    assert_eq!(
        helper_of(&world).calls(),
        ["limit JWE3.exe 60", "limit JWE3.exe 0"]
    );
    assert_eq!(world.lock().reloads, 2);
}

#[tokio::test]
async fn writes_but_does_not_reload_while_rtss_is_stopped() {
    let (world, deps) = setup_with(|w| w.snap = None);
    create_rtss_service(deps)
        .set_frame_limit("JWE3.exe", 30)
        .await
        .unwrap();
    assert_eq!(helper_of(&world).calls(), ["limit JWE3.exe 30"]);
    assert_eq!(world.lock().reloads, 0);
}

#[tokio::test]
async fn refuses_bad_input_no_rtss_and_no_helper_with_a_readable_error() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    assert!(message(s.set_frame_limit("..\\Global", 60).await).contains("Not a program name"));
    // PORT-NOTE: TS also refused 60.5; a limit is a whole number by its type here, so a negative one stands in.
    assert!(message(s.set_frame_limit("Game.exe", -1).await).contains("Not a frame rate limit"));
    assert!(message(s.set_frame_limit("Game.exe", 1001).await).contains("Not a frame rate limit"));
    world.lock().helper = None;
    assert!(message(s.set_frame_limit("Game.exe", 60).await).contains(&no_helper_message()));
    world.lock().snap = None;
    world.lock().install = None;
    world.lock().time += 1000;
    assert!(message(s.set_frame_limit("Game.exe", 60).await).contains(&no_rtss_message()));
}

#[tokio::test]
async fn passes_the_helper_error_through() {
    let (world, deps) = setup();
    *helper_of(&world).limit_error.lock() =
        Some("RivaTuner Statistics Server is not installed".to_string());
    assert!(message(
        create_rtss_service(deps)
            .set_frame_limit("Game.exe", 60)
            .await
    )
    .contains("RivaTuner Statistics Server is not installed"));
    assert_eq!(world.lock().reloads, 0);
}

// --- rtss service restore ---

#[tokio::test]
async fn puts_every_profile_back_through_the_helper_reloads_and_excludes_playout_again_later() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    s.exclude_self("PlayOut.exe").await;
    assert_eq!(s.restore_all().await.unwrap(), 2);
    s.exclude_self("PlayOut.exe").await;
    assert_eq!(
        helper_of(&world).calls(),
        ["self PlayOut.exe", "restore", "self PlayOut.exe"]
    );
    assert_eq!(world.lock().reloads, 3);
    world.lock().helper = None;
    assert!(message(s.restore_all().await).contains(&no_helper_message()));
}

// --- rtss service self exclusion ---

#[tokio::test]
async fn runs_once_per_run_when_it_worked_and_again_after_a_failure() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    world.lock().helper = None;
    s.exclude_self("PlayOut.exe").await;
    let helper = Arc::new(FakeHelper::default());
    world.lock().helper = Some(helper.clone());
    tokio::join!(s.exclude_self("PlayOut.exe"), s.exclude_self("PlayOut.exe"));
    s.exclude_self("PlayOut.exe").await;
    assert_eq!(helper.calls(), ["self PlayOut.exe"]);
    assert_eq!(world.lock().reloads, 1);
}

#[tokio::test]
async fn does_nothing_without_rtss_or_for_a_bad_name() {
    let (world, deps) = setup_with(|w| {
        w.snap = None;
        w.install = None;
    });
    let s = create_rtss_service(deps);
    s.exclude_self("PlayOut.exe").await;
    s.exclude_self("electron").await;
    assert!(helper_of(&world).calls().is_empty());
}

// --- rtss service OSD ---

#[tokio::test]
async fn writes_into_playouts_slot_and_releases_it() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    assert!(s.osd_write("60 FPS").await);
    s.osd_release().await;
    s.osd_release().await;
    assert_eq!(
        world.lock().osd_calls,
        [owner_call(Some("60 FPS")), owner_call(None)]
    );
}

#[tokio::test]
async fn clears_a_slot_left_by_an_earlier_run_on_the_first_release() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    s.osd_release().await;
    s.osd_release().await;
    assert_eq!(world.lock().osd_calls, [owner_call(None)]);
}

#[tokio::test]
async fn tries_a_busy_release_again_and_says_whether_the_slot_is_still_held() {
    let (world, deps) = setup();
    let busy = AtomicI32::new(2);
    world.lock().osd = Arc::new(move |_o, text| {
        if text.is_none() && busy.fetch_sub(1, Ordering::SeqCst) > 0 {
            osd_error("busy")
        } else {
            osd_ok(None)
        }
    });
    let s = create_rtss_service(deps);
    assert!(s.osd_release().await);
    assert_eq!(world.lock().osd_calls.len(), 3);
    // Busy every time: still held after OSD_RELEASE_TRIES, so a later release asks again.
    world.lock().osd_calls.clear();
    world.lock().osd = Arc::new(|_o, text| {
        if text.is_none() {
            osd_error("busy")
        } else {
            osd_ok(None)
        }
    });
    s.osd_write("x").await;
    assert!(!s.osd_release().await);
    assert_eq!(world.lock().osd_calls.len(), 1 + OSD_RELEASE_TRIES as usize);
    world.lock().osd = Arc::new(|_, _| osd_ok(None));
    assert!(s.osd_release().await);
    assert!(s.osd_release().await);
    assert_eq!(world.lock().osd_calls.len(), 2 + OSD_RELEASE_TRIES as usize);
}

#[tokio::test]
async fn releases_a_slot_claimed_by_a_write_that_came_back_busy() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    assert!(s.osd_release().await);
    world.lock().osd = Arc::new(|_, _| osd_error("busy"));
    assert!(!s.osd_write("x").await);
    world.lock().osd = Arc::new(|_, _| osd_ok(None));
    world.lock().osd_calls.clear();
    s.osd_release().await;
    assert_eq!(world.lock().osd_calls, [owner_call(None)]);
}

#[tokio::test]
async fn reports_a_missing_rtss_a_busy_lock_or_no_free_slot_as_not_written() {
    let (world, deps) = setup();
    let s = create_rtss_service(deps);
    for error in ["missing", "busy", "full"] {
        world.lock().osd = Arc::new(move |_, _| osd_error(error));
        assert!(!s.osd_write("x").await);
    }
}

#[tokio::test]
async fn keeps_writes_and_the_release_in_order_and_writes_nothing_after_dispose() {
    let gate = Arc::new(Semaphore::new(0));
    let (world, deps) = setup_with(|w| w.gate = Some(gate.clone()));
    let s = create_rtss_service(deps);
    let w = s.osd_write("slow");
    let d = s.dispose();
    gate.add_permits(1);
    assert!(w.await);
    d.await;
    assert!(!s.osd_write("late").await);
    assert_eq!(
        world.lock().osd_calls,
        [owner_call(Some("slow")), owner_call(None)]
    );
}

/// Not in the TS tests: see the PORT-NOTE on RtssService::dispose.
#[tokio::test]
async fn a_write_asked_for_while_dispose_is_under_way_does_not_claim_the_slot_again() {
    let gate = Arc::new(Semaphore::new(0));
    let (world, deps) = setup_with(|w| w.gate = Some(gate.clone()));
    let s = create_rtss_service(deps);
    let first = s.osd_write("slow");
    // Not waited for: the release and the end of writing are queued by the call itself.
    drop(s.dispose());
    let late = s.osd_write("late");
    gate.add_permits(1);
    assert!(first.await);
    assert!(!late.await);
    assert_eq!(
        world.lock().osd_calls,
        [owner_call(Some("slow")), owner_call(None)]
    );
}
