// <generated-mods> (keep this block; module list is generated)
pub mod launcher;
#[cfg(test)]
mod launcher_tests;
pub mod linux_processes;
#[cfg(test)]
mod linux_processes_tests;
pub mod process_monitor;
#[cfg(test)]
mod process_monitor_tests;
pub mod session_tracker;
#[cfg(test)]
mod session_tracker_tests;
pub mod types;
// </generated-mods>

// Launcher wiring: process monitor -> session tracker -> launcher (see docs/ARCHITECTURE.md section 4.5).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::FutureExt;
use playout_shared::types::{Game, LaunchResult};

use self::launcher::{
    create_game_launcher, BeforeLaunchContext, GameBeforeGameLaunchFn, GameBeforeLaunchFn,
    GameLauncher, GameLauncherDeps, ListNamesFn,
};
use self::process_monitor::{create_process_monitor, ProcessListOptions, PROCESS_LIST_REUSE_MS};
use self::session_tracker::{create_session_tracker, SessionTrackerDeps};
use self::types::{BeforeGameLaunchOptions, ChildProcess, GameProcess, TrackOptions};

pub use self::process_monitor::{ProcessInfo, ProcessMonitor};
pub use self::session_tracker::{SessionTiming, SessionTracker, TrackedLaunch, TrackedSession};
pub use self::types::{
    LaunchOptions, LauncherDeps, LauncherService, RunningGame, WindowController,
};

/// What [`create_launcher`] returns: the game launcher, and the process monitor it and its tracker share.
pub struct Launcher {
    launcher: GameLauncher,
    monitor: Arc<dyn ProcessMonitor>,
}

pub fn create_launcher(deps: LauncherDeps) -> Launcher {
    let monitor = create_process_monitor(&deps.log, None);
    let tracker = create_session_tracker(SessionTrackerDeps {
        library: deps.library,
        settings: deps.settings,
        window: deps.window,
        monitor: monitor.clone(),
        log: deps.log.clone(),
        timing: None,
        clock: None,
    });
    let list_names: ListNamesFn = {
        let monitor = monitor.clone();
        Arc::new(move || {
            let monitor = monitor.clone();
            async move { monitor.list_names(None).await }.boxed()
        })
    };
    // The hooks of LauncherDeps cannot fail; the game launcher's can (their TS originals could throw).
    let before_launch = deps
        .before_launch
        .map(|before_launch| -> GameBeforeLaunchFn {
            Arc::new(
                move |emulator_id: &str,
                      exe: &Path,
                      rom: Option<&str>,
                      context: Option<BeforeLaunchContext>| {
                    let step = before_launch(emulator_id, exe, rom, context);
                    async move {
                        step.await;
                        Ok(())
                    }
                    .boxed()
                },
            )
        });
    let before_game_launch =
        deps.before_game_launch
            .map(|before_game_launch| -> GameBeforeGameLaunchFn {
                Arc::new(move |game: &Game, context: BeforeGameLaunchOptions| {
                    let step = before_game_launch(game, context);
                    async move { Ok(step.await) }.boxed()
                })
            });
    let launcher = create_game_launcher(GameLauncherDeps {
        emulation: deps.emulation,
        tracker: Arc::new(tracker),
        monitor: Some(list_names),
        log: deps.log,
        before_launch,
        launch_blocked: deps.launch_blocked,
        before_game_launch,
        events: Some(deps.events),
        io: None,
    });
    Launcher { launcher, monitor }
}

#[async_trait]
impl LauncherService for Launcher {
    async fn launch(&self, game: &Game, options: Option<LaunchOptions>) -> LaunchResult {
        self.launcher.launch(game, options).await
    }

    fn running(&self) -> Option<RunningGame> {
        self.launcher.running()
    }

    fn track(&self, game: &Game, child: ChildProcess, options: Option<TrackOptions>) {
        self.launcher.track(game, child, options)
    }

    async fn stop(&self, game_id: &str) -> bool {
        self.launcher.stop(game_id).await
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        self.launcher.game_processes().await
    }

    async fn processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        self.monitor
            .list(Some(ProcessListOptions {
                max_age_ms: Some(PROCESS_LIST_REUSE_MS),
            }))
            .await
    }

    fn dispose(&self) {
        self.launcher.dispose();
        self.monitor.dispose();
    }
}
