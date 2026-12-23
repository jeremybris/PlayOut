//! What every thread reads: the windows as they are now, and the queue of work for the UI thread.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc};

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_core::host::{
    Bounds, HostState, LoadError, Size, WindowEvent, WindowId, WindowKind, WindowOptions,
};
use playout_shared::api::EventHub;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use super::ui::Ui;

/// The message that tells the UI thread to look at the queue.
pub const WM_RUN_QUEUE: u32 = WM_APP + 1;

/// Work for the UI thread.
pub type Command = Box<dyn FnOnce(&Ui) + Send>;

/// Who waits for a page to load.
pub struct LoadWaiter {
    pub generation: u64,
    pub url: String,
    pub done: oneshot::Sender<Result<(), LoadError>>,
}

/// A window as any thread sees it. The UI thread keeps it up to date; a command that says what it will be (`show`,
/// `set_fullscreen`) writes that at once, so the caller reads back what it just asked for, as in Electron.
pub struct WindowInfo {
    pub kind: WindowKind,
    pub parent: Option<WindowId>,
    pub partition: Option<String>,
    pub hwnd: isize,
    pub visible: bool,
    pub minimized: bool,
    pub focused: bool,
    pub fullscreen: bool,
    pub bounds: Bounds,
    pub content_size: Size,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub zoom: f64,
    pub page_pid: u32,
    /// Counts the loads: only the newest one's outcome counts.
    pub generation: u64,
    pub waiter: Option<LoadWaiter>,
    /// The listeners of the page, while the window shows PlayOut's own UI.
    pub events: Option<EventHub>,
}

impl WindowInfo {
    pub fn new(options: &WindowOptions, bounds: Bounds) -> Self {
        Self {
            kind: options.kind,
            parent: options.parent,
            partition: options.web_preferences.partition.clone(),
            hwnd: 0,
            visible: options.show,
            minimized: false,
            focused: false,
            fullscreen: options.fullscreen,
            bounds,
            content_size: bounds.size(),
            url: String::new(),
            title: options.title.clone(),
            loading: false,
            can_go_back: false,
            can_go_forward: false,
            zoom: 1.0,
            page_pid: 0,
            generation: 0,
            waiter: None,
            events: None,
        }
    }
}

/// A process of the web view (`app.getAppMetrics()`'s parts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebViewProcess {
    pub pid: u32,
    pub kind: &'static str,
}

pub struct Shared {
    pub state: HostState,
    pub runtime: Handle,
    /// In the order they were made. A window that is gone is not here.
    pub windows: Mutex<IndexMap<WindowId, WindowInfo>>,
    /// The web view's processes, by the browser process they belong to (one for each data folder in use).
    pub processes: Mutex<HashMap<u32, Vec<WebViewProcess>>>,
    /// The event loop runs and windows can be made.
    pub ready: watch::Sender<bool>,
    /// PlayOut is ending: nothing new is opened.
    pub quitting: AtomicBool,
    start_ui: Mutex<Option<mpsc::Sender<()>>>,
    queue: Mutex<VecDeque<Command>>,
    /// The window that gets [`WM_RUN_QUEUE`] (0 before the UI thread runs).
    control: AtomicIsize,
}

impl Shared {
    /// `start_ui` is told when the first thing needs the UI thread.
    pub fn new(runtime: Handle, start_ui: mpsc::Sender<()>) -> Arc<Self> {
        Arc::new(Self {
            state: HostState::new(),
            runtime,
            windows: Mutex::new(IndexMap::new()),
            processes: Mutex::new(HashMap::new()),
            ready: watch::channel(false).0,
            quitting: AtomicBool::new(false),
            start_ui: Mutex::new(Some(start_ui)),
            queue: Mutex::new(VecDeque::new()),
            control: AtomicIsize::new(0),
        })
    }

    /// Have the event loop started, if it was not. A run that shows nothing (`--stream-launch`) never gets here.
    pub fn need_ui(&self) {
        if let Some(start) = self.start_ui.lock().take() {
            let _ = start.send(());
        }
    }

    /// Whether the event loop was asked for.
    pub fn has_ui(&self) -> bool {
        self.start_ui.lock().is_none()
    }

    pub fn set_control(&self, hwnd: HWND) {
        self.control.store(hwnd.0 as isize, Ordering::SeqCst);
        self.wake();
    }

    pub fn wake(&self) {
        let control = self.control.load(Ordering::SeqCst);
        if control != 0 {
            // SAFETY: posting to a window of this process; a dead handle is an error, not a fault.
            let _ = unsafe {
                PostMessageW(Some(HWND(control as _)), WM_RUN_QUEUE, WPARAM(0), LPARAM(0))
            };
        }
    }

    /// Run `command` on the UI thread, after everything posted before it.
    pub fn post(&self, command: impl FnOnce(&Ui) + Send + 'static) {
        self.need_ui();
        self.queue.lock().push_back(Box::new(command));
        self.wake();
    }

    pub fn next_command(&self) -> Option<Command> {
        self.queue.lock().pop_front()
    }

    /// Read a window; `None` when it is gone.
    pub fn read<T>(&self, window: WindowId, read: impl FnOnce(&WindowInfo) -> T) -> Option<T> {
        self.windows.lock().get(&window).map(read)
    }

    /// Change what is known of a window. Never emits: listeners read the windows too.
    pub fn update<T>(
        &self,
        window: WindowId,
        change: impl FnOnce(&mut WindowInfo) -> T,
    ) -> Option<T> {
        self.windows.lock().get_mut(&window).map(change)
    }

    /// Note whether the window's page can go back and forward; `true` when that is news.
    pub fn note_history(&self, window: WindowId, back: bool, forward: bool) -> bool {
        self.update(window, |w| {
            let before = (w.can_go_back, w.can_go_forward);
            (w.can_go_back, w.can_go_forward) = (back, forward);
            before != (back, forward)
        })
        .unwrap_or(false)
    }

    pub fn emit(&self, window: WindowId, event: WindowEvent) {
        self.state.emit_window(window, event);
    }

    /// Whether `generation` is still the window's newest load.
    pub fn is_current_load(&self, window: WindowId, generation: u64) -> bool {
        self.read(window, |w| w.generation == generation) == Some(true)
    }

    /// Tell whoever waits for this load how it ended.
    pub fn finish_load(&self, window: WindowId, generation: u64, result: Result<(), LoadError>) {
        let waiter = self.update(window, |w| match &w.waiter {
            Some(waiter) if waiter.generation == generation => w.waiter.take(),
            _ => None,
        });
        if let Some(Some(waiter)) = waiter {
            let _ = waiter.done.send(result);
        }
    }
}
