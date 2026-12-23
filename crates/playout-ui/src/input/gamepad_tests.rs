//! The tests of input/gamepad.test.ts. The page's frames and events are handed to the poller directly (the original
//! stubbed `requestAnimationFrame`, `window` and `document`), and the modules it calls are replaced.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use futures::channel::oneshot;
use futures::future::LocalBoxFuture;
use playout_shared::api::ApiResult;
use playout_shared::defaults::default_settings;
use playout_shared::overlay::{OverlayPadState, OverlayState, PadInfo};
use playout_shared::types::{InputSettings, PlayOutEvent, PlayOutEventName};

use super::actions::{Action, ActionSource};
use super::gamepad::*;
use super::overlay_pause::{pause_gamepad_while_overlay_open, OverlayStateSource};
use crate::dom::{DomEvent, Frame, GamepadButton, NodeRef};
use crate::react::Unsubscribe;
use crate::state::ui::InputMethod;
use crate::testing::{advance, settle, ui_test};

/// The mocked modules: what was asked of them.
struct Mock {
    dispatched: RefCell<Vec<Action>>,
    /// Actions `dispatchAction` answers false to (every other one is taken).
    declined: RefCell<Vec<Action>>,
    releases: Cell<u32>,
    scroll_box: NodeRef,
    targets_asked: Cell<u32>,
    scrolls: RefCell<Vec<(NodeRef, f64)>>,
    stick_x: RefCell<Vec<(f64, f64)>>,
}

impl GamepadCalls for Mock {
    fn dispatch_action(&self, action: Action, source: ActionSource) -> bool {
        assert_eq!(source, ActionSource::Gamepad);
        self.dispatched.borrow_mut().push(action);
        !self.declined.borrow().contains(&action)
    }
    fn release_enter(&self) {
        self.releases.set(self.releases.get() + 1);
    }
    fn stick_scroll_target(&self, found: FoundTarget) {
        self.targets_asked.set(self.targets_asked.get() + 1);
        found(Some(self.scroll_box));
    }
    fn stick_scroll(&self, target: NodeRef, deflection: f64, _ms: f64) {
        self.scrolls.borrow_mut().push((target, deflection));
    }
    fn dispatch_stick_x(&self, deflection: f64, ms: f64) -> bool {
        self.stick_x.borrow_mut().push((deflection, ms));
        true
    }
    fn input_settings(&self) -> InputSettings {
        default_settings().input
    }
    fn set_input_method(&self, _method: InputMethod) {}
}

impl Mock {
    /// Replace the modules of this window.
    fn install() -> Rc<Self> {
        let mock = Rc::new(Self {
            dispatched: RefCell::default(),
            declined: RefCell::default(),
            releases: Cell::default(),
            scroll_box: NodeRef::new(),
            targets_asked: Cell::default(),
            scrolls: RefCell::default(),
            stick_x: RefCell::default(),
        });
        CALLS.set(mock.clone());
        mock
    }

    fn dispatched(&self) -> Vec<Action> {
        self.dispatched.borrow().clone()
    }

    /// `vi.mocked(dispatchAction).mockClear()`.
    fn clear(&self) {
        self.dispatched.borrow_mut().clear();
    }
}

/// A window with one fake standard pad: `held` button indices are pressed, `axes` the sticks.
struct Page {
    mock: Rc<Mock>,
    clock: f64,
    held: HashSet<usize>,
    axes: [f64; 4],
    focused: bool,
    stop: Option<Unsubscribe>,
}

impl Page {
    /// `beforeEach`.
    fn open() -> Self {
        let mock = Mock::install();
        set_gamepad_paused(false);
        Self {
            mock,
            clock: 0.0,
            held: HashSet::new(),
            axes: [0.0; 4],
            focused: true,
            stop: Some(start_gamepad_polling()),
        }
    }

