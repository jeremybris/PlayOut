//! The in-game overlay's frames (docs/home-overlay.md, "In-game overlay"): a hidden offscreen window renders the
//! overlay page (the app with ?overlay=1&ingame=1) at the game's back-buffer size, and every paint goes down the pipe
//! as a FRAME holding the part that changed. It is created on the first in-game open and kept, so the next open is
//! quick; it receives the app's events like the overlay window (suite.ingameWindow).

use std::sync::{Arc, LazyLock, Weak};

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use regex::Regex;

use super::protocol::{encode_frame, FrameRect, FRAME_HEADER_BYTES, MAX_PAYLOAD_BYTES};
use super::session::{FrameSink, IngamePump, PrepareSize};
use crate::host::{
    host, Bitmap, Bounds, BrowserWindow, Host, OffscreenOptions, PaintFrame, WindowEvent, WindowId,
    WindowKind, WindowOpenDecision, WindowOptions,
};
use crate::logger::Logger;
use crate::overlay::overlay_window::overlay_window_options;
use crate::util::app_origin::is_app_url;

pub const FRAME_RATE: u32 = 60;

/// The host's paint rectangle (Electron's).
pub type PaintRect = Bounds;

/// The part of a `NativeImage` the pump reads: the host's [`Bitmap`].
pub type PumpImage = Bitmap;

/// The offscreen window the pump drives.
///
/// PORT-NOTE: TS described the part of Electron's `BrowserWindow` it used as an interface, so tests could pass a
/// fake window. Here the window is the host's [`BrowserWindow`], and tests run on the fake host
/// ([`FramePumpDeps::host`]).
pub type PumpWin = BrowserWindow;

/// Where the frames go: the encoded FRAME message; false when it was not written.
pub type FrameSinkFn = Arc<dyn Fn(Vec<u8>) -> bool + Send + Sync>;

pub struct FramePumpDeps {
    pub log: Logger,
    // NOT-PORTED: `preload` (the path of Electron's preload script): there is no preload bridge, the page is
    // PlayOut's own UI and reaches the API directly (as overlay_window.rs).
    /// Load the app page with ?overlay=1&ingame=1 into the window.
    pub load: Arc<dyn Fn(&BrowserWindow) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    /// The display scale factor the page renders with (the game's monitor).
    pub scale_factor: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// Where the window is made (tests pass the fake host; the TS `createWindow`). Defaults to [`host()`].
    pub host: Option<Arc<dyn Host>>,
    /// Tests: which address is the app's own page. Defaults to [`is_app_url`] (the TS test mocked that module).
    pub is_app_url: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
}

/// The offscreen window: the overlay window's options, offscreen at `scale`, never shown.
///
/// PORT-NOTE: TS took Electron's `preload` path first; it has no counterpart (see [`FramePumpDeps`]). Electron's
/// `useSharedTexture: false` has none either: the host always hands frames out as bitmaps ([`WindowEvent::Paint`]).
pub fn frame_pump_options(scale: f64) -> WindowOptions {
    let base = overlay_window_options();
    let mut web_preferences = base.web_preferences.clone();
    web_preferences.offscreen = Some(OffscreenOptions {
        device_scale_factor: scale,
    });
    WindowOptions {
        label: "ingame".to_string(),
        kind: WindowKind::Offscreen,
        show: false,
        transparent: true,
        background_color: Some("#00000000".to_string()),
        focusable: false,
        title: "PlayOut in-game overlay".to_string(),
        web_preferences,
        ..base
    }
}

