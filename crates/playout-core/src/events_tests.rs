use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::{Unsubscribe, IPC_EVENT_CHANNEL};
use playout_shared::overlay::OverlayState;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};

use crate::events::{
    broadcast_windows, create_renderer_broadcast, create_renderer_broadcast_for, BroadcastTarget,
    BroadcastTargets, EventBus,
};
use crate::host::testing::FakeHost;
use crate::host::{override_host, BrowserWindow, WindowOptions};

static NEXT_WIN: AtomicU64 = AtomicU64::new(1);

/// A fake window; two are the same window when they have the same id (TS: the same object).
#[derive(Debug, Clone)]
struct Win {
    id: u64,
    destroyed: bool,
    sent: Arc<Mutex<Vec<(String, PlayOutEvent)>>>,
}

impl PartialEq for Win {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl BroadcastTarget for Win {
    fn send(&self, channel: &str, message: &PlayOutEvent) {
        self.sent
            .lock()
            .push((channel.to_string(), message.clone()));
    }
    fn is_destroyed(&self) -> bool {
        self.destroyed
    }
}

fn win(destroyed: bool) -> Win {
    Win {
        id: NEXT_WIN.fetch_add(1, Ordering::Relaxed),
        destroyed,
        sent: Arc::new(Mutex::new(Vec::new())),
    }
}

fn overlay_state(open: bool) -> PlayOutEvent {
    PlayOutEvent::OverlayState(OverlayState {
        open,
        ..Default::default()
    })
}

struct Windows {
    main: Win,
    overlay: Win,
    sign_in: Win,
}

impl Windows {
    fn new() -> Self {
        Self {
            main: win(false),
            overlay: win(false),
            sign_in: win(false),
        }
    }
    fn all(&self) -> Vec<Win> {
        vec![
            self.main.clone(),
            self.overlay.clone(),
            self.sign_in.clone(),
        ]
    }
}

// --- broadcastWindows ---------------------------------------------------------------------------------------

#[test]
fn sends_to_the_one_named_window() {
    let w = Windows::new();
    assert_eq!(
        broadcast_windows(w.main.clone(), || w.all(), None),
        vec![w.main.clone()]
    );
}

#[test]
fn sends_to_every_named_window_once_each() {
    let w = Windows::new();
    assert_eq!(
        broadcast_windows(
            vec![
                Some(w.main.clone()),
                None,
                Some(w.overlay.clone()),
                Some(w.main.clone())
            ],
            || w.all(),
            None
        ),
        vec![w.main.clone(), w.overlay.clone()]
    );
}

#[test]
fn falls_back_to_every_window_when_none_is_named() {
    let w = Windows::new();
    assert_eq!(
        broadcast_windows(BroadcastTargets::none(), || w.all(), None),
        w.all()
    );
    assert_eq!(
        broadcast_windows(BroadcastTargets::<Win>::default(), || w.all(), None),
        w.all()
    );
    assert_eq!(
        broadcast_windows(BroadcastTargets::Many(vec![None, None]), || w.all(), None),
        w.all()
    );
}

#[test]
fn skips_a_destroyed_named_window_without_falling_back() {
    let w = Windows::new();
    let gone = win(true);
    assert_eq!(
        broadcast_windows(gone.clone(), || w.all(), None),
        Vec::<Win>::new()
    );
    assert_eq!(
        broadcast_windows(vec![gone.clone(), w.overlay.clone()], || w.all(), None),
        vec![w.overlay.clone()]
    );
}

#[test]
fn leaves_the_parked_main_window_out_without_falling_back_to_every_window() {
    let w = Windows::new();
    // The overlay window gone (closed or crashed) and no in-game page: the main window is the only one named.
    assert_eq!(
        broadcast_windows(
            vec![Some(w.main.clone()), None, None],
            || w.all(),
            Some(&w.main)
        ),
        Vec::<Win>::new()
    );
    assert_eq!(
        broadcast_windows(
            vec![w.main.clone(), w.overlay.clone()],
            || w.all(),
            Some(&w.main)
        ),
        vec![w.overlay.clone()]
    );
    assert_eq!(
        broadcast_windows(BroadcastTargets::none(), || w.all(), Some(&w.main)),
        vec![w.overlay.clone(), w.sign_in.clone()]
    );
}

// --- EventBus -----------------------------------------------------------------------------------------------

#[test]
fn broadcasts_and_calls_listeners() {
    let broadcast: Arc<Mutex<Vec<(String, PlayOutEvent)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = broadcast.clone();
    let bus = EventBus::with_broadcast(move |channel, message| {
        seen.lock().push((channel.to_string(), message.clone()))
    });
    let heard: Arc<Mutex<Vec<PlayOutEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = heard.clone();
    let off = bus.on(PlayOutEventName::OverlayState, move |event| {
        sink.lock().push(event.clone())
    });
    bus.emit(overlay_state(true));
    assert_eq!(
        *broadcast.lock(),
        vec![(IPC_EVENT_CHANNEL.to_string(), overlay_state(true))]
    );
    // The message on the wire is `{ event: 'overlay:state', payload: { open: true } }`.
    assert_eq!(
        serde_json::to_value(&broadcast.lock()[0].1).unwrap(),
        serde_json::json!({ "event": "overlay:state", "payload": { "open": true } })
    );
    assert_eq!(*heard.lock(), vec![overlay_state(true)]);
    off();
    bus.emit(&overlay_state(false));
    assert_eq!(heard.lock().len(), 1);
    assert_eq!(broadcast.lock().len(), 2);
}

#[test]
fn survives_a_throwing_broadcast() {
    let bus = EventBus::with_broadcast(|_, _| panic!("gone"));
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let _off = bus.on(PlayOutEventName::OverlayState, move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    });
    bus.emit(overlay_state(true));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// Not in the TypeScript tests: behaviour the TS got from the language, and the port's additions.

#[test]
fn a_failing_listener_does_not_keep_the_event_from_the_next() {
    let bus = EventBus::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let _first = bus.on(PlayOutEventName::OverlayState, |_| {
        panic!("listener failed")
    });
    let count = calls.clone();
    let _second = bus.on(PlayOutEventName::OverlayState, move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    });
    bus.emit(overlay_state(true));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn listeners_hear_only_their_event_and_clones_share_the_bus() {
    let bus = EventBus::new(None);
    let other = bus.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let _off = bus.on(PlayOutEventName::WindowFocus, move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    });
    let every = Arc::new(AtomicUsize::new(0));
    let count = every.clone();
    let off_any = other.on_any(Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    other.emit(overlay_state(true));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(every.load(Ordering::SeqCst), 1);
    off_any();
    other.emit(overlay_state(false));
    assert_eq!(every.load(Ordering::SeqCst), 1);
}

#[test]
fn a_listener_may_unsubscribe_and_emit_while_it_runs() {
    let bus = EventBus::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let again = bus.clone();
    let _off = bus.on(PlayOutEventName::OverlayState, move |event| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            again.emit(event);
        }
    });
    bus.emit(overlay_state(true));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// A JS Set is iterated live: what a listener removes or adds counts for the emit that is running.