    /// Run one animation frame `ms` after the last.
    fn frame_after(&mut self, ms: f64) {
        self.clock += ms;
        let pad = Gamepad {
            index: 0,
            id: "Test pad".to_string(),
            mapping: "standard".to_string(),
            connected: true,
            axes: self.axes.to_vec(),
            buttons: (0..17)
                .map(|i| {
                    let pressed = self.held.contains(&i);
                    GamepadButton {
                        pressed,
                        value: if pressed { 1.0 } else { 0.0 },
                    }
                })
                .collect(),
            ..Gamepad::default()
        };
        on_frame(&Frame {
            now: self.clock,
            has_focus: self.focused,
            hidden: false,
            pads: vec![Some(pad)],
        });
    }

    fn frame(&mut self) {
        self.frame_after(16.0);
    }

    fn event(&self, hidden: bool) -> DomEvent {
        DomEvent {
            time_stamp: self.clock,
            has_focus: self.focused,
            hidden,
            ..DomEvent::default()
        }
    }

    fn dispatched(&self) -> Vec<Action> {
        self.mock.dispatched()
    }
}

impl Drop for Page {
    /// `afterEach`.
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
        set_gamepad_paused(false);
        set_gamepad_needs_focus(false);
    }
}

// describe('gamepad pause (the overlay open over PlayOut)')

#[test]
fn scrolls_the_menu_while_the_right_stick_is_held_when_no_screen_takes_its_up_down() {
    ui_test(async {
        let mut page = Page::open();
        *page.mock.declined.borrow_mut() = vec![
            Action::RsDown,
            Action::RsUp,
            Action::SectionPrev,
            Action::SectionNext,
        ];
        page.frame();
        page.axes[3] = 1.0;
        page.frame();
        page.frame();
        page.frame();
        assert_eq!(page.dispatched(), [Action::RsDown, Action::SectionNext]);
        assert_eq!(page.mock.targets_asked.get(), 1);
        assert_eq!(page.mock.scrolls.borrow().len(), 3);
        let scroll_box = page.mock.scroll_box;
        assert!(page
            .mock
            .scrolls
            .borrow()
            .iter()
            .all(|(el, deflection)| *el == scroll_box && *deflection > 0.0));
        // Let go: it stops.
        page.axes[3] = 0.0;
        page.frame();
        page.frame();
        assert_eq!(page.mock.scrolls.borrow().len(), 3);
        // Up scrolls up.
        page.axes[3] = -0.6;
        page.frame();
        assert!(page.mock.scrolls.borrow().last().unwrap().1 < 0.0);
    });
}

#[test]
fn leaves_the_right_stick_to_a_view_that_takes_it_no_scrolling() {
    ui_test(async {
        let mut page = Page::open();
        page.frame();
        page.axes[3] = 1.0;
        page.frame();
        page.frame();
        assert_eq!(page.dispatched(), [Action::RsDown]);
        assert!(page.mock.scrolls.borrow().is_empty());
    });
}

#[test]
fn the_right_stick_jumps_from_section_to_section_and_keeps_jumping_while_it_is_held() {
    ui_test(async {
        let mut page = Page::open();
        *page.mock.declined.borrow_mut() = vec![Action::RsDown, Action::RsUp];
        let input = default_settings().input;
        page.frame();
        page.axes[3] = 1.0;
        page.frame();
        assert_eq!(page.dispatched(), [Action::RsDown, Action::SectionNext]);
        // Nothing more until the repeat delay has passed, then one jump per 220 ms at most.
        page.mock.clear();
        page.frame_after(input.repeat_delay_ms as f64 - 20.0);
        assert_eq!(page.dispatched(), []);
        page.frame_after(20.0);
        assert_eq!(page.dispatched(), [Action::SectionNext]);
        page.frame_after(200.0);
        assert_eq!(page.dispatched(), [Action::SectionNext]);
        page.frame_after(20.0);
        assert_eq!(page.dispatched(), [Action::SectionNext; 2]);
        // At the last section the held stick stays put: it does not turn into scrolling.
        page.mock.declined.borrow_mut().push(Action::SectionNext);
        page.frame_after(1000.0);
        page.frame();
        assert!(page.mock.scrolls.borrow().is_empty());
        assert_eq!(page.mock.targets_asked.get(), 0);
        // Let go, then up: the previous section.
        page.mock.clear();
        page.axes[3] = 0.0;
        page.frame();
        page.axes[3] = -1.0;
        page.frame();
        assert_eq!(page.dispatched(), [Action::RsUp, Action::SectionPrev]);
    });
}

