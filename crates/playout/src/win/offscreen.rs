//! The frames of a page that is never on screen (`webPreferences.offscreen`): the in-game overlay's.
//!
//! The page is drawn into a window beyond every display, and Windows.Graphics.Capture hands over what the compositor
//! made of it, with its transparency. It reports a frame only when the page changed, always the whole one: what changed
//! ([`PaintFrame::dirty`]) is found by comparing it with the frame sent before.
//!
//! One capture lasts as long as the window. Starting another is slow (hundreds of milliseconds on the UI thread), and
//! one that starts while the page stands still may never report a frame. So the newest frame is always kept, on the
//! graphics card, and copied to memory only when it is sent.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use playout_core::host::{Bitmap, Bounds, PaintFrame, WindowEvent, WindowId};
use playout_core::logger::log;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use windows::core::{factory, IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use super::displays;
use super::shared::Shared;
use crate::frame_diff::changed_area;

/// One is kept, one is on its way, one is free for the compositor.
const BUFFERS: i32 = 3;

/// Whether this Windows can capture a window.
pub fn is_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// The newest frame, and the copy of it that the CPU reads.
struct Reader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    newest: Option<Direct3D11CaptureFrame>,
}

// SAFETY: a D3D11 device and a frame of a free-threaded pool may be used from any thread; the device's immediate
// context is used under the mutex around `Reader` only.
unsafe impl Send for Reader {}

impl Reader {
    /// The newest frame's pixels.
    fn read(&mut self) -> windows::core::Result<Option<Bitmap>> {
        let Some(frame) = &self.newest else {
            return Ok(None);
        };
        let content = frame.ContentSize()?;
        // SAFETY: D3D11 calls on live objects (the surface of a frame of a D3D11 pool is a D3D11 texture); the mapped
        // rows are read inside the bounds Map reported.
        unsafe {
            let texture: ID3D11Texture2D = frame
                .Surface()?
                .cast::<IDirect3DDxgiInterfaceAccess>()?
                .GetInterface()?;
            let mut description = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut description);
            let width = (content.Width.max(0) as u32).min(description.Width);
            let height = (content.Height.max(0) as u32).min(description.Height);
            if width == 0 || height == 0 {
                return Ok(None);
            }
            if !matches!(&self.staging, Some((_, w, h)) if (*w, *h) == (width, height)) {
                let wanted = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    ..description
                };
                let mut staging = None;
                self.device
                    .CreateTexture2D(&wanted, None, Some(&mut staging))?;
                self.staging = staging.map(|t| (t, width, height));
            }
            let Some((staging, ..)) = &self.staging else {
                return Ok(None);
            };
            let page = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: width,
                bottom: height,
                back: 1,
            };
            self.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, 0, Some(&page));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let row = width as usize * 4;
            let mut bgra = Vec::with_capacity(row * height as usize);
            for y in 0..height as usize {
                let start = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                bgra.extend_from_slice(std::slice::from_raw_parts(start, row));
            }
            self.context.Unmap(staging, 0);
            Ok(Some(Bitmap {
                width,
                height,
                bgra,
            }))
        }
    }
}

/// What the frame handler, on a thread of the system, and the sending task share with the window.
struct Painter {
    shared: Arc<Shared>,
    window: WindowId,
    painting: AtomicBool,
    rate: AtomicU32,
    reader: Mutex<Reader>,
    /// The frame sent last, while painting.
    sent: Mutex<Option<Arc<Bitmap>>>,
    /// The next frame counts as changed everywhere (`invalidate`).
    whole: AtomicBool,
    /// There is something to send.
    wanted: Notify,
}

impl Painter {
    /// Send the newest frame whenever one is wanted, no faster than the frame rate.
    async fn deliver(self: Arc<Self>) {
        let mut sent: Option<Instant> = None;
        loop {
            self.wanted.notified().await;
            while let Some(pause) = sent.and_then(|sent| self.pause(sent)) {
                // The next frame wakes it as well: a sleep on Windows is too coarse to keep 60 frames a second.
                let _ = tokio::time::timeout(pause, self.wanted.notified()).await;
            }
            if self.painting.load(Ordering::SeqCst) {
                sent = Some(Instant::now());
                tokio::task::block_in_place(|| self.send());
            }
        }
    }

    /// How long until the next frame may go out (`setFrameRate`).
    fn pause(&self, sent: Instant) -> Option<Duration> {
        let interval = Duration::from_secs(1) / self.rate.load(Ordering::Relaxed).clamp(1, 240);
        // A frame that is only a little early (the display's own beat) is on time.
        interval
            .checked_sub(Duration::from_millis(3))?
            .checked_sub(sent.elapsed())
            .filter(|pause| !pause.is_zero())
    }

