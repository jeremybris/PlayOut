use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::overlay::PadButton::{Guide, Lb, Ls, Menu, Rb, Rs, View, A, X};
use playout_shared::overlay::{
    mask_of, ComboCaptureEvent, HomeButtonStatus, HomeButtonStatusReader,
    HomeButtonStatusReaderState, OverrideStatus, OverrideStatusState, PadButton, PadInfo,
};
use playout_shared::types::{InputSettings, PlayOutEvent, Settings};

use super::game_bar::GameBarOverride;
use super::service::{
    create_home_button_service, wants_of, HomeButtonEvents, HomeButtonPadReader,
    HomeButtonServiceDeps, HomeButtonSettings, Wants, HOME_DEBOUNCE_MS,
};
use super::steam_guide::{OnPending, SteamGuideOverride, STEAM_BUSY_MESSAGE};
use super::testing::{create_fake_windows, silent_log, FakeWindows};

fn pad(id: &str, buttons: &[PadButton]) -> PadInfo {
    PadInfo {
        id: id.to_string(),
        name: format!("Pad {id}"),
        buttons: mask_of(buttons),
        axes: None,
        triggers: None,
    }
}

fn status(state: OverrideStatusState, message: Option<&str>) -> OverrideStatus {
    OverrideStatus {
        state,
        message: message.map(str::to_string),
    }
}

/// A set of listeners (TypeScript's `Set<listener>`), with the unsubscribe each `add` gives back.
struct Listeners<T: ?Sized> {
    next: AtomicU64,
    list: Arc<Mutex<Vec<(u64, Arc<T>)>>>,
}

impl<T: ?Sized + Send + Sync + 'static> Listeners<T> {
    fn new() -> Self {
        Listeners {
            next: AtomicU64::new(0),
            list: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn add(&self, listener: Arc<T>) -> Unsubscribe {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        self.list.lock().push((id, listener));
        let list = Arc::clone(&self.list);
        Box::new(move || list.lock().retain(|(other, _)| *other != id))
    }

    /// The listeners now, to call outside the lock.
    fn all(&self) -> Vec<Arc<T>> {
        self.list
            .lock()
            .iter()
            .map(|(_, l)| Arc::clone(l))
            .collect()
    }

    fn len(&self) -> usize {
        self.list.lock().len()
    }
}

struct FakeSettings {
    settings: Mutex<Settings>,
    listeners: Listeners<dyn Fn(&Settings) + Send + Sync>,
}

impl HomeButtonSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.settings.lock().clone()
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        self.listeners.add(listener)
    }
}

struct FakePadReader {
    pads: Mutex<Vec<PadInfo>>,
    pad_listeners: Listeners<dyn Fn(&[PadInfo]) + Send + Sync>,
    reader: Mutex<HomeButtonStatusReader>,
    status_listeners: Listeners<dyn Fn(&HomeButtonStatusReader) + Send + Sync>,
}

impl HomeButtonPadReader for FakePadReader {
    fn pads(&self) -> Vec<PadInfo> {
        self.pads.lock().clone()
    }

    fn on_pads(&self, listener: Arc<dyn Fn(&[PadInfo]) + Send + Sync>) -> Unsubscribe {
        self.pad_listeners.add(listener)
    }

    fn status(&self) -> HomeButtonStatusReader {
        self.reader.lock().clone()
    }

    fn on_status(
        &self,
        listener: Arc<dyn Fn(&HomeButtonStatusReader) + Send + Sync>,
    ) -> Unsubscribe {
        self.status_listeners.add(listener)
    }
}

#[derive(Default)]
struct FakeEvents {
    emitted: Mutex<Vec<PlayOutEvent>>,
}

impl HomeButtonEvents for FakeEvents {
    fn emit(&self, event: PlayOutEvent) {
        self.emitted.lock().push(event);
    }
}

#[derive(Default)]
struct FakeSteam {
    calls: Mutex<Vec<String>>,
    busy: AtomicBool,
    hold: AtomicBool,
    release: tokio::sync::Notify,
}

impl FakeSteam {
    fn busy_status() -> OverrideStatus {
        status(
            OverrideStatusState::Pending,
            Some(STEAM_BUSY_MESSAGE.as_str()),
        )
    }
}