#[test]
fn a_section_jump_held_across_a_pause_does_not_go_on() {
    ui_test(async {
        let mut page = Page::open();
        *page.mock.declined.borrow_mut() = vec![Action::RsDown];
        page.frame();
        page.axes[3] = 1.0;
        page.frame();
        page.mock.clear();
        set_gamepad_paused(true);
        page.frame();
        set_gamepad_paused(false);
        page.frame_after(1000.0);
        page.frame_after(1000.0);
        assert_eq!(page.dispatched(), []);
    });
}

#[test]
fn the_d_pad_moves_exactly_like_the_left_stick() {
    ui_test(async {
        let directions = [
            (STANDARD_BUTTONS.up, 1, -1.0, Action::Up),
            (STANDARD_BUTTONS.down, 1, 1.0, Action::Down),
            (STANDARD_BUTTONS.left, 0, -1.0, Action::Left),
            (STANDARD_BUTTONS.right, 0, 1.0, Action::Right),
        ];
        for (button, axis, value, action) in directions {
            let mut moves = Vec::new();
            for dpad in [true, false] {
                let mut page = Page::open();
                page.frame();
                if dpad {
                    page.held.insert(button);
                } else {
                    page.axes[axis] = value;
                }
                for _ in 0..90 {
                    page.frame();
                }
                moves.push(page.dispatched());
            }
            assert_eq!(moves[0], moves[1]);
            assert!(moves[0].len() > 3);
            assert!(moves[0].iter().all(|moved| *moved == action));
        }
    });
}

#[test]
fn scrolls_sideways_every_frame_the_right_stick_is_held_left_right_never_as_a_button() {
    ui_test(async {
        let mut page = Page::open();
        page.frame();
        page.axes[2] = 1.0;
        page.frame();
        page.frame();
        page.axes[2] = -0.6;
        page.frame();
        {
            let calls = page.mock.stick_x.borrow();
            assert_eq!(calls.len(), 3);
            // The first frame scrolls for one frame's time, not since the stick last moved.
            assert_eq!(calls[0], (1.0, 16.0));
            assert_eq!(calls[1].0, 1.0);
            assert!(calls[2].0 < 0.0);
        }
        assert_eq!(page.dispatched(), []);
        assert!(page.mock.scrolls.borrow().is_empty());
        // Let go: it stops.
        page.axes[2] = 0.0;
        page.frame();
        assert_eq!(page.mock.stick_x.borrow().len(), 3);
    });
}

#[test]
fn ignores_the_pads_while_the_window_is_not_the_active_one_a_game_in_front_when_asked_to() {
    ui_test(async {
        let mut page = Page::open();
        set_gamepad_needs_focus(true);
        page.focused = false;
        // The game's menu: A and directions pressed while PlayOut is behind it or on the other screen.
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        page.held.insert(STANDARD_BUTTONS.down);
        page.frame();
        page.frame_after(1000.0);
        assert_eq!(page.dispatched(), []);
        assert!(!is_gamepad_paused());

        // Back in PlayOut: what is still held from the game does not fire; a new press does.
        page.focused = true;
        page.frame();
        page.frame_after(1000.0);
        assert_eq!(page.dispatched(), []);
        page.held.clear();
        page.frame();
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Accept]);
    });
}

