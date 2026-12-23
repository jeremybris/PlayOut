//! Parking the main window (docs/ARCHITECTURE.md "Main window parking"): while PlayOut is out of sight for a game (it
//! minimised itself at the game's or the stream's start, or the user minimised it while one runs) or hidden to the
//! tray, its page is swapped for a tiny dark page after a grace delay. The app's UI, its heap and its GPU tiles are
//! freed; the window itself stays, so the taskbar entry, the tray, 'closed' -> quit and every backend flow are
//! unchanged. When the window comes back (restore, show, a focus while visible, or the safety poll) the app is loaded
//! again and puts the user back where they were (resume state pushed by the UI; the Library's own place is in
//! settings.ui).
//!
//! The backend never waits on the main window's page: it only broadcasts events to it. While parked (until the resumed
//! app page commits) the main window gets no events; the ones it would show as a toast are kept as notices
//! (`playout_shared::parked_notices`), and the resumed page shows them when it asks for them. The notices are kept
//! until then, not only until the commit: an event sent to the new page before its listeners exist is lost, so the
//! page holds back its live toasts of these events until its notices arrive (the UI's state/ui).
//!
//! The host is injected so the decisions can be unit-tested; main_process.rs wires the real window (window.rs
//! park/unpark).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use playout_shared::parked_notices::{
    parked_notices_of, ParkedNotice, ParkedNoticeChannel, PARKED_NOTICE_CHANNELS,
    PARKED_NOTICE_LIMIT,
};
use playout_shared::types::{ParkResumeState, PlayOutEvent};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::host::{LoadError, Unsubscribe};
use crate::logger::Logger;

/// Out of sight this long before the page is unloaded (longer than the UI's own debounced saves, 1.5 s).
pub const PARK_GRACE_MS: i64 = 8_000;
/// After a return, a new park waits at least this long since it (an Alt-Tab to PlayOut mid-game reloads it once).
pub const PARK_AGAIN_AFTER_MS: i64 = 60_000;
/// Between 'window:parking' (the page saves what it has pending) and the unload.
pub const PARK_FLUSH_MS: i64 = 600;
/// While parked: how often the window is checked for being back in sight ('restore' is not sent everywhere).
pub const PARKED_POLL_MS: i64 = 1_500;
/// Something keeps the page (a native dialog, a sign-in window): asked again this much later while still away.
pub const PARK_RETRY_MS: i64 = 10_000;
/// A resumed page that never asks for its notices gets the events again this long after it loaded.
pub const NOTICE_WAIT_MS: i64 = 20_000;
/// A UI hold older than this is dropped (a stuck page must not stop parking for the rest of the run).
pub const HOLD_MAX_MS: i64 = 2 * 60 * 60_000;

/// What JS `encodeURIComponent` leaves as it is: letters, digits and `-_.!~*'()`.
const URI_COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// The page a parked main window shows: dark like the app (no white flash in a taskbar preview or on a restore) and
/// titled PlayOut (the taskbar and Alt-Tab label). It holds the app's start-up spinner (the large ring of
/// components.css, its rem sizes worked out for base.css's 1rem = 100vh / 108), so a return shows a loading state at
/// once instead of an empty window while the app loads again. CSS only: no script, and a window out of sight draws
/// nothing, so it costs nothing while parked. Encoded: a raw '#' would start the URL's fragment.
pub static PARKED_URL: LazyLock<String> = LazyLock::new(|| {
    let html = concat!(
        "<!doctype html><html style=\"background:#1f1f1f;color-scheme:dark\"><head><title>PlayOut</title><style>",
        "html,body{margin:0;height:100%;overflow:hidden}",
        "body{display:grid;place-items:center}",
        "i{width:4.44vh;height:4.44vh;box-sizing:border-box;border-radius:50%;",
        "border:.37vh solid rgba(255,255,255,.18);border-top-color:#0078d4;animation:s 1s linear infinite}",
        "@keyframes s{to{transform:rotate(360deg)}}",
        "</style></head><body><i></i></body></html>"
    );
    format!(
        "data:text/html;charset=utf-8,{}",
        percent_encoding::utf8_percent_encode(html, URI_COMPONENT)
    )
});

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParkState {
    #[serde(rename = "live")]
    Live,
    #[serde(rename = "parking")]
    Parking,
    #[serde(rename = "parked")]
    Parked,
    #[serde(rename = "resuming")]
    Resuming,
}

