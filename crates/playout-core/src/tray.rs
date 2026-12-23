//! Settings > System > "Minimize to tray": while it is on, closing the main window (X, Alt+F4, the app's own Exit)
//! hides it and leaves PlayOut running behind a system tray icon. A real quit (the tray's Quit, an update install,
//! Windows shutting down or signing out) always goes through. While it is off nothing here changes how PlayOut closes.
//!
//! The host is injected (window and tray factory) so the decisions can be unit-tested; main_process.rs wires the real
//! ones.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

use crate::host::{BrowserWindow, WindowEvent};
use crate::logger::Logger;

/// The parts of a window this module uses. [`BrowserWindow`] is one.
pub trait TrayWindow: Send + Sync {
    /// `on('close', event => ...)`: `guard` returns `true` to keep the window open (`event.preventDefault()`).
    fn on_close(&self, guard: Box<dyn Fn() -> bool + Send + Sync>);
    /// `on('query-session-end' | 'session-end' | 'show', ...)`: every event of the window; this module reads
    /// [`WindowEvent::QuerySessionEnd`], [`WindowEvent::SessionEnd`] and [`WindowEvent::Show`].
    fn on(&self, listener: Box<dyn Fn(&WindowEvent) + Send + Sync>);
    fn hide(&self);
    fn show(&self);
    fn focus(&self);
    fn restore(&self);
    fn is_minimized(&self) -> bool;
    fn is_destroyed(&self) -> bool;
}

impl TrayWindow for BrowserWindow {
    fn on_close(&self, guard: Box<dyn Fn() -> bool + Send + Sync>) {
        // Kept for the life of the window (the host drops a closed window's guards).
        let _ = BrowserWindow::on_close(self, guard);
    }

    fn on(&self, listener: Box<dyn Fn(&WindowEvent) + Send + Sync>) {
        let _ = BrowserWindow::on(self, listener);
    }

    fn hide(&self) {
        BrowserWindow::hide(self)
    }

    fn show(&self) {
        BrowserWindow::show(self)
    }

    fn focus(&self) {
        BrowserWindow::focus(self)
    }

    fn restore(&self) {
        BrowserWindow::restore(self)
    }

    fn is_minimized(&self) -> bool {
        BrowserWindow::is_minimized(self)
    }

    fn is_destroyed(&self) -> bool {
        BrowserWindow::is_destroyed(self)
    }
}

/// The parts of a tray icon this module uses.
pub trait TrayIcon: Send + Sync {
    fn destroy(&self) -> anyhow::Result<()>;
}

/// What the tray icon and its menu do.
#[derive(Clone)]
pub struct TrayActions {
    /// Bring the window back (tray click, "Open PlayOut").
    pub open: Arc<dyn Fn() + Send + Sync>,
    /// Quit for real ("Quit").
    pub quit: Arc<dyn Fn() + Send + Sync>,
}

pub struct CloseToTrayOptions {
    /// Current value of settings.system.minimizeToTray.
    pub enabled: Box<dyn Fn() -> bool + Send + Sync>,
    /// Creates the tray icon with its menu; called only while the setting is on.
    pub create_tray: Box<dyn Fn(TrayActions) -> anyhow::Result<Box<dyn TrayIcon>> + Send + Sync>,
    /// The host's `quit()`.
    pub quit: Box<dyn Fn() + Send + Sync>,
    pub log: Option<Logger>,
}

struct Inner {
    options: CloseToTrayOptions,
    win: Mutex<Option<Arc<dyn TrayWindow>>>,
    tray: Mutex<Option<Box<dyn TrayIcon>>>,
    quitting: AtomicBool,
    hidden: AtomicBool,
}

/// The close-to-tray controller. Cloning gives another handle on the same controller.
#[derive(Clone)]
pub struct CloseToTray {
    inner: Arc<Inner>,
}

impl Inner {
    fn info(&self, message: &str) {
        if let Some(log) = &self.options.log {
            log.info(message);
        }
    }

    fn warn(&self, message: String) {
        if let Some(log) = &self.options.log {
            log.warn(message);
        }
    }

    fn alive(&self) -> Option<Arc<dyn TrayWindow>> {
        self.win.lock().clone().filter(|w| !w.is_destroyed())
    }

    fn remove_tray(&self) {
        let Some(tray) = self.tray.lock().take() else {
            return;
        };
        if let Err(err) = tray.destroy() {
            self.warn(format!("tray destroy failed: {err}"));
        }
    }