#[test]
fn stops_a_held_direction_when_the_window_loses_the_focus() {
    ui_test(async {
        let mut page = Page::open();
        set_gamepad_needs_focus(true);
        page.held.insert(STANDARD_BUTTONS.right);
        page.frame();
        page.frame_after(1000.0);
        page.mock.clear();
        page.focused = false;
        for _ in 0..60 {
            page.frame();
        }
        assert_eq!(page.dispatched(), []);
    });
}

#[test]
fn takes_the_press_that_first_reveals_a_pad_chromium_shows_a_pad_to_a_page_only_with_a_press() {
    ui_test(async {
        let mut page = Page::open();
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Accept]);
    });
}

#[test]
fn never_takes_a_button_held_across_a_hidden_window_a_still_down_from_a_game_exit_as_a_press() {
    ui_test(async {
        let mut page = Page::open();
        page.held.insert(STANDARD_BUTTONS.down);
        page.frame();
        page.mock.clear();
        on_visibility_change(&page.event(true));
        // The game's Exit: A goes down while PlayOut is hidden, and is still down when it shows again.
        page.held.clear();
        page.held.insert(STANDARD_BUTTONS.a);
        on_visibility_change(&page.event(false));
        page.frame();
        page.frame_after(1000.0);
        assert_eq!(page.dispatched(), []);
        page.held.clear();
        page.frame();
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Accept]);
    });
}

#[test]
fn settles_on_the_window_focus_events_even_when_no_frame_ran_while_it_was_away_minimized_at_once() {
    ui_test(async {
        let mut page = Page::open();
        set_gamepad_needs_focus(true);
        page.frame();
        // Minimized the moment the game started: no frame runs until PlayOut is back.
        on_window_blur();
        page.held.insert(STANDARD_BUTTONS.a);
        page.clock += 5000.0;
        on_window_focus(&page.event(false));
        page.frame();
        page.frame_after(100.0);
        assert_eq!(page.dispatched(), []);
        page.held.clear();
        page.frame_after(500.0);
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Accept]);
    });
}

#[test]
fn only_records_presses_for_a_moment_after_the_window_becomes_active_again() {
    ui_test(async {
        let mut page = Page::open();
        set_gamepad_needs_focus(true);
        page.focused = false;
        page.frame();
        // Windows hands PlayOut the foreground while the game starts or closes, and A is pressed for the game right
        // then.
        page.focused = true;
        page.frame();
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame_after(100.0);
        page.held.clear();
        page.frame_after(100.0);
        assert_eq!(page.dispatched(), []);
        // Once settled, PlayOut takes presses again.
        page.frame_after(400.0);
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Accept]);
    });
}

#[test]
fn without_the_focus_requirement_the_overlay_window_reads_the_pads_whatever_has_the_focus() {
    ui_test(async {
        let mut page = Page::open();
        page.focused = false;
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Accept]);
    });
}

#[test]
fn dispatches_presses_normally() {
    ui_test(async {
        let mut page = Page::open();
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Accept]);
    });
}

#[test]
fn dispatches_nothing_while_paused_and_a_button_held_across_the_pause_does_not_fire_on_resume() {
    ui_test(async {
        let mut page = Page::open();
        set_gamepad_paused(true);
        assert!(is_gamepad_paused());
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        // B pressed in the overlay to close it: still held when the main window resumes.
        page.held.insert(STANDARD_BUTTONS.b);
        page.held.insert(STANDARD_BUTTONS.down);
        page.frame();
        page.frame_after(1000.0);
        assert_eq!(page.dispatched(), []);

        set_gamepad_paused(false);
        page.frame();
        page.frame_after(1000.0);
        assert_eq!(page.dispatched(), []);

        // A new press after the resume counts.
        page.held.remove(&STANDARD_BUTTONS.b);
        page.frame();
        page.held.insert(STANDARD_BUTTONS.b);
        page.frame();
        assert_eq!(page.dispatched(), [Action::Back]);
    });
}

