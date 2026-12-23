//! The home button (docs/home-overlay.md): matches the controller reader's pads against the combo and calls on_home,
//! runs Settings' combo capture, keeps the Steam and Game Bar overrides in line with the settings, and checks for a
//! clash with Winhanced.
//!
//! Overrides are wanted while the home button is on, its combo uses Guide and the override's setting is on. Changes
//! run one at a time (a Steam restart takes up to 30 s and must not interleave with another), and each override is
//! only re-run when whether it is wanted changes, so an unrelated settings change never restarts Steam.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::overlay::{
    ComboCaptureEvent, HomeButtonStatus, HomeButtonStatusReader, OverrideStatus,
    OverrideStatusState, PadButton, PadInfo,
};
use playout_shared::types::{PlayOutEvent, Settings};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::combo::{
    create_combo_capture, create_combo_matcher, date_now, ComboCapture, ComboClock, ComboMatcher,
    CreateComboMatcherOptions,
};
use super::game_bar::{create_game_bar_override, CreateGameBarOverrideOptions, GameBarOverride};
use super::io::{create_real_io, HomeButtonIo};
use super::overrides_store::create_overrides_store;
use super::steam_guide::{
    create_steam_guide_override, is_steam_busy_message, OnPending, SteamGuideDeps,
    SteamGuideOverride,
};
use super::winhanced::{detect_winhanced, winhanced_clash, WinhancedSettings};
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::{catch_panic, catch_panic_async};
use crate::store::settings_store::SettingsStore;

/// The settings as the home button reads them (TypeScript's `deps.settings`): the settings store, or a fake.
pub trait HomeButtonSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

impl HomeButtonSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        SettingsStore::on_change(self, move |settings| listener(settings))
    }
}

/// The part of the controller reader the home button uses (TypeScript's
/// `Pick<PadReader, 'pads' | 'onPads' | 'status' | 'onStatus'>`).
// PORT-NOTE: the reader's status is given as the HomeButtonStatusReader the status event carries (the same two
// fields as the reader's own ReaderStatus), so this module does not depend on the reader's types; the wiring adapts
// the real PadReader to this trait.
pub trait HomeButtonPadReader: Send + Sync {
    fn pads(&self) -> Vec<PadInfo>;
    fn on_pads(&self, listener: Arc<dyn Fn(&[PadInfo]) + Send + Sync>) -> Unsubscribe;
    fn status(&self) -> HomeButtonStatusReader;
    fn on_status(
        &self,
        listener: Arc<dyn Fn(&HomeButtonStatusReader) + Send + Sync>,
    ) -> Unsubscribe;
}

/// Where 'home:status' and 'home:capture' go (TypeScript's `deps.events`): the event bus, or a fake.
pub trait HomeButtonEvents: Send + Sync {
    fn emit(&self, event: PlayOutEvent);
}

impl HomeButtonEvents for EventBus {
    fn emit(&self, event: PlayOutEvent) {
        EventBus::emit(self, event);
    }
}

#[derive(Clone)]
pub struct HomeButtonServiceDeps {
    pub settings: Arc<dyn HomeButtonSettings>,
    pub pad_reader: Arc<dyn HomeButtonPadReader>,
    pub events: Arc<dyn HomeButtonEvents>,
    pub log: Logger,
    /// userData\home-button: overrides.json and the Steam file backups.
    pub data_dir: String,
    /// The combo was pressed: open (or close) the overlay.
    pub on_home: Arc<dyn Fn() + Send + Sync>,
    /// The on-screen keyboard's buttons (Settings › Controls) were pressed: open the keyboard.
    pub on_keyboard: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Replaces the real Windows access (tests).
    // PORT-NOTE: TypeScript took a Partial<HomeButtonIo> laid over the real one; a trait object is replaced whole.
    pub io: Option<Arc<dyn HomeButtonIo>>,
    pub now: Option<ComboClock>,
    /// How often to look for Winhanced (default 60 s; it may start after PlayOut). 0: only at start.
    pub winhanced_check_ms: Option<u64>,
    /// A PlayOut game is running (Steam is not restarted then).
    pub game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// A session (a game PlayOut launched) runs: the Game Bar override is on only then, so Game Bar and Win+G work
    /// in games started elsewhere. Default: always (tests). Call session_changed() when it changes.
    pub in_session: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// How soon a Steam change that waited for a game is tried again (default 60 s).
    pub steam_retry_ms: Option<u64>,
    /// How soon a failed Game Bar restore is tried again (default 60 s; doubles after each failure, up to 8x).
    pub game_bar_retry_ms: Option<u64>,
    /// Replace the overrides (tests); built from io otherwise.
    pub steam: Option<Arc<dyn SteamGuideOverride>>,
    pub game_bar: Option<Arc<dyn GameBarOverride>>,
}

