//! The in-game overlay for one game process at a time (docs/home-overlay.md, "In-game overlay"): the gate, the
//! injection, the pipe and the frames, put in order. try_open answers whether the overlay is now drawn inside the
//! game; on any doubt it answers false and the window overlay opens as before. A game that crashes soon after the
//! injection, or whose hook faults, never gets the in-game overlay again (Settings › Controls lists it) and the user
//! is told.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::overlay::PadInfo;
use playout_shared::translate_vars;
use playout_shared::types::{InputSettingsPatch, Settings, SettingsPatch};
use serde_json::json;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::time::Sleep;

use super::gate::{GateResult, IngameGate};
use super::helper::{IngameHelper, InjectOptions, InjectResult};
use super::pipe_server::{PipeServer, PipeServerEvent, PipeServerEvents};
use super::protocol::{LogLevel, ResizePayload, ToDll, DRAWABLE_FORMATS};
use crate::host::Unsubscribe;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::overlay::overlay_logic::{ForegroundWindow, OverlayTarget};
use crate::store::settings_store::SettingsStore;

/// How long each step may take (the TS `TIMING`), in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How long after the injector finished the DLL has to say HELLO.
    pub hello_ms: u64,
    /// How long a HELLO without a back buffer may wait for the first RESIZE.
    pub resize_ms: u64,
    /// How long after SHOW the first Present with the overlay may take.
    pub presenting_ms: u64,
    /// How long HIDE may take to be answered.
    pub hidden_ms: u64,
    /// Input is given back once no button is held, or after this long.
    pub release_max_ms: u64,
    pub release_poll_ms: u64,
    /// A crash (an NTSTATUS exception exit code) this soon after the injection is put down to the overlay.
    pub crash_window_ms: u64,
}

pub const TIMING: Timing = Timing {
    hello_ms: 2_000,
    resize_ms: 1_000,
    presenting_ms: 1_000,
    hidden_ms: 1_000,
    release_max_ms: 3_000,
    release_poll_ms: 50,
    crash_window_ms: 10 * 60_000,
};

/// `Partial<typeof TIMING>`: the steps a test shortens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimingPatch {
    pub hello_ms: Option<u64>,
    pub resize_ms: Option<u64>,
    pub presenting_ms: Option<u64>,
    pub hidden_ms: Option<u64>,
    pub release_max_ms: Option<u64>,
    pub release_poll_ms: Option<u64>,
    pub crash_window_ms: Option<u64>,
}

impl Timing {
    /// `{ ...this, ...patch }`.
    pub fn with(self, patch: &TimingPatch) -> Timing {
        Timing {
            hello_ms: patch.hello_ms.unwrap_or(self.hello_ms),
            resize_ms: patch.resize_ms.unwrap_or(self.resize_ms),
            presenting_ms: patch.presenting_ms.unwrap_or(self.presenting_ms),
            hidden_ms: patch.hidden_ms.unwrap_or(self.hidden_ms),
            release_max_ms: patch.release_max_ms.unwrap_or(self.release_max_ms),
            release_poll_ms: patch.release_poll_ms.unwrap_or(self.release_poll_ms),
            crash_window_ms: patch.crash_window_ms.unwrap_or(self.crash_window_ms),
        }
    }
}

/// After this many failed opens a game process is left alone until it exits.
pub const MAX_FAILURES: u32 = 2;

const NOT_DRAWABLE: &str = "cannot draw on its back buffer";

/// Exit codes from here up are NTSTATUS errors (0xC0000005 access violation and the like).
const NTSTATUS_ERROR: i64 = 0xc000_0000;

/// The size the offscreen page is prepared at: the game's back buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrepareSize {
    pub width: i64,
    pub height: i64,
}

/// Where the pump's frames go (`{ sendFrame(message): boolean }`).
pub trait FrameSink: Send + Sync {
    /// An encoded FRAME message, taken whole (as the pipe takes it); false when it was not written.
    fn send_frame(&self, message: Vec<u8>) -> bool;
}

/// Where the frames come from (frame_pump.rs).
#[async_trait]
pub trait IngamePump: Send + Sync {
    /// Get the offscreen page ready at the back buffer's size. False when it could not be.
    async fn prepare(&self, size: PrepareSize) -> bool;
    /// Start sending frames to `sink` (a whole frame first).
    fn show(&self, sink: Arc<dyn FrameSink>);
    fn hide(&self);
}