#[test]
fn stops_a_held_direction_repeating_when_it_pauses() {
    ui_test(async {
        let mut page = Page::open();
        page.held.insert(STANDARD_BUTTONS.right);
        page.frame();
        page.frame_after(1000.0);
        assert!(page.dispatched().len() >= 2);
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        page.mock.clear();

        set_gamepad_paused(true);
        assert!(page.mock.releases.get() > 0);
        for _ in 0..60 {
            page.frame();
        }
        assert_eq!(page.dispatched(), []);
    });
}

type Listener = Rc<dyn Fn(&PlayOutEvent)>;

/// The API's events: the last listener of each.
#[derive(Clone, Default)]
struct Events(Rc<RefCell<Vec<(PlayOutEventName, Listener)>>>);

impl Events {
    fn emit(&self, event: PlayOutEvent) {
        let name = event.name();
        let listeners: Vec<Listener> = self
            .0
            .borrow()
            .iter()
            .filter(|(of, _)| *of == name)
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(&event);
        }
    }

    fn state(&self, state: OverlayState) {
        self.emit(PlayOutEvent::OverlayState(state));
    }

    fn pads(&self, pads: Vec<PadInfo>) {
        self.emit(PlayOutEvent::OverlayPad(OverlayPadState { pads }));
    }
}

impl EventSource for Events {
    fn on_event(&self, event: PlayOutEventName, listener: Listener) -> Unsubscribe {
        self.0.borrow_mut().push((event, listener));
        let events = self.clone();
        Box::new(move || events.0.borrow_mut().retain(|(of, _)| *of != event))
    }
}

/// `{ on, getOverlayState }`: answers what the test sends.
struct OverlayApi {
    events: Events,
    answer: RefCell<Option<oneshot::Receiver<OverlayState>>>,
}

impl OverlayApi {
    fn new() -> (Self, Events, oneshot::Sender<OverlayState>) {
        let events = Events::default();
        let (send, answer) = oneshot::channel();
        let api = Self {
            events: events.clone(),
            answer: RefCell::new(Some(answer)),
        };
        (api, events, send)
    }
}

impl EventSource for OverlayApi {
    fn on_event(&self, event: PlayOutEventName, listener: Listener) -> Unsubscribe {
        self.events.on_event(event, listener)
    }
}

impl OverlayStateSource for OverlayApi {
    fn overlay_state(&self) -> LocalBoxFuture<'static, ApiResult<OverlayState>> {
        let answer = self.answer.take().expect("asked once");
        Box::pin(async move { Ok(answer.await.expect("the test answers")) })
    }
}

fn overlay(open: bool, ingame: Option<bool>) -> OverlayState {
    OverlayState {
        open,
        ingame,
        ..OverlayState::default()
    }
}

#[test]
fn follows_overlay_state_in_the_main_window_starting_from_get_overlay_state() {
    ui_test(async {
        let mut page = Page::open();
        let (api, events, answer) = OverlayApi::new();
        let off = pause_gamepad_while_overlay_open(api);
        answer.send(overlay(true, None)).unwrap();
        settle().await;
        assert!(is_gamepad_paused());
        page.held.insert(STANDARD_BUTTONS.a);
        page.frame();
        assert_eq!(page.dispatched(), []);

        events.state(overlay(false, None));
        assert!(!is_gamepad_paused());
        events.state(OverlayState {
            game_id: Some("g1".to_string()),
            ..overlay(true, None)
        });
        assert!(is_gamepad_paused());

        off();
        assert!(!is_gamepad_paused());
        assert!(events.0.borrow().is_empty());
    });
}

#[test]
fn an_overlay_state_event_that_arrives_before_get_overlay_state_answers_wins() {
    ui_test(async {
        let _page = Page::open();
        let (api, events, answer) = OverlayApi::new();
        let off = pause_gamepad_while_overlay_open(api);
        events.state(overlay(false, None));
        answer.send(overlay(true, None)).unwrap();
        settle().await;
        assert!(!is_gamepad_paused());
        off();
    });
}

// describe('gamepadFromPad')

fn bit(index: usize) -> u32 {
    1 << index
}