impl HomeButtonServiceDeps {
    /// The required dependencies, everything else at its default.
    pub fn new(
        settings: Arc<dyn HomeButtonSettings>,
        pad_reader: Arc<dyn HomeButtonPadReader>,
        events: Arc<dyn HomeButtonEvents>,
        log: Logger,
        data_dir: &str,
        on_home: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        HomeButtonServiceDeps {
            settings,
            pad_reader,
            events,
            log,
            data_dir: data_dir.to_string(),
            on_home,
            on_keyboard: None,
            io: None,
            now: None,
            winhanced_check_ms: None,
            game_running: None,
            in_session: None,
            steam_retry_ms: None,
            game_bar_retry_ms: None,
            steam: None,
            game_bar: None,
        }
    }
}

/// Which overrides are wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wants {
    pub steam: bool,
    pub game_bar: bool,
}

/// A second fire within this long of the last one is the same press seen through another pad (ms).
pub const HOME_DEBOUNCE_MS: i64 = 500;

/// `in_session`: None = true.
pub fn wants_of(settings: &Settings, in_session: Option<bool>) -> Wants {
    let in_session = in_session.unwrap_or(true);
    let input = &settings.input;
    let guide = input.home_button_enabled && input.home_combo.contains(&PadButton::Guide);
    // Game Bar goes off whenever the home button is on: another launcher reading the Guide button (or View + Menu)
    // may open it, whatever PlayOut's own combo is. Only during a session: the overlay opens only then, and outside
    // one Game Bar (and Win+G) stays the user's own for games started elsewhere. Steam's override stays (changing it
    // restarts Steam, which around every game could break a Steam game that is starting).
    Wants {
        steam: guide && input.home_override_steam,
        game_bar: input.home_button_enabled && input.home_override_game_bar && in_session,
    }
}

/// What a status event carries apart from button presses (pads are reported on connect and disconnect only).
fn status_key(s: &HomeButtonStatus) -> String {
    let mut value = serde_json::to_value(s).unwrap_or(serde_json::Value::Null);
    if let Some(object) = value.as_object_mut() {
        let pads: Vec<serde_json::Value> = s
            .pads
            .iter()
            .map(|p| serde_json::json!([p.id, p.name]))
            .collect();
        object.insert("pads".to_string(), serde_json::Value::Array(pads));
    }
    value.to_string()
}

fn off() -> OverrideStatus {
    OverrideStatus {
        state: OverrideStatusState::Off,
        message: None,
    }
}

/// What a panic carried, as text (the `err` of the TypeScript `catch`).
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// The override changes queued so far, one after the other (TypeScript's promise chain).
type Queue = Shared<BoxFuture<'static, ()>>;

/// A setTimeout / setInterval that can be cleared. `id` tells a timer that fired whether it is still the one set.
#[derive(Default)]
struct TimerSlot {
    id: u64,
    handle: Option<JoinHandle<()>>,
}