impl ParkState {
    pub const fn as_str(&self) -> &'static str {
        match self {
            ParkState::Live => "live",
            ParkState::Parking => "parking",
            ParkState::Parked => "parked",
            ParkState::Resuming => "resuming",
        }
    }
}

impl std::str::FromStr for ParkState {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "live" => Ok(ParkState::Live),
            "parking" => Ok(ParkState::Parking),
            "parked" => Ok(ParkState::Parked),
            "resuming" => Ok(ParkState::Resuming),
            other => Err(anyhow::anyhow!("unknown park state '{other}'")),
        }
    }
}

type Check = Box<dyn Fn() -> bool + Send + Sync>;
type Step = Box<dyn Fn() + Send + Sync>;
type Load = Box<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// What [`WindowParkDeps::on`] subscribes: gets every event of the channel it was subscribed to.
pub type ParkedEventListener = Arc<dyn Fn(&PlayOutEvent) + Send + Sync>;

pub struct WindowParkDeps {
    /// The window is minimised or hidden (to the tray, or by anything else).
    pub out_of_sight: Check,
    /// Hidden to the tray (Settings > System > Minimize to tray, then closed).
    pub hidden_to_tray: Check,
    /// A game PlayOut started, or a stream from a host, is running.
    pub game_active: Check,
    /// Why the page must stay now (a native dialog, a sign-in window, devtools, quitting ...), or `None`.
    pub blocked: Box<dyn Fn() -> Option<String> + Send + Sync>,
    /// Just before the unload: the page saves what it has pending, the web viewer and any capture close.
    pub before_park: Step,
    /// The park goes ahead: the parked page loads right after this ('window:unloading', the page's last event; a park
    /// called off during the flush never gets here).
    pub before_unload: Option<Step>,
    /// Load the parked page. Fails when the load failed or was replaced by a newer one.
    pub load_parked: Load,
    /// Load the app again (resumed). Fails when the load failed or was replaced by a newer one.
    pub load_app: Load,
    /// After the parked page loaded: the backend's trims (caches, polling).
    pub after_parked: Option<Step>,
    /// When the app starts loading again: polling restarts, a memory note.
    pub on_resume: Option<Step>,
    /// The resumed app finished loading.
    pub after_resumed: Option<Step>,
    /// Subscribe to a backend event (`EventBus::on` with the channel's `event_name()`).
    pub on: Box<dyn Fn(ParkedNoticeChannel, ParkedEventListener) -> Unsubscribe + Send + Sync>,
    pub log: Logger,
    /// Milliseconds on a clock that only moves forward. Default: the time since this park was created.
    pub now: Option<Box<dyn Fn() -> i64 + Send + Sync>>,
    pub grace_ms: Option<i64>,
    pub park_again_after_ms: Option<i64>,
    pub flush_ms: Option<i64>,
    pub poll_ms: Option<i64>,
    pub retry_ms: Option<i64>,
    pub notice_wait_ms: Option<i64>,
    pub hold_max_ms: Option<i64>,
}

/// ERR_ABORTED: a load replaced by a newer one (ours), which is expected and never an error.
pub fn is_aborted_load(err: &anyhow::Error) -> bool {
    if let Some(load) = err.downcast_ref::<LoadError>() {
        if load.is_aborted() {
            return true;
        }
    }
    err.chain()
        .any(|cause| cause.to_string().contains("ERR_ABORTED"))
}