fn info(id: &str, name: &str, buttons: u32) -> PadInfo {
    PadInfo {
        id: id.to_string(),
        name: name.to_string(),
        buttons,
        axes: None,
        triggers: None,
    }
}

#[test]
fn maps_pad_button_bits_to_the_standard_buttons_the_triggers_and_the_sticks() {
    let mask = bit(STANDARD_BUTTONS.a) | bit(STANDARD_BUTTONS.lt) | bit(STANDARD_BUTTONS.guide);
    let pad = gamepad_from_pad(
        &PadInfo {
            axes: Some([0.5, -1.0, 0.0, 0.25]),
            triggers: Some([0.75, 0.0]),
            ..info("xinput:0", "Pad", mask)
        },
        2,
        None,
    );
    assert_eq!(pad.index, 2);
    assert_eq!(pad.mapping, "standard");
    assert!(pad.connected);
    assert_eq!(pad.axes, [0.5, -1.0, 0.0, 0.25]);
    assert_eq!(pad.buttons.len(), 17);
    let pressed: Vec<bool> = pad.buttons.iter().map(|b| b.pressed).collect();
    let expected: Vec<bool> = (0..17).map(|i| i == 0 || i == 6 || i == 16).collect();
    assert_eq!(pressed, expected);
    assert_eq!(pad.buttons[STANDARD_BUTTONS.lt].value, 0.75);
    assert_eq!(pad.buttons[STANDARD_BUTTONS.a].value, 1.0);
    assert_eq!(pad.buttons[STANDARD_BUTTONS.rt].value, 0.0);
}

#[test]
fn without_sticks_or_triggers_sent_centred_sticks_triggers_from_the_button_bits() {
    let pad = gamepad_from_pad(&info("sdl:1", "Old", bit(STANDARD_BUTTONS.rt)), 0, None);
    assert_eq!(pad.axes, [0.0; 4]);
    assert_eq!(
        pad.buttons[STANDARD_BUTTONS.rt],
        GamepadButton {
            pressed: true,
            value: 1.0
        }
    );
}

// describe('the in-game overlay pad source (overlay:pad)')

/// The in-game overlay's page: its pads come from the events, read on a timer.
struct IngamePage {
    mock: Rc<Mock>,
    events: Events,
    source: Rc<OverlayPadSource>,
    stop: Option<Unsubscribe>,
}

impl IngamePage {
    /// `beforeEach`.
    fn open() -> Self {
        let mock = Mock::install();
        let events = Events::default();
        let source = create_overlay_pad_source(events.clone());
        set_gamepad_source(Some(source.clone()));
        // The overlay page asks for focus like the main window would: a source ignores it (never focused, never
        // visible).
        set_gamepad_needs_focus(true);
        let stop = Some(start_gamepad_polling());
        events.state(overlay(true, None));
        Self {
            mock,
            events,
            source,
            stop,
        }
    }

    async fn tick(&self) {
        advance(SOURCE_POLL_MS).await;
    }
}

impl Drop for IngamePage {
    /// `afterEach`.
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
        set_gamepad_source(None);
        self.source.dispose();
        set_gamepad_needs_focus(false);
    }
}

fn pad(buttons: u32) -> PadInfo {
    info("xinput:0", "Controller 1 (XInput)", buttons)
}

#[test]
fn polls_on_a_timer_not_animation_frames_and_ignores_the_focus_and_visibility_gates() {
    ui_test(async {
        let page = IngamePage::open();
        assert!(SOURCE_TIMER.get().is_some());
        assert!(FRAME_LOOP.with_ref(Option::is_none));
        page.events.pads(vec![pad(0)]);
        page.tick().await;
        page.events.pads(vec![pad(bit(STANDARD_BUTTONS.a))]);
        page.tick().await;
        assert_eq!(page.mock.dispatched(), [Action::Accept]);
    });
}