#[async_trait]
impl SteamGuideOverride for FakeSteam {
    async fn apply(&self, on_pending: Option<OnPending>) -> OverrideStatus {
        self.calls.lock().push("apply".to_string());
        if self.busy.load(Ordering::SeqCst) {
            return Self::busy_status();
        }
        if self.hold.load(Ordering::SeqCst) {
            if let Some(on_pending) = on_pending {
                on_pending();
            }
            self.release.notified().await;
        }
        status(OverrideStatusState::Applied, None)
    }

    async fn restore(&self, _on_pending: Option<OnPending>) -> OverrideStatus {
        self.calls.lock().push("restore".to_string());
        if self.busy.load(Ordering::SeqCst) {
            return Self::busy_status();
        }
        status(OverrideStatusState::Off, None)
    }

    async fn recover(&self) {
        self.calls.lock().push("recover".to_string());
    }
}

#[derive(Default)]
struct FakeGameBar {
    calls: Mutex<Vec<String>>,
    restore_fails: AtomicBool,
    apply_panics: AtomicBool,
}

#[async_trait]
impl GameBarOverride for FakeGameBar {
    async fn apply(&self) -> OverrideStatus {
        self.calls.lock().push("apply".to_string());
        if self.apply_panics.load(Ordering::SeqCst) {
            panic!("the fake Game Bar override failed");
        }
        status(OverrideStatusState::Already, None)
    }

    async fn restore(&self) -> OverrideStatus {
        self.calls.lock().push("restore".to_string());
        if self.restore_fails.load(Ordering::SeqCst) {
            return status(OverrideStatusState::Error, Some("reg add failed"));
        }
        status(OverrideStatusState::Off, None)
    }
}

struct Fakes {
    deps: HomeButtonServiceDeps,
    w: FakeWindows,
    settings: Arc<FakeSettings>,
    pad_reader: Arc<FakePadReader>,
    events: Arc<FakeEvents>,
    steam: Arc<FakeSteam>,
    game_bar: Arc<FakeGameBar>,
    on_home: Arc<AtomicUsize>,
    /// Added to the clock (works with paused time too).
    clock_offset: Arc<AtomicI64>,
}

/// `createFakes(input)`: `input` changes the default input settings.
fn create_fakes(input: impl FnOnce(&mut InputSettings)) -> Fakes {
    let mut settings = default_settings();
    input(&mut settings.input);
    let settings = Arc::new(FakeSettings {
        settings: Mutex::new(settings),
        listeners: Listeners::new(),
    });
    let pad_reader = Arc::new(FakePadReader {
        pads: Mutex::new(Vec::new()),
        pad_listeners: Listeners::new(),
        reader: Mutex::new(HomeButtonStatusReader {
            state: HomeButtonStatusReaderState::Running,
            message: None,
        }),
        status_listeners: Listeners::new(),
    });
    let events = Arc::new(FakeEvents::default());
    let steam = Arc::new(FakeSteam::default());
    let game_bar = Arc::new(FakeGameBar::default());
    let on_home = Arc::new(AtomicUsize::new(0));
    let w = create_fake_windows();
    let clock_offset = Arc::new(AtomicI64::new(0));

    let home_calls = Arc::clone(&on_home);
    let mut deps = HomeButtonServiceDeps::new(
        settings.clone(),
        pad_reader.clone(),
        events.clone(),
        silent_log(),
        "C:\\data\\home-button",
        Arc::new(move || {
            home_calls.fetch_add(1, Ordering::SeqCst);
        }),
    );
    deps.io = Some(Arc::clone(&w.io));
    deps.steam = Some(steam.clone());
    deps.game_bar = Some(game_bar.clone());
    deps.winhanced_check_ms = Some(0);
    // `Date.now() + clockOffset`: the runtime's clock (which a paused test advances), from 1000 on.
    let (started, offset) = (tokio::time::Instant::now(), Arc::clone(&clock_offset));
    deps.now = Some(Arc::new(move || {
        1000 + started.elapsed().as_millis() as i64 + offset.load(Ordering::SeqCst)
    }));

    Fakes {
        deps,
        w,
        settings,
        pad_reader,
        events,
        steam,
        game_bar,
        on_home,
        clock_offset,
    }
}

