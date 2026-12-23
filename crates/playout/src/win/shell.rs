//! One window: a Win32 window that carries the options of `WindowOptions` and holds the page as a child.
//!
//! It is PlayOut's own window class, not a tao window: what the original relied on is what Chromium's windows do
//! (a frameless window that still resizes, borderless full screen that comes back to the old place, a window that is
//! never activated, a page that is replaced while its window stays), and a page's own window is a child either way.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;

use playout_core::host::{Bounds, Size, WindowEvent, WindowId, WindowKind, WindowOptions};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmEnableBlurBehindWindow, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
    DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWM_BB_BLURREGION, DWM_BB_ENABLE,
    DWM_BLURBEHIND,
};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, CreateSolidBrush, DeleteObject, FillRect, InvalidateRect, ScreenToClient, HDC,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, ReleaseCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::displays::{self, bounds_of};
use super::page::Page;
use super::shared::Shared;
use super::ui::{self, Ui};

const CLASS: PCWSTR = w!("PlayOutWindow");
const GRIP_CLASS: PCWSTR = w!("PlayOutResizeGrip");
/// How wide the edge is that resizes a frameless window, and how far a corner reaches, in device-independent pixels.
const GRIP: i32 = 5;
const CORNER: i32 = 14;
/// `new BrowserWindow()` without a size.
const DEFAULT_SIZE: (i32, i32) = (800, 600);
/// Where an offscreen page's window is: beyond every display.
const OFFSCREEN: i32 = -32000;

pub struct Shell {
    pub id: WindowId,
    pub hwnd: HWND,
    pub options: WindowOptions,
    pub page: RefCell<Option<Rc<Page>>>,
    /// A page that is loading and will take the place of `page`.
    pub incoming: RefCell<Option<Rc<Page>>>,
    pub background: Cell<(u8, u8, u8, u8)>,
    /// What to go back to from full screen: the place, and the styles taken away.
    windowed: Cell<Option<(RECT, WINDOW_STYLE)>>,
    topmost: Cell<bool>,
    skip_taskbar: Cell<bool>,
    pub throttle: Cell<bool>,
    /// The window was shown once: a window that never was runs at full speed (a hidden sign-in page).
    shown_once: Cell<bool>,
    pub ready_to_show: Cell<bool>,
    shown: Cell<bool>,
    iconic: Cell<bool>,
    active: Cell<bool>,
    grips: RefCell<Vec<HWND>>,
    /// The scale of the display the window was made for.
    scale_at_start: Cell<f64>,
}

/// `#rrggbb` or `#aarrggbb` (Electron's order) as red, green, blue, alpha.
pub fn parse_color(text: &str) -> Option<(u8, u8, u8, u8)> {
    let digits = text.trim().strip_prefix('#')?;
    if !digits.is_ascii() {
        return None;
    }
    let byte = |at: usize| u8::from_str_radix(digits.get(at..at + 2)?, 16).ok();
    match digits.len() {
        6 => Some((byte(0)?, byte(2)?, byte(4)?, 255)),
        8 => Some((byte(2)?, byte(4)?, byte(6)?, byte(0)?)),
        3 => {
            let digit = |at: usize| {
                u8::from_str_radix(digits.get(at..=at)?, 16)
                    .ok()
                    .map(|d| d * 17)
            };
            Some((digit(0)?, digit(1)?, digit(2)?, 255))
        }
        _ => None,
    }
}

fn instance() -> HINSTANCE {
    // SAFETY: no name asks for this program's own module, which always exists.
    unsafe { GetModuleHandleW(None) }
        .map(Into::into)
        .unwrap_or_default()
}

/// Register the window classes, once.
fn register_classes(icon: HICON) {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let class = |name: PCWSTR, procedure: WNDPROC, icon: HICON| WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: procedure,
            hInstance: instance(),
            hIcon: icon,
            // SAFETY: a system cursor.
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
            lpszClassName: name,
            ..Default::default()
        };
        // SAFETY: the structures are complete and copied by the calls.
        unsafe {
            RegisterClassExW(&class(CLASS, Some(window_procedure), icon));
            RegisterClassExW(&class(GRIP_CLASS, Some(grip_procedure), HICON::default()));
        }
    });
}