/// The settings as the session reads and writes them (`{ get(): Settings; update(patch): unknown }`): the settings
/// store, or a test's own.
pub trait IngameSessionSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn update(&self, patch: SettingsPatch);
}

impl IngameSessionSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn update(&self, patch: SettingsPatch) {
        SettingsStore::update(self, patch);
    }
}

/// The game a notice is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngameGame {
    pub id: String,
    pub title: String,
}

/// `(ms) => Promise<void>`.
pub type SleepFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct IngameSessionDeps {
    pub log: Logger,
    /// Only `check` is used.
    pub gate: Arc<dyn IngameGate>,
    /// Only `inject`, `watch` and `dll` are used.
    pub helper: Arc<dyn IngameHelper>,
    pub create_pipe: Arc<dyn Fn(i64) -> Arc<dyn PipeServer> + Send + Sync>,
    pub pump: Arc<dyn IngamePump>,
    /// The controller reader: input goes back to the game only once every button is up.
    pub pads: Arc<dyn Fn() -> Vec<PadInfo> + Send + Sync>,
    pub settings: Arc<dyn IngameSessionSettings>,
    /// Tell the user (a toast in the main window).
    pub notify: Arc<dyn Fn(&IngameGame, &str) + Send + Sync>,
    /// PlayOut main's pid (the only pipe server the DLL accepts).
    pub own_pid: Option<i64>,
    /// The time in milliseconds (tests).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub sleep: Option<SleepFn>,
    pub timing: Option<TimingPatch>,
}

/// `tryOpen`'s options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TryOpenOptions {
    /// "Pause the game": the game is held on its last frame while the overlay is shown.
    pub hold: bool,
}

#[async_trait]
pub trait IngameSession: Send + Sync {
    async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> bool;
    /// Hide the in-game overlay; the controller goes back to the game once every button is up.
    async fn close(&self);
    fn active(&self) -> bool;
    /// The game process the in-game overlay is shown in (`None` while hidden).
    fn active_pid(&self) -> Option<i64>;
    /// The in-game overlay stopped by itself (the game or the DLL went away, or the game left exclusive mode).
    fn on_ended(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe;
    /// Tests: the pending input release has run.
    async fn idle(&self);
    /// Detach from every game (quitting PlayOut).
    fn dispose(&self);
}

struct ConnState {
    game: IngameGame,
    pipe: Option<Arc<dyn PipeServer>>,
    /// When the DLL was first injected into this process (0: not yet).
    injected_at: i64,
    watching: bool,
    failures: u32,
    /// Left alone until it exits (too many failures, a fault, a crash).
    skip: bool,
    buffer: Option<ResizePayload>,
}

struct Conn {
    pid: i64,
    c: Mutex<ConnState>,
}

impl Conn {
    fn pipe(&self) -> Option<Arc<dyn PipeServer>> {
        self.c.lock().pipe.clone()
    }

    /// `conn.pipe === pipe`.
    fn pipe_is(&self, pipe: usize) -> bool {
        self.c
            .lock()
            .pipe
            .as_ref()
            .is_some_and(|p| address(p) == pipe)
    }

    /// `conn.pipe?.connected()`.
    fn connected(&self) -> bool {
        self.pipe().is_some_and(|p| p.connected())
    }

    fn title(&self) -> String {
        self.c.lock().game.title.clone()
    }

