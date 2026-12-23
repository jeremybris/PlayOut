use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::host::WindowEvent;
use crate::tray::{
    create_close_to_tray, CloseToTray, CloseToTrayOptions, TrayActions, TrayIcon, TrayWindow,
};

/// A stand-in window: listeners, and counters for the calls the controller makes.
#[derive(Default)]
struct FakeWindow {
    close_guards: Mutex<Vec<Box<dyn Fn() -> bool + Send + Sync>>>,
    listeners: Mutex<Vec<Arc<dyn Fn(&WindowEvent) + Send + Sync>>>,
    visible: AtomicBool,
    minimized: AtomicBool,
    hides: AtomicUsize,
    shows: AtomicUsize,
    focuses: AtomicUsize,
}

impl FakeWindow {
    fn new() -> Arc<Self> {
        let w = FakeWindow::default();
        w.visible.store(true, Ordering::SeqCst);
        Arc::new(w)
    }

    /// The window is asked to close; `true`: a guard prevented it.
    fn emit_close(&self) -> bool {
        let mut prevented = false;
        for guard in self.close_guards.lock().iter() {
            prevented |= guard();
        }
        prevented
    }

    fn emit(&self, event: WindowEvent) {
        let listeners: Vec<_> = self.listeners.lock().clone();
        for l in listeners {
            l(&event);
        }
    }

    fn visible(&self) -> bool {
        self.visible.load(Ordering::SeqCst)
    }
}

impl TrayWindow for FakeWindow {
    fn on_close(&self, guard: Box<dyn Fn() -> bool + Send + Sync>) {
        self.close_guards.lock().push(guard);
    }

    fn on(&self, listener: Box<dyn Fn(&WindowEvent) + Send + Sync>) {
        self.listeners.lock().push(Arc::from(listener));
    }

    fn hide(&self) {
        self.hides.fetch_add(1, Ordering::SeqCst);
        self.visible.store(false, Ordering::SeqCst);
    }

    fn show(&self) {
        self.shows.fetch_add(1, Ordering::SeqCst);
        self.visible.store(true, Ordering::SeqCst);
        self.emit(WindowEvent::Show);
    }

    fn focus(&self) {
        self.focuses.fetch_add(1, Ordering::SeqCst);
    }

    fn restore(&self) {
        self.minimized.store(false, Ordering::SeqCst);
    }

    fn is_minimized(&self) -> bool {
        self.minimized.load(Ordering::SeqCst)
    }

    fn is_destroyed(&self) -> bool {
        false
    }
}

struct FakeTray {
    destroyed: Arc<AtomicUsize>,
}