/// The host's paint rectangle may be in DIP or in pixels: the rectangle sent covers both readings (the second one
/// scaled by `ratio`, pixels per DIP), so no change is ever missed.
pub fn dirty_pixels(dirty: FrameRect, ratio: f64) -> FrameRect {
    // `!(ratio > 0)`: a NaN ratio leaves the rectangle as it is, too.
    if ratio.is_nan() || ratio <= 0.0 || (ratio - 1.0).abs() < 1e-6 {
        return dirty;
    }
    let x = dirty.x.min(dirty.x * ratio);
    let y = dirty.y.min(dirty.y * ratio);
    let right = (dirty.x + dirty.w).max((dirty.x + dirty.w) * ratio);
    let bottom = (dirty.y + dirty.h).max((dirty.y + dirty.h) * ratio);
    FrameRect {
        x,
        y,
        w: right - x,
        h: bottom - y,
    }
}

/// `/^https?:/i`
static HTTP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?:").expect("valid http pattern"));

type Loaded = Shared<BoxFuture<'static, bool>>;

fn not_loaded() -> Loaded {
    futures::future::ready(false).boxed().shared()
}

/// JS's `Math.round`.
fn round(x: f64) -> f64 {
    (x + 0.5).floor()
}

struct State {
    win: Option<BrowserWindow>,
    win_scale: f64,
    loaded: Loaded,
    sink: Option<FrameSinkFn>,
    need_full: bool,
    /// Counts the times a whole frame was asked for, so a paint under way does not take the request back.
    full_asked: u64,
    /// The page's size in DIP.
    dip: (i32, i32),
    disposed: bool,
}

impl State {
    fn ask_full(&mut self) {
        self.need_full = true;
        self.full_asked += 1;
    }
}

struct Inner {
    log: Logger,
    load: Arc<dyn Fn(&BrowserWindow) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    scale_factor: Arc<dyn Fn() -> f64 + Send + Sync>,
    host: Arc<dyn Host>,
    is_app_url: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    st: Mutex<State>,
}

impl Inner {
    fn alive(&self) -> Option<BrowserWindow> {
        let win = self.st.lock().win.clone();
        win.filter(|w| !w.is_destroyed())
    }

    fn is_current(&self, id: WindowId) -> bool {
        self.st.lock().win.as_ref().is_some_and(|w| w.id() == id)
    }

    /// The window `id` is gone: the next prepare() makes a new one.
    fn forget(&self, id: WindowId) {
        let mut st = self.st.lock();
        if st.win.as_ref().is_some_and(|w| w.id() == id) {
            st.win = None;
            st.sink = None;
            st.dip = (0, 0);
        }
    }

    fn on_paint(&self, frame: &PaintFrame) {
        let (sink, need_full, asked, dip_width) = {
            let st = self.st.lock();
            let Some(sink) = st.sink.clone() else {
                return;
            };
            (sink, st.need_full, st.full_asked, st.dip.0)
        };
        let image = &frame.image;
        if image.width == 0 || image.height == 0 {
            return;
        }
        let dirty = frame.dirty;
        let rect = FrameRect {
            x: f64::from(dirty.x),
            y: f64::from(dirty.y),
            w: f64::from(dirty.width),
            h: f64::from(dirty.height),
        };
        let full = need_full || dirty.width == 0 || dirty.height == 0;
        let area = if full {
            FrameRect {
                x: 0.0,
                y: 0.0,
                w: f64::from(image.width),
                h: f64::from(image.height),
            }
        } else {
            dirty_pixels(
                rect,
                if dip_width != 0 {
                    f64::from(image.width) / f64::from(dip_width)
                } else {
                    1.0
                },
            )
        };
        let message = match encode_frame(image.to_bitmap(), image.width, image.height, &area) {
            Ok(Some(message)) => message,
            Ok(None) => return,
            Err(err) => {
                self.log
                    .warn_with("ingame: frame could not be encoded", err);
                self.st.lock().ask_full();
                return;
            }
        };
        // A frame the pipe could not take is lost: the next one goes whole.
        let sent = sink(message);
        let mut st = self.st.lock();
        if !sent {
            st.ask_full();
        } else if st.full_asked == asked {
            st.need_full = false;
        }
    }