fn styles_of(options: &WindowOptions) -> (WINDOW_STYLE, WINDOW_EX_STYLE) {
    let mut style = WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
    let mut extended = WINDOW_EX_STYLE::default();
    match options.kind {
        WindowKind::ChildView => return (style | WS_CHILD, extended),
        WindowKind::Offscreen => {
            return (
                style | WS_POPUP,
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            )
        }
        WindowKind::Window => {}
    }
    if options.frame {
        style |= WS_CAPTION | WS_SYSMENU;
    } else {
        style |= WS_POPUP | WS_SYSMENU;
        if !options.transparent && options.has_shadow {
            // The frame is there for Windows (its shadow, the minimize animation, snapping) and taken out of the
            // picture in WM_NCCALCSIZE.
            style |= WS_CAPTION;
        }
    }
    if options.resizable {
        style |= WS_THICKFRAME;
    }
    if options.minimizable {
        style |= WS_MINIMIZEBOX;
    }
    if options.maximizable && options.resizable {
        style |= WS_MAXIMIZEBOX;
    }
    if options.always_on_top {
        extended |= WS_EX_TOPMOST;
    }
    if !options.focusable {
        extended |= WS_EX_NOACTIVATE;
    }
    if options.transparent {
        extended |= WS_EX_NOREDIRECTIONBITMAP;
    }
    (style, extended)
}

/// Where a new window goes, in device-independent pixels: where its options say, else in the middle of the display
/// its parent is on (the primary one without a parent).
pub fn first_bounds(shared: &Shared, options: &WindowOptions) -> Bounds {
    let width = options.width.unwrap_or(DEFAULT_SIZE.0);
    let height = options.height.unwrap_or(DEFAULT_SIZE.1);
    match options.kind {
        WindowKind::ChildView => {
            return Bounds::new(
                options.x.unwrap_or(0),
                options.y.unwrap_or(0),
                width,
                height,
            )
        }
        WindowKind::Offscreen => return Bounds::new(OFFSCREEN, OFFSCREEN, width, height),
        WindowKind::Window => {}
    }
    let displays = displays::displays();
    let beside = options
        .parent
        .and_then(|parent| shared.read(parent, |w| w.bounds))
        .and_then(|bounds| playout_core::host::match_display(&displays, bounds));
    let area = beside
        .or_else(|| displays.iter().find(|d| d.primary).cloned())
        .or_else(|| displays.first().cloned())
        .map(|d| d.work_area)
        .unwrap_or(Bounds::new(0, 0, 1920, 1080));
    Bounds::new(
        options.x.unwrap_or(area.x + (area.width - width) / 2),
        options.y.unwrap_or(area.y + (area.height - height) / 2),
        width,
        height,
    )
}

/// `bounds` in physical pixels at `scale`.
fn scaled(bounds: Bounds, scale: f64) -> (Bounds, f64) {
    let px = |v: i32| (f64::from(v) * scale).round() as i32;
    (
        Bounds::new(
            px(bounds.x),
            px(bounds.y),
            px(bounds.width),
            px(bounds.height),
        ),
        scale,
    )
}

