//! The in-game overlay put together (docs/home-overlay.md, "In-game overlay"): the helper, the gate, the frame pump
//! and the session. The overlay suite creates it and hands it to the overlay window, which tries it first over a
//! game in true exclusive full screen.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use playout_shared::overlay::PadInfo;
use playout_shared::types::{Game, Settings};

use super::frame_pump::{create_frame_pump, FramePump, FramePumpDeps};
use super::gate::{create_ingame_gate, IngameGate, IngameGateDeps, IngameRunning};
use super::helper::{create_ingame_helper, IngameHelper, IngameHelperDeps};
use super::pipe_server::{create_pipe_server, PipeServerDeps};
use super::session::{
    create_ingame_session, IngameGame, IngameSession, IngameSessionDeps, IngameSessionSettings,
    TryOpenOptions,
};
use crate::host::{BrowserWindow, Unsubscribe};
use crate::logger::Logger;
use crate::overlay::overlay_logic::{ForegroundWindow, OverlayTarget};
use crate::overlay::suite::SuiteIngame;

pub struct IngameOverlayDeps {
    pub log: Arc<dyn Fn(&str) -> Logger + Send + Sync>,
    /// The settings store (`{ get(): Settings; update(patch): unknown }`).
    pub settings: Arc<dyn IngameSessionSettings>,
    pub running: Arc<dyn Fn() -> Option<IngameRunning> + Send + Sync>,
    pub game: Arc<dyn Fn(&str) -> Option<Game> + Send + Sync>,
    pub games: Arc<dyn Fn() -> Vec<Game> + Send + Sync>,
    pub running_images: Arc<dyn Fn() -> BoxFuture<'static, Option<HashSet<String>>> + Send + Sync>,
    /// resources\ingame (unpacked): PlayOutIngame64.exe and PlayOutOverlay64.dll.
    pub helper_dir: PathBuf,
    // NOT-PORTED: `preload` (the path of Electron's preload script): there is no preload bridge (frame_pump.rs).
    /// Load the app page with ?overlay=1&ingame=1 into the offscreen window.
    pub load: Arc<dyn Fn(&BrowserWindow) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    /// The display scale factor of the monitor a window is on.
    pub scale_factor: Arc<dyn Fn(&ForegroundWindow) -> f64 + Send + Sync>,
    /// The controller reader's pads (`{ pads(): PadInfo[] }`).
    pub pads: Arc<dyn Fn() -> Vec<PadInfo> + Send + Sync>,
    /// Tell the user (a toast in the main window).
    pub notify: Arc<dyn Fn(&IngameGame, &str) + Send + Sync>,
}

/// The in-game overlay. A handle: its clones are the same overlay.
#[derive(Clone)]
pub struct IngameOverlay {
    last_fg: Arc<Mutex<Option<ForegroundWindow>>>,
    helper: Arc<dyn IngameHelper>,
    gate: Arc<dyn IngameGate>,
    pump: FramePump,
    session: Arc<dyn IngameSession>,
}

impl IngameOverlay {
    pub async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> bool {
        *self.last_fg.lock() = Some(fg.clone());
        self.session.try_open(target, fg, options).await
    }

    pub async fn close(&self) {
        self.session.close().await
    }

    pub fn active(&self) -> bool {
        self.session.active()
    }

    pub fn active_pid(&self) -> Option<i64> {
        self.session.active_pid()
    }

    pub fn on_ended(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe {
        self.session.on_ended(listener)
    }

    /// Scan a game's folder for anti-cheat ahead of the first press.
    pub fn prewarm(&self, game_id: &str) {
        self.gate.prewarm(game_id)
    }

    /// The offscreen window, for the event broadcast.
    pub fn window(&self) -> Option<BrowserWindow> {
        self.pump.window()
    }

    pub fn dispose(&self) {
        self.session.dispose();
        self.pump.dispose();
        self.helper.dispose();
    }
}

/// The in-game overlay as the overlay suite takes it (suite.rs).
#[async_trait]
impl SuiteIngame for IngameOverlay {
    async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> anyhow::Result<bool> {
        Ok(IngameOverlay::try_open(self, target, fg, options).await)
    }

    async fn close(&self) -> anyhow::Result<()> {
        IngameOverlay::close(self).await;
        Ok(())
    }

    fn active(&self) -> bool {
        IngameOverlay::active(self)
    }

    fn active_pid(&self) -> Option<i64> {
        IngameOverlay::active_pid(self)
    }

    fn on_ended(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe {
        IngameOverlay::on_ended(self, listener)
    }

    fn prewarm(&self, game_id: &str) {
        IngameOverlay::prewarm(self, game_id)
    }

    fn window(&self) -> Option<BrowserWindow> {
        IngameOverlay::window(self)
    }

    fn dispose(&self) {
        IngameOverlay::dispose(self)
    }
}

pub fn create_ingame_overlay(deps: IngameOverlayDeps) -> IngameOverlay {
    let log = (deps.log)("ingame");
    let last_fg: Arc<Mutex<Option<ForegroundWindow>>> = Arc::new(Mutex::new(None));
    let helper: Arc<dyn IngameHelper> = create_ingame_helper(IngameHelperDeps {
        log: log.clone(),
        dir: deps.helper_dir.clone(),
        run: None,
        exists: None,
    });
    let gate: Arc<dyn IngameGate> = create_ingame_gate(IngameGateDeps {
        log: log.clone(),
        settings: {
            let settings = deps.settings.clone();
            Arc::new(move || -> Settings { settings.get() })
        },
        running: deps.running.clone(),
        game: deps.game.clone(),
        games: deps.games.clone(),
        running_images: deps.running_images.clone(),
        helper: helper.clone(),
        scan: None,
    });
    let pump: FramePump = create_frame_pump(FramePumpDeps {
        log: log.clone(),
        load: deps.load.clone(),
        scale_factor: {
            let last_fg = last_fg.clone();
            let scale_factor = deps.scale_factor.clone();
            Arc::new(move || {
                // Cloned out of the lock: the scale is read from the host's screen.
                let fg = last_fg.lock().clone();
                match fg {
                    Some(fg) => scale_factor(&fg),
                    None => 1.0,
                }
            })
        },
        host: None,
        is_app_url: None,
    });
    let session: Arc<dyn IngameSession> = create_ingame_session(IngameSessionDeps {
        log: log.clone(),
        gate: gate.clone(),
        helper: helper.clone(),
        create_pipe: {
            let log = log.clone();
            Arc::new(move |game_pid: i64| {
                create_pipe_server(PipeServerDeps::new(log.clone(), game_pid))
            })
        },
        pump: Arc::new(pump.clone()),
        pads: deps.pads.clone(),
        settings: deps.settings.clone(),
        notify: deps.notify.clone(),
        own_pid: None,
        now: None,
        sleep: None,
        timing: None,
    });
    IngameOverlay {
        last_fg,
        helper,
        gate,
        pump,
        session,
    }
}