impl TrayIcon for FakeTray {
    fn destroy(&self) -> anyhow::Result<()> {
        self.destroyed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct MadeTray {
    destroyed: Arc<AtomicUsize>,
    actions: TrayActions,
}

struct Setup {
    enabled: Arc<AtomicBool>,
    trays: Arc<Mutex<Vec<MadeTray>>>,
    quit: Arc<AtomicUsize>,
    controller: CloseToTray,
    win: Arc<FakeWindow>,
}

fn setup(enabled: bool) -> Setup {
    let enabled = Arc::new(AtomicBool::new(enabled));
    let trays: Arc<Mutex<Vec<MadeTray>>> = Arc::new(Mutex::new(Vec::new()));
    let quit = Arc::new(AtomicUsize::new(0));
    let is_enabled = enabled.clone();
    let made = trays.clone();
    let quits = quit.clone();
    let controller = create_close_to_tray(CloseToTrayOptions {
        enabled: Box::new(move || is_enabled.load(Ordering::SeqCst)),
        create_tray: Box::new(move |actions| {
            let destroyed = Arc::new(AtomicUsize::new(0));
            made.lock().push(MadeTray {
                destroyed: destroyed.clone(),
                actions,
            });
            Ok(Box::new(FakeTray { destroyed }) as Box<dyn TrayIcon>)
        }),
        quit: Box::new(move || {
            quits.fetch_add(1, Ordering::SeqCst);
        }),
        log: None,
    });
    let win = FakeWindow::new();
    controller.attach(win.clone());
    Setup {
        enabled,
        trays,
        quit,
        controller,
        win,
    }
}

#[test]
fn with_the_setting_off_closing_and_exit_behave_as_before_and_no_tray_icon_exists() {
    let s = setup(false);
    assert!(!s.win.emit_close());
    assert_eq!(s.win.hides.load(Ordering::SeqCst), 0);
    s.controller.exit();
    assert_eq!(s.quit.load(Ordering::SeqCst), 1);
    assert_eq!(s.trays.lock().len(), 0);
}

#[test]
fn with_the_setting_on_closing_hides_the_window_to_the_tray_instead() {
    let s = setup(true);
    assert_eq!(s.trays.lock().len(), 1);
    assert!(s.win.emit_close());
    assert!(s.win.hides.load(Ordering::SeqCst) > 0);
    assert!(s.controller.is_hidden());
}

#[test]
fn the_apps_own_exit_hides_to_the_tray_while_the_setting_is_on() {
    let s = setup(true);
    s.controller.exit();
    assert_eq!(s.quit.load(Ordering::SeqCst), 0);
    assert!(!s.win.visible());
}

#[test]
fn a_tray_click_or_open_playout_brings_the_window_back() {
    let s = setup(true);
    s.win.emit_close();
    let open = s.trays.lock()[0].actions.open.clone();
    open();
    assert!(s.win.visible());
    assert!(s.win.focuses.load(Ordering::SeqCst) > 0);
    assert!(!s.controller.is_hidden());
}

#[test]
fn the_tray_quit_quits_for_real_and_the_close_that_follows_is_not_stopped() {
    let s = setup(true);
    s.win.emit_close();
    let quit = s.trays.lock()[0].actions.quit.clone();
    quit();
    assert_eq!(s.quit.load(Ordering::SeqCst), 1);
    assert!(!s.win.emit_close());
}

#[test]
fn a_quit_from_anywhere_else_lets_the_window_close() {
    let s = setup(true);
    s.controller.mark_quitting();
    assert!(!s.win.emit_close());
}

#[test]
fn windows_shutting_down_or_signing_out_lets_the_window_close() {
    for event in [WindowEvent::QuerySessionEnd, WindowEvent::SessionEnd] {
        let s = setup(true);
        s.win.emit(event.clone());
        assert!(!s.win.emit_close(), "{event:?}");
    }
}

#[test]
fn turning_the_setting_off_while_hidden_removes_the_tray_icon_and_shows_the_window() {
    let s = setup(true);
    s.win.emit_close();
    s.enabled.store(false, Ordering::SeqCst);
    s.controller.sync();
    assert!(s.trays.lock()[0].destroyed.load(Ordering::SeqCst) > 0);
    assert!(s.win.visible());
    assert!(!s.controller.is_hidden());
    assert!(!s.win.emit_close());
}

#[test]
fn turning_the_setting_on_adds_the_tray_icon_once() {
    let s = setup(false);
    s.enabled.store(true, Ordering::SeqCst);
    s.controller.sync();
    s.controller.sync();
    assert_eq!(s.trays.lock().len(), 1);
}

#[test]
fn quits_instead_of_hiding_when_the_tray_icon_cannot_be_created() {
    let quit = Arc::new(AtomicUsize::new(0));
    let quits = quit.clone();
    let controller = create_close_to_tray(CloseToTrayOptions {
        enabled: Box::new(|| true),
        create_tray: Box::new(|_| Err(anyhow::anyhow!("no tray"))),
        quit: Box::new(move || {
            quits.fetch_add(1, Ordering::SeqCst);
        }),
        log: None,
    });
    let win = FakeWindow::new();
    controller.attach(win.clone());
    assert!(!win.emit_close());
    controller.exit();
    assert!(quit.load(Ordering::SeqCst) > 0);
    assert_eq!(win.hides.load(Ordering::SeqCst), 0);
}