    fn create(self: &Arc<Self>, scale: f64) -> anyhow::Result<BrowserWindow> {
        let w = BrowserWindow::create(&self.host, frame_pump_options(scale))?;
        let id = w.id();
        {
            let mut st = self.st.lock();
            st.win = Some(w.clone());
            st.win_scale = scale;
            // A new window has the host's default size: prepare() sizes it whatever the last window's size was.
            st.dip = (0, 0);
            st.ask_full();
        }
        // The listeners hold the pump weakly and the window by its id: the host keeps them as long as the window.
        let weak: Weak<Inner> = Arc::downgrade(self);
        let _ = w.on(move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            match event {
                WindowEvent::Closed => inner.forget(id),
                // A page that crashed paints nothing: the window is dropped, so the next prepare() makes a new one
                // (and the open in progress, if any, falls back to the window overlay rather than showing nothing
                // over a blocked game).
                WindowEvent::RenderProcessGone { reason } => {
                    inner.log.warn(format!(
                        "ingame: overlay page gone ({}); it is made again next time",
                        if reason.is_empty() {
                            "unknown"
                        } else {
                            reason.as_str()
                        }
                    ));
                    inner.forget(id);
                    let w = BrowserWindow::from_id(&inner.host, id);
                    if !w.is_destroyed() {
                        w.destroy();
                    }
                }
                WindowEvent::Paint(frame) => {
                    if inner.is_current(id) {
                        inner.on_paint(frame);
                    }
                }
                _ => {}
            }
        });
        let runtime = tokio::runtime::Handle::try_current().ok();
        {
            let host = self.host.clone();
            let runtime = runtime.clone();
            w.set_window_open_handler(move |url| {
                if HTTP.is_match(url) {
                    if let Some(runtime) = &runtime {
                        let (host, url) = (host.clone(), url.to_string());
                        runtime.spawn(async move {
                            let _ = host.open_external(&url).await;
                        });
                    }
                }
                WindowOpenDecision::Deny
            });
        }
        {
            // One guard for 'will-navigate' and 'will-redirect'.
            let is_app = self.is_app_url.clone();
            let log = self.log.clone();
            let _ = w.on_navigation(move |request| {
                let url = request.url.as_str();
                if is_app(url) {
                    return false;
                }
                log.warn(format!("ingame: blocked navigation to {url}"));
                true
            });
        }
        w.set_frame_rate(FRAME_RATE);
        // Nothing is painted until the overlay is shown in a game.
        w.stop_painting();
        let load = (self.load)(&w);
        let log = self.log.clone();
        let loading = async move {
            match load.await {
                Ok(()) => true,
                Err(err) => {
                    log.error_with("ingame: overlay page load failed", err);
                    false
                }
            }
        };
        // The load starts now, whoever waits for it (TS called `deps.load` here).
        let loaded: Loaded = match runtime {
            Some(runtime) => {
                let task = crate::main_process::spawn_awaited_on(&runtime, loading);
                async move { task.await.unwrap_or(false) }.boxed().shared()
            }
            None => loading.boxed().shared(),
        };
        self.st.lock().loaded = loaded;
        self.log.info(format!(
            "ingame: offscreen overlay window created (scale {scale})"
        ));
        Ok(w)
    }
}

/// The frame pump: [`IngamePump`] for the session, plus the window for the event broadcast.
#[derive(Clone)]
pub struct FramePump(Arc<Inner>);

