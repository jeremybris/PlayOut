//! The API one window's page talks to: the counterpart of the preload bridge (`ipcRenderer.invoke` and the
//! `IPC_EVENT_CHANNEL` listener) of the original.
//!
//! * A call goes through the gate every invoke went through ([`playout_core::ipc::register::ipc_main`]) and runs on the
//!   backend's runtime, not on the window's thread: the original's handlers ran in the main process, so a slow one
//!   never held the page up, and a page that lost interest (a closed screen, a reload) never cut one short.
//! * Calls start in the order the page made them, as the main process took them off the bridge one after the other:
//!   each runs up to where it first waits, then the next one starts ([`StartOrder`]).
//! * An event reaches the page only when the backend sends it to this window
//!   (`webContents.send` → [`playout_core::host::WindowHost::send_event`]).

use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use parking_lot::Mutex;
use playout_core::ipc::register::{ipc_main, IpcMain, IpcMainInvokeEvent};
use playout_shared::api::{ApiError, ApiMethod, ApiResult, EventHub, PlayOutApi};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// How often a call that came before the backend registered its handlers looks for them.
const HANDLERS_POLL: Duration = Duration::from_millis(20);
/// How long such a call waits at most. Then it fails as an invoke without a handler does.
const HANDLERS_WAIT: Duration = Duration::from_secs(120);

/// The order a page's calls start in: the order they were made.
///
/// Every call is a task of its own, and the runtime starts tasks in any order. So each call waits until the one before
/// it has run up to its first wait (or has ended, or failed). What it does after that holds nobody up.
#[derive(Default)]
struct StartOrder {
    /// Closes when the newest call has started.
    newest: Mutex<Option<oneshot::Receiver<()>>>,
}

/// One call's place in the [`StartOrder`]. Dropping it lets the next call start.
struct Turn {
    before: Option<oneshot::Receiver<()>>,
    /// Never sent on: the next call waits for it to go away, which it does also when this call panics.
    started: oneshot::Sender<()>,
}

impl StartOrder {
    /// The next place in line.
    fn take_turn(&self) -> Turn {
        let (started, next) = oneshot::channel();
        Turn {
            before: self.newest.lock().replace(next),
            started,
        }
    }
}

impl Turn {
    /// Wait until every call made before this one has started.
    async fn come(&mut self) {
        if let Some(before) = self.before.take() {
            let _ = before.await;
        }
    }

    /// Run `call`, and let the next one start as soon as this one waits for something.
    async fn run<F: Future>(self, call: F) -> F::Output {
        let mut call = pin!(call);
        let first = poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
        drop(self.started);
        match first {
            Poll::Ready(result) => result,
            Poll::Pending => call.await,
        }
    }
}

pub struct WindowApi {
    runtime: Handle,
    ipc: &'static IpcMain,
    order: StartOrder,
    /// The document the calls come from (`event.senderFrame.url`).
    frame: String,
    hub: EventHub,
}

impl WindowApi {
    /// The API of a page showing `frame`; `hub` is what [`EventHub::emit`] is called on to send it an event.
    pub fn new(runtime: Handle, frame: String, hub: EventHub) -> Self {
        Self {
            runtime,
            ipc: ipc_main(),
            order: StartOrder::default(),
            frame,
            hub,
        }
    }

    pub fn hub(&self) -> &EventHub {
        &self.hub
    }

    /// One invoke: `call` runs the backend's handler. Its place in line is taken when this is first polled.
    ///
    /// PORT-NOTE: the original loaded the page and registered the handlers in one turn of the event loop, so no
    /// invoke could come first. The start-up awaits in between here, so an early call waits for the handlers (and
    /// the calls after it for their turn).
    pub(crate) async fn call<T, F, Fut>(&self, method: ApiMethod, call: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<dyn PlayOutApi>) -> Fut + Send + 'static,
        Fut: Future<Output = ApiResult<T>> + Send + 'static,
    {
        let event = IpcMainInvokeEvent::from_url(self.frame.clone());
        let ipc = self.ipc;
        let mut turn = self.order.take_turn();
        let running = playout_core::main_process::spawn_awaited_on(&self.runtime, async move {
            // Counted from here, not from its turn: calls that wait together give up together.
            let deadline = Instant::now() + HANDLERS_WAIT;
            turn.come().await;
            let _ = tokio::time::timeout_at(deadline, async {
                while ipc.handlers().is_none() {
                    tokio::time::sleep(HANDLERS_POLL).await;
                }
            })
            .await;
            turn.run(ipc.invoke(&event, method, call)).await
        });
        match running.await {
            Ok(result) => result,
            Err(err) => Err(ApiError::new(format!("{} failed: {err}", method.as_str()))),
        }
    }
}

#[cfg(test)]
#[path = "window_api_tests.rs"]
mod tests;