impl Shell {
    /// Create the window, hidden. [`Shell::finish`] follows once the window's messages find the shell.
    pub fn create(ui: &Ui, id: WindowId, options: WindowOptions) -> anyhow::Result<Rc<Self>> {
        register_classes(ui.icon());
        let bounds = first_bounds(&ui.shared, &options);
        let parent = options
            .parent
            .and_then(|parent| ui.shell(parent))
            .map(|parent| parent.hwnd);
        if options.kind == WindowKind::ChildView && parent.is_none() {
            anyhow::bail!("the window of the view is gone");
        }
        let (style, extended) = styles_of(&options);
        let (place, scale) = match options.kind {
            WindowKind::Window => displays::dip_to_physical(bounds),
            WindowKind::ChildView => scaled(bounds, parent.map_or(1.0, displays::window_scale)),
            WindowKind::Offscreen => {
                let offscreen = options.web_preferences.offscreen;
                let (size, scale) =
                    scaled(bounds, offscreen.map_or(1.0, |o| o.device_scale_factor));
                (
                    Bounds::new(OFFSCREEN, OFFSCREEN, size.width, size.height),
                    scale,
                )
            }
        };
        // SAFETY: the class is registered; the strings outlive the call.
        let hwnd = unsafe {
            CreateWindowExW(
                extended,
                CLASS,
                &HSTRING::from(options.title.as_str()),
                style,
                place.x,
                place.y,
                place.width,
                place.height,
                parent,
                None,
                Some(instance()),
                None,
            )?
        };
        let background = options
            .background_color
            .as_deref()
            .and_then(parse_color)
            .unwrap_or(if options.transparent {
                (0, 0, 0, 0)
            } else {
                (255, 255, 255, 255)
            });
        let shell = Rc::new(Self {
            id,
            hwnd,
            page: RefCell::new(None),
            incoming: RefCell::new(None),
            background: Cell::new(background),
            windowed: Cell::new(None),
            topmost: Cell::new(options.always_on_top),
            skip_taskbar: Cell::new(options.skip_taskbar),
            throttle: Cell::new(options.web_preferences.background_throttling),
            shown_once: Cell::new(false),
            ready_to_show: Cell::new(false),
            shown: Cell::new(false),
            iconic: Cell::new(false),
            active: Cell::new(false),
            grips: RefCell::new(Vec::new()),
            scale_at_start: Cell::new(1.0),
            options,
        });
        // SAFETY: a window of this thread. The id is how its messages find the shell.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, id.0 as isize) };
        shell.dress();
        shell.scale_at_start.set(scale);
        Ok(shell)
    }

