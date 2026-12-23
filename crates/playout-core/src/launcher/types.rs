// The launcher's contract: what it needs (LauncherDeps), what it offers (LauncherService) and the handle of a
// process it tracks (ChildProcess).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use playout_shared::types::{Game, LaunchError, LaunchResult};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};

use super::launcher::BeforeLaunchContext;
use super::process_monitor::ProcessInfo;
use crate::emulation::types::EmulationService;
use crate::events::EventBus;
use crate::logger::Logger;
use crate::services::library_service::LibraryService;
use crate::store::settings_store::SettingsStore;

// ---------------------------------------------------------------------------
// ChildProcess
// ---------------------------------------------------------------------------

/// How a process ended (the arguments of Node's `'exit'` event).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildExit {
    /// The exit code; `None` when a signal ended the process.
    pub code: Option<i32>,
    /// The signal that ended the process (`"SIGTERM"`), else `None`.
    pub signal: Option<String>,
}

/// An exit code as Node reports it: Windows codes are unsigned (3221225477 for 0xC0000005, not -1073741819).
pub fn node_exit_code(code: i32) -> i64 {
    if cfg!(windows) {
        i64::from(code as u32)
    } else {
        i64::from(code)
    }
}

struct ChildInner {
    pid: Option<u32>,
    exit: watch::Sender<Option<ChildExit>>,
    kill: Notify,
    kill_requested: AtomicBool,
}

/// A started process the launcher follows: its pid and its exit.
///
/// PORT-NOTE: the TS code passed Node's `ChildProcess` (an event emitter with `pid`, `exitCode`, `signalCode` and an
/// `'exit'` event) between modules. A `tokio::process::Child` cannot be shared like that (waiting for it needs
/// `&mut`), so this is a cloneable handle on the same facts: build it with [`ChildProcess::from_tokio`] (or `.into()`)
/// from a spawned child, or with [`ChildProcess::new`] + [`ChildProcess::emit_exit`] where the process is followed
/// some other way (tests, a process started without a handle).
#[derive(Clone)]
pub struct ChildProcess {
    inner: Arc<ChildInner>,
}

impl std::fmt::Debug for ChildProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildProcess")
            .field("pid", &self.inner.pid)
            .field("exit", &*self.inner.exit.borrow())
            .finish()
    }
}

impl ChildProcess {
    /// A handle whose exit is reported with [`ChildProcess::emit_exit`]. `pid` is `None` when the spawn failed.
    pub fn new(pid: Option<u32>) -> Self {
        let (exit, _) = watch::channel(None);
        ChildProcess {
            inner: Arc::new(ChildInner {
                pid,
                exit,
                kill: Notify::new(),
                kill_requested: AtomicBool::new(false),
            }),
        }
    }

    /// Follow a spawned process: a task waits for its exit and reports it. Must be called inside a tokio runtime.
    pub fn from_tokio(mut child: tokio::process::Child) -> Self {
        let handle = ChildProcess::new(child.id());
        let task = handle.clone();
        tokio::spawn(async move {
            let status = loop {
                tokio::select! {
                    status = child.wait() => break status,
                    _ = task.inner.kill.notified() => {
                        let _ = child.start_kill();
                    }
                }
            };
            match status {
                Ok(status) => {
                    let signal = exit_signal(&status);
                    task.emit_exit(status.code(), signal.as_deref());
                }
                // The process can no longer be waited for: as far as anyone can tell it is gone.
                Err(_) => task.emit_exit(None, None),
            }
        });
        handle
    }

    /// The process id; `None` when the process could not be started.
    pub fn pid(&self) -> Option<u32> {
        self.inner.pid
    }

    /// How the process ended, once it has.
    pub fn exit(&self) -> Option<ChildExit> {
        self.inner.exit.borrow().clone()
    }

    /// True once the process ended (TS: `exitCode !== null || signalCode !== null`).
    pub fn has_exited(&self) -> bool {
        self.inner.exit.borrow().is_some()
    }

