//! PlayOut: the program. It puts the backend (`playout_core`), the UI (`playout_ui`) and the window system together:
//! what Electron's binary, the main process' entry (upstream/src/main/index.ts) and the preload bridge were.
//!
//! The backend runs on a tokio runtime of its own threads; this thread runs the windows. A run that shows nothing
//! (`--stream-launch`, a second PlayOut that only wakes the first) never starts the window system.
//!
//! The command line is read by `playout_core::main_process::run` and by the host (`--user-data-dir=`).

// A packaged build is a program with windows, not a console program (Electron's was one too).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod display_layout;
#[cfg(windows)]
mod frame_diff;
#[cfg(windows)]
mod keys;
#[cfg(windows)]
mod url_filter;
#[cfg(windows)]
mod win;
#[cfg(windows)]
mod window_api;
#[cfg(windows)]
mod window_api_methods;

/// Stack of the runtime's threads: the backend's start-up is one large future, polled deep in a debug build.
const THREAD_STACK: usize = 16 * 1024 * 1024;

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("playout")
        .thread_stack_size(THREAD_STACK)
        .build()
}

#[cfg(windows)]
fn main() {
    use std::sync::{mpsc, Arc};

    use win::host::DesktopHost;

    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(err) => {
            playout_core::host::os::show_error_box(
                "PlayOut",
                &format!("PlayOut cannot start: {err}"),
            );
            std::process::exit(1);
        }
    };
    let (start_ui, ui_wanted) = mpsc::channel();
    let host = Arc::new(DesktopHost::new(runtime.handle().clone(), start_ui));
    playout_core::host::set_host(host.clone());

    // Dioxus runs its own timers and connections on the runtime this thread is in.
    let _entered = runtime.enter();
    // PORT-NOTE: the logger is started by the start-up itself, as in the original: a mock run first moves the data
    // folder its files go to.
    runtime.spawn(playout_core::main_process::run());

    // The sender lives in the host, which lives as long as the program: this ends with the first window, dialog or
    // tray icon, or never (the run ends the process itself).
    match ui_wanted.recv() {
        Ok(()) => {
            // Electron brought its own browser; without WebView2 there is no page to show the reason in.
            if let Err(err) = dioxus::desktop::wry::webview_version() {
                playout_core::logger::log::error!("no WebView2 on this PC: {err}");
                playout_core::host::os::show_error_box(
                    "PlayOut",
                    "PlayOut needs the Microsoft Edge WebView2 Runtime, and this PC does not have it.\n\nInstall it \
                     from https://developer.microsoft.com/microsoft-edge/webview2/consumer, close this message and start \
                     PlayOut again.",
                );
                std::process::exit(1);
            }
            win::ui::run(host)
        }
        Err(_) => std::process::exit(0),
    }
}

// NOT-PORTED: the window host off Windows (notes/not-ported/bin.md). The parts of PlayOut that need no window work.
#[cfg(not(windows))]
fn main() {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("PlayOut cannot start: {err}");
            std::process::exit(1);
        }
    };
    runtime.block_on(playout_core::main_process::run());
}
