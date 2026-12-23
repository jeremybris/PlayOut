// Starting games on Android, and timing them. A game is another app: PlayOut hands over with an intent and goes to
// the background. Android gives an app no view of other apps' processes, so a session is what happens between
// PlayOut going to the background after a launch and PlayOut coming back to the front.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use playout_shared::api::{LaunchGameOptions, RunningGame};
use playout_shared::types::{
    Game, LaunchError, LaunchErrorKind, LaunchErrorPayload, LaunchResult, LaunchSpec, PlayOutEvent,
};
use regex::Regex;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::apps::package_of;
use super::emulation::AndroidEmulationService;
use super::native::{NativeBridge, Unsubscribe};
use super::shared::{ActiveSession, Events, LibraryAccess};
use crate::js::{date_parse_ms, now_ms};

/// A launch that did not take PlayOut to the background within this time did not start anything.
const LEAVE_TIMEOUT_MS: u64 = 8_000;
/// Sessions shorter than this are a launch that bounced straight back (a crash, a missing core).
const MIN_SESSION_MS: i64 = 4_000;

static WEB_ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?:").expect("a valid pattern"));
static NOT_THERE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)not installed|no activity|ActivityNotFound").expect("a valid pattern")
});

/// How a game is started (`launcher/types.ts` LaunchOptions): the emulator picked in the Play menu.
pub type LaunchOptions = LaunchGameOptions;

struct Active {
    session: ActiveSession,
    /// PlayOut went to the background since the launch.
    left: bool,
    timer: Option<JoinHandle<()>>,
}

pub struct CreateAndroidLauncherOptions {
    pub native: Arc<dyn NativeBridge>,
    pub library: Arc<dyn LibraryAccess>,
    pub emulation: Arc<AndroidEmulationService>,
    pub events: Arc<dyn Events>,
}

/// `LauncherService` of main/launcher/types.ts for Android.
pub struct AndroidLauncher {
    native: Arc<dyn NativeBridge>,
    library: Arc<dyn LibraryAccess>,
    emulation: Arc<AndroidEmulationService>,
    events: Arc<dyn Events>,
    active: Mutex<Option<Active>>,
    /// PlayOut is in the background. Written only while `active` is locked.
    away: AtomicBool,
    /// The runtime the launcher was made on: the shell reports its events from its own thread, and the stores can
    /// only plan a write on a runtime.
    runtime: Handle,
    this: Weak<AndroidLauncher>,
    subscriptions: Mutex<Vec<Unsubscribe>>,
}

enum Start {
    App(String),
    Intent(Value),
    Url(String),
}

/// Must be called on a Tokio runtime.
pub fn create_android_launcher(deps: CreateAndroidLauncherOptions) -> Arc<AndroidLauncher> {
    let launcher = Arc::new_cyclic(|this: &Weak<AndroidLauncher>| AndroidLauncher {
        native: deps.native,
        library: deps.library,
        emulation: deps.emulation,
        events: deps.events,
        active: Mutex::new(None),
        away: AtomicBool::new(false),
        runtime: Handle::current(),
        this: this.clone(),
        subscriptions: Mutex::new(Vec::new()),
    });
    let paused = launcher.native.on("pause", {
        let this = Arc::downgrade(&launcher);
        Arc::new(move |_: &Value| {
            if let Some(this) = this.upgrade() {
                let mut active = this.active.lock();
                this.away.store(true, Ordering::SeqCst);
                if let Some(active) = active.as_mut() {
                    active.left = true;
                }
            }
        })
    });
    let resumed = launcher.native.on("resume", {
        let this = Arc::downgrade(&launcher);
        Arc::new(move |_: &Value| {
            if let Some(this) = this.upgrade() {
                let left = {
                    let active = this.active.lock();
                    this.away.store(false, Ordering::SeqCst);
                    active.as_ref().is_some_and(|a| a.left)
                };
                if left {
                    this.end("PlayOut is in front again");
                }
            }
        })
    });
    launcher.subscriptions.lock().extend([paused, resumed]);
    launcher
}

impl AndroidLauncher {
    fn fail(&self, game: &Game, error: LaunchError) -> LaunchResult {
        self.events
            .emit(PlayOutEvent::LaunchError(LaunchErrorPayload {
                game_id: game.id.clone(),
                error: error.clone(),
                launch_option_id: None,
            }));
        LaunchResult {
            ok: false,
            error: Some(error),
            started_at: None,
        }
    }