    /// Node's `child.exitCode`: `None` while the process runs, and when a signal ended it.
    pub fn exit_code(&self) -> Option<i32> {
        self.inner.exit.borrow().as_ref().and_then(|e| e.code)
    }

    /// Node's `child.signalCode`.
    pub fn signal_code(&self) -> Option<String> {
        self.inner
            .exit
            .borrow()
            .as_ref()
            .and_then(|e| e.signal.clone())
    }

    /// Report the exit (Node's `child.emit('exit', code, signal)`). Only the first report counts.
    pub fn emit_exit(&self, code: Option<i32>, signal: Option<&str>) {
        self.inner.exit.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(ChildExit {
                code,
                signal: signal.map(str::to_string),
            });
            true
        });
    }

    /// Resolves once the process ended (Node's `child.once('exit', ..)`); at once when it already has.
    pub async fn exited(&self) -> ChildExit {
        let mut rx = self.inner.exit.subscribe();
        let found = match rx.wait_for(Option::is_some).await {
            Ok(value) => value.clone(),
            Err(_) => None,
        };
        match found {
            Some(exit) => exit,
            // Unreachable while a handle exists (it holds the sender); never report an exit that did not happen.
            None => std::future::pending().await,
        }
    }

    /// Ask the process to end (Node's `child.kill()`); only a handle made by [`ChildProcess::from_tokio`] can.
    /// False when it already ended.
    pub fn kill(&self) -> bool {
        if self.has_exited() {
            return false;
        }
        self.inner.kill_requested.store(true, Ordering::SeqCst);
        self.inner.kill.notify_one();
        true
    }

    /// True once [`ChildProcess::kill`] was called (Node's `child.killed`).
    pub fn killed(&self) -> bool {
        self.inner.kill_requested.load(Ordering::SeqCst)
    }

    /// True when both handles follow the same process object.
    pub fn same(&self, other: &ChildProcess) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl From<tokio::process::Child> for ChildProcess {
    fn from(child: tokio::process::Child) -> Self {
        ChildProcess::from_tokio(child)
    }
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|n| {
        let name = match n {
            1 => "SIGHUP",
            2 => "SIGINT",
            3 => "SIGQUIT",
            4 => "SIGILL",
            6 => "SIGABRT",
            8 => "SIGFPE",
            9 => "SIGKILL",
            11 => "SIGSEGV",
            13 => "SIGPIPE",
            14 => "SIGALRM",
            15 => "SIGTERM",
            _ => return format!("SIG{n}"),
        };
        name.to_string()
    })
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<String> {
    None
}

// ---------------------------------------------------------------------------
// The launcher's contract
// ---------------------------------------------------------------------------

/// The subset of the main window the launcher needs.
pub trait WindowController: Send + Sync {
    fn minimize(&self);
    fn restore(&self);
    fn is_minimized(&self) -> bool;
    /// PlayOut is the foreground window (`None`: unknown; an emulator launch then minimizes at once).
    fn is_focused(&self) -> Option<bool> {
        None
    }
    fn focus(&self);
    /// Shown (also when minimized); false when closed to the tray.
    fn is_visible(&self) -> bool;
}

/// The context of `LauncherDeps::before_game_launch` (TS: the inline `{ streamed: boolean }`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BeforeGameLaunchOptions {
    /// The start is for a paired PC's stream.
    pub streamed: bool,
}

/// `beforeLaunch(emulatorId, exe, rom?, context?)`.
pub type BeforeLaunchFn = Arc<
    dyn for<'a> Fn(
            &'a str,
            &'a Path,
            Option<&'a str>,
            Option<BeforeLaunchContext>,
        ) -> BoxFuture<'static, ()>
        + Send
        + Sync,
>;

/// `launchBlocked(game)`: why the game must not start now, else `None`.
pub type LaunchBlockedFn = Arc<dyn Fn(&Game) -> Option<String> + Send + Sync>;