struct St {
    state: ParkState,
    timer: Option<JoinHandle<()>>,
    poll: Option<JoinHandle<()>>,
    notice_timer: Option<JoinHandle<()>>,
    /// A return asked for while the park was under way: the app loads again as soon as the park settles.
    want_back: bool,
    excluding: bool,
    collecting: bool,
    notices: Vec<ParkedNotice>,
    hold_since: Option<i64>,
    resume_state: Option<ParkResumeState>,
    resume_pending: bool,
    /// `None`: never (TS `-Infinity`).
    last_resume_at: Option<i64>,
    disposed: bool,
    /// Logged once per away spell, not at every retry.
    logged_why: Option<String>,
    /// Every notice channel is followed for the whole run: an account import's end needs the payload before it.
    previous: HashMap<ParkedNoticeChannel, PlayOutEvent>,
    unsubscribe: Vec<Unsubscribe>,
}

struct Inner {
    deps: WindowParkDeps,
    started: tokio::time::Instant,
    /// The runtime the timers run on: the one this park was created in.
    runtime: Option<tokio::runtime::Handle>,
    grace_ms: i64,
    park_again_after_ms: i64,
    flush_ms: i64,
    poll_ms: i64,
    retry_ms: i64,
    notice_wait_ms: i64,
    hold_max_ms: i64,
    st: Mutex<St>,
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

impl Inner {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => self.started.elapsed().as_millis() as i64,
        }
    }

    /// Start a task on the park's runtime. `None` (and nothing runs) when there is no runtime to run it on.
    fn spawn(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        let handle = self
            .runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        match handle {
            Some(handle) => Some(handle.spawn(task)),
            None => {
                self.deps
                    .log
                    .warn("park: no async runtime to run a timer on");
                None
            }
        }
    }

    /// A dependency's step that must never break parking (TS: try/catch with a warning).
    fn guarded(&self, failed: &str, step: Option<&Step>) {
        let Some(step) = step else { return };
        if crate::main_process::catch_panic(|| step()).is_err() {
            self.deps.log.warn(failed);
        }
    }

    fn blocked(&self) -> Option<String> {
        (self.deps.blocked)().filter(|why| !why.is_empty())
    }

    fn clear_timer(&self) {
        if let Some(timer) = self.st.lock().timer.take() {
            timer.abort();
        }
    }

    fn stop_poll(&self) {
        if let Some(poll) = self.st.lock().poll.take() {
            poll.abort();
        }
    }

    fn stop_notice_wait(&self) {
        if let Some(timer) = self.st.lock().notice_timer.take() {
            timer.abort();
        }
    }

    fn arm(self: &Arc<Self>, delay_ms: i64) {
        let inner = self.clone();
        // Spawned under the lock: the task cannot fire (it needs the lock) before its handle is kept.
        let mut st = self.st.lock();
        if let Some(timer) = st.timer.take() {
            timer.abort();
        }
        st.timer = self.spawn(async move {
            tokio::time::sleep(millis(delay_ms)).await;
            inner.fire();
        });
    }

    fn held(&self) -> bool {
        let now = self.now();
        {
            let mut st = self.st.lock();
            match st.hold_since {
                None => return false,
                Some(since) if now - since > self.hold_max_ms => st.hold_since = None,
                Some(_) => return true,
            }
        }
        self.deps
            .log
            .warn("park: a hold from the page was older than the limit; dropped");
        false
    }

    fn note(&self, why: &str) {
        {
            let mut st = self.st.lock();
            if st.logged_why.as_deref() == Some(why) {
                return;
            }
            st.logged_why = Some(why.to_string());
        }
        self.deps.log.info(format!("park: not now ({why})"));
    }

    /// The grace delay ended: park when the window is still away for a game or the tray, and nothing keeps it.
    fn fire(self: &Arc<Self>) {
        {
            let mut st = self.st.lock();
            st.timer = None;
            if st.disposed || st.state != ParkState::Live {
                return;
            }
        }
        if !(self.deps.out_of_sight)() {
            return;
        }
        // A plain minimise with no game running keeps its page (only a game or the tray parks it).
        if !(self.deps.hidden_to_tray)() && !(self.deps.game_active)() {
            return;
        }
        if self.held() {
            self.note("the page holds it");
            // Asked again while still away, and at the latest when the hold is too old to count: a stuck hold must
            // not keep the page for the whole game session.
            let now = self.now();
            let since = self.st.lock().hold_since.unwrap_or(now);
            self.arm(self.retry_ms.min(since + self.hold_max_ms - now + 1).max(1));
            return;
        }
        if let Some(why) = self.blocked() {
            self.note(&why);
            self.arm(self.retry_ms);
            return;
        }
        self.park();
    }

    fn park(self: &Arc<Self>) {
        {
            let mut st = self.st.lock();
            st.state = ParkState::Parking;
            st.want_back = false;
            st.logged_why = None;
        }
        self.guarded("park: preparing failed", Some(&self.deps.before_park));
        let inner = self.clone();
        self.spawn(async move {
            tokio::time::sleep(millis(inner.flush_ms)).await;
            inner.unload().await;
        });
    }

    /// The flush delay ended: the parked page loads, unless the window came back or something keeps the page now.
    async fn unload(self: &Arc<Self>) {
        let want_back = {
            let st = self.st.lock();
            if st.disposed {
                return;
            }
            st.want_back
        };
        // Back already: no park after all.
        if want_back || !(self.deps.out_of_sight)() {
            let mut st = self.st.lock();
            st.state = ParkState::Live;
            st.want_back = false;
            return;
        }
        // Still away, but held now or something opened (a dialog, a sign-in window): tried again later, as fire()
        // does.
        let why = if self.held() {
            Some("the page holds it".to_string())
        } else {
            self.blocked()
        };
        if let Some(why) = why {
            self.st.lock().state = ParkState::Live;
            self.note(&why);
            self.arm(self.retry_ms);
            return;
        }
        self.guarded(
            "park: announcing the unload failed",
            self.deps.before_unload.as_ref(),
        );
        {
            let mut st = self.st.lock();
            st.excluding = true;
            st.collecting = true;
        }
        self.stop_notice_wait();
        self.deps.log.info("park: unloading the main window page");
        match (self.deps.load_parked)().await {
            Ok(()) => {
                let want_back = {
                    let mut st = self.st.lock();
                    if st.disposed {
                        return;
                    }
                    // Resuming at once when a return is waiting: a second return on another thread must not find
                    // the page parked and load the app a second time.
                    st.state = if st.want_back {
                        ParkState::Resuming
                    } else {
                        ParkState::Parked
                    };
                    st.want_back
                };
                if want_back {
                    self.resume(0);
                    return;
                }
                {
                    let inner = self.clone();
                    let every = millis(self.poll_ms.max(1));
                    let mut st = self.st.lock();
                    // Brought back or disposed of by another thread since: no poll, and nothing to trim.
                    if st.disposed || st.state != ParkState::Parked {
                        return;
                    }
                    st.poll = self.spawn(async move {
                        loop {
                            tokio::time::sleep(every).await;
                            if !(inner.deps.out_of_sight)() {
                                inner.back();
                            }
                        }
                    });
                }
                self.guarded("park: trimming failed", self.deps.after_parked.as_ref());
            }
            Err(err) => {
                {
                    let mut st = self.st.lock();
                    if st.disposed {
                        return;
                    }
                    st.state = ParkState::Resuming;
                }
                // Never left on a broken page: the app loads again.
                if !is_aborted_load(&err) {
                    self.deps
                        .log
                        .warn_with("park: the parked page did not load", format!("{err:#}"));
                }
                self.resume(0);
            }
        }
    }

    fn resume(self: &Arc<Self>, attempt: u32) {
        {
            let mut st = self.st.lock();
            st.state = ParkState::Resuming;
            st.want_back = false;
            st.resume_pending = true;
        }
        self.stop_poll();
        if attempt == 0 {
            self.deps
                .log
                .info("park: loading the main window page again");
            self.guarded("park: resuming failed", self.deps.on_resume.as_ref());
        }
        let load = (self.deps.load_app)();
        let inner = self.clone();
        self.spawn(async move {
            match crate::main_process::caught(load).await {
                Ok(()) => inner.resumed(),
                Err(err) => inner.resume_failed(attempt, err),
            }
        });
    }

    fn resumed(self: &Arc<Self>) {
        let now = self.now();
        {
            let mut st = self.st.lock();
            if st.disposed {
                return;
            }
            st.state = ParkState::Live;
            st.last_resume_at = Some(now);
            // A page that never asks for its notices (it failed early) still gets the events again.
            if let Some(timer) = st.notice_timer.take() {
                timer.abort();
            }
            let inner = self.clone();
            st.notice_timer = self.spawn(async move {
                tokio::time::sleep(millis(inner.notice_wait_ms)).await;
                let mut st = inner.st.lock();
                st.notice_timer = None;
                st.excluding = false;
                st.collecting = false;
            });
        }
        self.guarded(
            "park: after resuming failed",
            self.deps.after_resumed.as_ref(),
        );
        // Gone again while it loaded.
        if (self.deps.out_of_sight)() {
            self.away();
        }
    }

    fn resume_failed(self: &Arc<Self>, attempt: u32, err: anyhow::Error) {
        {
            let st = self.st.lock();
            if st.disposed {
                return;
            }
            if is_aborted_load(&err) && st.state != ParkState::Resuming {
                return;
            }
        }
        self.deps.log.warn_with(
            format!("park: the page did not load again (try {})", attempt + 1),
            format!("{err:#}"),
        );
        if attempt < 2 {
            let inner = self.clone();
            self.spawn(async move {
                tokio::time::sleep(millis(1_000 * (i64::from(attempt) + 1))).await;
                if !inner.st.lock().disposed {
                    inner.resume(attempt + 1);
                }
            });
            return;
        }
        // Out of tries: events flow again so a manual reload (or the next return) finds a working app.
        let now = self.now();
        let mut st = self.st.lock();
        st.state = ParkState::Live;
        st.last_resume_at = Some(now);
        st.excluding = false;
        st.collecting = false;
    }

    fn away(self: &Arc<Self>) {
        let now = self.now();
        let delay = {
            let mut st = self.st.lock();
            if st.disposed {
                return;
            }
            match st.state {
                ParkState::Parked | ParkState::Parking => return,
                // Re-checked when the load ends.
                ParkState::Resuming => return,
                ParkState::Live => {}
            }
            st.logged_why = None;
            match st.last_resume_at {
                Some(at) => self.grace_ms.max(at + self.park_again_after_ms - now),
                None => self.grace_ms,
            }
        };
        self.arm(delay);
    }

    fn back(self: &Arc<Self>) {
        let parked = {
            let mut st = self.st.lock();
            if st.disposed {
                return;
            }
            if let Some(timer) = st.timer.take() {
                timer.abort();
            }
            st.logged_why = None;
            if st.state == ParkState::Parking {
                st.want_back = true;
                return;
            }
            let parked = st.state == ParkState::Parked;
            if parked {
                // Under the same lock: restore, show and the safety poll may come from different threads, and only
                // one of them loads the app.
                st.state = ParkState::Resuming;
            }
            parked
        };
        if parked {
            self.resume(0);
        }
    }

    fn on_event(&self, channel: ParkedNoticeChannel, event: &PlayOutEvent) {
        let mut st = self.st.lock();
        let before = st.previous.insert(channel, event.clone());
        if !st.collecting {
            return;
        }
        let made = parked_notices_of(event, before.as_ref());
        if made.is_empty() {
            return;
        }
        st.notices.extend(made);
        // The newest PARKED_NOTICE_LIMIT (`.slice(-PARKED_NOTICE_LIMIT)`).
        let extra = st.notices.len().saturating_sub(PARKED_NOTICE_LIMIT);
        st.notices.drain(..extra);
    }
}