    fn send(&self) {
        let read = self.reader.lock().read();
        match read {
            Ok(Some(image)) => {
                let image = Arc::new(image);
                let whole = self.whole.swap(false, Ordering::SeqCst);
                let before = self.sent.lock().replace(image.clone());
                let dirty = match before.filter(|_| !whole) {
                    Some(before) => changed_area(&before, &image),
                    None => Some(Bounds::new(0, 0, image.width as i32, image.height as i32)),
                };
                // A frame that looks like the last one is none: Chromium would not have painted.
                if let Some(dirty) = dirty {
                    self.shared
                        .emit(self.window, WindowEvent::Paint(PaintFrame { dirty, image }));
                }
            }
            Ok(None) => {}
            Err(err) => log::warn!("a frame of an offscreen page could not be read: {err}"),
        }
    }
}

/// The frames of one offscreen window.
pub struct Capture {
    painter: Arc<Painter>,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    token: i64,
    sending: JoinHandle<()>,
}

fn create_device() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut last = windows::core::Error::from(windows::Win32::Foundation::E_FAIL);
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let (mut device, mut context) = (None, None);
        // SAFETY: plain out parameters.
        let made = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        match (made, device, context) {
            (Ok(()), Some(device), Some(context)) => return Ok((device, context)),
            (Err(err), ..) => last = err,
            _ => {}
        }
    }
    Err(last)
}

/// Buffers every page fits in that is no larger than a display, so that a window that gets another size needs no others.
fn buffer_size(window: SizeInt32) -> SizeInt32 {
    displays::displays()
        .iter()
        .map(|display| display.physical())
        .fold(window, |size, display| SizeInt32 {
            Width: size.Width.max(display.width),
            Height: size.Height.max(display.height),
        })
}

impl Capture {
    /// Capture `hwnd`, a window of this program that is shown (anywhere, also beyond the displays). Nothing is sent
    /// before [`Capture::paint`].
    pub fn new(
        shared: &Arc<Shared>,
        window: WindowId,
        hwnd: HWND,
        rate: u32,
    ) -> windows::core::Result<Self> {
        let (device, context) = create_device()?;
        let dxgi: IDXGIDevice = device.cast()?;
        // SAFETY: calls on live objects; `hwnd` is a window of this process.
        let (direct3d, item): (IDirect3DDevice, GraphicsCaptureItem) = unsafe {
            (
                CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?,
                factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?
                    .CreateForWindow(hwnd)?,
            )
        };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &direct3d,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            BUFFERS,
            buffer_size(item.Size()?),
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        // The yellow frame around a captured window: nobody sees this window, and older versions have no such switch.
        let _ = session.SetIsBorderRequired(false);
        let painter = Arc::new(Painter {
            shared: shared.clone(),
            window,
            painting: AtomicBool::new(false),
            rate: AtomicU32::new(rate.max(1)),
            reader: Mutex::new(Reader {
                device,
                context,
                staging: None,
                newest: None,
            }),
            sent: Mutex::new(None),
            whole: AtomicBool::new(true),
            wanted: Notify::new(),
        });
        let frames = painter.clone();
        let token = pool.FrameArrived(&TypedEventHandler::<
            Direct3D11CaptureFramePool,
            IInspectable,
        >::new(move |pool, _| {
            let Some(pool) = &*pool else { return Ok(()) };
            let frame = pool.TryGetNextFrame()?;
            let replaced = frames.reader.lock().newest.replace(frame);
            if let Some(replaced) = replaced {
                replaced.Close()?;
            }
            if frames.painting.load(Ordering::SeqCst) {
                frames.wanted.notify_one();
            }
            Ok(())
        }))?;
        let sending = shared.runtime.spawn(painter.clone().deliver());
        let capture = Self {
            painter,
            pool,
            session,
            token,
            sending,
        };
        capture.session.StartCapture()?;
        Ok(capture)
    }

    /// `startPainting` / `stopPainting`. Painting begins with the page as it is now.
    pub fn paint(&self, painting: bool) {
        let before = self.painter.painting.swap(painting, Ordering::SeqCst);
        if painting && !before {
            self.invalidate();
        } else if !painting {
            // As large as the page, and painting begins with the whole page anyway.
            *self.painter.sent.lock() = None;
        }
    }

    /// `setFrameRate`.
    pub fn set_rate(&self, rate: u32) {
        self.painter.rate.store(rate.max(1), Ordering::Relaxed);
    }

    /// `invalidate`: the page as it is now, also when nothing changed.
    pub fn invalidate(&self) {
        self.painter.whole.store(true, Ordering::SeqCst);
        self.painter.wanted.notify_one();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.paint(false);
        self.sending.abort();
        let ended = self
            .pool
            .RemoveFrameArrived(self.token)
            .and_then(|()| self.session.Close())
            .and_then(|()| self.pool.Close());
        if let Err(err) = ended {
            log::debug!("the capture of an offscreen page did not end cleanly: {err}");
        }
    }
}