    fn ensure_tray(self: &Arc<Self>) -> bool {
        if self.tray.lock().is_some() {
            return true;
        }
        // Weak: the tray icon (kept here) keeps its actions, which must not keep this controller alive in turn.
        let open: Weak<Inner> = Arc::downgrade(self);
        let quit: Weak<Inner> = Arc::downgrade(self);
        let actions = TrayActions {
            open: Arc::new(move || {
                if let Some(inner) = open.upgrade() {
                    inner.show();
                }
            }),
            quit: Arc::new(move || {
                if let Some(inner) = quit.upgrade() {
                    inner.quit_now();
                }
            }),
        };
        // Outside the lock: the factory may call back in.
        match (self.options.create_tray)(actions) {
            Ok(tray) => {
                let extra = {
                    let mut kept = self.tray.lock();
                    if kept.is_some() {
                        Some(tray)
                    } else {
                        *kept = Some(tray);
                        None
                    }
                };
                match extra {
                    // Another thread (a settings change while the window closes) made one meanwhile: one icon only.
                    Some(extra) => {
                        if let Err(err) = extra.destroy() {
                            self.warn(format!("tray destroy failed: {err}"));
                        }
                    }
                    None => self.info("tray icon shown"),
                }
                true
            }
            Err(err) => {
                // No tray icon means no way back to a hidden window: callers fall back to quitting.
                self.warn(format!("tray icon could not be created: {err}"));
                false
            }
        }
    }

    /// Hide to the tray; false when that is not possible (setting off, quitting, no tray).
    fn hide_to_tray(self: &Arc<Self>) -> bool {
        let Some(w) = self.alive() else {
            return false;
        };
        if self.quitting.load(Ordering::SeqCst) || !(self.options.enabled)() || !self.ensure_tray()
        {
            return false;
        }
        w.hide();
        self.hidden.store(true, Ordering::SeqCst);
        self.info("window hidden to the tray");
        true
    }

    fn quit_now(&self) {
        self.quitting.store(true, Ordering::SeqCst);
        (self.options.quit)();
    }

    fn show(&self) {
        let w = self.alive();
        self.hidden.store(false, Ordering::SeqCst);
        let Some(w) = w else {
            return;
        };
        if w.is_minimized() {
            w.restore();
        }
        w.show();
        w.focus();
    }

    fn sync(self: &Arc<Self>) {
        if self.quitting.load(Ordering::SeqCst) {
            return;
        }
        if (self.options.enabled)() {
            self.ensure_tray();
            return;
        }
        if self.tray.lock().is_some() {
            self.info("tray icon removed");
        }
        self.remove_tray();
        // Turned off while hidden: the window must not stay invisible with no tray icon to bring it back.
        if self.hidden.load(Ordering::SeqCst) {
            self.show();
        }
    }
}

impl CloseToTray {
    /// Hook the main window's close and session-end events.
    pub fn attach(&self, window: Arc<dyn TrayWindow>) {
        *self.inner.win.lock() = Some(window.clone());
        // Weak: the window's listeners live as long as the window, the controller need not.
        let weak = Arc::downgrade(&self.inner);
        window.on_close(Box::new(move || {
            weak.upgrade().is_some_and(|inner| inner.hide_to_tray())
        }));
        let weak = Arc::downgrade(&self.inner);
        window.on(Box::new(move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            match event {
                // Shown by anything else (a game exiting restores the window, for one): no longer hidden.
                WindowEvent::Show => inner.hidden.store(false, Ordering::SeqCst),
                // Windows is shutting down or signing out: never hold the window open.
                WindowEvent::QuerySessionEnd | WindowEvent::SessionEnd => {
                    inner.quitting.store(true, Ordering::SeqCst)
                }
                _ => {}
            }
        }));
        self.sync();
    }

    /// A real quit is under way (before-quit): windows close normally from now on.
    pub fn mark_quitting(&self) {
        self.inner.quitting.store(true, Ordering::SeqCst);
    }

    /// The tray's "Quit": quit for real.
    pub fn quit_now(&self) {
        self.inner.quit_now();
    }

    /// The app's own Exit: hides to the tray while the setting is on, quits otherwise.
    pub fn exit(&self) {
        if !self.inner.hide_to_tray() {
            (self.inner.options.quit)();
        }
    }

    /// Show, restore and focus the window (also used for a second instance).
    pub fn show(&self) {
        self.inner.show();
    }

    /// Re-read the setting: create or remove the tray icon, and bring a hidden window back when it was turned off.
    pub fn sync(&self) {
        self.inner.sync();
    }

    /// Whether the window is currently hidden to the tray.
    pub fn is_hidden(&self) -> bool {
        self.inner.hidden.load(Ordering::SeqCst)
    }

    pub fn dispose(&self) {
        if self.inner.tray.lock().is_some() {
            self.inner.info("tray icon removed");
        }
        self.inner.remove_tray();
    }
}

pub fn create_close_to_tray(options: CloseToTrayOptions) -> CloseToTray {
    CloseToTray {
        inner: Arc::new(Inner {
            options,
            win: Mutex::new(None),
            tray: Mutex::new(None),
            quitting: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
        }),
    }
}