    /// What Windows' compositor is told once.
    fn dress(&self) {
        let options = &self.options;
        if options.kind == WindowKind::ChildView {
            return;
        }
        // SAFETY: calls on a window of this thread; every structure is a local that outlives its call.
        unsafe {
            let dark: windows::core::BOOL = true.into();
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark).cast(),
                size_of_val(&dark) as u32,
            );
            if options.transparent || options.kind == WindowKind::Offscreen {
                // An empty blur region: the window's alpha counts, and nothing behind it is blurred.
                let region = CreateRectRgn(0, 0, -1, -1);
                let blur = DWM_BLURBEHIND {
                    dwFlags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
                    fEnable: true.into(),
                    hRgnBlur: region,
                    fTransitionOnMaximized: false.into(),
                };
                let _ = DwmEnableBlurBehindWindow(self.hwnd, &blur);
                let _ = DeleteObject(region.into());
                let square = DWMWCP_DONOTROUND;
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&raw const square).cast(),
                    size_of_val(&square) as u32,
                );
                let none = DWMWA_COLOR_NONE;
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_BORDER_COLOR,
                    (&raw const none).cast(),
                    size_of_val(&none) as u32,
                );
            } else if !options.frame && options.has_shadow {
                // One pixel of frame inside the client area keeps the window's shadow.
                let _ = DwmExtendFrameIntoClientArea(
                    self.hwnd,
                    &MARGINS {
                        cxLeftWidth: 0,
                        cxRightWidth: 0,
                        cyTopHeight: 1,
                        cyBottomHeight: 0,
                    },
                );
            }
        }
    }

    /// The rest of the creation, which asks the window's own procedure: its frame, and the size its page gets.
    pub fn finish(&self) {
        let options = &self.options;
        if options.kind == WindowKind::ChildView {
            return;
        }
        // SAFETY: a call on a window of this thread. The frame is worked out again, now by `window_procedure`.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
        };
        if options.use_content_size && options.frame && options.kind == WindowKind::Window {
            let bounds = Bounds::new(
                0,
                0,
                options.width.unwrap_or(DEFAULT_SIZE.0),
                options.height.unwrap_or(DEFAULT_SIZE.1),
            );
            let (size, _) = scaled(bounds, self.scale_at_start.get());
            self.resize_client(size.width, size.height);
        }
        if options.kind == WindowKind::Window && !options.frame && options.resizable {
            self.make_grips();
        }
    }

    /// Physical pixels a device-independent one.
    pub fn scale(&self) -> f64 {
        match self.options.web_preferences.offscreen {
            Some(offscreen) if offscreen.device_scale_factor > 0.0 => offscreen.device_scale_factor,
            _ => displays::window_scale(self.hwnd),
        }
    }

    /// The scale the page is told, when it is not the display's.
    pub fn page_scale(&self) -> Option<f64> {
        match self.options.web_preferences.offscreen {
            Some(offscreen) if offscreen.device_scale_factor > 0.0 => {
                Some(offscreen.device_scale_factor)
            }
            _ => displays::forced_scale(),
        }
    }

    pub fn client_size(&self) -> (i32, i32) {
        let mut rect = RECT::default();
        // SAFETY: a plain out parameter.
        let _ = unsafe { GetClientRect(self.hwnd, &mut rect) };
        (rect.right, rect.bottom)
    }

    fn window_rect(&self) -> RECT {
        let mut rect = RECT::default();
        // SAFETY: a plain out parameter.
        let _ = unsafe { GetWindowRect(self.hwnd, &mut rect) };
        rect
    }

    /// Give the page this size, in physical pixels; the window's frame comes on top.
    fn resize_client(&self, width: i32, height: i32) {
        let now = self.client_size();
        let window = self.window_rect();
        self.resize_to(
            window.right - window.left + width - now.0,
            window.bottom - window.top + height - now.1,
        );
    }

    fn resize_to(&self, width: i32, height: i32) {
        self.move_window(0, 0, width, height, SWP_NOMOVE);
    }

    fn move_window(&self, x: i32, y: i32, width: i32, height: i32, flags: SET_WINDOW_POS_FLAGS) {
        // SAFETY: a window of this thread, or a dead handle (an error).
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                width,
                height,
                flags | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }

    // --- what the backend asks for ---------------------------------------------

    /// `win.setBounds(bounds)`; for a view, inside its window.
    pub fn set_bounds(&self, bounds: Bounds) {
        match self.options.kind {
            WindowKind::ChildView => {
                let px = |v: i32| (f64::from(v) * self.scale()).round() as i32;
                self.move_window(
                    px(bounds.x),
                    px(bounds.y),
                    px(bounds.width),
                    px(bounds.height),
                    SET_WINDOW_POS_FLAGS(0),
                );
            }
            WindowKind::Offscreen => {
                let px = |v: i32| (f64::from(v) * self.scale()).round() as i32;
                self.resize_to(px(bounds.width), px(bounds.height));
            }
            WindowKind::Window => {
                let (place, _) = displays::dip_to_physical(bounds);
                self.move_window(
                    place.x,
                    place.y,
                    place.width,
                    place.height,
                    SET_WINDOW_POS_FLAGS(0),
                );
                // Moved to a display of another scale, Windows may have resized it on the way.
                let now = bounds_of(&self.window_rect());
                if now != place {
                    self.move_window(
                        place.x,
                        place.y,
                        place.width,
                        place.height,
                        SET_WINDOW_POS_FLAGS(0),
                    );
                }
            }
        }
    }

    /// `win.setContentSize(width, height)`.
    pub fn set_content_size(&self, width: i32, height: i32) {
        let px = |v: i32| (f64::from(v) * self.scale()).round() as i32;
        self.resize_client(px(width), px(height));
    }

    /// `win.show()` / `win.showInactive()` / `view.setVisible(true)`.
    pub fn show(&self, ui: &Ui, activate: bool) {
        self.set_modal(ui, true);
        // SAFETY: calls on a window of this thread.
        unsafe {
            match self.options.kind {
                WindowKind::Offscreen => return,
                WindowKind::ChildView => {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOP),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                WindowKind::Window if activate => {
                    let _ = ShowWindow(self.hwnd, SW_SHOW);
                }
                WindowKind::Window => {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNA);
                }
            }
        }
        if self.skip_taskbar.get() {
            ui.set_taskbar_button(self.hwnd, false);
        }
        if activate {
            self.focus();
        }
    }

    pub fn hide(&self, ui: &Ui) {
        self.set_modal(ui, false);
        // SAFETY: a call on a window of this thread.
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }

    /// While a modal window is open, its parent takes no input.
    pub fn set_modal(&self, ui: &Ui, open: bool) {
        if !self.options.modal {
            return;
        }
        if let Some(parent) = self.options.parent.and_then(|parent| ui.shell(parent)) {
            // SAFETY: a window of this thread.
            let _ = unsafe { EnableWindow(parent.hwnd, !open) };
        }
    }

    /// `win.focus()`.
    pub fn focus(&self) {
        // SAFETY: calls on a window of this thread. Windows refuses the foreground to a program the user is not in;
        // the caller has a way around that (`forceForeground`).
        unsafe {
            if self.options.kind == WindowKind::Window {
                let _ = BringWindowToTop(self.hwnd);
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
        self.focus_page();
    }

    /// `webContents.focus()`.
    pub fn focus_page(&self) {
        if let Some(page) = &*self.page.borrow() {
            page.focus();
        }
    }

    pub fn minimize(&self) {
        // SAFETY: a call on a window of this thread.
        let _ = unsafe { ShowWindow(self.hwnd, SW_MINIMIZE) };
    }

    pub fn restore(&self) {
        // SAFETY: calls on a window of this thread.
        unsafe {
            if IsIconic(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
            }
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        self.windowed.get().is_some()
    }

    /// `win.setFullScreen(flag)`: borderless, over the whole display the window is on.
    pub fn set_fullscreen(&self, ui: &Ui, fullscreen: bool) {
        if fullscreen == self.is_fullscreen()
            || self.options.kind != WindowKind::Window
            || (fullscreen && !self.options.fullscreenable)
        {
            return;
        }
        let framing = WS_CAPTION | WS_THICKFRAME;
        // SAFETY: calls on a window of this thread.
        unsafe {
            let style = WINDOW_STYLE(GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32);
            if fullscreen {
                self.windowed
                    .set(Some((self.window_rect(), style & framing)));
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, (style & !framing).0 as isize);
                let (screen, _) = displays::monitor_of(self.hwnd);
                self.move_window(
                    screen.x,
                    screen.y,
                    screen.width,
                    screen.height,
                    SWP_FRAMECHANGED,
                );
            } else if let Some((place, taken)) = self.windowed.take() {
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, (style | taken).0 as isize);
                let place = bounds_of(&place);
                self.move_window(
                    place.x,
                    place.y,
                    place.width,
                    place.height,
                    SWP_FRAMECHANGED,
                );
            }
        }
        self.place_grips();
        ui.shared.update(self.id, |w| w.fullscreen = fullscreen);
        ui.shared.emit(
            self.id,
            if fullscreen {
                WindowEvent::EnterFullScreen
            } else {
                WindowEvent::LeaveFullScreen
            },
        );
    }

    pub fn set_always_on_top(&self, on_top: bool) {
        self.topmost.set(on_top);
        // SAFETY: a call on a window of this thread.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                Some(if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST }),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }

    pub fn set_focusable(&self, focusable: bool) {
        // SAFETY: calls on a window of this thread.
        unsafe {
            let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let flag = WS_EX_NOACTIVATE.0 as isize;
            let style = if focusable {
                style & !flag
            } else {
                style | flag
            };
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style);
        }
    }

    pub fn set_skip_taskbar(&self, ui: &Ui, skip: bool) {
        self.skip_taskbar.set(skip);
        if self.shown.get() {
            ui.set_taskbar_button(self.hwnd, !skip);
        }
    }

    pub fn set_background(&self, color: (u8, u8, u8, u8)) {
        self.background.set(color);
        for page in [&self.page, &self.incoming] {
            if let Some(page) = &*page.borrow() {
                page.set_background(color);
            }
        }
        // SAFETY: a call on a window of this thread.
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, true) };
    }

    pub fn set_title(&self, title: &str) {
        // SAFETY: a call on a window of this thread; the string outlives it.
        let _ = unsafe { SetWindowTextW(self.hwnd, &HSTRING::from(title)) };
    }

    /// Put the offscreen window where the compositor draws it and nobody sees it.
    pub fn show_offscreen(&self) {
        // SAFETY: calls on a window of this thread.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_BOTTOM),
                OFFSCREEN,
                OFFSCREEN,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    /// The pages of the window, taken out of it.
    pub fn take_pages(&self) -> Vec<Rc<Page>> {
        let mut pages = Vec::new();
        pages.extend(self.page.borrow_mut().take());
        pages.extend(self.incoming.borrow_mut().take());
        pages
    }

    // --- state -----------------------------------------------------------------

    /// Let a page that may be throttled rest while its window is out of sight.
    pub fn update_activity(&self) {
        let seen = self.shown.get() && !self.iconic.get();
        let active = !self.throttle.get() || seen || !self.shown_once.get();
        if let Some(page) = &*self.page.borrow() {
            page.set_active(active);
        }
    }

    /// Fill the window with its page, and note its place and size.
    pub fn arrange(&self, shared: &Shared) {
        // SAFETY: any handle may be asked about.
        let iconic = unsafe { IsIconic(self.hwnd) }.as_bool();
        if !iconic {
            let (width, height) = self.client_size();
            for page in [&self.page, &self.incoming] {
                let page = page.borrow().clone();
                if let Some(page) = page {
                    page.resize(width, height);
                }
            }
            self.place_grips();
            let scale = self.scale();
            let dip = |v: i32| (f64::from(v) / scale).round() as i32;
            let content_size = Size {
                width: dip(width),
                height: dip(height),
            };
            let rect = bounds_of(&self.window_rect());
            let bounds = match self.options.kind {
                WindowKind::Window => displays::window_dip(self.hwnd, rect),
                WindowKind::Offscreen => Bounds::new(0, 0, content_size.width, content_size.height),
                WindowKind::ChildView => {
                    let mut origin = POINT {
                        x: rect.x,
                        y: rect.y,
                    };
                    // SAFETY: a plain in-out parameter; the parent is a window of this thread.
                    unsafe {
                        if let Ok(parent) = GetParent(self.hwnd) {
                            let _ = ScreenToClient(parent, &mut origin);
                        }
                    }
                    Bounds::new(
                        dip(origin.x),
                        dip(origin.y),
                        content_size.width,
                        content_size.height,
                    )
                }
            };
            shared.update(self.id, |w| {
                w.bounds = bounds;
                w.content_size = content_size;
            });
        }
        if self.iconic.replace(iconic) != iconic {
            shared.update(self.id, |w| w.minimized = iconic);
            self.update_activity();
            shared.emit(
                self.id,
                if iconic {
                    WindowEvent::Minimize
                } else {
                    WindowEvent::Restore
                },
            );
        }
    }

    fn visibility(&self, shared: &Shared, visible: bool) {
        if self.shown.replace(visible) == visible {
            return;
        }
        if visible {
            self.shown_once.set(true);
        }
        shared.update(self.id, |w| w.visible = visible);
        self.update_activity();
        shared.emit(
            self.id,
            if visible {
                WindowEvent::Show
            } else {
                WindowEvent::Hide
            },
        );
    }

    fn activation(&self, shared: &Shared, active: bool) {
        if self.active.replace(active) == active {
            return;
        }
        shared.update(self.id, |w| w.focused = active);
        shared.emit(
            self.id,
            if active {
                WindowEvent::Focus
            } else {
                WindowEvent::Blur
            },
        );
    }

    pub fn is_active(&self) -> bool {
        self.active.get()
    }

    // --- the edges of a frameless window ----------------------------------------

    /// The page covers a frameless window to its edges and gets every mouse event there, so four thin windows that
    /// draw nothing lie over the edges and hand the drag to Windows.
    fn make_grips(&self) {
        let mut grips = self.grips.borrow_mut();
        for _ in 0..4 {
            // SAFETY: the class is registered; the parent is a window of this thread.
            let grip = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    GRIP_CLASS,
                    PCWSTR::null(),
                    WS_CHILD | WS_CLIPSIBLINGS,
                    0,
                    0,
                    0,
                    0,
                    Some(self.hwnd),
                    None,
                    Some(instance()),
                    None,
                )
            };
            if let Ok(grip) = grip {
                grips.push(grip);
            }
        }
    }

    /// Lay the edges over the page (the newest page is on top of them), or away in full screen.
    pub fn place_grips(&self) {
        let grips = self.grips.borrow();
        if grips.is_empty() {
            return;
        }
        let (width, height) = self.client_size();
        let edge = (f64::from(GRIP) * self.scale()).round() as i32;
        // SAFETY: reads and calls on windows of this thread.
        unsafe {
            let away = self.is_fullscreen() || IsZoomed(self.hwnd).as_bool();
            let places = [
                (0, 0, width, edge),
                (0, height - edge, width, edge),
                (0, edge, edge, height - 2 * edge),
                (width - edge, edge, edge, height - 2 * edge),
            ];
            for (grip, (x, y, w, h)) in grips.iter().zip(places) {
                let show = if away { SWP_HIDEWINDOW } else { SWP_SHOWWINDOW };
                let _ = SetWindowPos(*grip, Some(HWND_TOP), x, y, w, h, show | SWP_NOACTIVATE);
            }
        }
    }
}