    /// `conn.pipe?.close(); conn.pipe = null`.
    fn drop_pipe(&self) {
        let pipe = self.c.lock().pipe.take();
        if let Some(pipe) = pipe {
            pipe.close();
        }
    }
}

/// Which pipe this is (`===` between two pipes).
fn address(pipe: &Arc<dyn PipeServer>) -> usize {
    Arc::as_ptr(pipe).cast::<()>() as usize
}

fn drawable(b: &ResizePayload) -> bool {
    b.width > 0 && b.height > 0 && b.exclusive && DRAWABLE_FORMATS.contains(&b.format)
}

fn describe(b: Option<&ResizePayload>) -> String {
    match b {
        Some(b) => format!(
            "{}x{}, format {}{}",
            b.width,
            b.height,
            b.format,
            if b.exclusive {
                ", exclusive"
            } else {
                ", not exclusive"
            }
        ),
        None => "no back buffer".to_string(),
    }
}

/// The first of `events` the pipe sends within `ms`, or `None`. Listening (and the clock) starts when it is made, so
/// a message sent right after is never missed.
struct Waiter {
    got: oneshot::Receiver<PipeServerEvents>,
    offs: Vec<Unsubscribe>,
    late: Pin<Box<Sleep>>,
}

fn wait_for(pipe: &Arc<dyn PipeServer>, events: &[PipeServerEvent], ms: u64) -> Waiter {
    let (tx, got) = oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let offs = events
        .iter()
        .map(|event| {
            let tx = tx.clone();
            pipe.on(
                *event,
                Arc::new(move |payload: &PipeServerEvents| {
                    let tx = tx.lock().take();
                    if let Some(tx) = tx {
                        let _ = tx.send(payload.clone());
                    }
                }),
            )
        })
        .collect();
    Waiter {
        got,
        offs,
        late: Box::pin(tokio::time::sleep(Duration::from_millis(ms))),
    }
}

impl Waiter {
    async fn wait(mut self) -> Option<PipeServerEvents> {
        tokio::select! {
            biased;
            event = &mut self.got => event.ok(),
            () = &mut self.late => None,
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        for off in self.offs.drain(..) {
            off();
        }
    }
}

/// The pump's frames go down the pipe.
struct PipeSink(Arc<dyn PipeServer>);

impl FrameSink for PipeSink {
    fn send_frame(&self, message: Vec<u8>) -> bool {
        self.0.send_frame(message)
    }
}

type Release = Shared<BoxFuture<'static, ()>>;
type EndedListener = Arc<dyn Fn(&str) + Send + Sync>;

struct State {
    conns: HashMap<i64, Arc<Conn>>,
    ended_listeners: Vec<(u64, EndedListener)>,
    next_listener: u64,
    active: Option<Arc<Conn>>,
    /// The connection an open is waiting on (its own failure is reported by open(), never as 'ended').
    opening: Option<Arc<Conn>>,
    release_gen: u64,
    release: Release,
    disposed: bool,
}

struct Inner {
    deps: IngameSessionDeps,
    t: Timing,
    own_pid: i64,
    st: Mutex<State>,
}

/// Run in the background (`void promise`). Outside a runtime there is nothing to run it on.
fn detach(future: impl Future<Output = ()> + Send + 'static) {
    if let Ok(handle) = Handle::try_current() {
        let log = crate::logger::create_logger("overlay");
        handle.spawn(crate::main_process::log_panic(log, future));
    }
}

/// `openingConn` is given up when the open ends, however it ends (the TS `finally`).
struct Opening<'a> {
    inner: &'a Inner,
    conn: &'a Arc<Conn>,
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        let mut st = self.inner.st.lock();
        if st
            .opening
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, self.conn))
        {
            st.opening = None;
        }
    }
}