fn defaults(_: &mut InputSettings) {}

impl Fakes {
    fn home_calls(&self) -> usize {
        self.on_home.load(Ordering::SeqCst)
    }

    fn steam_calls(&self) -> Vec<String> {
        self.steam.calls.lock().clone()
    }

    fn game_bar_calls(&self) -> Vec<String> {
        self.game_bar.calls.lock().clone()
    }

    fn advance(&self, ms: i64) {
        self.clock_offset.fetch_add(ms, Ordering::SeqCst);
    }

    fn steam_busy(&self, on: bool) {
        self.steam.busy.store(on, Ordering::SeqCst);
    }

    fn game_bar_restore_fails(&self, on: bool) {
        self.game_bar.restore_fails.store(on, Ordering::SeqCst);
    }

    fn hold_steam(&self, on: bool) {
        self.steam.hold.store(on, Ordering::SeqCst);
    }

    fn release_steam(&self) {
        self.steam.release.notify_one();
    }

    fn set_pads(&self, next: Vec<PadInfo>) {
        *self.pad_reader.pads.lock() = next.clone();
        for l in self.pad_reader.pad_listeners.all() {
            l(&next);
        }
    }

    fn set_reader(&self, next: HomeButtonStatusReader) {
        *self.pad_reader.reader.lock() = next.clone();
        for l in self.pad_reader.status_listeners.all() {
            l(&next);
        }
    }

    fn set_input(&self, patch: impl FnOnce(&mut InputSettings)) {
        let settings = {
            let mut settings = self.settings.settings.lock();
            patch(&mut settings.input);
            settings.clone()
        };
        for l in self.settings.listeners.all() {
            l(&settings);
        }
    }

    fn statuses(&self) -> Vec<HomeButtonStatus> {
        self.events
            .emitted
            .lock()
            .iter()
            .filter_map(|e| match e {
                PlayOutEvent::HomeStatus(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn captures(&self) -> Vec<ComboCaptureEvent> {
        self.events
            .emitted
            .lock()
            .iter()
            .filter_map(|e| match e {
                PlayOutEvent::HomeCapture(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    fn listener_count(&self) -> usize {
        self.pad_reader.pad_listeners.len()
            + self.pad_reader.status_listeners.len()
            + self.settings.listeners.len()
    }
}

fn calls(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn held(buttons: &[PadButton]) -> ComboCaptureEvent {
    ComboCaptureEvent {
        held: buttons.to_vec(),
        done: None,
    }
}

/// Let what is ready run (the tasks the service started).
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// `vi.advanceTimersByTimeAsync(ms)` on a paused clock: in small steps, so a timer set by one that fired inside the
/// span still fires at its own time.
async fn advance_timers(ms: u64) {
    settle().await;
    let step = if ms <= 5_000 { 1 } else { 50 };
    let mut left = ms;
    while left > 0 {
        let by = step.min(left);
        tokio::time::advance(Duration::from_millis(by)).await;
        left -= by;
        settle().await;
    }
}

/// `vi.waitFor`: lets the background work run until `check` holds.
async fn wait_for(mut check: impl FnMut() -> bool) {
    for _ in 0..100_000 {
        if check() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the condition never held");
}

// --- wantsOf -------------------------------------------------------------------------------------------------------

#[test]
fn wants_the_steam_override_only_with_a_guide_combo_and_game_bar_off_whenever_the_home_button_is_on(
) {
    let s = default_settings();
    let wants = |steam, game_bar| Wants { steam, game_bar };
    let with = |patch: fn(&mut InputSettings)| {
        let mut changed = s.clone();
        patch(&mut changed.input);
        changed
    };
    assert_eq!(wants_of(&s, None), wants(true, true));
    assert_eq!(
        wants_of(&with(|i| i.home_combo = vec![View, Menu]), None),
        wants(false, true)
    );
    assert_eq!(
        wants_of(&with(|i| i.home_button_enabled = false), None),
        wants(false, false)
    );
    assert_eq!(
        wants_of(&with(|i| i.home_override_steam = false), None),
        wants(false, true)
    );
    // Outside a PlayOut session Game Bar stays the user's own; Steam's override stays as set.
    assert_eq!(wants_of(&s, Some(false)), wants(true, false));
}

// --- home button service: Game Bar during sessions only ----------------------------------------------------------------

#[tokio::test]
async fn turns_game_bar_off_when_a_session_starts_and_puts_it_back_when_it_ends_steam_is_not_touched(
) {
    let f = create_fakes(defaults);
    let session = Arc::new(AtomicBool::new(false));
    let mut deps = f.deps.clone();
    let in_session = Arc::clone(&session);
    deps.in_session = Some(Arc::new(move || in_session.load(Ordering::SeqCst)));
    let service = create_home_button_service(deps);
    service.start();
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["restore"]));
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    session.store(true, Ordering::SeqCst);
    service.session_changed();
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["restore", "apply"]));
    session.store(false, Ordering::SeqCst);
    service.session_changed();
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["restore", "apply", "restore"]));
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    service.dispose();
}

#[tokio::test(start_paused = true)]
async fn a_failed_restore_after_a_session_is_tried_again_backing_off_until_it_works() {
    let f = create_fakes(defaults);
    let session = Arc::new(AtomicBool::new(true));
    let mut deps = f.deps.clone();
    let in_session = Arc::clone(&session);
    deps.in_session = Some(Arc::new(move || in_session.load(Ordering::SeqCst)));
    deps.game_bar_retry_ms = Some(1_000);
    let service = create_home_button_service(deps);
    service.start();
    advance_timers(0).await;
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["apply"]));
    f.game_bar_restore_fails(true);
    session.store(false, Ordering::SeqCst);
    service.session_changed();
    advance_timers(0).await;
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["apply", "restore"]));
    assert_eq!(service.status().game_bar.state, OverrideStatusState::Error);
    advance_timers(1_000).await;
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["apply", "restore", "restore"]));
    // Backing off: the next try waits twice as long.
    advance_timers(1_000).await;
    assert_eq!(f.game_bar_calls().len(), 3);
    f.game_bar_restore_fails(false);
    advance_timers(1_000).await;
    service.idle().await;
    assert_eq!(
        f.game_bar_calls(),
        calls(&["apply", "restore", "restore", "restore"])
    );
    assert_eq!(service.status().game_bar.state, OverrideStatusState::Off);
    advance_timers(60_000).await;
    assert_eq!(f.game_bar_calls().len(), 4);
    service.dispose();
}