/// `beforeGameLaunch(game, context)`: an error refuses the start with it.
pub type BeforeGameLaunchFn = Arc<
    dyn for<'a> Fn(&'a Game, BeforeGameLaunchOptions) -> BoxFuture<'static, Option<LaunchError>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct LauncherDeps {
    pub settings: Arc<SettingsStore>,
    pub emulation: Arc<dyn EmulationService>,
    pub library: Arc<LibraryService>,
    pub events: EventBus,
    pub window: Arc<dyn WindowController>,
    pub log: Logger,
    /// Before an emulator game is spawned (see GameLauncherDeps.before_launch).
    pub before_launch: Option<BeforeLaunchFn>,
    /// Why the game must not start now, else `None` (see GameLauncherDeps.launch_blocked).
    pub launch_blocked: Option<LaunchBlockedFn>,
    /// Before a planned launch starts anything (see GameLauncherDeps.before_game_launch).
    pub before_game_launch: Option<BeforeGameLaunchFn>,
}

/// How a game is started: the emulator picked in the Play menu, the launch option picked at Play or in the Play menu
/// (shared launch_options; absent = the remembered choice, else the default); `streamed` = for a paired PC's stream.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_option_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streamed: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunningGame {
    pub game_id: String,
    pub started_at: String,
    /// The spawned process, for games PlayOut started itself ('spawned' tracking).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The launch option the session was started with ('default' = the game's own launch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_option_id: Option<String>,
    /// The program that launch started, when known (exec: the spawned file; uwp: the option's exe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_exe: Option<String>,
}

/// The launch option a session was started with and the program it ran (TS: the inline `{ optionId, exe? }`;
/// RunningGame.launch_option_id / launched_exe).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchedOption {
    pub option_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
}

/// The options of [`LauncherService::track`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackOptions {
    /// Also counts the processes under that folder as the game.
    pub handoff_dir: Option<PathBuf>,
    pub reason: Option<String>,
    /// The launch option started (the remembered choice) and its program.
    pub launched: Option<LaunchedOption>,
}

/// One process of the running game (TS: the inline `{ pid, name }`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameProcess {
    pub pid: u32,
    pub name: String,
}

#[async_trait]
pub trait LauncherService: Send + Sync {
    /// Start the game, begin a session, and track it according to game.tracking.
    async fn launch(&self, game: &Game, options: Option<LaunchOptions>) -> LaunchResult;
    fn running(&self) -> Option<RunningGame>;
    /// Track a game started some other way (PeerParty: its process runs the game's copies and lives as long as the
    /// session): the running session ends first, the new one ends when `child` exits. `handoff_dir` also counts the
    /// processes under that folder as the game (PeerParty: an Xbox app game is started by Windows, not by `child`).
    fn track(&self, game: &Game, child: ChildProcess, options: Option<TrackOptions>);
    /// Close the game of the running session (a streamed game whose viewer left): `taskkill /T /F` on every process
    /// the session counts as the game, then end the session once none is left. Resolves true when no session of
    /// `game_id` remains (also when none was running), false when processes survived (an elevated game a standard
    /// user cannot close): that session keeps being tracked and ends when the game exits.
    async fn stop(&self, game_id: &str) -> bool;
    /// The live processes the running session counts as the game (the spawned tree, or the processes matched by
    /// image name or install folder); empty without a session. Dynamic TDP measures their frame rate.
    ///
    /// PORT-NOTE: optional in TS (`gameProcesses?()`); an implementation without it answers with the empty list,
    /// which is what every caller made of its absence.
    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        Ok(Vec::new())
    }
    /// Every running process, from the process monitor's warm worker (a list younger than 2 s is reused). The
    /// memory cleanup decides from it what it may trim.
    ///
    /// PORT-NOTE: optional in TS (`processes?()`); an implementation without it fails with the line the callers
    /// that needed the list threw themselves.
    async fn processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        Err(anyhow::anyhow!("the process list is not available"))
    }
    /// Stop polling and close any open session (used on app quit).
    fn dispose(&self);
}