impl Inner {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        match &self.deps.sleep {
            Some(sleep) => sleep(ms),
            None => tokio::time::sleep(Duration::from_millis(ms)).boxed(),
        }
    }

    fn is_active(&self, conn: &Arc<Conn>) -> bool {
        self.st
            .lock()
            .active
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, conn))
    }

    /// `if (activeConn === conn) activeConn = null`.
    fn deactivate(&self, conn: &Arc<Conn>) {
        let mut st = self.st.lock();
        if st.active.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
            st.active = None;
        }
    }

    fn emit_ended(&self, why: &str) {
        let listeners: Vec<EndedListener> = self
            .st
            .lock()
            .ended_listeners
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for listener in listeners {
            listener(why);
        }
    }

    /// Give the controller back to the game once every button is up (at most release_max_ms from now).
    fn schedule_release(self: &Arc<Self>, conn: &Arc<Conn>) {
        let generation = {
            let mut st = self.st.lock();
            st.release_gen += 1;
            st.release_gen
        };
        let inner = self.clone();
        let conn = conn.clone();
        let release: Release = async move {
            // Counted in polls, not by the clock, so a stuck clock never keeps the controller from the game.
            let mut waited = 0;
            while waited < inner.t.release_max_ms {
                if inner.st.lock().release_gen != generation {
                    return;
                }
                let held = (inner.deps.pads)().iter().any(|p| p.buttons != 0);
                if !held {
                    break;
                }
                inner.sleep(inner.t.release_poll_ms).await;
                waited += inner.t.release_poll_ms;
            }
            if inner.st.lock().release_gen != generation {
                return;
            }
            if let Some(pipe) = conn.pipe() {
                pipe.send(ToDll::INPUT_RELEASE, None);
            }
        }
        .boxed()
        .shared();
        self.st.lock().release = release.clone();
        // It starts now, as the TS async function did: with no button held the input is released before this
        // returns.
        if release.clone().now_or_never().is_none() {
            detach(release);
        }
    }

    /// The overlay stops by itself while shown.
    fn end(self: &Arc<Self>, conn: &Arc<Conn>, why: &str) {
        let opening = {
            let mut st = self.st.lock();
            if !st.active.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
                return;
            }
            st.active = None;
            st.opening.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn))
        };
        self.deps
            .log
            .info(format!("ingame: overlay in {} ended ({why})", conn.title()));
        self.deps.pump.hide();
        if let Some(pipe) = conn.pipe() {
            pipe.send(ToDll::HIDE, None);
        }
        self.schedule_release(conn);
        // During an open the open itself fails (and the window overlay is used): an 'ended' would close that
        // fallback.
        if !opening {
            self.emit_ended(why);
        }
    }

    /// Never again for this game: added to Settings › Controls' list, and the user is told.
    fn disable(self: &Arc<Self>, conn: &Arc<Conn>, why: &str, notice: &str) {
        let game = {
            let mut c = conn.c.lock();
            c.skip = true;
            c.game.clone()
        };
        self.deps.log.warn(format!(
            "ingame: turning the in-game overlay off for {} ({why})",
            game.title
        ));
        // PORT-NOTE: the TS guarded the settings and the notice with try/catch; neither can fail here.
        let never = self.deps.settings.get().input.ingame_never;
        if !never.contains(&game.id) {
            let mut next = never;
            next.push(game.id.clone());
            self.deps.settings.update(SettingsPatch {
                input: Some(InputSettingsPatch {
                    ingame_never: Some(next),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        (self.deps.notify)(&game, notice);
        self.end(conn, why);
        conn.drop_pipe();
    }

    fn fail(&self, conn: &Arc<Conn>, why: &str) {
        let (title, give_up) = {
            let mut c = conn.c.lock();
            c.failures += 1;
            let give_up = c.failures >= MAX_FAILURES && !c.skip;
            if give_up {
                c.skip = true;
            }
            (c.game.title.clone(), give_up)
        };
        self.deps.log.warn(format!(
            "ingame: could not open in {title} ({}): {why}",
            conn.pid
        ));
        if give_up {
            self.deps.log.info(format!(
                "ingame: {title} ({}) gets the window overlay until it exits",
                conn.pid
            ));
            conn.drop_pipe();
        }
    }

    fn watch(self: &Arc<Self>, conn: &Arc<Conn>) {
        {
            let mut c = conn.c.lock();
            if c.watching {
                return;
            }
            c.watching = true;
        }
        let inner = self.clone();
        let conn = conn.clone();
        detach(async move {
            let code = inner.deps.helper.watch(conn.pid).await;
            {
                let mut st = inner.st.lock();
                if st
                    .conns
                    .get(&conn.pid)
                    .is_some_and(|c| Arc::ptr_eq(c, &conn))
                {
                    st.conns.remove(&conn.pid);
                }
            }
            let Some(code) = code else {
                // Unknown (the watch could not run): the process is treated as gone only when the pipe is.
                if !conn.connected() {
                    inner.end(&conn, "the game is gone");
                }
                return;
            };
            let title = conn.title();
            inner.deps.log.info(format!(
                "ingame: {title} ({}) exited with 0x{code:x}",
                conn.pid
            ));
            let injected_at = conn.c.lock().injected_at;
            if code >= NTSTATUS_ERROR
                && injected_at != 0
                && inner.now() - injected_at < inner.t.crash_window_ms as i64
            {
                let hex = format!("0x{code:X}");
                inner.disable(
                    &conn,
                    &format!("crashed ({hex}) after the in-game overlay was added"),
                    &t_main(
                        "mainOverlay.ingame.crashed",
                        Some(
                            &translate_vars! { "title" => title.as_str(), "code" => hex.as_str() },
                        ),
                    ),
                );
            }
            inner.end(&conn, "the game exited");
            conn.drop_pipe();
        });
    }

    fn listen(self: &Arc<Self>, conn: &Arc<Conn>, pipe: &Arc<dyn PipeServer>) {
        let inner = Arc::downgrade(self);
        let pipe_address = address(pipe);
        // Never taken off: the listeners go with the pipe. They keep the connection (as the TS closures did), so a
        // fault still counts when the process watch ended early and dropped it from the list; the two let go of each
        // other when the pipe is closed or gone.
        for event in [
            PipeServerEvent::Resize,
            PipeServerEvent::Unsupported,
            PipeServerEvent::Fault,
            PipeServerEvent::Log,
            PipeServerEvent::Gone,
        ] {
            let inner = inner.clone();
            let conn = conn.clone();
            let _ = pipe.on(
                event,
                Arc::new(move |payload: &PipeServerEvents| {
                    if let Some(inner) = inner.upgrade() {
                        inner.on_pipe_event(&conn, pipe_address, payload);
                    }
                }),
            );
        }
    }

    fn on_pipe_event(self: &Arc<Self>, conn: &Arc<Conn>, pipe: usize, event: &PipeServerEvents) {
        let log = &self.deps.log;
        match event {
            PipeServerEvents::Resize(r) => {
                if !conn.pipe_is(pipe) {
                    return;
                }
                conn.c.lock().buffer = Some(*r);
                if !self.is_active(conn) {
                    return;
                }
                if !drawable(r) {
                    self.end(
                        conn,
                        &format!("the back buffer changed ({})", describe(Some(r))),
                    );
                    return;
                }
                let inner = self.clone();
                let conn = conn.clone();
                let size = PrepareSize {
                    width: r.width,
                    height: r.height,
                };
                detach(async move {
                    if !inner.deps.pump.prepare(size).await {
                        inner.end(&conn, "the overlay page could not follow the new size");
                    }
                });
            }
            PipeServerEvents::Unsupported(u) => {
                if conn.pipe_is(pipe) && self.is_active(conn) {
                    self.end(conn, &format!("unsupported: {}", u.reason));
                }
            }
            PipeServerEvents::Fault(f) => {
                if !conn.pipe_is(pipe) {
                    return;
                }
                // `f.code >>> 0`: the code as an unsigned 32-bit number.
                let place = format!("{}, 0x{:x}", f.r#where, f.code as u32);
                let title = conn.title();
                self.disable(
                    conn,
                    &format!("had a problem with the in-game overlay ({place})"),
                    &t_main(
                        "mainOverlay.ingame.fault",
                        Some(&translate_vars! { "title" => title.as_str(), "where" => place.as_str() }),
                    ),
                );
            }
            PipeServerEvents::Log(l) => {
                let line = format!("ingame dll: {}", l.message);
                match l.level {
                    LogLevel::Error => log.error(line),
                    LogLevel::Warn => log.warn(line),
                    _ => log.info(line),
                }
            }
            PipeServerEvents::Gone { reason } => {
                if !conn.pipe_is(pipe) {
                    return;
                }
                conn.c.lock().pipe = None;
                self.end(
                    conn,
                    &format!("the overlay in the game stopped answering ({reason})"),
                );
            }
            PipeServerEvents::Hello(_)
            | PipeServerEvents::Presenting(_)
            | PipeServerEvents::Hidden => {}
        }
    }

    /// Connect (inject first when needed), show, and wait for the first Present with the overlay. `None`: shown;
    /// else why not.
    async fn open(self: &Arc<Self>, conn: &Arc<Conn>, hold: bool) -> Option<String> {
        let deps = &self.deps;
        let pipe = match conn.pipe().filter(|p| p.connected()) {
            Some(pipe) => pipe,
            None => {
                if let Some(old) = conn.pipe() {
                    old.close();
                }
                let pipe = (deps.create_pipe)(conn.pid);
                {
                    let mut c = conn.c.lock();
                    c.pipe = Some(pipe.clone());
                    c.buffer = None;
                }
                self.listen(conn, &pipe);
                if let Err(err) = pipe.listen().await {
                    conn.c.lock().pipe = None;
                    return Some(format!("the pipe could not be created ({err})"));
                }
                let injected = deps
                    .helper
                    .inject(InjectOptions {
                        pid: conn.pid,
                        dll: deps.helper.dll(),
                        pipe: pipe.name(),
                        token: pipe.token(),
                        playout_pid: self.own_pid,
                    })
                    .await;
                match injected {
                    None => return Some("the injector gave no answer".to_string()),
                    Some(InjectResult::Failed(failure)) => {
                        return Some(format!(
                            "injection failed at {}: {}",
                            failure.step, failure.error
                        ));
                    }
                    Some(InjectResult::Ok { .. }) => {}
                }
                {
                    let mut c = conn.c.lock();
                    if c.injected_at == 0 {
                        c.injected_at = self.now();
                    }
                }
                self.watch(conn);
                if pipe.hello().is_none() {
                    wait_for(
                        &pipe,
                        &[PipeServerEvent::Hello, PipeServerEvent::Gone],
                        self.t.hello_ms,
                    )
                    .wait()
                    .await;
                }
                let Some(hello) = pipe.hello().filter(|_| pipe.connected()) else {
                    return Some("no HELLO from the game".to_string());
                };
                {
                    let mut c = conn.c.lock();
                    if c.buffer.is_none() {
                        c.buffer = Some(ResizePayload {
                            width: hello.width,
                            height: hello.height,
                            format: hello.format,
                            exclusive: hello.exclusive,
                        });
                    }
                }
                pipe
            }
        };
        let has_buffer = conn.c.lock().buffer.is_some_and(|b| b.width > 0);
        if !has_buffer {
            let got = wait_for(
                &pipe,
                &[PipeServerEvent::Resize, PipeServerEvent::Gone],
                self.t.resize_ms,
            )
            .wait()
            .await;
            if !matches!(got, Some(PipeServerEvents::Resize(_))) {
                return Some("the game has presented nothing yet".to_string());
            }
        }
        let buffer = conn.c.lock().buffer;
        let Some(buffer) = buffer.filter(drawable) else {
            return Some(format!("{NOT_DRAWABLE} ({})", describe(buffer.as_ref())));
        };
        if !deps
            .pump
            .prepare(PrepareSize {
                width: buffer.width,
                height: buffer.height,
            })
            .await
        {
            return Some("the overlay page could not be prepared".to_string());
        }
        if !conn.pipe_is(address(&pipe)) || !pipe.connected() {
            return Some("the game went away".to_string());
        }

        // Any input release still pending is dropped: SHOW blocks the controller again.
        {
            let mut st = self.st.lock();
            st.release_gen += 1;
            st.active = Some(conn.clone());
            st.opening = Some(conn.clone());
        }
        let got = {
            let _opening = Opening { inner: self, conn };
            let presenting = wait_for(
                &pipe,
                &[
                    PipeServerEvent::Presenting,
                    PipeServerEvent::Unsupported,
                    PipeServerEvent::Gone,
                ],
                self.t.presenting_ms,
            );
            deps.pump.show(Arc::new(PipeSink(pipe.clone())));
            pipe.send(ToDll::SHOW, Some(&json!({ "hold": hold })));
            presenting.wait().await
        };
        if matches!(got, Some(PipeServerEvents::Presenting(_))) && self.is_active(conn) {
            deps.log.info(format!(
                "ingame: overlay shown in {} ({}, {}{})",
                conn.title(),
                conn.pid,
                describe(Some(&buffer)),
                if hold { ", held" } else { "" }
            ));
            return None;
        }
        self.deactivate(conn);
        deps.pump.hide();
        pipe.send(ToDll::HIDE, None);
        // SHOW blocked the controller: it goes back to the game right away (the window overlay opens instead).
        pipe.send(ToDll::INPUT_RELEASE, None);
        Some(match got {
            None => "the game drew no frame with the overlay".to_string(),
            Some(PipeServerEvents::Unsupported(u)) => format!("unsupported: {}", u.reason),
            Some(_) => "the game went away".to_string(),
        })
    }
}

struct Session {
    inner: Arc<Inner>,
}

#[async_trait]
impl IngameSession for Session {
    async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> bool {
        let inner = &self.inner;
        let log = &inner.deps.log;
        let existing = {
            let st = inner.st.lock();
            if st.disposed || target.pid == 0 {
                return false;
            }
            st.conns.get(&target.pid).cloned()
        };
        if let Some(existing) = &existing {
            let c = existing.c.lock();
            if c.skip {
                log.info(format!(
                    "ingame: skipping {} ({}) this session",
                    c.game.title, target.pid
                ));
                return false;
            }
        }
        let game = match inner.deps.gate.check(target, fg).await {
            GateResult::Ok { game, .. } => IngameGame {
                id: game.id,
                title: game.title,
            },
            GateResult::Blocked { reason, detail } => {
                log.info(format!(
                    "ingame: not for {}: {}{}",
                    target.program,
                    reason.as_str(),
                    match detail.filter(|d| !d.is_empty()) {
                        Some(detail) => format!(" ({detail})"),
                        None => String::new(),
                    }
                ));
                return false;
            }
        };
        let conn = existing.unwrap_or_else(|| {
            Arc::new(Conn {
                pid: target.pid,
                c: Mutex::new(ConnState {
                    game: game.clone(),
                    pipe: None,
                    injected_at: 0,
                    watching: false,
                    failures: 0,
                    skip: false,
                    buffer: None,
                }),
            })
        });
        conn.c.lock().game = game;
        inner.st.lock().conns.insert(conn.pid, conn.clone());
        // PORT-NOTE: the TS turned a throw inside open() into the reason `failed: <message>`; open() cannot fail
        // here other than by the reason it returns.
        let Some(why) = inner.open(&conn, options.hold).await else {
            return true;
        };
        inner.deactivate(&conn);
        // A game out of exclusive mode (or in HDR) is no failure: the window overlay is right for it, and it may
        // come back.
        if why.starts_with(NOT_DRAWABLE) && conn.connected() {
            log.info(format!("ingame: {}: {why}", conn.title()));
        } else if !conn.c.lock().skip {
            inner.fail(&conn, &why);
        }
        false
    }

    async fn close(&self) {
        let inner = &self.inner;
        let Some(conn) = inner.st.lock().active.take() else {
            return;
        };
        if let Some(pipe) = conn.pipe().filter(|p| p.connected()) {
            let hidden = wait_for(
                &pipe,
                &[PipeServerEvent::Hidden, PipeServerEvent::Gone],
                inner.t.hidden_ms,
            );
            pipe.send(ToDll::HIDE, None);
            if hidden.wait().await.is_none() {
                inner
                    .deps
                    .log
                    .warn(format!("ingame: {} did not answer HIDE", conn.title()));
            }
        }
        inner.deps.pump.hide();
        inner.schedule_release(&conn);
        inner
            .deps
            .log
            .info(format!("ingame: overlay hidden in {}", conn.title()));
    }

    fn active(&self) -> bool {
        self.inner.st.lock().active.is_some()
    }

    fn active_pid(&self) -> Option<i64> {
        self.inner.st.lock().active.as_ref().map(|c| c.pid)
    }

    fn on_ended(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe {
        let id = {
            let mut st = self.inner.st.lock();
            st.next_listener += 1;
            let id = st.next_listener;
            st.ended_listeners.push((id, listener));
            id
        };
        let inner = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = inner.upgrade() {
                inner
                    .st
                    .lock()
                    .ended_listeners
                    .retain(|(other, _)| *other != id);
            }
        })
    }

    async fn idle(&self) {
        let release = self.inner.st.lock().release.clone();
        release.await;
    }

    fn dispose(&self) {
        let conns: Vec<Arc<Conn>> = {
            let mut st = self.inner.st.lock();
            st.disposed = true;
            st.release_gen += 1;
            st.active = None;
            st.ended_listeners.clear();
            st.conns.drain().map(|(_, conn)| conn).collect()
        };
        for conn in conns {
            conn.drop_pipe();
        }
    }
}

pub fn create_ingame_session(deps: IngameSessionDeps) -> Arc<dyn IngameSession> {
    let t = match &deps.timing {
        Some(patch) => TIMING.with(patch),
        None => TIMING,
    };
    let own_pid = deps
        .own_pid
        .unwrap_or_else(|| i64::from(std::process::id()));
    Arc::new(Session {
        inner: Arc::new(Inner {
            deps,
            t,
            own_pid,
            st: Mutex::new(State {
                conns: HashMap::new(),
                ended_listeners: Vec::new(),
                next_listener: 0,
                active: None,
                opening: None,
                release_gen: 0,
                release: futures::future::ready(()).boxed().shared(),
                disposed: false,
            }),
        }),
    })
}
