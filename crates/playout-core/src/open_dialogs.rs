// Native file pickers open on PlayOut's windows: the main window's page is never unloaded (window_park.rs) while one
// is open, since its answer goes back to that page.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::host::{host, BrowserWindow, OpenDialogOptions, OpenDialogReturnValue};

static OPEN: AtomicUsize = AtomicUsize::new(0);

/// How many native dialogs PlayOut has open now.
pub fn open_dialog_count() -> usize {
    OPEN.load(Ordering::SeqCst)
}

/// Counts one dialog until dropped (also when the future showing it is dropped before it settles).
struct OpenDialog;

impl OpenDialog {
    fn new() -> Self {
        OPEN.fetch_add(1, Ordering::SeqCst);
        OpenDialog
    }
}

impl Drop for OpenDialog {
    fn drop(&mut self) {
        // `Math.max(0, open - 1)`.
        let _ = OPEN.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |open| {
            Some(open.saturating_sub(1))
        });
    }
}

/// Count `shown` as an open dialog until it settles.
pub async fn track_dialog<T>(shown: impl Future<Output = T>) -> T {
    let _open = OpenDialog::new();
    shown.await
}

/// `dialog.showOpenDialog`, counted while it is open. `window`: the window the dialog opens on, if any.
pub async fn show_open_dialog(
    window: Option<&BrowserWindow>,
    options: OpenDialogOptions,
) -> anyhow::Result<OpenDialogReturnValue> {
    let owner = window.map(BrowserWindow::id);
    // The window's own host when there is one (the same as host() outside tests).
    let host = window.map(|w| w.host().clone()).unwrap_or_else(host);
    track_dialog(host.show_open_dialog(owner, options)).await
}