#[tokio::test(start_paused = true)]
async fn a_session_starting_while_a_restore_waits_to_be_retried_turns_the_override_back_on_and_stops_the_retry(
) {
    let f = create_fakes(defaults);
    let session = Arc::new(AtomicBool::new(false));
    f.game_bar_restore_fails(true);
    let mut deps = f.deps.clone();
    let in_session = Arc::clone(&session);
    deps.in_session = Some(Arc::new(move || in_session.load(Ordering::SeqCst)));
    deps.game_bar_retry_ms = Some(1_000);
    let service = create_home_button_service(deps);
    service.start();
    advance_timers(0).await;
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["restore"]));
    session.store(true, Ordering::SeqCst);
    service.session_changed();
    advance_timers(0).await;
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["restore", "apply"]));
    advance_timers(10_000).await;
    assert_eq!(f.game_bar_calls(), calls(&["restore", "apply"]));
    service.dispose();
}

// --- home button service -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn calls_on_home_when_the_combo_is_pressed() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    f.set_pads(vec![pad("xinput:0", &[])]);
    f.set_pads(vec![pad("xinput:0", &[Guide])]);
    f.set_pads(vec![pad("xinput:0", &[Guide])]);
    assert_eq!(f.home_calls(), 1);
    f.advance(HOME_DEBOUNCE_MS);
    f.set_pads(vec![pad("xinput:0", &[])]);
    f.set_pads(vec![pad("xinput:0", &[Guide])]);
    assert_eq!(f.home_calls(), 2);
    service.dispose();
}

