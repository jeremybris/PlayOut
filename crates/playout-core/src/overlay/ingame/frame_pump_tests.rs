// PORT-NOTE: the TS tests passed a fake window through `createWindow`; here the pump runs on the fake host
// (`FramePumpDeps::host`), which records what the window was told and hands out the frames.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;

use super::frame_pump::{
    create_frame_pump, dirty_pixels, frame_pump_options, FramePump, FramePumpDeps,
};
use super::protocol::{FrameRect, ToDll, HEADER_BYTES};
use super::session::{FrameSink, IngamePump, PrepareSize};
use crate::host::testing::{FakeHost, FakeWindow};
use crate::host::{
    Bitmap, Bounds, BrowserWindow, OffscreenOptions, PaintFrame, WindowEvent, WindowId, WindowKind,
};
use crate::logger::Logger;

fn image(width: u32, height: u32) -> Arc<Bitmap> {
    let len = (width * height * 4) as usize;
    Arc::new(Bitmap {
        width,
        height,
        bgra: (0..len).map(|i| (i & 0xff) as u8).collect(),
    })
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The FRAME's x, y, w, h, fullWidth, fullHeight.
fn frame_fields(m: &[u8]) -> Vec<u32> {
    assert_eq!(u32_at(m, 0), ToDll::FRAME);
    [0, 4, 8, 12, 16, 20]
        .iter()
        .map(|o| u32_at(m, HEADER_BYTES + o))
        .collect()
}

/// Where a test's frames go.
struct Sink {
    frames: Mutex<Vec<Vec<u8>>>,
    accept: AtomicBool,
}

impl Sink {
    fn new(accept: bool) -> Arc<Self> {
        Arc::new(Sink {
            frames: Mutex::new(Vec::new()),
            accept: AtomicBool::new(accept),
        })
    }

    fn frames(&self) -> Vec<Vec<u8>> {
        self.frames.lock().clone()
    }
}

impl FrameSink for Sink {
    fn send_frame(&self, message: Vec<u8>) -> bool {
        self.frames.lock().push(message);
        self.accept.load(Ordering::SeqCst)
    }
}

struct Setup {
    pump: FramePump,
    fake: Arc<FakeHost>,
    loads: Arc<AtomicUsize>,
    fail_next_load: Arc<AtomicBool>,
    scale: Arc<Mutex<f64>>,
}

impl Setup {
    /// Every window the pump made, oldest first.
    fn wins(&self) -> Vec<FakeWindow> {
        self.fake.windows()
    }

    fn size(&self, at: usize) -> (i32, i32) {
        let bounds = self.wins()[at].bounds;
        (bounds.width, bounds.height)
    }

    async fn prepare(&self, width: i64, height: i64) -> bool {
        self.pump.prepare(PrepareSize { width, height }).await
    }

    fn paint(&self, window: WindowId, dirty: Bounds, image: Arc<Bitmap>) {
        self.fake.paint(window, PaintFrame { dirty, image });
    }
}

fn setup(scale: f64) -> Setup {
    let fake = FakeHost::new();
    let loads = Arc::new(AtomicUsize::new(0));
    let fail_next_load = Arc::new(AtomicBool::new(false));
    let scale = Arc::new(Mutex::new(scale));
    let pump = create_frame_pump(FramePumpDeps {
        log: Logger::silent(),
        load: {
            let (loads, fail) = (loads.clone(), fail_next_load.clone());
            Arc::new(move |_win: &BrowserWindow| {
                loads.fetch_add(1, Ordering::SeqCst);
                let failed = fail.swap(false, Ordering::SeqCst);
                async move {
                    if failed {
                        anyhow::bail!("nope");
                    }
                    Ok(())
                }
                .boxed()
            })
        },
        scale_factor: {
            let scale = scale.clone();
            Arc::new(move || *scale.lock())
        },
        host: Some(fake.as_host()),
        is_app_url: Some(Arc::new(|url: &str| url.starts_with("file:///app/"))),
    });
    Setup {
        pump,
        fake,
        loads,
        fail_next_load,
        scale,
    }
}

// --- framePumpOptions ----------------------------------------------------------------------------------------------

#[test]
fn is_the_overlay_window_offscreen_transparent_hidden_at_the_scale_without_a_shared_texture() {
    let o = frame_pump_options(1.5);
    assert!(!o.show);
    assert!(o.transparent);
    assert_eq!(o.background_color.as_deref(), Some("#00000000"));
    assert!(!o.frame);
    assert_eq!(o.kind, WindowKind::Offscreen);
    assert!(!o.focusable);
    // `preload`, `sandbox`, `contextIsolation` and `nodeIntegration` have no counterpart: a page has no Node, and
    // the host hands frames out as bitmaps (no shared texture).
    assert_eq!(
        o.web_preferences.offscreen,
        Some(OffscreenOptions {
            device_scale_factor: 1.5
        })
    );
}

// --- dirtyPixels ---------------------------------------------------------------------------------------------------

#[test]
fn covers_the_rectangle_read_both_in_dip_and_in_pixels() {
    let rect = |x, y, w, h| FrameRect { x, y, w, h };
    assert_eq!(
        dirty_pixels(rect(10.0, 10.0, 5.0, 5.0), 1.0),
        rect(10.0, 10.0, 5.0, 5.0)
    );
    assert_eq!(
        dirty_pixels(rect(10.0, 20.0, 10.0, 10.0), 2.0),
        rect(10.0, 20.0, 30.0, 40.0)
    );
}

// --- createFramePump -----------------------------------------------------------------------------------------------

#[tokio::test]
async fn creates_the_window_once_loads_it_and_sizes_the_page_to_the_back_buffer() {
    let s = setup(1.0);
    assert!(s.prepare(1920, 1080).await);
    assert!(s.prepare(1920, 1080).await);
    assert_eq!(s.wins().len(), 1);
    assert_eq!(s.loads.load(Ordering::SeqCst), 1);
    assert_eq!(s.size(0), (1920, 1080));
    assert_eq!(s.fake.calls_of("set_bounds").len(), 1);
    // Nothing is painted before show.
    assert!(!s.wins()[0].painting);
    assert_eq!(s.pump.window().map(|w| w.id()), Some(s.wins()[0].id));
}

#[tokio::test]
async fn renders_at_the_display_scale_dip_size_is_back_buffer_over_scale() {
    let s = setup(1.5);
    s.prepare(2560, 1440).await;
    assert_eq!(s.size(0), (1707, 960));
    // A different scale needs a new window.
    *s.scale.lock() = 1.0;
    s.prepare(2560, 1440).await;
    assert_eq!(s.wins().len(), 2);
    assert!(s.wins()[0].destroyed);
    assert_eq!(s.size(1), (2560, 1440));
}

#[tokio::test]
async fn sends_a_whole_frame_first_then_the_changed_rectangles_while_shown() {
    let s = setup(1.0);
    s.prepare(4, 3).await;
    let sink = Sink::new(true);
    s.pump.show(sink.clone());
    let w = s.wins()[0].clone();
    assert_eq!(w.frame_rate, 60);
    let calls = s.fake.calls();
    assert_eq!(
        calls[calls.len() - 2..],
        ["start_painting ingame", "invalidate ingame"]
    );
    s.paint(w.id, Bounds::new(1, 1, 1, 1), image(4, 3));
    s.paint(w.id, Bounds::new(1, 1, 2, 1), image(4, 3));
    let frames = sink.frames();
    assert_eq!(frame_fields(&frames[0]), vec![0, 0, 4, 3, 4, 3]);
    assert_eq!(frame_fields(&frames[1]), vec![1, 1, 2, 1, 4, 3]);
    // The pixels are the bitmap's rows.
    assert_eq!(
        &frames[1][HEADER_BYTES + 24..],
        &image(4, 3).to_bitmap()[20..28]
    );

    s.pump.hide();
    assert!(!s.wins()[0].painting);
    // A frame that still arrives goes nowhere.
    s.fake.emit_window(
        w.id,
        WindowEvent::Paint(PaintFrame {
            dirty: Bounds::new(0, 0, 1, 1),
            image: image(4, 3),
        }),
    );
    assert_eq!(sink.frames().len(), 2);
}

#[tokio::test]
async fn sends_the_whole_image_again_after_the_pipe_dropped_a_frame() {
    let s = setup(1.0);
    s.prepare(4, 3).await;
    let sink = Sink::new(false);
    s.pump.show(sink.clone());
    let id = s.wins()[0].id;
    s.paint(id, Bounds::new(0, 0, 4, 3), image(4, 3));
    sink.accept.store(true, Ordering::SeqCst);
    s.paint(id, Bounds::new(1, 1, 1, 1), image(4, 3));
    s.paint(id, Bounds::new(1, 1, 1, 1), image(4, 3));
    let rects: Vec<Vec<u32>> = sink
        .frames()
        .iter()
        .map(|m| frame_fields(m)[..4].to_vec())
        .collect();
    assert_eq!(
        rects,
        vec![vec![0, 0, 4, 3], vec![0, 0, 4, 3], vec![1, 1, 1, 1]]
    );
}

#[tokio::test]
async fn uses_the_painted_image_size_so_a_rounded_page_size_still_fills_the_back_buffer() {
    let s = setup(1.5);
    s.prepare(5, 5).await;
    let sink = Sink::new(true);
    s.pump.show(sink.clone());
    s.paint(s.wins()[0].id, Bounds::new(0, 0, 3, 3), image(5, 5));
    assert_eq!(frame_fields(&sink.frames()[0]), vec![0, 0, 5, 5, 5, 5]);
}

#[tokio::test]
async fn fails_to_prepare_when_the_page_does_not_load_and_blocks_navigation_away_from_the_app() {
    let s = setup(1.0);
    s.fail_next_load.store(true, Ordering::SeqCst);
    assert!(!s.prepare(10, 10).await);
    let id = s.wins()[0].id;
    // The fake host answers whether the navigation went through (TS: whether it was prevented).
    assert!(!s.fake.navigate(id, "https://evil.example"));
    assert!(s.fake.navigate(id, "file:///app/index.html"));
    assert!(!s.prepare(0, 10).await);
}

#[tokio::test]
async fn sizes_a_new_window_even_when_its_dip_size_equals_the_last_window_size() {
    let s = setup(1.0);
    s.prepare(1920, 1080).await;
    // A 4K game on a 200% monitor: the same 1920x1080 DIP, in a new window (the host's default size).
    *s.scale.lock() = 2.0;
    s.fake.take_calls();
    s.prepare(3840, 2160).await;
    assert_eq!(s.wins().len(), 2);
    assert_eq!(s.size(1), (1920, 1080));
    assert!(s
        .fake
        .calls_of("set_bounds")
        .iter()
        .any(|call| call.ends_with("1920x1080")));
}

#[tokio::test]
async fn makes_the_page_again_after_its_renderer_crashed() {
    let s = setup(1.0);
    s.prepare(1920, 1080).await;
    s.fake.crash(s.wins()[0].id, "crashed");
    assert!(s.wins()[0].destroyed);
    assert!(s.pump.window().is_none());
    assert!(s.prepare(1920, 1080).await);
    assert_eq!(s.wins().len(), 2);
    assert_eq!(s.size(1), (1920, 1080));
}

#[tokio::test]
async fn refuses_a_back_buffer_whose_whole_frame_would_not_fit_one_message_8k() {
    let s = setup(1.0);
    assert!(!s.prepare(7680, 4320).await);
    assert_eq!(s.wins().len(), 0);
    assert!(s.prepare(3840, 2160).await);
}

#[tokio::test]
async fn destroys_the_window_on_dispose() {
    let s = setup(1.0);
    s.prepare(10, 10).await;
    s.pump.dispose();
    assert!(s.wins()[0].destroyed);
    assert!(s.pump.window().is_none());
    assert!(!s.prepare(10, 10).await);
}