/// The main window's park. Cloning gives another handle on the same park.
#[derive(Clone)]
pub struct WindowPark {
    inner: Arc<Inner>,
}

impl WindowPark {
    /// The window went out of sight (minimize, hide) or a game started while it was: arm the grace delay.
    pub fn away(&self) {
        self.inner.away();
    }

    /// The window is back (restore, show, a focus while visible): cancel the delay, or load the app again.
    pub fn back(&self) {
        self.inner.back();
    }

    /// Whether the main window must get no events now (parking, parked, or resuming until the app page commits).
    pub fn excluded(&self) -> bool {
        self.inner.st.lock().excluding
    }

    pub fn state(&self) -> ParkState {
        self.inner.st.lock().state
    }

    /// The UI keeps its page now (an editor or a progress dialog is open).
    pub fn set_hold(&self, hold: bool) {
        let now = self.inner.now();
        let released_live = {
            let mut st = self.inner.st.lock();
            let before = st.hold_since.is_some();
            st.hold_since = if hold {
                Some(st.hold_since.unwrap_or(now))
            } else {
                None
            };
            before && !hold && st.state == ParkState::Live
        };
        // Released while still away: park after the usual delay.
        if released_live && (self.inner.deps.out_of_sight)() && self.inner.st.lock().timer.is_none()
        {
            self.inner.away();
        }
    }

