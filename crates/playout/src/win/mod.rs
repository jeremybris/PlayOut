//! The host on Windows: what Electron gave the original, made of Win32 windows, Dioxus desktop (tao, wry) and WebView2.
//!
//! * [`host`]: `DesktopHost`, the implementation of `playout_core::host::Host`. Its getters answer from [`shared`].
//! * [`shared`]: the state every thread reads, and the queue of work for the UI thread.
//! * [`ui`]: the UI thread: the event loop, the queue, the system's messages (sleep, lock, displays).
//! * [`shell`]: one window. A plain Win32 window that carries every option of `WindowOptions`; its page fills it.
//! * [`page`]: what a window shows: PlayOut's own UI (a Dioxus window, child of the shell) or an address (a wry web
//!   view in the shell). A window can go from one to the other and back (window_park.rs) and stays the same window.
//! * [`com`]: what is asked of WebView2 directly.
//! * [`freeze`]: notes what the UI thread was doing when it stops answering.
//! * [`offscreen`]: the frames of a page that is never on screen (the in-game overlay).

pub mod com;
pub mod dialogs;
pub mod displays;
pub mod freeze;
pub mod host;
pub mod offscreen;
pub mod page;
pub mod processes;
pub mod shared;
pub mod shell;
pub mod tray;
pub mod ui;