#[tokio::test]
async fn opens_the_on_screen_keyboard_on_its_buttons_none_by_default_also_with_the_home_button_off()
{
    let f = create_fakes(|i| i.home_button_enabled = false);
    let on_keyboard = Arc::new(AtomicUsize::new(0));
    let mut deps = f.deps.clone();
    let keyboard_calls = Arc::clone(&on_keyboard);
    deps.on_keyboard = Some(Arc::new(move || {
        keyboard_calls.fetch_add(1, Ordering::SeqCst);
    }));
    let service = create_home_button_service(deps);
    service.start();
    // Not set: L3 + R3 does nothing.
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Ls, Rs])]);
    assert_eq!(on_keyboard.load(Ordering::SeqCst), 0);
    f.set_input(|i| i.keyboard_combo = vec![Ls, Rs]);
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Ls, Rs])]);
    f.set_pads(vec![pad("p", &[Ls, Rs])]);
    assert_eq!(on_keyboard.load(Ordering::SeqCst), 1);
    assert_eq!(f.home_calls(), 0);
    // Cleared: nothing again.
    f.set_input(|i| i.keyboard_combo = vec![]);
    f.advance(HOME_DEBOUNCE_MS);
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Ls, Rs])]);
    assert_eq!(on_keyboard.load(Ordering::SeqCst), 1);
    service.dispose();
}

#[tokio::test]
async fn does_nothing_while_the_home_button_is_off_and_follows_a_new_combo() {
    let f = create_fakes(|i| i.home_button_enabled = false);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Guide])]);
    assert_eq!(f.home_calls(), 0);
    f.set_input(|i| {
        i.home_button_enabled = true;
        i.home_combo = vec![Lb, Rb];
    });
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Guide])]);
    assert_eq!(f.home_calls(), 0);
    f.set_pads(vec![pad("p", &[Lb, Rb])]);
    assert_eq!(f.home_calls(), 1);
    service.dispose();
}

#[tokio::test]
async fn does_not_fire_for_buttons_already_held_when_the_combo_changes() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    f.set_pads(vec![pad("p", &[Lb, Rb])]);
    f.set_input(|i| i.home_combo = vec![Lb, Rb]);
    f.set_pads(vec![pad("p", &[Lb, Rb, A])]);
    assert_eq!(f.home_calls(), 0);
    service.dispose();
}

#[tokio::test(start_paused = true)]
async fn waits_for_the_hold_time_with_a_timer() {
    let f = create_fakes(|i| i.home_hold_ms = 400);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Guide])]);
    advance_timers(399).await;
    assert_eq!(f.home_calls(), 0);
    advance_timers(1).await;
    assert_eq!(f.home_calls(), 1);

    // Released early: no fire.
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Guide])]);
    advance_timers(200).await;
    f.set_pads(vec![pad("p", &[])]);
    advance_timers(1000).await;
    assert_eq!(f.home_calls(), 1);
    service.dispose();
}

#[tokio::test]
async fn records_a_combo_without_opening_the_overlay_then_works_again() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    // The A press that started the capture is still held.
    f.set_pads(vec![pad("p", &[A])]);
    service.start_capture();
    assert_eq!(f.captures(), vec![held(&[])]);
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Guide])]);
    f.set_pads(vec![pad("p", &[Guide, Lb])]);
    f.set_pads(vec![pad("p", &[])]);
    assert_eq!(
        f.captures(),
        vec![
            held(&[]),
            held(&[Guide]),
            held(&[Lb, Guide]),
            ComboCaptureEvent {
                held: vec![Lb, Guide],
                done: Some(vec![Lb, Guide]),
            },
        ]
    );
    assert_eq!(f.home_calls(), 0);
    // Capture over: the old combo fires again.
    f.set_pads(vec![pad("p", &[Guide])]);
    assert_eq!(f.home_calls(), 1);
    service.dispose();
}

#[tokio::test]
async fn stop_capture_ends_a_capture_early() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    f.set_pads(vec![pad("p", &[])]);
    service.start_capture();
    f.set_pads(vec![pad("p", &[X])]);
    service.stop_capture();
    f.set_pads(vec![pad("p", &[])]);
    assert!(!f.captures().iter().any(|c| c.done.is_some()));
    f.set_pads(vec![pad("p", &[Guide])]);
    assert_eq!(f.home_calls(), 1);
    service.dispose();
}

#[tokio::test]
async fn applies_both_overrides_at_start_once() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    service.start();
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    assert_eq!(f.game_bar_calls(), calls(&["apply"]));
    let now = service.status();
    assert!(now.enabled);
    assert_eq!(now.steam.state, OverrideStatusState::Applied);
    assert_eq!(now.game_bar.state, OverrideStatusState::Already);
    // Unrelated settings changes do not run them again.
    f.set_input(|i| i.deadzone = 0.3);
    f.set_input(|i| i.home_hold_ms = 200);
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    service.dispose();
}