    /// The main window navigated or its page's process went away: a hold it set is gone with it.
    pub fn page_reset(&self) {
        self.inner.st.lock().hold_since = None;
    }

    /// The main window committed an app page (did-navigate to the app URL). While resuming, events reach it again from
    /// now on: modules that subscribe and fetch as soon as they load, before the app asks for its notices, must not
    /// miss one. The notices are still collected until the page asks for them (its listeners may not exist yet); the
    /// page shows no live toast of a notice event until then, so nothing is shown twice.
    pub fn app_committed(&self) {
        let mut st = self.inner.st.lock();
        if st.state != ParkState::Resuming {
            return;
        }
        // Events flow again; the notices are kept until take_notices (or the wait for it ends).
        st.excluding = false;
    }

    pub fn set_resume_state(&self, state: Option<ParkResumeState>) {
        self.inner.st.lock().resume_state = state;
    }

    /// The resume state, once, for a page loaded by a return from parking; `None` otherwise.
    pub fn take_resume_state(&self) -> Option<ParkResumeState> {
        let mut st = self.inner.st.lock();
        if !st.resume_pending {
            return None;
        }
        st.resume_pending = false;
        st.resume_state.clone()
    }

    /// The notices kept while parked (cleared); the main window gets events again from now on, if it did not yet.
    pub fn take_notices(&self) -> Vec<ParkedNotice> {
        // One lock for all of it: an event between the taking and the end of the keeping would be kept for nobody.
        let mut st = self.inner.st.lock();
        // Only the page that loaded after a park ends it (not the parked page, which never asks).
        if matches!(st.state, ParkState::Parking | ParkState::Parked) {
            return Vec::new();
        }
        if let Some(timer) = st.notice_timer.take() {
            timer.abort();
        }
        st.excluding = false;
        st.collecting = false;
        std::mem::take(&mut st.notices)
    }