impl FramePump {
    /// Get the offscreen page ready at the back buffer's size. False when it could not be.
    pub async fn prepare_size(&self, width: i64, height: i64) -> bool {
        let inner = &self.0;
        let log = &inner.log;
        if inner.st.lock().disposed || width <= 0 || height <= 0 {
            return false;
        }
        // A whole frame must fit one message (8K back buffers do not): the window overlay is used then.
        let frame_bytes = i128::from(width) * i128::from(height) * 4 + FRAME_HEADER_BYTES as i128;
        if frame_bytes > MAX_PAYLOAD_BYTES as i128 {
            log.info(format!(
                "ingame: a {width}x{height} back buffer is too large for the overlay's frames"
            ));
            return false;
        }
        let mut scale = 1.0;
        let s = (inner.scale_factor)();
        if s.is_finite() && s > 0.0 {
            scale = s;
        }
        let mut w = inner.alive();
        // The scale is fixed when the window is made: a different one needs a new window.
        let other_scale = (inner.st.lock().win_scale - scale).abs() > 1e-3;
        if let Some(old) = w.as_ref().filter(|_| other_scale) {
            inner.st.lock().sink = None;
            old.destroy();
            inner.st.lock().win = None;
            w = None;
        }
        let w = match w {
            Some(w) => w,
            None => match inner.create(scale) {
                Ok(w) => w,
                Err(err) => {
                    // PORT-NOTE: TS let `new BrowserWindow` throw out of prepare(); the answer here is "not
                    // ready", which is what the session made of that.
                    log.error_with("ingame: offscreen overlay window could not be made", err);
                    return false;
                }
            },
        };
        let loaded = inner.st.lock().loaded.clone();
        if !loaded.await {
            return false;
        }
        if inner.alive().map(|alive| alive.id()) != Some(w.id()) {
            return false;
        }
        let next = (
            round(width as f64 / scale).max(1.0) as i32,
            round(height as f64 / scale).max(1.0) as i32,
        );
        if next != inner.st.lock().dip {
            w.set_size(next.0, next.1);
            {
                let mut st = inner.st.lock();
                st.dip = next;
                st.ask_full();
            }
            log.info(format!(
                "ingame: overlay page at {}x{} DIP (scale {scale}) for a {width}x{height} back buffer",
                next.0, next.1
            ));
        }
        if inner.st.lock().sink.is_some() {
            w.invalidate();
        }
        true
    }

    /// Start sending frames to `sink` (a whole frame first).
    pub fn show_to(&self, sink: FrameSinkFn) {
        let inner = &self.0;
        let Some(w) = inner.alive() else {
            return;
        };
        {
            let mut st = inner.st.lock();
            st.sink = Some(sink);
            st.ask_full();
        }
        w.set_frame_rate(FRAME_RATE);
        w.start_painting();
        w.invalidate();
    }

    pub fn hide(&self) {
        let inner = &self.0;
        inner.st.lock().sink = None;
        if let Some(w) = inner.alive() {
            w.stop_painting();
        }
    }

    /// The offscreen window, for the event broadcast (`None` before the first in-game open).
    pub fn window(&self) -> Option<BrowserWindow> {
        self.0.alive()
    }

    pub fn dispose(&self) {
        let inner = &self.0;
        let w = inner.alive();
        {
            let mut st = inner.st.lock();
            st.disposed = true;
            st.sink = None;
            st.win = None;
        }
        if let Some(w) = w {
            w.destroy();
        }
    }
}

#[async_trait]
impl IngamePump for FramePump {
    async fn prepare(&self, size: PrepareSize) -> bool {
        self.prepare_size(size.width, size.height).await
    }

    fn show(&self, sink: Arc<dyn FrameSink>) {
        self.show_to(Arc::new(move |message: Vec<u8>| sink.send_frame(message)));
    }

    fn hide(&self) {
        FramePump::hide(self);
    }
}

pub fn create_frame_pump(deps: FramePumpDeps) -> FramePump {
    FramePump(Arc::new(Inner {
        log: deps.log,
        load: deps.load,
        scale_factor: deps.scale_factor,
        host: deps.host.unwrap_or_else(host),
        is_app_url: deps
            .is_app_url
            .unwrap_or_else(|| Arc::new(|url: &str| is_app_url(Some(url), None))),
        st: Mutex::new(State {
            win: None,
            win_scale: 1.0,
            loaded: not_loaded(),
            sink: None,
            need_full: true,
            full_asked: 0,
            dip: (0, 0),
            disposed: false,
        }),
    }))
}