#[tokio::test]
async fn restores_when_the_combo_stops_using_guide_or_an_override_is_turned_off() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    service.idle().await;
    f.set_input(|i| i.home_override_game_bar = false);
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["apply", "restore"]));
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    f.set_input(|i| i.home_combo = vec![View, Menu]);
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply", "restore"]));
    let now = service.status();
    assert_eq!(now.steam.state, OverrideStatusState::Off);
    assert_eq!(now.game_bar.state, OverrideStatusState::Off);
    service.dispose();
}

#[tokio::test]
async fn restores_leftovers_at_start_when_the_overrides_are_not_wanted() {
    let f = create_fakes(|i| i.home_button_enabled = false);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "restore"]));
    assert_eq!(f.game_bar_calls(), calls(&["restore"]));
    service.dispose();
}

#[tokio::test]
async fn serializes_shows_pending_while_steam_closes_and_follows_the_latest_setting() {
    let f = create_fakes(defaults);
    f.hold_steam(true);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    wait_for(|| service.status().steam.state == OverrideStatusState::Pending).await;
    assert!(service
        .status()
        .steam
        .message
        .unwrap_or_default()
        .contains("Closing Steam"));
    // Turned off and on and off again while Steam closes: one restore after the apply, nothing in parallel.
    f.set_input(|i| i.home_override_steam = false);
    f.set_input(|i| i.home_override_steam = true);
    f.set_input(|i| i.home_override_steam = false);
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    f.release_steam();
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply", "restore"]));
    assert_eq!(f.game_bar_calls(), calls(&["apply"]));
    assert!(f
        .statuses()
        .iter()
        .any(|s| s.steam.state == OverrideStatusState::Pending));
    assert_eq!(service.status().steam.state, OverrideStatusState::Off);
    service.dispose();
}

#[tokio::test]
async fn emits_status_on_reader_and_pad_set_changes_not_on_every_button_press() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    let n0 = f.statuses().len();
    f.set_pads(vec![pad("xinput:0", &[])]);
    assert_eq!(f.statuses().len(), n0 + 1);
    f.set_pads(vec![pad("xinput:0", &[A])]);
    f.set_pads(vec![pad("xinput:0", &[])]);
    assert_eq!(f.statuses().len(), n0 + 1);
    let unavailable = HomeButtonStatusReader {
        state: HomeButtonStatusReaderState::Unavailable,
        message: Some("no powershell".to_string()),
    };
    f.set_reader(unavailable.clone());
    assert_eq!(
        f.statuses().last().map(|s| s.reader.clone()),
        Some(unavailable)
    );
    service.dispose();
}

#[tokio::test]
async fn reports_a_winhanced_clash_for_a_view_menu_combo() {
    let f = create_fakes(|i| i.home_combo = vec![View, Menu]);
    f.w.processes.lock().insert("WHService.exe".to_string());
    f.w.set_text(
        "C:\\Users\\u\\AppData\\Local\\Winhanced\\appsettings.json",
        "{\"StartSelectOpensGameBar\":true}",
    );
    let service = create_home_button_service(f.deps.clone());
    service.start();
    wait_for(|| {
        service
            .status()
            .clash
            .is_some_and(|clash| clash.contains("View + Menu"))
    })
    .await;
    f.set_input(|i| i.home_combo = vec![Guide]);
    assert_eq!(service.status().clash, None);
    assert_eq!(f.statuses().last().and_then(|s| s.clash.clone()), None);
    service.dispose();
}

#[tokio::test]
async fn unsubscribes_on_dispose() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    assert_eq!(f.listener_count(), 3);
    service.dispose();
    assert_eq!(f.listener_count(), 0);
}