    pub fn dispose(&self) {
        let unsubscribe = {
            let mut st = self.inner.st.lock();
            st.disposed = true;
            for timer in [st.timer.take(), st.poll.take(), st.notice_timer.take()]
                .into_iter()
                .flatten()
            {
                timer.abort();
            }
            std::mem::take(&mut st.unsubscribe)
        };
        for off in unsubscribe {
            off();
        }
    }
}

/// PORT-NOTE: the timers (TS `setTimeout` / `setInterval`) are tokio tasks on the runtime this is called in; call it
/// from inside the app's runtime.
pub fn create_window_park(deps: WindowParkDeps) -> WindowPark {
    let inner = Arc::new(Inner {
        started: tokio::time::Instant::now(),
        runtime: tokio::runtime::Handle::try_current().ok(),
        grace_ms: deps.grace_ms.unwrap_or(PARK_GRACE_MS),
        park_again_after_ms: deps.park_again_after_ms.unwrap_or(PARK_AGAIN_AFTER_MS),
        flush_ms: deps.flush_ms.unwrap_or(PARK_FLUSH_MS),
        poll_ms: deps.poll_ms.unwrap_or(PARKED_POLL_MS),
        retry_ms: deps.retry_ms.unwrap_or(PARK_RETRY_MS),
        notice_wait_ms: deps.notice_wait_ms.unwrap_or(NOTICE_WAIT_MS),
        hold_max_ms: deps.hold_max_ms.unwrap_or(HOLD_MAX_MS),
        deps,
        st: Mutex::new(St {
            state: ParkState::Live,
            timer: None,
            poll: None,
            notice_timer: None,
            want_back: false,
            excluding: false,
            collecting: false,
            notices: Vec::new(),
            hold_since: None,
            resume_state: None,
            resume_pending: false,
            last_resume_at: None,
            disposed: false,
            logged_why: None,
            previous: HashMap::new(),
            unsubscribe: Vec::new(),
        }),
    });

    let unsubscribe: Vec<Unsubscribe> = PARKED_NOTICE_CHANNELS
        .iter()
        .map(|&channel| {
            // Weak: the bus keeps the listener, which must not keep the park alive.
            let weak = Arc::downgrade(&inner);
            (inner.deps.on)(
                channel,
                Arc::new(move |event: &PlayOutEvent| {
                    if let Some(inner) = weak.upgrade() {
                        inner.on_event(channel, event);
                    }
                }),
            )
        })
        .collect();
    inner.st.lock().unsubscribe = unsubscribe;

    WindowPark { inner }
}