impl TimerSlot {
    /// clearTimeout, and the slot back to null.
    fn clear(&mut self) {
        self.id += 1;
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

fn hold_timer_slot(state: &mut State) -> &mut TimerSlot {
    &mut state.hold_timer
}

fn steam_retry_slot(state: &mut State) -> &mut TimerSlot {
    &mut state.steam_retry
}

fn game_bar_retry_slot(state: &mut State) -> &mut TimerSlot {
    &mut state.game_bar_retry
}

struct State {
    started: bool,
    disposed: bool,
    /// The runtime the timers and the override changes run on (the one start() or the creation ran in).
    runtime: Option<Handle>,
    unsubscribers: Vec<Unsubscribe>,
    hold_timer: TimerSlot,
    winhanced_timer: TimerSlot,
    steam_retry: TimerSlot,
    game_bar_retry: TimerSlot,
    game_bar_failures: u32,

    matcher: ComboMatcher,
    keyboard_matcher: Option<ComboMatcher>,
    combo_key: String,
    /// When the keyboard's buttons last fired (None: never).
    last_keyboard: Option<i64>,
    capture: Option<ComboCapture>,
    /// When the combo last fired (None: never).
    last_fire: Option<i64>,

    steam_status: OverrideStatus,
    game_bar_status: OverrideStatus,
    winhanced: Option<WinhancedSettings>,
    last_emitted: String,
    /// A thread is sending 'home:status' now, and whether another asked for one meanwhile.
    emitting: bool,
    emit_again: bool,

    /// What each override was last brought in line with (None: not yet).
    settled_steam: Option<bool>,
    settled_game_bar: Option<bool>,
    queue: Queue,
    reconciling: bool,
    /// reconcile() was called while a pass was running: it looks at the settings once more before it ends.
    reconcile_again: bool,
}

struct Inner {
    settings: Arc<dyn HomeButtonSettings>,
    pad_reader: Arc<dyn HomeButtonPadReader>,
    events: Arc<dyn HomeButtonEvents>,
    log: Logger,
    on_home: Arc<dyn Fn() + Send + Sync>,
    on_keyboard: Option<Arc<dyn Fn() + Send + Sync>>,
    io: Arc<dyn HomeButtonIo>,
    now: ComboClock,
    winhanced_check_ms: Option<u64>,
    in_session: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    steam_retry_ms: Option<u64>,
    game_bar_retry_ms: Option<u64>,
    steam: Arc<dyn SteamGuideOverride>,
    game_bar: Arc<dyn GameBarOverride>,
    state: Mutex<State>,
}

/// Cloning gives another handle on the same service.
#[derive(Clone)]
pub struct HomeButtonService {
    inner: Arc<Inner>,
}

fn matcher_key_of(settings: &Settings) -> String {
    let input = &settings.input;
    serde_json::json!([input.home_combo, input.home_hold_ms, input.keyboard_combo]).to_string()
}

/// The on-screen keyboard's buttons, at once (no hold time); None while none are set.
fn new_keyboard_matcher(
    settings: &Settings,
    pads: &[PadInfo],
    now: &ComboClock,
) -> Option<ComboMatcher> {
    let buttons = &settings.input.keyboard_combo;
    if buttons.is_empty() {
        return None;
    }
    let mut m = create_combo_matcher(CreateComboMatcherOptions {
        combo: buttons.clone(),
        hold_ms: 0.0,
        now: Some(Arc::clone(now)),
    });
    m.update(pads, Some(now()));
    Some(m)
}

fn new_matcher(settings: &Settings, pads: &[PadInfo], now: &ComboClock) -> ComboMatcher {
    let input = &settings.input;
    let mut m = create_combo_matcher(CreateComboMatcherOptions {
        combo: input.home_combo.clone(),
        hold_ms: input.home_hold_ms as f64,
        now: Some(Arc::clone(now)),
    });
    // Seed with the pads as they are, so buttons already held are not taken as a press.
    m.update(pads, Some(now()));
    m
}

pub fn create_home_button_service(deps: HomeButtonServiceDeps) -> HomeButtonService {
    let now: ComboClock = deps.now.clone().unwrap_or_else(|| Arc::new(date_now));
    let io: Arc<dyn HomeButtonIo> = deps.io.clone().unwrap_or_else(create_real_io);
    let store = create_overrides_store(Arc::clone(&io), &deps.data_dir);
    let steam = deps.steam.clone().unwrap_or_else(|| {
        let mut steam_deps = SteamGuideDeps::new(
            Arc::clone(&io),
            store.clone(),
            &deps.data_dir,
            deps.log.clone(),
        );
        steam_deps.game_running = deps.game_running.clone();
        create_steam_guide_override(steam_deps)
    });
    let game_bar = deps.game_bar.clone().unwrap_or_else(|| {
        create_game_bar_override(CreateGameBarOverrideOptions {
            run: io.run(),
            store: store.clone(),
            log: deps.log.clone(),
        })
    });

    let settings = deps.settings.get();
    let pads = deps.pad_reader.pads();
    let queue: Queue = futures::future::ready(()).boxed().shared();
    let state = State {
        started: false,
        disposed: false,
        runtime: Handle::try_current().ok(),
        unsubscribers: Vec::new(),
        hold_timer: TimerSlot::default(),
        winhanced_timer: TimerSlot::default(),
        steam_retry: TimerSlot::default(),
        game_bar_retry: TimerSlot::default(),
        game_bar_failures: 0,
        matcher: new_matcher(&settings, &pads, &now),
        keyboard_matcher: new_keyboard_matcher(&settings, &pads, &now),
        combo_key: matcher_key_of(&settings),
        last_keyboard: None,
        capture: None,
        last_fire: None,
        steam_status: off(),
        game_bar_status: off(),
        winhanced: None,
        last_emitted: String::new(),
        emitting: false,
        emit_again: false,
        settled_steam: None,
        settled_game_bar: None,
        queue,
        reconciling: false,
        reconcile_again: false,
    };
    HomeButtonService {
        inner: Arc::new(Inner {
            settings: deps.settings,
            pad_reader: deps.pad_reader,
            events: deps.events,
            log: deps.log,
            on_home: deps.on_home,
            on_keyboard: deps.on_keyboard,
            io,
            now,
            winhanced_check_ms: deps.winhanced_check_ms,
            in_session: deps.in_session,
            steam_retry_ms: deps.steam_retry_ms,
            game_bar_retry_ms: deps.game_bar_retry_ms,
            steam,
            game_bar,
            state: Mutex::new(state),
        }),
    }
}

impl Inner {
    fn wants(&self) -> Wants {
        let in_session = self.in_session.as_ref().map(|in_session| in_session());
        wants_of(&self.settings.get(), in_session)
    }

    /// Run `future` on the service's runtime; None (and nothing runs) when there is none.
    fn spawn(
        &self,
        state: &State,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        match state.runtime.clone().or_else(|| Handle::try_current().ok()) {
            Some(runtime) => Some(runtime.spawn(future)),
            None => {
                self.log
                    .error("home button: no async runtime to run a timer or an override change on");
                None
            }
        }
    }

    /// setTimeout(action, delay) into the slot `slot` picks, clearing what was there.
    fn set_timer(
        self: &Arc<Self>,
        state: &mut State,
        slot: fn(&mut State) -> &mut TimerSlot,
        delay_ms: u64,
        action: impl FnOnce(&Arc<Inner>) + Send + 'static,
    ) {
        slot(state).clear();
        let id = slot(state).id;
        let me = Arc::clone(self);
        let handle = self.spawn(state, async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            {
                let mut state = me.state.lock();
                let slot = slot(&mut state);
                // Cleared or set again while this one was firing.
                if slot.id != id {
                    return;
                }
                slot.handle = None;
            }
            action(&me);
        });
        slot(state).handle = handle;
    }

    fn status(&self) -> HomeButtonStatus {
        let settings = self.settings.get();
        let enabled = settings.input.home_button_enabled;
        let (steam, game_bar, winhanced) = {
            let state = self.state.lock();
            (
                state.steam_status.clone(),
                state.game_bar_status.clone(),
                state.winhanced.clone(),
            )
        };
        let clash = match (&winhanced, enabled) {
            (Some(winhanced), true) => winhanced_clash(&settings.input.home_combo, winhanced),
            _ => None,
        };
        let reader = self.pad_reader.status();
        HomeButtonStatus {
            enabled,
            reader: HomeButtonStatusReader {
                state: reader.state,
                // An empty message is none.
                message: reader.message.filter(|message| !message.is_empty()),
            },
            pads: self.pad_reader.pads(),
            steam,
            game_bar,
            clash,
        }
    }

    // PORT-NOTE: called from several threads here (the reader, the settings, the override changes). One of them
    // sends at a time, and looks again when another asked meanwhile, so an older status never arrives last.
    fn emit_status(&self) {
        {
            let mut state = self.state.lock();
            if state.disposed {
                return;
            }
            if state.emitting {
                state.emit_again = true;
                return;
            }
            state.emitting = true;
        }
        loop {
            self.state.lock().emit_again = false;
            let s = self.status();
            let key = status_key(&s);
            let changed = {
                let mut state = self.state.lock();
                let changed = !state.disposed && key != state.last_emitted;
                if changed {
                    state.last_emitted = key;
                }
                changed
            };
            if changed {
                self.events.emit(PlayOutEvent::HomeStatus(s));
            }
            let mut state = self.state.lock();
            if !state.emit_again || state.disposed {
                state.emitting = false;
                return;
            }
        }
    }

    // --- the combo -----------------------------------------------------------------------------------------------

    fn feed(self: &Arc<Self>, pads: &[PadInfo]) {
        let t = (self.now)();
        let enabled = self.settings.get().input.home_button_enabled;
        let (keyboard, home) = {
            let mut state = self.state.lock();
            let fired = state.matcher.update(pads, Some(t));
            let keyboard = state
                .keyboard_matcher
                .as_mut()
                .is_some_and(|m| m.update(pads, Some(t)));
            self.schedule_hold(&mut state);
            let mut open_keyboard = false;
            if keyboard && state.capture.is_none() && self.on_keyboard.is_some() {
                // One controller seen as two pads fires twice: once is enough.
                if state
                    .last_keyboard
                    .map_or(true, |last| t - last >= HOME_DEBOUNCE_MS)
                {
                    state.last_keyboard = Some(t);
                    open_keyboard = true;
                }
            }
            let mut open_home = false;
            if fired && state.capture.is_none() && enabled {
                // One controller seen as both an XInput and an SDL pad fires twice, a poll or two apart: once is
                // enough.
                if !state
                    .last_fire
                    .is_some_and(|last| t - last < HOME_DEBOUNCE_MS)
                {
                    state.last_fire = Some(t);
                    open_home = true;
                }
            }
            (open_keyboard, open_home)
        };
        // The handlers run outside the lock: they may call back into the service.
        if keyboard {
            if let Some(on_keyboard) = &self.on_keyboard {
                if let Err(panic) = catch_panic(|| on_keyboard()) {
                    self.log.error_with(
                        "on-screen keyboard handler failed",
                        panic_text(panic.as_ref()),
                    );
                }
            }
        }
        if home {
            if let Err(panic) = catch_panic(|| (self.on_home)()) {
                self.log
                    .error_with("home button handler failed", panic_text(panic.as_ref()));
            }
        }
    }

    /// With a hold time nothing new arrives while the combo is held, so a timer checks again when it is due.
    fn schedule_hold(self: &Arc<Self>, state: &mut State) {
        state.hold_timer.clear();
        let Some(due) = state.matcher.pending_until() else {
            return;
        };
        if state.disposed {
            return;
        }
        let delay = (due - (self.now)()).max(0) as u64;
        self.set_timer(state, hold_timer_slot, delay, |me| {
            let pads = me.pad_reader.pads();
            me.feed(&pads);
        });
    }

    fn on_pads(self: &Arc<Self>, pads: &[PadInfo]) {
        let (event, rejected): (Option<ComboCaptureEvent>, Option<String>) = {
            let mut state = self.state.lock();
            match state.capture.as_mut() {
                Some(capture) => {
                    let event = capture.feed(pads);
                    let mut rejected = None;
                    if capture.finished() {
                        rejected = capture.rejected().map(str::to_string);
                        state.capture = None;
                    }
                    (event, rejected)
                }
                None => (None, None),
            }
        };
        if let Some(event) = event {
            self.events.emit(PlayOutEvent::HomeCapture(event));
        }
        if let Some(rejected) = rejected {
            self.log
                .info(format!("home combo capture rejected: {rejected}"));
        }
        self.feed(pads);
        self.emit_status();
    }

    // --- overrides -----------------------------------------------------------------------------------------------

    fn reconcile(self: &Arc<Self>) -> Queue {
        let mut state = self.state.lock();
        if state.reconciling {
            // PORT-NOTE: the running pass may have read the settings already and be about to end (it runs on
            // another thread here), so it is told to look again.
            state.reconcile_again = true;
            return state.queue.clone();
        }
        state.reconciling = true;
        let previous = state.queue.clone();
        let me = Arc::clone(self);
        let next: Queue = async move {
            previous.await;
            // A failure ends this pass only: the changes queued after it still run.
            let passed = catch_panic_async(me.reconcile_pass()).await;
            if let Err(panic) = passed {
                me.state.lock().reconciling = false;
                me.log
                    .error_with("home button overrides failed", panic_text(panic.as_ref()));
            }
        }
        .boxed()
        .shared();
        state.queue = next.clone();
        // Driven here, so it runs whether or not anyone waits for idle().
        let _ = self.spawn(&state, next.clone());
        next
    }

    /// One pass; `reconciling` is false again when it returns.
    async fn reconcile_pass(self: &Arc<Self>) {
        // A Steam change that waited for a game is not tried again in this pass (the retry timer runs it later);
        // without this the loop would re-run it back to back for the whole game.
        let mut steam_busy = false;
        // Likewise a failed Game Bar restore waits for its retry timer.
        let mut game_bar_failed = false;
        // Loop: settings may change again while Steam closes.
        loop {
            let (settled_steam, settled_game_bar) = {
                let mut state = self.state.lock();
                if state.disposed {
                    state.reconciling = false;
                    return;
                }
                state.reconcile_again = false;
                (state.settled_steam, state.settled_game_bar)
            };
            let want = self.wants();
            if Some(want.steam) != settled_steam && !steam_busy {
                self.state.lock().settled_steam = Some(want.steam);
                let pending = |message: String| -> OnPending {
                    let me = Arc::clone(self);
                    Arc::new(move || {
                        me.state.lock().steam_status = OverrideStatus {
                            state: OverrideStatusState::Pending,
                            message: Some(message.clone()),
                        };
                        me.emit_status();
                    })
                };
                let status = if want.steam {
                    self.steam
                        .apply(Some(pending(t_main("mainApp.steamGuide.closingOff", None))))
                        .await
                } else {
                    self.steam
                        .restore(Some(pending(t_main(
                            "mainApp.steamGuide.closingRestore",
                            None,
                        ))))
                        .await
                };
                let busy = status.state == OverrideStatusState::Pending
                    && status.message.as_deref().is_some_and(is_steam_busy_message);
                {
                    let mut state = self.state.lock();
                    state.steam_status = status;
                    if busy {
                        // A game was running: nothing changed; try again in a while.
                        state.settled_steam = None;
                        steam_busy = true;
                        self.set_timer(
                            &mut state,
                            steam_retry_slot,
                            self.steam_retry_ms.unwrap_or(60_000),
                            |me| {
                                me.reconcile();
                            },
                        );
                    }
                }
                self.emit_status();
            } else if Some(want.game_bar) != settled_game_bar && !game_bar_failed {
                {
                    let mut state = self.state.lock();
                    state.settled_game_bar = Some(want.game_bar);
                    state.game_bar_retry.clear();
                }
                let status = if want.game_bar {
                    self.game_bar.apply().await
                } else {
                    self.game_bar.restore().await
                };
                {
                    let mut state = self.state.lock();
                    let restore_failed =
                        !want.game_bar && status.state == OverrideStatusState::Error;
                    state.game_bar_status = status;
                    if restore_failed {
                        // Game Bar must come back for games started elsewhere: try the restore again in a while
                        // (backing off), until it works or a session wants the override on again.
                        state.settled_game_bar = None;
                        game_bar_failed = true;
                        let delay = self
                            .game_bar_retry_ms
                            .unwrap_or(60_000)
                            .saturating_mul(1u64 << state.game_bar_failures.min(3));
                        state.game_bar_failures += 1;
                        if !state.disposed {
                            self.set_timer(&mut state, game_bar_retry_slot, delay, |me| {
                                me.reconcile();
                            });
                        }
                    } else {
                        state.game_bar_failures = 0;
                    }
                }
                self.emit_status();
            } else {
                let mut state = self.state.lock();
                if !state.reconcile_again {
                    state.reconciling = false;
                    return;
                }
            }
        }
    }

    async fn check_winhanced(self: &Arc<Self>) {
        let detected = crate::main_process::caught(detect_winhanced(self.io.as_ref())).await;
        let winhanced = match detected {
            Ok(winhanced) => winhanced,
            Err(err) => {
                self.log.warn_with("Winhanced check failed", &err);
                None
            }
        };
        self.state.lock().winhanced = winhanced;
        self.emit_status();
    }

    /// New matchers for the settings as they are, seeded with the pads as they are.
    fn renew_matchers(self: &Arc<Self>, settings: &Settings, key: String) {
        let pads = self.pad_reader.pads();
        let matcher = new_matcher(settings, &pads, &self.now);
        let keyboard_matcher = new_keyboard_matcher(settings, &pads, &self.now);
        let mut state = self.state.lock();
        state.combo_key = key;
        state.matcher = matcher;
        state.keyboard_matcher = keyboard_matcher;
        self.schedule_hold(&mut state);
    }

    fn on_settings(self: &Arc<Self>) {
        let settings = self.settings.get();
        let key = matcher_key_of(&settings);
        let changed = key != self.state.lock().combo_key;
        if changed {
            self.renew_matchers(&settings, key);
        }
        let want = self.wants();
        let unsettled = {
            let state = self.state.lock();
            Some(want.steam) != state.settled_steam || Some(want.game_bar) != state.settled_game_bar
        };
        if unsettled {
            self.reconcile();
        }
        self.emit_status();
    }
}

impl HomeButtonService {
    /// Subscribe and bring the overrides in line with the settings. Once; later calls do nothing.
    pub fn start(&self) {
        let inner = &self.inner;
        {
            let mut state = inner.state.lock();
            if state.started || state.disposed {
                return;
            }
            state.started = true;
            if let Ok(runtime) = Handle::try_current() {
                state.runtime = Some(runtime);
            }
        }
        let me = Arc::clone(inner);
        let off_pads = inner
            .pad_reader
            .on_pads(Arc::new(move |pads: &[PadInfo]| me.on_pads(pads)));
        let me = Arc::clone(inner);
        let off_status = inner
            .pad_reader
            .on_status(Arc::new(move |_: &HomeButtonStatusReader| me.emit_status()));
        let me = Arc::clone(inner);
        let off_settings = inner
            .settings
            .on_change(Arc::new(move |_: &Settings| me.on_settings()));
        inner
            .state
            .lock()
            .unsubscribers
            .extend([off_pads, off_status, off_settings]);

        let settings = inner.settings.get();
        let key = matcher_key_of(&settings);
        inner.renew_matchers(&settings, key);
        inner.emit_status();
        // Steam left closed by a PlayOut that quit or crashed mid-change is started first (before apply sees its
        // files already changed and returns without starting it).
        {
            let mut state = inner.state.lock();
            let previous = state.queue.clone();
            let (steam, log) = (Arc::clone(&inner.steam), inner.log.clone());
            let next: Queue = async move {
                previous.await;
                let recovered = catch_panic_async(steam.recover()).await;
                if let Err(panic) = recovered {
                    log.warn_with("Steam restart check failed", panic_text(panic.as_ref()));
                }
            }
            .boxed()
            .shared();
            state.queue = next.clone();
            let _ = inner.spawn(&state, next);
        }
        inner.reconcile();
        {
            let state = inner.state.lock();
            let me = Arc::clone(inner);
            let _ = inner.spawn(&state, async move { me.check_winhanced().await });
        }
        let every = inner.winhanced_check_ms.unwrap_or(60_000);
        if every > 0 {
            let mut state = inner.state.lock();
            state.winhanced_timer.clear();
            let me = Arc::clone(inner);
            // setInterval: a check every `every` ms, none of them waited for.
            let handle = inner.spawn(&state, async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(every)).await;
                    let checker = Arc::clone(&me);
                    tokio::spawn(async move { checker.check_winhanced().await });
                }
            });
            state.winhanced_timer.handle = handle;
        }
    }

    pub fn status(&self) -> HomeButtonStatus {
        self.inner.status()
    }

    /// Record a new combo: 'home:capture' events until every button is released. The combo does not fire
    /// meanwhile.
    pub fn start_capture(&self) {
        let pads = self.inner.pad_reader.pads();
        let mut capture = create_combo_capture();
        // Pads holding buttons now are ignored until released (the press that started the capture).
        capture.feed(&pads);
        self.inner.state.lock().capture = Some(capture);
        self.inner
            .events
            .emit(PlayOutEvent::HomeCapture(ComboCaptureEvent {
                held: Vec::new(),
                done: None,
            }));
    }

    pub fn stop_capture(&self) {
        self.inner.state.lock().capture = None;
    }

    /// A session started or ended: the Game Bar override follows it.
    pub fn session_changed(&self) {
        {
            let state = self.inner.state.lock();
            if !state.started || state.disposed {
                return;
            }
        }
        let want = self.inner.wants();
        let unsettled = Some(want.game_bar) != self.inner.state.lock().settled_game_bar;
        if unsettled {
            self.inner.reconcile();
        }
    }

    /// Resolves when the override changes queued so far are done (tests; quitting).
    pub fn idle(&self) -> impl Future<Output = ()> + Send + 'static {
        self.inner.state.lock().queue.clone()
    }

    pub fn dispose(&self) {
        let unsubscribers = {
            let mut state = self.inner.state.lock();
            state.disposed = true;
            state.hold_timer.clear();
            state.winhanced_timer.clear();
            state.steam_retry.clear();
            state.game_bar_retry.clear();
            state.capture = None;
            std::mem::take(&mut state.unsubscribers)
        };
        for off in unsubscribers {
            off();
        }
    }
}
