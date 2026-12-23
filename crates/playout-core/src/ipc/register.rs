// The gate every API call from a screen goes through (port of src/main/ipc/register.ts).
//
// PORT-NOTE: Electron's `ipcMain.handle(channel, (event, ...args) => handler(...args))` took untyped arguments off a
// process boundary and spread them into the handler. There is no such boundary here: the UI calls the typed
// `PlayOutApi` in this process (PORTING.md, host table: "`ipcMain.handle`, `contextBridge` → none"). What register.ts
// did beyond the plumbing is kept as it was: the handlers are registered once, under one channel per method; an
// invoke names the frame it came from, and one from any document but the app's own is refused with `Unauthorized`
// before the handler runs; a handler's error is logged and handed on with a clean message. The untyped dispatch
// itself (`handler(...args)` by channel name) is replaced by [`IpcMain::invoke`], which takes the method and the
// typed call (notes/not-ported/core_ipc_1.md).

use std::future::Future;
use std::sync::{Arc, LazyLock};

use parking_lot::RwLock;
use playout_shared::api::{ipc_channel, ApiError, ApiMethod, ApiResult, PlayOutApi};
use playout_shared::panics::{catch_panic_async, panic_text};

use crate::logger::{create_logger, Logger};
use crate::util::app_origin::is_app_url;

/// Main-process implementation of every invokable PlayOutApi method.
pub use super::handlers::ApiHandlers;

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("ipc"));

/// Decides whether the frame that sent an invoke may use the API.
pub type IsTrustedSender = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct RegisterIpcOptions {
    /// Decides whether the frame that sent an invoke may use the API. Defaults to [`is_app_url`]: only the app's
    /// own document (dev server origin or packaged index.html) is trusted, so a page the window was navigated to by
    /// a dropped link or file gets `Unauthorized` for every call.
    pub is_trusted_sender: Option<IsTrustedSender>,
}

/// The frame an invoke came from (`event.senderFrame`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenderFrame {
    pub url: String,
}

/// What Electron handed a handler with every invoke (`IpcMainInvokeEvent`): here, the frame it came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IpcMainInvokeEvent {
    /// None when the frame is gone or unknown.
    pub sender_frame: Option<SenderFrame>,
}

impl IpcMainInvokeEvent {
    /// An invoke from the frame showing `url`.
    pub fn from_url(url: impl Into<String>) -> Self {
        Self {
            sender_frame: Some(SenderFrame { url: url.into() }),
        }
    }
}

/// URL of the frame an invoke came from, or '' when the frame is gone or unknown.
pub fn sender_url(event: &IpcMainInvokeEvent) -> String {
    event
        .sender_frame
        .as_ref()
        .map(|frame| frame.url.clone())
        .unwrap_or_default()
}

struct Registered {
    handlers: Arc<dyn PlayOutApi>,
    trusted: IsTrustedSender,
    channels: Vec<String>,
}

/// What `ipcMain` was to register.ts: where the handlers are registered and invokes arrive.
#[derive(Default)]
pub struct IpcMain {
    registered: RwLock<Option<Registered>>,
}

impl IpcMain {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the handlers for every method. Invokes from any frame other than the app document are rejected
    /// before the handler runs; handler errors are logged and re-thrown with a clean message.
    pub fn register(&self, handlers: Arc<dyn PlayOutApi>, options: RegisterIpcOptions) {
        let trusted = options
            .is_trusted_sender
            .unwrap_or_else(|| Arc::new(|url: &str| is_app_url(Some(url), None)));
        let channels = ApiMethod::ALL.iter().map(|m| ipc_channel(*m)).collect();
        *self.registered.write() = Some(Registered {
            handlers,
            trusted,
            channels,
        });
    }

    /// The channels handled (one per API method once registered).
    pub fn channels(&self) -> Vec<String> {
        self.registered
            .read()
            .as_ref()
            .map(|registered| registered.channels.clone())
            .unwrap_or_default()
    }

    /// The registered handlers, for a caller that is the app itself (no frame to check).
    pub fn handlers(&self) -> Option<Arc<dyn PlayOutApi>> {
        self.registered
            .read()
            .as_ref()
            .map(|registered| registered.handlers.clone())
    }

    /// One invoke of `method` from the frame of `event`: `call` runs the handler with the arguments it was sent.
    pub async fn invoke<T, F, Fut>(
        &self,
        event: &IpcMainInvokeEvent,
        method: ApiMethod,
        call: F,
    ) -> ApiResult<T>
    where
        F: FnOnce(Arc<dyn PlayOutApi>) -> Fut,
        Fut: Future<Output = ApiResult<T>>,
    {
        let found = {
            let registered = self.registered.read();
            registered
                .as_ref()
                .map(|registered| (registered.handlers.clone(), registered.trusted.clone()))
        };
        let Some((handlers, trusted)) = found else {
            // Electron's own answer for a channel nothing handles.
            return Err(ApiError::new(format!(
                "No handler registered for '{}'",
                ipc_channel(method)
            )));
        };
        let method_name = method.as_str();
        let from = sender_url(event);
        if !trusted(&from) {
            let shown = if from.is_empty() {
                "(unknown frame)"
            } else {
                from.as_str()
            };
            LOG.error(format!("{method_name} rejected: untrusted sender {shown}"));
            return Err(ApiError::new("Unauthorized"));
        }
        // A handler that panics fails its call only: what Electron did with one that threw. (`call` itself runs inside
        // the caught future too.)
        let answer = catch_panic_async(async move { call(handlers).await })
            .await
            .unwrap_or_else(|panic| Err(ApiError::new(panic_text(&*panic))));
        match answer {
            Ok(value) => Ok(value),
            Err(err) => {
                let message = err.to_string();
                LOG.error(format!("{method_name} failed: {message}"));
                Err(ApiError::new(message))
            }
        }
    }
}

static IPC_MAIN: LazyLock<IpcMain> = LazyLock::new(IpcMain::new);

/// The program's `ipcMain`.
pub fn ipc_main() -> &'static IpcMain {
    &IPC_MAIN
}

/// Register the handlers for every method on the program's [`ipc_main`]. Invokes from any frame other than the app
/// document are rejected before the handler runs; handler errors are logged and re-thrown with a clean message.
pub fn register_ipc(handlers: Arc<dyn PlayOutApi>, options: RegisterIpcOptions) {
    ipc_main().register(handlers, options);
}