/// What [`status_poll_after_wake`] decides on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusPollAfterWakeOptions {
    /// No main window (a run without one): the poll runs as it always did.
    pub no_window: bool,
    pub parked: bool,
    pub visible: bool,
    pub minimized: bool,
    pub overlay_open: bool,
}

/// Whether the status poll starts again when the machine wakes up: only while something shows the status, the main
/// window's page in sight (not parked, not minimised, not hidden to the tray) or the overlay open. Otherwise the window
/// showing (or the return from parking, or the overlay opening) starts it.
pub fn status_poll_after_wake(deps: StatusPollAfterWakeOptions) -> bool {
    if deps.no_window || deps.overlay_open {
        return true;
    }
    !deps.parked && deps.visible && !deps.minimized
}

pub struct FollowOverlayForStatusPollOptions {
    pub main_page_away: Box<dyn Fn() -> bool + Send + Sync>,
    pub start: Box<dyn Fn() + Send + Sync>,
    pub pause: Box<dyn Fn() + Send + Sync>,
}

/// The status poll while the main window's page is away (parked or hidden to the tray, where the poll is paused): the
/// overlay's battery, Wi-Fi and similar tiles show the status while it is open, so the poll runs while the overlay is
/// open and pauses again when it closes, if the page is still away then. Returns the 'overlay:state' listener; it is
/// called with the state's `open`.
pub fn follow_overlay_for_status_poll(
    deps: FollowOverlayForStatusPollOptions,
) -> impl Fn(bool) + Send + Sync + 'static {
    let open = std::sync::atomic::AtomicBool::new(false);
    move |state_open: bool| {
        if open.swap(state_open, std::sync::atomic::Ordering::SeqCst) == state_open {
            return;
        }
        if !(deps.main_page_away)() {
            return;
        }
        if state_open {
            (deps.start)();
        } else {
            (deps.pause)();
        }
    }
}

pub struct PrepareMainPageUnloadOptions {
    /// 'window:parking': the page saves its pending Library place now (the UI's state/library_tabs).
    pub announce: Box<dyn Fn() + Send + Sync>,
    pub close_web_viewer: Box<dyn Fn() + Send + Sync>,
    /// Settings > Input's home-button capture: no page is left to stop it.
    pub stop_capture: Box<dyn Fn() + Send + Sync>,
    /// The Library's H.L.T.B. sort looks the times up while it is shown and stops them when it goes away: stopped
    /// here, or the pass would scrape on in the background. The resumed page starts it again when the sort is still
    /// shown.
    pub stop_hltb_times: Box<dyn Fn() + Send + Sync>,
}

/// Just before the main window's page unloads (`WindowParkDeps::before_park`): an unload runs no clean-up of the
/// page, so the backend work a page would stop in one is stopped here.
pub fn prepare_main_page_unload(deps: &PrepareMainPageUnloadOptions) {
    (deps.announce)();
    (deps.close_web_viewer)();
    (deps.stop_capture)();
    (deps.stop_hltb_times)();
}