/// The part of the window's edge a point of its client area is on, in `WM_NCHITTEST`'s terms.
fn edge_at(x: i32, y: i32, width: i32, height: i32, corner: i32) -> u32 {
    let left = x < corner;
    let right = x >= width - corner;
    let top = y < corner;
    let bottom = y >= height - corner;
    match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, ..) => HTLEFT,
        (_, true, ..) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        _ => HTBOTTOM,
    }
}

unsafe extern "system" fn grip_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the messages of a window of this thread; every out parameter is a local.
    unsafe {
        match message {
            WM_SETCURSOR | WM_LBUTTONDOWN => {
                if let Ok(shell) = GetParent(hwnd) {
                    let mut point = POINT::default();
                    let _ = GetCursorPos(&mut point);
                    let screen =
                        LPARAM(((point.y as u16 as u32) << 16 | point.x as u16 as u32) as isize);
                    let _ = ScreenToClient(shell, &mut point);
                    let mut client = RECT::default();
                    let _ = GetClientRect(shell, &mut client);
                    let corner = (f64::from(CORNER) * displays::window_scale(shell)) as i32;
                    let edge = edge_at(point.x, point.y, client.right, client.bottom, corner);
                    if message == WM_LBUTTONDOWN {
                        let _ = ReleaseCapture();
                        SendMessageW(
                            shell,
                            WM_NCLBUTTONDOWN,
                            Some(WPARAM(edge as usize)),
                            Some(screen),
                        );
                        return LRESULT(0);
                    }
                    let cursor = match edge {
                        HTLEFT | HTRIGHT => IDC_SIZEWE,
                        HTTOP | HTBOTTOM => IDC_SIZENS,
                        HTTOPLEFT | HTBOTTOMRIGHT => IDC_SIZENWSE,
                        _ => IDC_SIZENESW,
                    };
                    if let Ok(cursor) = LoadCursorW(None, cursor) {
                        SetCursor(Some(cursor));
                    }
                }
                LRESULT(1)
            }
            // Nothing is drawn: what is under the edge stays visible.
            WM_ERASEBKGND => LRESULT(1),
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

/// The messages of every window. The borrow of the shell is an `Rc` of its own: a listener may destroy the window.
unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the default handling of a window's own message.
    let default = || unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    // SAFETY: a read of a window of this thread.
    let id = WindowId(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64);
    let found = ui::with_ui(|ui| ui.shell(id).map(|shell| (shell, ui.shared.clone()))).flatten();
    let Some((shell, shared)) = found else {
        // Being created, or gone for the backend and waiting for its page to end.
        return match message {
            WM_CLOSE => LRESULT(0),
            _ => default(),
        };
    };
    let frameless = !shell.options.frame || shell.options.kind != WindowKind::Window;
    match message {
        WM_ERASEBKGND => {
            let (r, g, b, a) = shell.background.get();
            if a == 0 {
                return LRESULT(1);
            }
            // SAFETY: Windows gives a device context of this window; the brush is deleted again.
            unsafe {
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                let brush = CreateSolidBrush(COLORREF(
                    u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16,
                ));
                FillRect(HDC(wparam.0 as _), &client, brush);
                let _ = DeleteObject(brush.into());
            }
            LRESULT(1)
        }
        WM_NCCALCSIZE if frameless && wparam.0 != 0 => {
            // The page has the whole window. Maximized, Windows makes a window larger than the display by its frame.
            // SAFETY: with a true `wparam`, `lparam` points at an NCCALCSIZE_PARAMS for the length of the message.
            unsafe {
                if IsZoomed(hwnd).as_bool() && !shell.is_fullscreen() {
                    let dpi = GetDpiForWindow(hwnd);
                    let padding = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    let x = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + padding;
                    let y = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + padding;
                    let area = &mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0];
                    area.left += x;
                    area.right -= x;
                    area.top += y;
                    area.bottom -= y;
                }
            }
            LRESULT(0)
        }
        // Without the last argument Windows would paint an old-style caption over the page.
        WM_NCACTIVATE if frameless => {
            // SAFETY: the default handling of a window's own message.
            unsafe { DefWindowProcW(hwnd, message, wparam, LPARAM(-1)) }
        }
        WM_GETMINMAXINFO => {
            let scale = shell.scale();
            let px = |v: i32| (f64::from(v) * scale).round() as i32;
            // SAFETY: `lparam` points at a MINMAXINFO for the length of the message.
            let limits = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            if let Some(width) = shell.options.min_width {
                limits.ptMinTrackSize.x = px(width);
            }
            if let Some(height) = shell.options.min_height {
                limits.ptMinTrackSize.y = px(height);
            }
            // A page may be larger than the display (a screenshot run, an offscreen page).
            limits.ptMaxTrackSize = POINT { x: 32767, y: 32767 };
            LRESULT(0)
        }
        WM_WINDOWPOSCHANGED => {
            // SAFETY: `lparam` points at a WINDOWPOS for the length of the message.
            let flags = unsafe { (*(lparam.0 as *const WINDOWPOS)).flags };
            let result = default();
            shell.arrange(&shared);
            if flags.contains(SWP_SHOWWINDOW) {
                shell.visibility(&shared, true);
            } else if flags.contains(SWP_HIDEWINDOW) {
                shell.visibility(&shared, false);
            }
            result
        }
        WM_DPICHANGED => {
            if shell.is_fullscreen() {
                let (screen, _) = displays::monitor_of(hwnd);
                shell.move_window(
                    screen.x,
                    screen.y,
                    screen.width,
                    screen.height,
                    SET_WINDOW_POS_FLAGS(0),
                );
            } else {
                // SAFETY: `lparam` points at the suggested rectangle for the length of the message.
                let place = bounds_of(unsafe { &*(lparam.0 as *const RECT) });
                shell.move_window(
                    place.x,
                    place.y,
                    place.width,
                    place.height,
                    SET_WINDOW_POS_FLAGS(0),
                );
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            if shell.is_fullscreen() {
                let (screen, _) = displays::monitor_of(hwnd);
                shell.move_window(
                    screen.x,
                    screen.y,
                    screen.width,
                    screen.height,
                    SET_WINDOW_POS_FLAGS(0),
                );
            }
            default()
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) as u32 != WA_INACTIVE;
            let result = default();
            shell.activation(&shared, active);
            result
        }
        WM_SETFOCUS => {
            shell.focus_page();
            LRESULT(0)
        }
        // The window itself has the keyboard only while it has no page to give it to.
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            if super::com::key_guarded(&shared, id, wparam.0 as u32, down) {
                LRESULT(0)
            } else {
                default()
            }
        }
        WM_CLOSE => {
            ui::with_ui(|ui| ui.close_requested(id));
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            shared.emit(id, WindowEvent::QuerySessionEnd);
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                shared.emit(id, WindowEvent::SessionEnd);
            }
            LRESULT(0)
        }
        // Destroyed by Windows with its parent.
        WM_NCDESTROY => {
            ui::with_ui(|ui| ui.lost(id));
            default()
        }
        _ => default(),
    }
}

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