    fn end(&self, reason: &str) {
        let Some(active) = self.active.lock().take() else {
            return;
        };
        if let Some(timer) = active.timer {
            timer.abort();
        }
        // Without it, a session that ends on the shell's thread ("resume") would not be written to disk.
        let _on_runtime = self.runtime.enter();
        let session = active.session;
        // A start time that cannot be read (NaN in JavaScript) fails the "too short" test, as it did there.
        let ms = date_parse_ms(&session.started_at).map(|started| now_ms() - started);
        info!(
            "launcher: session of {} ended ({reason}) after {} s",
            session.game_id,
            ms.map(|ms| ((ms as f64) / 1000.0).round().to_string())
                .unwrap_or_else(|| "NaN".to_string())
        );
        let too_short = ms.is_some_and(|ms| ms < MIN_SESSION_MS);
        self.library
            .end_session(&session, if too_short { Some(0) } else { None });
    }

    /// Start the game, begin a session, and time it until PlayOut is in front again.
    pub async fn launch(&self, game: &Game, options: Option<LaunchOptions>) -> LaunchResult {
        let running = self.active.lock().is_some();
        if running {
            self.end("another game was started");
        }
        let pkg = package_of(game);
        let start = if let Some(pkg) = &pkg {
            Start::App(pkg.clone())
        } else if matches!(game.launch, LaunchSpec::Emulator { .. }) {
            let emulator_id = options.as_ref().and_then(|o| o.emulator_id.as_deref());
            match self.emulation.intent_for(game, emulator_id).await {
                Err(error) => return self.fail(game, error),
                Ok(resolved) => {
                    let intent = serde_json::to_value(&resolved.intent).unwrap_or(Value::Null);
                    info!("launcher: launch {}: {intent}", game.title);
                    Start::Intent(intent)
                }
            }
        } else {
            match &game.launch {
                LaunchSpec::Uri { uri } if WEB_ADDRESS.is_match(uri) => Start::Url(uri.clone()),
                _ => {
                    return self.fail(
                        game,
                        LaunchError {
                            kind: LaunchErrorKind::Failed,
                            message: format!(
                                "{} is a Windows game: it cannot be started on Android.",
                                game.title
                            ),
                            emulator_id: None,
                            core_file: None,
                        },
                    )
                }
            }
        };

        let was_away = self.away.load(Ordering::SeqCst);
        let started = match start {
            Start::App(pkg) => self.native.call("apps.launch", vec![json!(pkg)]).await,
            Start::Intent(intent) => self.native.call("intent.start", vec![intent]).await,
            Start::Url(uri) => self.native.call("sys.openUrl", vec![json!(uri)]).await,
        };
        if let Err(err) = started {
            let message = err.message;
            warn!("launcher: launch of {} failed: {message}", game.title);
            return self.fail(
                game,
                LaunchError {
                    kind: if NOT_THERE.is_match(&message) {
                        if pkg.is_some() {
                            LaunchErrorKind::FileMissing
                        } else {
                            LaunchErrorKind::EmulatorMissing
                        }
                    } else {
                        LaunchErrorKind::Failed
                    },
                    message: if pkg.is_some() {
                        format!("{} could not be started: {message}", game.title)
                    } else {
                        format!("The emulator could not be started: {message}")
                    },
                    emulator_id: None,
                    core_file: None,
                },
            );
        }
        let session = self.library.begin_session(&game.id);
        let timer = tokio::spawn({
            let this = self.this.clone();
            let session_id = session.session_id.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(LEAVE_TIMEOUT_MS)).await;
                let Some(this) = this.upgrade() else { return };
                let nothing_came = this.active.lock().as_mut().is_some_and(|active| {
                    let stale = active.session.session_id == session_id && !active.left;
                    if stale {
                        // This task is the timer: end() must not abort it half way through.
                        active.timer = None;
                    }
                    stale
                });
                if nothing_came {
                    this.end("nothing came to the front");
                }
            }
        });
        {
            let mut active = self.active.lock();
            // PORT-NOTE: in TypeScript nothing could come between the shell's answer and this line. Here "pause"
            // arrives on the shell's thread and may already be past: PlayOut left if it is away since the launch.
            let left = !was_away && self.away.load(Ordering::SeqCst);
            *active = Some(Active {
                session: session.clone(),
                left,
                timer: Some(timer),
            });
        }
        LaunchResult {
            ok: true,
            error: None,
            started_at: Some(session.started_at),
        }
    }

    pub fn running(&self) -> Option<RunningGame> {
        self.active.lock().as_ref().map(|active| RunningGame {
            game_id: active.session.game_id.clone(),
            started_at: active.session.started_at.clone(),
        })
    }

    /// Track a game started some other way (PeerParty on Windows): nothing starts games that way on Android.
    pub fn track(&self) {}

    /// End the session of `game_id`; false when it is not the running one.
    pub async fn stop(&self, game_id: &str) -> bool {
        let is_running = self
            .active
            .lock()
            .as_ref()
            .is_some_and(|active| active.session.game_id == game_id);
        if !is_running {
            return false;
        }
        self.end("stopped");
        true
    }

    /// Close any open session (used when PlayOut closes).
    pub fn dispose(&self) {
        self.end("PlayOut is closing");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::emulation::{create_android_emulation, CreateAndroidEmulationOptions};
    use crate::backend::native::{call_sync_as, NativeError, NativeInfo};
    use crate::backend::native_fake::{create_fake_native, FakeNative, EXTERNAL};
    use crate::backend::shared::SettingsAccess;
    use crate::backend::test_support::{
        game, rom_game, system, TestCatalog, TestEvents, TestLibrary, TestSettings,
    };
    use playout_shared::types::SourceId;

    struct World {
        launcher: Arc<AndroidLauncher>,
        native: Arc<FakeNative>,
        library: Arc<TestLibrary>,
        events: Arc<TestEvents>,
    }

    fn app(package: &str, title: &str) -> Game {
        let mut g = game(&format!("manual:{package}"), SourceId::Manual, "android");
        g.title = title.to_string();
        g.launch = LaunchSpec::Uri {
            uri: format!("android-app://{package}"),
        };
        g
    }

    fn world(games: Vec<Game>) -> World {
        let native = create_fake_native();
        let settings = TestSettings::new();
        settings.mutate(&mut |d| d.library.roms_root = Some(format!("{EXTERNAL}/ROMs")));
        let info: NativeInfo = call_sync_as(&*native, "sys.info", vec![]).unwrap();
        let emulation = create_android_emulation(CreateAndroidEmulationOptions {
            native: native.clone(),
            settings,
            catalog: TestCatalog::new(vec![system(
                "psp",
                "PSP",
                &[(
                    "ppsspp",
                    "PPSSPP",
                    "%EMULATOR_PPSSPP% %ACTION%=android.intent.action.VIEW %DATA%=%ROM%",
                )],
            )]),
            info,
        });
        let library = TestLibrary::new(games);
        let events = TestEvents::new();
        let launcher = create_android_launcher(CreateAndroidLauncherOptions {
            native: native.clone(),
            library: library.clone(),
            emulation,
            events: events.clone(),
        });
        World {
            launcher,
            native,
            library,
            events,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_app_is_started_and_timed_until_playout_is_in_front_again() {
        let minecraft = app("com.mojang.minecraftpe", "Minecraft");
        let w = world(vec![minecraft.clone()]);
        let result = w.launcher.launch(&minecraft, None).await;
        assert!(result.ok);
        assert_eq!(
            w.native.calls_of("apps.launch"),
            vec![vec![json!("com.mojang.minecraftpe")]]
        );
        let running = w.launcher.running().unwrap();
        assert_eq!(running.game_id, minecraft.id);
        assert_eq!(Some(running.started_at), result.started_at);
        // A resume before PlayOut ever left ends nothing.
        w.native.emit("resume", json!({}));
        assert!(w.launcher.running().is_some());
        w.native.emit("pause", json!({}));
        // Long after the "nothing came to the front" time: PlayOut left, so the session stays open.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(w.launcher.running().is_some());
        w.native.emit("resume", json!({}));
        assert!(w.launcher.running().is_none());
        assert_eq!(w.library.ended().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn playout_leaving_before_the_launch_call_has_answered_counts_as_leaving() {
        let minecraft = app("com.mojang.minecraftpe", "Minecraft");
        let w = world(vec![minecraft.clone()]);
        let shell = Arc::downgrade(&w.native);
        w.native.answer_with("apps.launch", move |_| {
            if let Some(shell) = shell.upgrade() {
                shell.emit("pause", json!({}));
            }
            Ok(Value::Null)
        });
        assert!(w.launcher.launch(&minecraft, None).await.ok);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(w.launcher.running().is_some());
        w.native.emit("resume", json!({}));
        assert!(w.launcher.running().is_none());
        assert_eq!(w.library.ended().len(), 1);

        // Gone and back again before the answer: nothing is in front of PlayOut, so the session does not stay open.
        let shell = Arc::downgrade(&w.native);
        w.native.answer_with("apps.launch", move |_| {
            if let Some(shell) = shell.upgrade() {
                shell.emit("pause", json!({}));
                shell.emit("resume", json!({}));
            }
            Ok(Value::Null)
        });
        assert!(w.launcher.launch(&minecraft, None).await.ok);
        tokio::time::sleep(Duration::from_millis(LEAVE_TIMEOUT_MS + 50)).await;
        assert!(w.launcher.running().is_none());
        assert_eq!(w.library.ended().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_launch_that_leaves_playout_in_front_ends_as_no_session() {
        let minecraft = app("com.mojang.minecraftpe", "Minecraft");
        let w = world(vec![minecraft.clone()]);
        assert!(w.launcher.launch(&minecraft, None).await.ok);
        tokio::time::sleep(Duration::from_millis(LEAVE_TIMEOUT_MS + 50)).await;
        assert!(w.launcher.running().is_none());
        let ended = w.library.ended();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].0.game_id, minecraft.id);
        // The mocked clock did not move the wall clock: under MIN_SESSION_MS, so zero minutes.
        assert_eq!(ended[0].1, Some(0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_rom_starts_through_its_emulator_s_intent_and_a_web_address_in_the_browser() {
        let rom = rom_game(
            "rom:psp:1",
            "psp",
            "/storage/emulated/0/ROMs/psp/Lumines (USA).iso",
        );
        let mut web = game("manual:web", SourceId::Manual, "android");
        web.launch = LaunchSpec::Uri {
            uri: "HTTPS://example.com/play".into(),
        };
        let w = world(vec![rom.clone(), web.clone()]);
        assert!(w.launcher.launch(&rom, None).await.ok);
        let intent = &w.native.calls_of("intent.start")[0][0];
        assert_eq!(intent["action"], json!("android.intent.action.VIEW"));
        assert_eq!(
            intent["data"],
            json!("/storage/emulated/0/ROMs/psp/Lumines (USA).iso")
        );
        assert!(intent["component"]
            .as_str()
            .unwrap()
            .starts_with("org.ppsspp.ppsspp/"));
        // Starting another game ends the first one's session.
        assert!(w.launcher.launch(&web, None).await.ok);
        assert_eq!(
            w.native.calls_of("sys.openUrl"),
            vec![vec![json!("HTTPS://example.com/play")]]
        );
        assert_eq!(w.library.ended().len(), 1);
        assert_eq!(w.launcher.running().unwrap().game_id, "manual:web");
        assert!(!w.launcher.stop("rom:psp:1").await);
        assert!(w.launcher.stop("manual:web").await);
        assert!(w.launcher.running().is_none());
        w.launcher.dispose();
        assert_eq!(w.library.ended().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_are_reported_as_launch_errors() {
        let minecraft = app("com.mojang.minecraftpe", "Minecraft");
        let mut windows = game("steam:10", SourceId::Steam, "steam");
        windows.title = "Half-Life".into();
        windows.launch = LaunchSpec::Uri {
            uri: "steam://rungameid/10".into(),
        };
        let gone = rom_game("rom:psp:9", "psp", "/storage/emulated/0/ROMs/psp/Gone.iso");
        let rom = rom_game(
            "rom:psp:1",
            "psp",
            "/storage/emulated/0/ROMs/psp/Lumines (USA).iso",
        );
        let w = world(vec![]);

        let result = w.launcher.launch(&windows, None).await;
        assert!(!result.ok);
        let error = result.error.unwrap();
        assert_eq!(error.kind, LaunchErrorKind::Failed);
        assert_eq!(
            error.message,
            "Half-Life is a Windows game: it cannot be started on Android."
        );

        let error = w.launcher.launch(&gone, None).await.error.unwrap();
        assert_eq!(error.kind, LaunchErrorKind::FileMissing);

        w.native.answer_with("apps.launch", |_| {
            Err(NativeError::new(
                "EFAIL",
                "com.mojang.minecraftpe is not installed",
            ))
        });
        let error = w.launcher.launch(&minecraft, None).await.error.unwrap();
        assert_eq!(error.kind, LaunchErrorKind::FileMissing);
        assert_eq!(
            error.message,
            "Minecraft could not be started: com.mojang.minecraftpe is not installed"
        );

        w.native.answer_with("intent.start", |_| {
            Err(NativeError::new(
                "EFAIL",
                "android.content.ActivityNotFoundException: no activity",
            ))
        });
        let error = w.launcher.launch(&rom, None).await.error.unwrap();
        assert_eq!(error.kind, LaunchErrorKind::EmulatorMissing);
        assert!(error
            .message
            .starts_with("The emulator could not be started: "));

        w.native
            .answer_with("intent.start", |_| Err(NativeError::new("EFAIL", "boom")));
        assert_eq!(
            w.launcher.launch(&rom, None).await.error.unwrap().kind,
            LaunchErrorKind::Failed
        );

        // Every failure was also sent as 'launch:error', and none began a session.
        let sent = w.events.emitted();
        assert_eq!(sent.len(), 5);
        assert!(sent
            .iter()
            .all(|e| matches!(e, PlayOutEvent::LaunchError(_))));
        assert!(w.launcher.running().is_none());
        assert!(w.library.begun().is_empty());
    }
}