#[tokio::test]
async fn fires_once_when_one_controller_is_seen_as_both_an_xinput_and_an_sdl_pad() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    f.set_pads(vec![pad("xinput:0", &[]), pad("sdl:3", &[])]);
    // The Guide press reaches XInput first, SDL one poll later.
    f.set_pads(vec![pad("xinput:0", &[Guide]), pad("sdl:3", &[])]);
    f.advance(16);
    f.set_pads(vec![pad("xinput:0", &[Guide]), pad("sdl:3", &[Guide])]);
    assert_eq!(f.home_calls(), 1);
    // Released on both and pressed again after the window: fires again.
    f.set_pads(vec![pad("xinput:0", &[]), pad("sdl:3", &[])]);
    f.advance(HOME_DEBOUNCE_MS);
    f.set_pads(vec![pad("xinput:0", &[Guide]), pad("sdl:3", &[Guide])]);
    assert_eq!(f.home_calls(), 2);
    service.dispose();
}

#[tokio::test(start_paused = true)]
async fn a_steam_change_that_waits_for_a_game_is_tried_once_per_pass_and_the_game_bar_is_still_applied(
) {
    let f = create_fakes(defaults);
    f.steam_busy(true);
    let mut deps = f.deps.clone();
    deps.steam_retry_ms = Some(60_000);
    let service = create_home_button_service(deps);
    service.start();
    advance_timers(0).await;
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    assert_eq!(f.game_bar_calls(), calls(&["apply"]));
    assert_eq!(
        service.status().steam,
        status(
            OverrideStatusState::Pending,
            Some(STEAM_BUSY_MESSAGE.as_str())
        )
    );
    // The retry timer runs the next pass: one more apply, then it waits again.
    advance_timers(60_000).await;
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply", "apply"]));
    assert_eq!(f.game_bar_calls(), calls(&["apply"]));
    // The game ended: the next retry applies it.
    f.steam_busy(false);
    advance_timers(60_000).await;
    service.idle().await;
    assert_eq!(
        f.steam_calls(),
        calls(&["recover", "apply", "apply", "apply"])
    );
    assert_eq!(service.status().steam.state, OverrideStatusState::Applied);
    advance_timers(120_000).await;
    assert_eq!(f.steam_calls().len(), 4);
    service.dispose();
}

#[tokio::test(start_paused = true)]
async fn a_busy_restore_override_turned_off_mid_game_does_not_spin_either() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    advance_timers(0).await;
    service.idle().await;
    f.steam_busy(true);
    f.set_input(|i| {
        i.home_override_steam = false;
        i.home_override_game_bar = false;
    });
    advance_timers(0).await;
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply", "restore"]));
    assert_eq!(f.game_bar_calls(), calls(&["apply", "restore"]));
    service.dispose();
}

#[tokio::test]
async fn checks_for_a_steam_left_closed_before_applying_the_overrides() {
    let f = create_fakes(defaults);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    service.idle().await;
    assert_eq!(f.steam_calls().first().map(String::as_str), Some("recover"));
    service.dispose();
}

// --- added: what the TypeScript's try/catch blocks did --------------------------------------------------------------

#[tokio::test]
async fn a_failing_override_change_does_not_stop_the_later_ones() {
    let f = create_fakes(defaults);
    f.game_bar.apply_panics.store(true, Ordering::SeqCst);
    let service = create_home_button_service(f.deps.clone());
    service.start();
    service.idle().await;
    assert_eq!(f.steam_calls(), calls(&["recover", "apply"]));
    assert_eq!(f.game_bar_calls(), calls(&["apply"]));
    f.set_input(|i| i.home_override_game_bar = false);
    service.idle().await;
    assert_eq!(f.game_bar_calls(), calls(&["apply", "restore"]));
    service.dispose();
}

#[tokio::test]
async fn a_failing_home_handler_does_not_stop_the_next_press() {
    let f = create_fakes(defaults);
    let mut deps = f.deps.clone();
    let home_calls = Arc::clone(&f.on_home);
    deps.on_home = Arc::new(move || {
        home_calls.fetch_add(1, Ordering::SeqCst);
        panic!("the home handler failed");
    });
    let service = create_home_button_service(deps);
    service.start();
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Guide])]);
    assert_eq!(f.home_calls(), 1);
    f.advance(HOME_DEBOUNCE_MS);
    f.set_pads(vec![pad("p", &[])]);
    f.set_pads(vec![pad("p", &[Guide])]);
    assert_eq!(f.home_calls(), 2);
    service.dispose();
}