#[test]
fn a_listener_removed_during_an_emit_is_not_called_and_one_added_is() {
    let bus = EventBus::default();
    let off_second: Arc<Mutex<Option<Unsubscribe>>> = Arc::default();
    let (removed, added) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let _first = bus.on(PlayOutEventName::OverlayState, {
        let (off_second, added, bus) = (off_second.clone(), added.clone(), bus.clone());
        move |_| {
            let off = off_second.lock().take();
            if let Some(off) = off {
                off();
                let added = added.clone();
                drop(bus.on(PlayOutEventName::OverlayState, move |_| {
                    added.fetch_add(1, Ordering::SeqCst);
                }));
            }
        }
    });
    let count = removed.clone();
    *off_second.lock() = Some(bus.on(PlayOutEventName::OverlayState, move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    bus.emit(overlay_state(true));
    assert_eq!(removed.load(Ordering::SeqCst), 0);
    assert_eq!(added.load(Ordering::SeqCst), 1);
    bus.emit(overlay_state(false));
    assert_eq!(removed.load(Ordering::SeqCst), 0);
    assert_eq!(added.load(Ordering::SeqCst), 2);
}

/// The renderer was sent an event before the main process's listeners ran, so what they emit came after it.
#[test]
fn listeners_for_every_event_hear_an_event_before_what_its_own_listeners_emit() {
    let bus = EventBus::default();
    let again = bus.clone();
    let _own = bus.on(PlayOutEventName::OverlayState, move |event| {
        if *event == overlay_state(true) {
            again.emit(overlay_state(false));
        }
    });
    let heard: Arc<Mutex<Vec<PlayOutEvent>>> = Arc::default();
    let sink = heard.clone();
    let _any = bus.on_any(Arc::new(move |event: &PlayOutEvent| {
        sink.lock().push(event.clone());
    }));
    bus.emit(overlay_state(true));
    assert_eq!(
        *heard.lock(),
        vec![overlay_state(true), overlay_state(false)]
    );
}

/// Removing a listener drops what it owns, which may use the bus itself.
#[test]
fn a_removed_listener_may_use_the_bus_when_it_is_dropped() {
    struct OnDrop(Option<Unsubscribe>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(off) = self.0.take() {
                off();
            }
        }
    }
    let bus = EventBus::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let inner = OnDrop(Some(bus.on(PlayOutEventName::OverlayState, move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    })));
    let outer = bus.on(PlayOutEventName::OverlayState, move |_| {
        let _keep = &inner;
    });
    outer();
    bus.emit(overlay_state(true));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_renderer_broadcast_sends_to_the_named_windows_of_the_host() {
    let fake = FakeHost::new();
    let host = fake.as_host();
    let main = BrowserWindow::create(&host, WindowOptions::default()).expect("window");
    let sign_in = BrowserWindow::create(&host, WindowOptions::default()).expect("window");

    // No target: every window.
    let broadcast = create_renderer_broadcast_for(host.clone(), None, None);
    broadcast(IPC_EVENT_CHANNEL, &overlay_state(true));
    assert_eq!(
        fake.window(main.id()).unwrap().sent,
        vec![overlay_state(true)]
    );
    assert_eq!(
        fake.window(sign_in.id()).unwrap().sent,
        vec![overlay_state(true)]
    );

    // A target: only that window; excluded: none.
    let named = main.clone();
    let parked = Arc::new(Mutex::new(None::<BrowserWindow>));
    let excluded = parked.clone();
    let _guard = override_host(host.clone());
    let bus = EventBus::new(Some(
        create_renderer_broadcast(
            Some(Arc::new(move || BroadcastTargets::one(named.clone()))),
            Some(Arc::new(move || excluded.lock().clone())),
        )
        .await,
    ));
    bus.emit(overlay_state(false));
    assert_eq!(fake.window(main.id()).unwrap().sent.len(), 2);
    assert_eq!(fake.window(sign_in.id()).unwrap().sent.len(), 1);
    *parked.lock() = Some(main.clone());
    bus.emit(overlay_state(true));
    assert_eq!(fake.window(main.id()).unwrap().sent.len(), 2);
    assert_eq!(fake.window(sign_in.id()).unwrap().sent.len(), 1);
}