#[test]
fn only_records_the_first_reading_after_the_overlay_opens_the_home_combo_still_held() {
    ui_test(async {
        let page = IngamePage::open();
        page.events.pads(vec![pad(
            bit(STANDARD_BUTTONS.select) | bit(STANDARD_BUTTONS.start)
        )]);
        page.tick().await;
        advance(1000).await;
        assert_eq!(page.mock.dispatched(), []);
        page.events.pads(vec![pad(0)]);
        page.tick().await;
        page.events.pads(vec![pad(bit(STANDARD_BUTTONS.start))]);
        page.tick().await;
        assert_eq!(page.mock.dispatched(), [Action::Start]);
    });
}

#[test]
fn moves_with_the_left_stick_up_negative_and_repeats_like_a_held_d_pad() {
    ui_test(async {
        let page = IngamePage::open();
        page.events.pads(vec![pad(0)]);
        page.tick().await;
        page.events.pads(vec![PadInfo {
            axes: Some([0.0, -1.0, 0.0, 0.0]),
            ..pad(0)
        }]);
        page.tick().await;
        assert_eq!(page.mock.dispatched(), [Action::Up]);
        for _ in 0..60 {
            page.tick().await;
        }
        let dispatched = page.mock.dispatched();
        assert!(dispatched.len() > 2);
        assert!(dispatched.iter().all(|action| *action == Action::Up));
    });
}

#[test]
fn forgets_every_pad_when_the_overlay_closes_and_opens_again_the_b_that_closed_it_is_not_a_press() {
    ui_test(async {
        let page = IngamePage::open();
        page.events.pads(vec![pad(0)]);
        page.tick().await;
        page.events.pads(vec![pad(bit(STANDARD_BUTTONS.b))]);
        page.tick().await;
        assert_eq!(page.mock.dispatched(), [Action::Back]);
        page.mock.clear();
        page.events.state(overlay(false, None));
        page.tick().await;
        page.events.state(overlay(true, Some(true)));
        // Reopened with the combo (A here) held while B is still down from before.
        page.events
            .pads(vec![pad(bit(STANDARD_BUTTONS.b) | bit(STANDARD_BUTTONS.a))]);
        page.tick().await;
        advance(100).await;
        assert_eq!(page.mock.dispatched(), []);
        // Another overlay:state while open (the game changed) does not forget the pads.
        page.events.state(OverlayState {
            game_id: Some("g1".to_string()),
            ..overlay(true, Some(true))
        });
        // Nor does the window overlay opening (another page's overlay).
        page.events.state(overlay(true, None));
        page.events.pads(vec![pad(bit(STANDARD_BUTTONS.b))]);
        page.tick().await;
        page.events.pads(vec![pad(0)]);
        page.tick().await;
        page.events.pads(vec![pad(bit(STANDARD_BUTTONS.y))]);
        page.tick().await;
        assert_eq!(page.mock.dispatched(), [Action::Y]);
    });
}

#[test]
fn keeps_each_pad_id_at_its_index_a_pad_gone_from_the_list_is_new_when_it_comes_back() {
    ui_test(async {
        let page = IngamePage::open();
        let second = |buttons| info("sdl:5", "DualSense", buttons);
        page.events.pads(vec![pad(0), second(0)]);
        page.tick().await;
        let indices: Vec<Option<u32>> = page
            .source
            .get_gamepads()
            .iter()
            .map(|pad| pad.as_ref().map(|pad| pad.index))
            .collect();
        assert_eq!(indices, [Some(0), Some(1)]);
        page.events.pads(vec![second(bit(STANDARD_BUTTONS.x))]);
        assert_eq!(page.source.get_gamepads().len(), 2);
        assert!(page.source.get_gamepads()[0].is_none());
        page.tick().await;
        assert_eq!(page.mock.dispatched(), [Action::X]);
        page.events.pads(vec![]);
        page.tick().await;
        page.events.pads(vec![second(bit(STANDARD_BUTTONS.x))]);
        page.tick().await;
        assert_eq!(page.mock.dispatched(), [Action::X]);
    });
}
