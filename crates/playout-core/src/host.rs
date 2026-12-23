//! The seam between the backend and everything Electron gave the original for free.
//!
//! `playout-core` never talks to a window system, a web view, the tray or the app's life cycle directly: it goes
//! through the [`Host`] trait. The binary crate (`crates/playout`) implements it on top of Dioxus desktop
//! (tao + wry / WebView2); tests use [`testing::FakeHost`]; without either, [`host()`] is a [`HeadlessHost`].
//!
//! # How to use it
//!
//! * Where the TypeScript module had Electron **injected** (`deps.window`, `deps.screen`, `createTray`, ...), keep the
//!   seam and take an `Arc<dyn Host>` (or the narrow closure the TS had) as a dependency.
//! * Where the TypeScript module **imported** `electron` itself, call [`host()`].
//! * A window is a [`BrowserWindow`]: a cheap handle (`WindowId` + host) with the methods of Electron's
//!   `BrowserWindow` and of its `webContents` (`win.show()`, `win.is_destroyed()`, `win.load(..).await`,
//!   `win.on(..)`). `BrowserWindow | null` → `Option<BrowserWindow>`.
//! * Events that Electron delivered through `.on(...)` arrive as [`HostEvent`] / [`WindowEvent`] through
//!   [`HostState::subscribe`] / [`BrowserWindow::on`]. Events whose listener could call `event.preventDefault()`
//!   are **guards**: closures that return `true` to prevent ([`BrowserWindow::on_close`],
//!   [`BrowserWindow::on_navigation`], [`BrowserWindow::on_input`], [`HostState::on_before_quit`]).
//! * Things Rust does by itself have default implementations here (paths, version, opening URLs and files, the
//!   Recycle Bin, the clipboard, the single-instance lock, login items, the idle state, the online check, the
//!   protocol handler registry, the updater in [`updater`]). The binary only overrides what needs a window system;
//!   that list is at [`WindowHost`], [`ShellHost::show_open_dialog`] and [`AppHost::quit`].
//!
//! # Adding to it
//!
//! Additive edits only. A new trait method **must have a default body** (a neutral value, or
//! `Err(unsupported("..."))`), so the binary, [`HeadlessHost`] and [`testing::FakeHost`] keep compiling; say in its
//! doc comment which Electron call it replaces, and add a row to the table below.
//!
//! # Electron API → Host
//!
//! | Electron                                                        | Here                                                                 |
//! | --------------------------------------------------------------- | -------------------------------------------------------------------- |
//! | **app**                                                         |                                                                      |
//! | `app.getPath('userData')`                                       | [`AppHost::user_data_dir`] (`%APPDATA%\playout`, or `--user-data-dir=`) |
//! | `app.getPath(name)` (`documents`, `home`, `temp`, `exe`, ...)   | [`AppHost::path`] with [`PathName`]; `exe` also [`AppHost::exe_path`] |
//! | `app.setPath('userData', dir)`                                  | [`AppHost::set_path`]                                                |
//! | `app.getAppPath()` (+ `.replace(/app\.asar$/, 'app.asar.unpacked')`) | [`AppHost::app_path`]; `join(.., 'resources')` → [`AppHost::resources_dir`] (no asar) |
//! | `app.getVersion()`                                              | [`AppHost::version`]                                                 |
//! | `app.isPackaged`, `is.dev` (`@electron-toolkit/utils`)          | [`AppHost::is_packaged`] (`is.dev` = `!is_packaged()`)               |
//! | `app.isReady()`, `app.whenReady()`                              | [`AppHost::is_ready`], [`AppHost::when_ready`]                       |
//! | `app.quit()`                                                    | [`AppHost::quit`]                                                    |
//! | `app.exit(code)`                                                | [`AppHost::exit`]                                                    |
//! | `app.relaunch()`                                                | [`AppHost::relaunch`]                                                |
//! | `app.requestSingleInstanceLock()`                               | [`AppHost::request_single_instance_lock`]                            |
//! | `app.on('second-instance')`                                     | [`HostEvent::SecondInstance`]                                        |
//! | `app.on('before-quit', e => e.preventDefault())`                | [`HostState::on_before_quit`] (guard; return `true` to hold the quit back) |
//! | `app.on('will-quit')`                                           | [`HostEvent::WillQuit`]                                              |
//! | `app.on('window-all-closed')`, `app.on('activate')`             | [`HostEvent::WindowAllClosed`], [`HostEvent::Activate`]              |
//! | `app.on('browser-window-created')`                              | [`HostEvent::WindowCreated`]                                         |
//! | `app.setLoginItemSettings`, `app.getLoginItemSettings`          | [`AppHost::set_login_item_settings`], [`AppHost::get_login_item_settings`] |
//! | `app.commandLine.appendSwitch(name, value)`                     | [`AppHost::append_switch`] (the binary reads [`HostState::switches`]) |
//! | `process.argv.slice(1)`                                         | [`AppHost::command_line`]                                            |
//! | `app.getPreferredSystemLanguages()`, `app.getLocale()`          | [`AppHost::preferred_system_languages`], [`AppHost::locale`]         |
//! | `app.getAppMetrics()`                                           | [`AppHost::app_metrics`]                                             |
//! | `webContents.getAllWebContents()` (pid, url, type)              | [`WindowHost::web_contents_info`]                                    |
//! | `electronApp.setAppUserModelId(id)`                             | [`AppHost::set_app_user_model_id`]                                   |
//! | `optimizer.watchWindowShortcuts(window)`                        | nothing to call: the binary builds its web views without reload/zoom accelerators |
//! | **powerMonitor**                                                |                                                                      |
//! | `powerMonitor.getSystemIdleState(s)`                            | [`AppHost::system_idle_state`]                                       |
//! | `powerMonitor.on('suspend' / 'resume' / 'lock-screen' / 'unlock-screen')` | [`HostEvent::Suspend`], [`HostEvent::Resume`], [`HostEvent::LockScreen`], [`HostEvent::UnlockScreen`] |
//! | **shell / clipboard / net / dialog**                            |                                                                      |
//! | `shell.openExternal(url)`                                       | [`ShellHost::open_external`]                                         |
//! | `shell.openPath(path)` (resolves `''` or an error text)         | [`ShellHost::open_path`] (`Ok(())` or `Err(text)`)                   |
//! | `shell.showItemInFolder(path)`                                  | [`ShellHost::show_item_in_folder`]                                   |
//! | `shell.trashItem(path)`                                         | [`ShellHost::trash_item`]                                            |
//! | `shell.readShortcutLink(path)`                                  | [`ShellHost::read_shortcut_link`] ([`ShortcutDetails`])              |
//! | `clipboard.readText()` / `writeText()`                          | [`ShellHost::clipboard_read_text`] / [`ShellHost::clipboard_write_text`] |
//! | `net.isOnline()`                                                | [`ShellHost::is_online`]                                             |
//! | `net.fetch(url)`, `net.request`                                 | `reqwest` (the shared client in `crate::util`); a `file:` fetch is `tokio::fs` |
//! | `dialog.showErrorBox(title, content)`                           | [`ShellHost::show_error_box`]                                        |
//! | `dialog.showOpenDialog([window,] options)`                      | [`ShellHost::show_open_dialog`] (count it with `crate::open_dialogs`) |
//! | **screen**                                                      |                                                                      |
//! | `screen.getPrimaryDisplay()`                                    | [`WindowHost::primary_display`]                                      |
//! | `screen.getAllDisplays()`                                       | [`WindowHost::displays`]                                             |
//! | `screen.getDisplayMatching(rect)`                               | [`WindowHost::display_matching`]                                     |
//! | `screen.screenToDipRect(null, rect)`                            | [`WindowHost::screen_to_dip_rect`]                                   |
//! | `screen.on('display-metrics-changed' / 'display-removed')`      | [`HostEvent::DisplayMetricsChanged`], [`HostEvent::DisplayRemoved`]  |
//! | **BrowserWindow**                                               |                                                                      |
//! | `new BrowserWindow(options)`                                    | [`BrowserWindow::create`] with [`WindowOptions`] ([`WindowHost::create_window`]) |
//! | `new WebContentsView(..)` + `win.contentView.addChildView(view)` | [`BrowserWindow::create`] with `kind: WindowKind::ChildView`, `parent: Some(win)` |
//! | `webPreferences.offscreen` window                               | `kind: WindowKind::Offscreen` + [`WebPreferences::offscreen`]        |
//! | `webPreferences.preload`, `sandbox`, `contextIsolation`, `nodeIntegration` | none: there is no Node and no IPC bridge. [`WindowContent::App`] is the only content that reaches the API |
//! | `win.loadFile(index.html, { query })`, `win.loadURL(devUrl + query)` | [`BrowserWindow::load`] with [`WindowContent::App`]                 |
//! | `win.loadURL(url)`, `webContents.loadURL(url)`                  | [`BrowserWindow::load`] with [`WindowContent::Url`]                  |
//! | `BrowserWindow.getAllWindows()`, `win.getChildWindows()`        | [`WindowHost::all_windows`], [`BrowserWindow::child_windows`]        |
//! | `win.isDestroyed()`, `win.destroy()`, `win.close()`             | [`BrowserWindow::is_destroyed`], [`BrowserWindow::destroy`], [`BrowserWindow::close`] |
//! | `win.show()`, `showInactive()`, `hide()`, `isVisible()`; `view.setVisible(v)` | [`BrowserWindow::show`], [`BrowserWindow::show_inactive`], [`BrowserWindow::hide`], [`BrowserWindow::is_visible`] |
//! | `win.focus()`, `isFocused()`; `webContents.focus()`             | [`BrowserWindow::focus`], [`BrowserWindow::is_focused`]; [`BrowserWindow::focus_page`] |
//! | `win.minimize()`, `restore()`, `isMinimized()`                  | [`BrowserWindow::minimize`], [`BrowserWindow::restore`], [`BrowserWindow::is_minimized`] |
//! | `win.setFullScreen(f)`, `isFullScreen()`                        | [`BrowserWindow::set_fullscreen`], [`BrowserWindow::is_fullscreen`]  |
//! | `win.setAlwaysOnTop(flag, level)`                               | [`BrowserWindow::set_always_on_top`]                                 |
//! | `win.setBounds`, `getBounds`, `setSize`, `getSize`, `setContentSize`, `getContentSize` | [`BrowserWindow::set_bounds`], [`BrowserWindow::bounds`], [`BrowserWindow::set_size`], [`BrowserWindow::size`], [`BrowserWindow::set_content_size`], [`BrowserWindow::content_size`] |
//! | `win.setFocusable`, `setSkipTaskbar`, `view.setBackgroundColor` | [`BrowserWindow::set_focusable`], [`BrowserWindow::set_skip_taskbar`], [`BrowserWindow::set_background_color`] |
//! | `hwndOf(win.getNativeWindowHandle())`                           | [`BrowserWindow::native_handle`] (already the decimal HWND string)   |
//! | `win.on('close', e => e.preventDefault())`                      | [`BrowserWindow::on_close`] (guard)                                  |
//! | `win.on('closed' / 'show' / 'hide' / 'focus' / 'blur' / 'minimize' / 'restore' / 'ready-to-show' / 'query-session-end' / 'session-end')` | [`BrowserWindow::on`] → [`WindowEvent`] |
//! | `win.on('page-title-updated', e => e.preventDefault())`         | [`WindowOptions::lock_title`]                                        |
//! | `win.webContents.send(channel, { event, payload })`             | [`BrowserWindow::send_event`]                                        |
//! | **webContents**                                                 |                                                                      |
//! | `getURL()`, `getTitle()`, `isLoading()`                         | [`BrowserWindow::url`], [`BrowserWindow::title`], [`BrowserWindow::is_loading`] |
//! | `navigationHistory.canGoBack / canGoForward / goBack / goForward / clear` | [`BrowserWindow::can_go_back`], [`BrowserWindow::can_go_forward`], [`BrowserWindow::go_back`], [`BrowserWindow::go_forward`], [`BrowserWindow::clear_history`] |
//! | `reload()`, `close()`                                           | [`BrowserWindow::reload`], [`BrowserWindow::destroy`]                |
//! | `setUserAgent(ua)`                                              | [`WebPreferences::user_agent`]                                       |
//! | `executeJavaScript(code)`, `executeJavaScriptInIsolatedWorld`   | [`BrowserWindow::execute_javascript`]                                |
//! | `getZoomFactor()`                                               | [`BrowserWindow::zoom_factor`]                                       |
//! | `setBackgroundThrottling(t)`                                    | [`BrowserWindow::set_background_throttling`]                         |
//! | `isDevToolsOpened()`                                            | [`BrowserWindow::is_devtools_open`]                                  |
//! | `getOSProcessId()`                                              | [`BrowserWindow::page_process_id`]                                   |
//! | `capturePage()` → `NativeImage` (`getSize`, `crop`, `toPNG`, `toBitmap`) | [`BrowserWindow::capture_page`] → [`Bitmap`] ([`Bitmap::crop`], [`Bitmap::to_png`]) |
//! | `setFrameRate`, `startPainting`, `stopPainting`, `invalidate`, `on('paint')` | [`BrowserWindow::set_frame_rate`], [`BrowserWindow::start_painting`], [`BrowserWindow::stop_painting`], [`BrowserWindow::invalidate`], [`WindowEvent::Paint`] |
//! | `setWindowOpenHandler(handler)`                                 | [`BrowserWindow::set_window_open_handler`]                           |
//! | `on('did-create-window')`                                       | [`WindowEvent::ChildWindowCreated`]                                  |
//! | `on('will-navigate' / 'will-redirect', e => e.preventDefault())` | [`BrowserWindow::on_navigation`] (guard, [`NavigationRequest`])     |
//! | `on('before-input-event', e => e.preventDefault())`             | [`BrowserWindow::on_input`] (guard, [`InputEvent`])                  |
//! | `on('before-mouse-event')`                                      | [`WindowEvent::MouseInput`]                                          |
//! | `on('did-start-loading' / 'did-stop-loading' / 'did-finish-load' / 'did-fail-load' / 'did-start-navigation' / 'did-redirect-navigation' / 'did-navigate' / 'did-navigate-in-page' / 'page-title-updated' / 'render-process-gone')` | [`WindowEvent`] variants of the same names |
//! | `on('select-bluetooth-device')`, permission / device handlers   | [`WebPreferences::deny_permissions`]                                 |
//! | **session**                                                     |                                                                      |
//! | `webPreferences.partition` (`persist:account-<source>`, `web-viewer`) | [`WebPreferences::partition`]; its folder: [`WindowHost::partition_data_dir`] (under [`WindowHost::web_data_dir`]) |
//! | `session.fromPartition(p).clearStorageData()`                   | [`WindowHost::clear_partition`]                                      |
//! | `ses.webRequest.onBeforeRequest / onBeforeSendHeaders(filter, ..)` | [`WebPreferences::request_filter`] → [`WindowEvent::Request`]     |
//! | `ses.on('will-download')` (cancelled, URL handed on)            | [`WebPreferences::block_downloads`] → [`WindowEvent::DownloadRequested`] |
//! | `ses.setPermissionRequestHandler` / `setPermissionCheckHandler` / `setDevicePermissionHandler` / `setDisplayMediaRequestHandler` / `select-*-device` | [`WebPreferences::deny_permissions`] |
//! | `ses.cookies.get(..)` (not used by the original)                | [`WindowHost::cookies`] → [`CookieInfo`]                             |
//! | **protocol**                                                    |                                                                      |
//! | `protocol.registerSchemesAsPrivileged([...])`                   | [`WindowHost::register_schemes_as_privileged`] with [`CustomScheme`] |
//! | `protocol.handle(scheme, handler)`                              | [`WindowHost::register_protocol`] with a [`ProtocolHandler`] (`Request` → [`ProtocolRequest`], `Response` → [`ProtocolResponse`]) |
//! | **Tray / Menu / nativeImage**                                   |                                                                      |
//! | `new Tray(icon)`, `setToolTip`, `Menu.buildFromTemplate`, `setContextMenu`, `nativeImage.createFromPath` + `resize` | [`WindowHost::create_tray`] with [`TrayOptions`] |
//! | `tray.setContextMenu(menu)`                                     | [`WindowHost::set_tray_menu`]                                        |
//! | `tray.destroy()`                                                | [`WindowHost::destroy_tray`]                                         |
//! | `tray.on('click')`, a menu item's `click`                       | [`HostEvent::TrayClick`], [`HostEvent::TrayMenuClick`]               |
//! | **electron-updater**                                            |                                                                      |
//! | `autoUpdater` (`setFeedURL`, `checkForUpdates`, `downloadUpdate`, `quitAndInstall`, events) | [`updater::AppUpdater`] |
//! | **electron-log**                                                |                                                                      |
//! | `log.scope(..)`, transports                                     | `tracing` + `crate::logger` (its file is under [`AppHost::user_data_dir`]`/logs`) |
//! | **ipcMain / preload**                                           |                                                                      |
//! | `ipcMain.handle`, `contextBridge`                               | none: the UI calls `playout_shared::api::PlayOutApi` directly        |

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use playout_shared::types::PlayOutEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod os;
pub mod testing;
pub mod updater;

// ---------------------------------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------------------------------

/// The folder name of the data folder under the roaming app data folder (`%APPDATA%\playout`): Electron named it
/// after package.json's `name`, and the library, settings and sessions of an existing install are there.
pub const APP_DIR_NAME: &str = "playout";
/// The Windows AppUserModelID (electron-builder's `appId`); also the name of the "launch at login" registry value.
pub const APP_USER_MODEL_ID: &str = "com.playout.app";
/// The address [`WindowContent::App`] reports as its URL (what `file:///.../out/renderer/index.html` was): only a
/// page at this address is PlayOut's own document (`crate::util::app_origin`).
pub const APP_URL: &str = "playout://app/index.html";
/// The command-line switch that moves the data folder (Chromium's; the stream-launch command passes it on).
pub const USER_DATA_DIR_SWITCH: &str = "--user-data-dir=";

/// Removes a listener or a guard. Dropping it without calling it keeps the subscription (same type as
/// `playout_shared::api::Unsubscribe`).
pub type Unsubscribe = Box<dyn FnOnce() + Send + Sync>;

/// The error of a host call that needs a window system the running host does not have.
pub fn unsupported(what: &str) -> anyhow::Error {
    anyhow::anyhow!("{what} is not available in this host")
}

// ---------------------------------------------------------------------------------------------------------------
// Ids and geometry
// ---------------------------------------------------------------------------------------------------------------

/// A window, a child view or an offscreen page of the host. Never reused during a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WindowId(pub u64);

/// A tray icon of the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TrayId(pub u64);

static NEXT_HOST_ID: AtomicU64 = AtomicU64::new(1);

impl WindowId {
    /// A new id, unique in this process (hosts use it so ids of different hosts never collide in tests).
    pub fn next() -> Self {
        WindowId(NEXT_HOST_ID.fetch_add(1, Ordering::Relaxed))
    }
}

impl TrayId {
    /// A new id, unique in this process.
    pub fn next() -> Self {
        TrayId(NEXT_HOST_ID.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "window#{}", self.0)
    }
}

/// Electron's `Rectangle`: device-independent pixels, integers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Bounds {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// From fractional values, rounded the way the original rounded before `setBounds` (`Math.round`).
    pub fn rounded(x: f64, y: f64, width: f64, height: f64) -> Self {
        let r = |v: f64| (v + 0.5).floor() as i32;
        Self::new(r(x), r(y), r(width).max(0), r(height).max(0))
    }

    pub const fn size(&self) -> Size {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    /// The area both rectangles cover, in square pixels (0 when they do not overlap).
    pub fn intersection_area(&self, other: &Bounds) -> i64 {
        let w = (self.x + self.width).min(other.x + other.width) - self.x.max(other.x);
        let h = (self.y + self.height).min(other.y + other.height) - self.y.max(other.y);
        if w <= 0 || h <= 0 {
            0
        } else {
            i64::from(w) * i64::from(h)
        }
    }

    fn center(&self) -> (i64, i64) {
        (
            i64::from(self.x) + i64::from(self.width) / 2,
            i64::from(self.y) + i64::from(self.height) / 2,
        )
    }
}

/// Electron's `Size`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

/// Electron's `Display`, the parts PlayOut reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Display {
    pub id: i64,
    /// The monitor in device-independent pixels.
    pub bounds: Bounds,
    /// `bounds` without the taskbar.
    pub work_area: Bounds,
    /// Physical pixels per device-independent pixel.
    pub scale_factor: f64,
    pub primary: bool,
    /// The monitor in physical pixels (what the native host's window rectangles are in); `None`: `bounds` scaled.
    pub physical_bounds: Option<Bounds>,
    /// Windows' device name (`\\.\DISPLAY1`), when the host knows it.
    pub device_name: Option<String>,
}

impl Display {
    /// `display.size`.
    pub fn size(&self) -> Size {
        self.bounds.size()
    }

    /// `display.workAreaSize`.
    pub fn work_area_size(&self) -> Size {
        self.work_area.size()
    }

    /// The monitor in physical pixels.
    pub fn physical(&self) -> Bounds {
        self.physical_bounds.unwrap_or_else(|| {
            let s = if self.scale_factor > 0.0 {
                self.scale_factor
            } else {
                1.0
            };
            Bounds::rounded(
                f64::from(self.bounds.x) * s,
                f64::from(self.bounds.y) * s,
                f64::from(self.bounds.width) * s,
                f64::from(self.bounds.height) * s,
            )
        })
    }

    /// What a host without a window system reports: one 1920x1080 monitor at 100 %.
    pub fn headless() -> Self {
        Display {
            id: 0,
            bounds: Bounds::new(0, 0, 1920, 1080),
            work_area: Bounds::new(0, 0, 1920, 1080),
            scale_factor: 1.0,
            primary: true,
            physical_bounds: None,
            device_name: None,
        }
    }
}

/// `screen.getDisplayMatching(rect)` over a list: the display the rectangle overlaps most, else the nearest one.
pub fn match_display(displays: &[Display], rect: Bounds) -> Option<Display> {
    nearest_display(displays, rect, |d| d.bounds).cloned()
}

fn nearest_display<'a>(
    displays: &'a [Display],
    rect: Bounds,
    area: impl Fn(&Display) -> Bounds,
) -> Option<&'a Display> {
    let overlapping = displays
        .iter()
        .map(|d| (area(d).intersection_area(&rect), d))
        .filter(|(covered, _)| *covered > 0)
        // The first of equally covered displays wins (max_by_key would keep the last).
        .fold(None::<(i64, &Display)>, |best, (covered, d)| match best {
            Some((most, _)) if most >= covered => best,
            _ => Some((covered, d)),
        });
    if let Some((_, d)) = overlapping {
        return Some(d);
    }
    let (cx, cy) = rect.center();
    displays.iter().min_by_key(|d| {
        let (dx, dy) = area(d).center();
        (dx - cx).pow(2) + (dy - cy).pow(2)
    })
}

/// `screen.screenToDipRect(null, rect)` over a list: a rectangle in physical pixels as device-independent pixels of
/// the display it is on. With no display, or all displays at 100 %, the rectangle comes back unchanged.
pub fn screen_to_dip_rect_in(displays: &[Display], rect: Bounds) -> Bounds {
    let Some(display) = nearest_display(displays, rect, Display::physical) else {
        return rect;
    };
    let scale = if display.scale_factor > 0.0 {
        display.scale_factor
    } else {
        1.0
    };
    let physical = display.physical();
    let x = f64::from(display.bounds.x) + (f64::from(rect.x - physical.x) / scale).floor();
    let y = f64::from(display.bounds.y) + (f64::from(rect.y - physical.y) / scale).floor();
    Bounds {
        x: x as i32,
        y: y as i32,
        width: (f64::from(rect.width) / scale).ceil() as i32,
        height: (f64::from(rect.height) / scale).ceil() as i32,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------------------------------------------

/// The names `app.getPath(name)` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PathName {
    /// The user's home folder.
    Home,
    /// The roaming app data folder (`%APPDATA%`, `~/.config`, `~/Library/Application Support`).
    AppData,
    /// PlayOut's data folder (library.json, settings.json, logs ...).
    UserData,
    Temp,
    /// The running executable.
    Exe,
    Desktop,
    Documents,
    Downloads,
    Music,
    Pictures,
    Videos,
    /// `<userData>/logs`.
    Logs,
}

impl PathName {
    /// Electron's name of the path (`'userData'`).
    pub const fn as_str(&self) -> &'static str {
        match self {
            PathName::Home => "home",
            PathName::AppData => "appData",
            PathName::UserData => "userData",
            PathName::Temp => "temp",
            PathName::Exe => "exe",
            PathName::Desktop => "desktop",
            PathName::Documents => "documents",
            PathName::Downloads => "downloads",
            PathName::Music => "music",
            PathName::Pictures => "pictures",
            PathName::Videos => "videos",
            PathName::Logs => "logs",
        }
    }
}

/// The argument and the answer of `app.setLoginItemSettings` / `app.getLoginItemSettings`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginItemSettings {
    /// Set: whether PlayOut starts at login. Get: whether the entry for `path` + `args` is there.
    pub open_at_login: bool,
    /// The executable to start (`crate::util::paths::login_item_path()`); `None`: the running executable.
    pub path: Option<PathBuf>,
    /// Its arguments (`--autostart`). A get must name the same path and arguments as the set.
    pub args: Vec<String>,
}

/// `powerMonitor.getSystemIdleState`'s answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IdleState {
    #[serde(rename = "active")]
    Active,
    #[serde(rename = "idle")]
    Idle,
    #[serde(rename = "locked")]
    Locked,
    #[serde(rename = "unknown")]
    Unknown,
}

impl IdleState {
    pub const fn as_str(&self) -> &'static str {
        match self {
            IdleState::Active => "active",
            IdleState::Idle => "idle",
            IdleState::Locked => "locked",
            IdleState::Unknown => "unknown",
        }
    }
}

/// Electron's `ProcessMetric` (`app.getAppMetrics()`), the parts the memory log reads. Memory is in kilobytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMetric {
    pub pid: u32,
    /// `Browser` (PlayOut's own process), `Tab` (a page), `GPU`, `Utility`, ...
    pub r#type: String,
    /// A utility process's name.
    pub name: Option<String>,
    pub memory: ProcessMemoryInfo,
}

/// `ProcessMetric.memory`, in kilobytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessMemoryInfo {
    pub working_set_size: i64,
    /// Windows only.
    pub private_bytes: Option<i64>,
}

/// One page of `webContents.getAllWebContents()`: what the memory log labels the page processes with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebContentsInfo {
    pub window: WindowId,
    /// The OS process the page runs in; 0 when the host cannot tell.
    pub pid: u32,
    pub url: String,
    /// `window`, `browserView` or `offscreen` (Electron's `webContents.getType()`).
    pub r#type: String,
}

// ---------------------------------------------------------------------------------------------------------------
// Dialogs
// ---------------------------------------------------------------------------------------------------------------

/// Electron's `FileFilter`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFilter {
    pub name: String,
    /// Without the dot (`exe`); `*` is every file.
    pub extensions: Vec<String>,
}

/// The `properties` of `dialog.showOpenDialog` PlayOut uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OpenDialogProperty {
    #[serde(rename = "openFile")]
    OpenFile,
    #[serde(rename = "openDirectory")]
    OpenDirectory,
    #[serde(rename = "multiSelections")]
    MultiSelections,
    #[serde(rename = "createDirectory")]
    CreateDirectory,
    #[serde(rename = "showHiddenFiles")]
    ShowHiddenFiles,
}

/// Electron's `OpenDialogOptions`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenDialogOptions {
    pub title: Option<String>,
    pub default_path: Option<PathBuf>,
    /// The confirm button's text.
    pub button_label: Option<String>,
    pub filters: Vec<FileFilter>,
    pub properties: Vec<OpenDialogProperty>,
}

impl OpenDialogOptions {
    pub fn has(&self, property: OpenDialogProperty) -> bool {
        self.properties.contains(&property)
    }
}

/// Electron's `OpenDialogReturnValue`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenDialogReturnValue {
    pub canceled: bool,
    pub file_paths: Vec<PathBuf>,
}

impl OpenDialogReturnValue {
    /// The answer of a dialog the user closed without choosing.
    pub fn canceled() -> Self {
        Self {
            canceled: true,
            file_paths: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------------------------------

/// What kind of surface a [`WindowId`] is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WindowKind {
    /// A top-level window (`new BrowserWindow`).
    #[default]
    Window,
    /// A page laid inside its parent window (`WebContentsView` + `contentView.addChildView`): it has bounds inside
    /// the parent, no frame, and is drawn over everything the parent's own page draws.
    ChildView,
    /// A page that is never on screen and hands its frames out ([`WindowEvent::Paint`]).
    Offscreen,
}

impl WindowKind {
    /// Electron's `webContents.getType()` for it.
    pub const fn web_contents_type(&self) -> &'static str {
        match self {
            WindowKind::Window => "window",
            WindowKind::ChildView => "browserView",
            WindowKind::Offscreen => "offscreen",
        }
    }
}

/// `webPreferences.offscreen`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OffscreenOptions {
    /// The scale the page renders with (fixed for the life of the window).
    pub device_scale_factor: f64,
}

/// The parts of Electron's `webPreferences` that still mean something, and the session set-up a page needs before
/// its first load. Electron's `preload`, `sandbox`, `contextIsolation`, `nodeIntegration` and `webSecurity` have no
/// counterpart: a web view has no Node, and only [`WindowContent::App`] can reach PlayOut's API.
#[derive(Debug, Clone, PartialEq)]
pub struct WebPreferences {
    /// The storage the page uses. `persist:<name>` is kept on disk ([`WindowHost::partition_data_dir`]); any other
    /// name is in memory and gone when PlayOut closes; `None`: PlayOut's own.
    pub partition: Option<String>,
    /// `false`: the page keeps its timers and its tiles while it is hidden (default `true`, as in Electron).
    pub background_throttling: bool,
    pub spellcheck: bool,
    pub dev_tools: bool,
    pub offscreen: Option<OffscreenOptions>,
    /// `webContents.setUserAgent`, before the first load.
    pub user_agent: Option<String>,
    /// Every permission and device request of the page is refused, every chooser cancelled (camera, notifications,
    /// HID, USB, serial, Bluetooth, screen capture).
    pub deny_permissions: bool,
    /// A download the page starts is cancelled and reported as [`WindowEvent::DownloadRequested`].
    pub block_downloads: bool,
    /// `session.webRequest` URL patterns (Electron match patterns): every request of the page's partition that
    /// matches is reported as [`WindowEvent::Request`], once when it is made and once with its request headers.
    pub request_filter: Vec<String>,
}

impl Default for WebPreferences {
    fn default() -> Self {
        Self {
            partition: None,
            background_throttling: true,
            spellcheck: true,
            dev_tools: true,
            offscreen: None,
            user_agent: None,
            deny_permissions: false,
            block_downloads: false,
            request_filter: Vec::new(),
        }
    }
}

/// Electron's `BrowserWindowConstructorOptions`, the parts PlayOut uses, with Electron's defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowOptions {
    /// A name for logs and tests (`main`, `overlay`, `ingame`, `auth:steam`, `web-viewer`).
    pub label: String,
    pub kind: WindowKind,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub min_width: Option<i32>,
    pub min_height: Option<i32>,
    /// `width` and `height` are the page's size, not the window's.
    pub use_content_size: bool,
    /// Shown as soon as it is created (Electron's default is `true`; every window of PlayOut passes `false`).
    pub show: bool,
    pub frame: bool,
    pub fullscreen: bool,
    pub transparent: bool,
    pub resizable: bool,
    pub movable: bool,
    pub minimizable: bool,
    pub maximizable: bool,
    pub fullscreenable: bool,
    pub skip_taskbar: bool,
    pub focusable: bool,
    pub has_shadow: bool,
    pub always_on_top: bool,
    pub auto_hide_menu_bar: bool,
    /// The owner: a child window stays above it and closes with it; a [`WindowKind::ChildView`] lives inside it.
    pub parent: Option<WindowId>,
    /// With `parent`: the parent takes no input while this window is open.
    pub modal: bool,
    pub title: String,
    /// The page's title never replaces `title` (`page-title-updated` prevented).
    pub lock_title: bool,
    /// `#RRGGBB` or `#AARRGGBB`.
    pub background_color: Option<String>,
    pub web_preferences: WebPreferences,
}

impl Default for WindowOptions {
    fn default() -> Self {
        Self {
            label: String::new(),
            kind: WindowKind::Window,
            width: None,
            height: None,
            x: None,
            y: None,
            min_width: None,
            min_height: None,
            use_content_size: false,
            show: true,
            frame: true,
            fullscreen: false,
            transparent: false,
            resizable: true,
            movable: true,
            minimizable: true,
            maximizable: true,
            fullscreenable: true,
            skip_taskbar: false,
            focusable: true,
            has_shadow: true,
            always_on_top: false,
            auto_hide_menu_bar: false,
            parent: None,
            modal: false,
            title: "PlayOut".to_string(),
            lock_title: false,
            background_color: None,
            web_preferences: WebPreferences::default(),
        }
    }
}

/// What a window shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowContent {
    /// PlayOut's own UI (the Dioxus app), with the query the renderer URL had: `mock=1`, `overlay=1`, `ingame=1`,
    /// `screen=<name>`, `resume=1`. The only content that can reach PlayOut's API.
    App { query: IndexMap<String, String> },
    /// Any other address: a store's sign-in page, a Steam page, a `data:` page (the parked page).
    Url(String),
}

impl WindowContent {
    /// The app with no query.
    pub fn app() -> Self {
        WindowContent::App {
            query: IndexMap::new(),
        }
    }

    /// The address a window showing this reports ([`BrowserWindow::url`]); `app_url` is [`AppHost::app_url`].
    pub fn url(&self, app_url: &str) -> String {
        match self {
            WindowContent::Url(url) => url.clone(),
            WindowContent::App { query } => {
                if query.is_empty() {
                    return app_url.to_string();
                }
                let pairs: Vec<String> = query
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}={}",
                            percent_encoding::utf8_percent_encode(k, QUERY_ENCODE),
                            percent_encoding::utf8_percent_encode(v, QUERY_ENCODE)
                        )
                    })
                    .collect();
                format!("{app_url}?{}", pairs.join("&"))
            }
        }
    }
}

/// What `URLSearchParams` leaves as it is: letters, digits, `*-._`.
const QUERY_ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'*')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_');

/// A page load that did not finish (what `loadURL` / `loadFile` rejected with).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{description} ({code}) loading '{url}'")]
pub struct LoadError {
    /// Chromium's network error number (`-3` is `ERR_ABORTED`).
    pub code: i32,
    /// Chromium's name of it (`ERR_ABORTED`).
    pub description: String,
    pub url: String,
}

impl LoadError {
    /// A load replaced by a newer one: expected, never a failure (`isAbortedLoad`).
    pub fn aborted(url: impl Into<String>) -> Self {
        Self {
            code: -3,
            description: "ERR_ABORTED".to_string(),
            url: url.into(),
        }
    }

    /// Any other failure (`ERR_FAILED`).
    pub fn failed(url: impl Into<String>) -> Self {
        Self {
            code: -2,
            description: "ERR_FAILED".to_string(),
            url: url.into(),
        }
    }

    pub fn is_aborted(&self) -> bool {
        self.code == -3 || self.description.contains("ERR_ABORTED")
    }
}

/// `win.setAlwaysOnTop`'s level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlwaysOnTopLevel {
    /// Electron's default (`floating`).
    Floating,
    /// Above full-screen windows and the taskbar (`screen-saver`).
    ScreenSaver,
}

/// A picture of a page: Electron's `NativeImage` as PlayOut uses it (`capturePage`, the `paint` event).
/// Four bytes a pixel, blue-green-red-alpha, rows top to bottom (what `toBitmap()` gives on Windows).
#[derive(Clone, PartialEq, Eq)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl fmt::Debug for Bitmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Bitmap({}x{})", self.width, self.height)
    }
}

impl Bitmap {
    /// `image.getSize()`.
    pub fn size(&self) -> Size {
        Size {
            width: self.width as i32,
            height: self.height as i32,
        }
    }

    /// `image.toBitmap()`.
    pub fn to_bitmap(&self) -> &[u8] {
        &self.bgra
    }

    /// `image.crop(rect)`; the rectangle is cut to the picture.
    pub fn crop(&self, rect: Bounds) -> Bitmap {
        let x = rect.x.max(0) as u32;
        let y = rect.y.max(0) as u32;
        let x = x.min(self.width);
        let y = y.min(self.height);
        let width = (rect.width.max(0) as u32).min(self.width - x);
        let height = (rect.height.max(0) as u32).min(self.height - y);
        let stride = self.width as usize * 4;
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for row in y..y + height {
            let start = row as usize * stride + x as usize * 4;
            let end = start + width as usize * 4;
            match self.bgra.get(start..end) {
                Some(pixels) => bgra.extend_from_slice(pixels),
                None => bgra.resize(bgra.len() + width as usize * 4, 0),
            }
        }
        Bitmap {
            width,
            height,
            bgra,
        }
    }

    /// `image.toPNG()`: an 8-bit RGBA PNG.
    pub fn to_png(&self) -> Vec<u8> {
        use std::io::Write;
        let width = self.width as usize;
        let height = self.height as usize;
        let mut raw = Vec::with_capacity((width * 4 + 1) * height);
        for row in 0..height {
            // Filter type 0 (none) for every scanline.
            raw.push(0);
            let start = row * width * 4;
            match self.bgra.get(start..start + width * 4) {
                Some(pixels) => {
                    for px in pixels.chunks_exact(4) {
                        raw.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                    }
                }
                None => raw.resize(raw.len() + width * 4, 0),
            }
        }
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        // Writing into a Vec cannot fail.
        let _ = encoder.write_all(&raw);
        let compressed = encoder.finish().unwrap_or_default();

        let mut png = Vec::with_capacity(compressed.len() + 64);
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut chunk = |kind: &[u8; 4], data: &[u8]| {
            png.extend_from_slice(&(data.len() as u32).to_be_bytes());
            png.extend_from_slice(kind);
            png.extend_from_slice(data);
            let mut crc = crc32fast::Hasher::new();
            crc.update(kind);
            crc.update(data);
            png.extend_from_slice(&crc.finalize().to_be_bytes());
        };
        let mut header = Vec::with_capacity(13);
        header.extend_from_slice(&self.width.to_be_bytes());
        header.extend_from_slice(&self.height.to_be_bytes());
        // 8 bits a channel, colour type 6 (RGBA), deflate, adaptive filtering, not interlaced.
        header.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(b"IHDR", &header);
        chunk(b"IDAT", &compressed);
        chunk(b"IEND", &[]);
        png
    }
}

/// One frame of an offscreen page (the `paint` event).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaintFrame {
    /// The part that changed since the last frame, in the units the host paints in (the whole frame when the host
    /// cannot tell).
    pub dirty: Bounds,
    /// The whole page.
    pub image: Arc<Bitmap>,
}

/// Electron's `Cookie`, the parts a store import can need.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieInfo {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    /// Seconds since the Unix epoch; `None` for a session cookie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration_date: Option<f64>,
}

// ---------------------------------------------------------------------------------------------------------------
// Events and guards
// ---------------------------------------------------------------------------------------------------------------

/// What a page wants to navigate to (`will-navigate` / `will-redirect`), before it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationRequest {
    pub url: String,
    /// `false`: an iframe's navigation.
    pub is_main_frame: bool,
    /// `true`: `will-redirect` (a server redirect in a navigation already under way).
    pub is_redirect: bool,
}

/// `before-input-event`'s `input.type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputKind {
    KeyDown,
    KeyUp,
}

/// A key press in a page, before the page gets it (`before-input-event`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputEvent {
    pub kind: InputKind,
    /// The DOM `KeyboardEvent.key` (`F11`, `Escape`, `ArrowLeft`).
    pub key: String,
    pub alt: bool,
    pub control: bool,
    pub shift: bool,
    pub meta: bool,
}

/// `before-mouse-event`'s `mouse.type`, the two PlayOut reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseInputKind {
    MouseDown,
    MouseUp,
}

/// What `setWindowOpenHandler`'s handler answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowOpenDecision {
    Deny,
    /// The host opens the address in a child window of the asking window, on the same partition, without a menu
    /// bar, and reports it as [`WindowEvent::ChildWindowCreated`].
    Allow,
}

/// A request of a page's partition that matched [`WebPreferences::request_filter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestDetails {
    pub url: String,
    /// `None`: the request is about to be made (`onBeforeRequest`). `Some`: its headers are known
    /// (`onBeforeSendHeaders`), names as the page or the engine wrote them.
    pub request_headers: Option<IndexMap<String, String>>,
}

/// What happens to a window or its page (Electron's `BrowserWindow` and `webContents` events of the same names).
#[derive(Debug, Clone, PartialEq)]
pub enum WindowEvent {
    /// The first page is drawn and the window can be shown without a flash.
    ReadyToShow,
    Show,
    Hide,
    Focus,
    Blur,
    Minimize,
    Restore,
    EnterFullScreen,
    LeaveFullScreen,
    /// The window is gone (its id is dead from now on; its guards and handlers are dropped after this event).
    Closed,
    /// Windows asks whether the session may end (shutdown, sign-out).
    QuerySessionEnd,
    /// The Windows session ends.
    SessionEnd,
    DidStartLoading,
    DidStopLoading,
    DidFinishLoad,
    DidFailLoad {
        error_code: i32,
        error_description: String,
        url: String,
        is_main_frame: bool,
    },
    DidStartNavigation {
        url: String,
        is_main_frame: bool,
        is_same_document: bool,
    },
    DidRedirectNavigation {
        url: String,
        is_main_frame: bool,
    },
    /// The main frame committed a new document.
    DidNavigate {
        url: String,
    },
    DidNavigateInPage {
        url: String,
        is_main_frame: bool,
    },
    /// [`BrowserWindow::can_go_back`] or [`BrowserWindow::can_go_forward`] answers differently from now on.
    ///
    /// PORT-NOTE: Electron had no such event; its answers were up to date when it reported a navigation. WebView2
    /// settles them after it reported the new address, so whoever shows them has to hear of that as well.
    HistoryChanged,
    PageTitleUpdated {
        title: String,
    },
    RenderProcessGone {
        reason: String,
    },
    /// A window the page opened and [`WindowOpenDecision::Allow`] let through (`did-create-window`).
    ChildWindowCreated {
        child: WindowId,
    },
    Request(RequestDetails),
    /// A download the page started; it was cancelled ([`WebPreferences::block_downloads`]).
    DownloadRequested {
        url: String,
    },
    /// The user pressed or released a mouse button in the page.
    MouseInput {
        kind: MouseInputKind,
    },
    /// A frame of an offscreen page.
    Paint(PaintFrame),
}

/// What the host tells the backend (Electron's `app`, `powerMonitor`, `screen` and `Tray` events).
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// Another PlayOut was started and found this one (`second-instance`).
    SecondInstance {
        argv: Vec<String>,
        working_directory: String,
    },
    /// macOS: the dock icon was clicked.
    Activate,
    WindowAllClosed,
    /// PlayOut ends now: the quit passed its guards and the windows are closed.
    WillQuit,
    WindowCreated {
        window: WindowId,
    },
    Window {
        window: WindowId,
        event: WindowEvent,
    },
    /// The PC goes to sleep.
    Suspend,
    /// The PC woke up.
    Resume,
    LockScreen,
    UnlockScreen,
    DisplayMetricsChanged,
    DisplayAdded,
    DisplayRemoved,
    /// The tray icon was clicked.
    TrayClick {
        tray: TrayId,
    },
    /// An item of the tray icon's menu was chosen.
    TrayMenuClick {
        tray: TrayId,
        id: String,
    },
}

pub type HostEventListener = Arc<dyn Fn(&HostEvent) + Send + Sync>;
/// Asked when a window is about to close; `true` keeps it open (`event.preventDefault()`).
pub type CloseGuard = Arc<dyn Fn() -> bool + Send + Sync>;
/// Asked at every quit request; `true` holds the quit back (`event.preventDefault()`).
pub type QuitGuard = Arc<dyn Fn() -> bool + Send + Sync>;
/// Asked before a page navigates; `true` stops the navigation.
pub type NavigationGuard = Arc<dyn Fn(&NavigationRequest) -> bool + Send + Sync>;
/// Asked before a page gets a key; `true` keeps the key from the page.
pub type InputGuard = Arc<dyn Fn(&InputEvent) -> bool + Send + Sync>;
/// Asked when a page wants a new window; gets the address.
pub type WindowOpenHandler = Arc<dyn Fn(&str) -> WindowOpenDecision + Send + Sync>;

// ---------------------------------------------------------------------------------------------------------------
// Protocols
// ---------------------------------------------------------------------------------------------------------------

/// Electron's `Privileges` of a custom scheme. The web view decides what a custom scheme may do; these are kept so
/// the binary can register the scheme as closely as its engine allows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Privileges {
    pub standard: bool,
    pub secure: bool,
    pub support_fetch_api: bool,
    pub stream: bool,
    pub bypass_csp: bool,
    pub cors_enabled: bool,
}

/// Electron's `CustomScheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomScheme {
    pub scheme: &'static str,
    pub privileges: Privileges,
}

/// A request to a custom scheme (the Fetch `Request` a `protocol.handle` handler got).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProtocolRequest {
    /// `GET`, `HEAD`, ...
    pub method: String,
    /// The address as the page wrote it (`media://cache/<id>/cover.jpg`), whatever the web view turned it into.
    pub url: String,
    pub headers: IndexMap<String, String>,
}

impl ProtocolRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".to_string(),
            url: url.into(),
            headers: IndexMap::new(),
        }
    }

    /// `request.headers.get(name)`: header names compare without case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// The body of a [`ProtocolResponse`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProtocolBody {
    #[default]
    Empty,
    Bytes(Vec<u8>),
    /// Part of a file, read when the answer is sent (`createReadStream(file, { start, end })`): `length` bytes
    /// from `start`, or to the end of the file.
    File {
        path: PathBuf,
        start: u64,
        length: Option<u64>,
    },
}

impl ProtocolBody {
    /// A whole file.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        ProtocolBody::File {
            path: path.into(),
            start: 0,
            length: None,
        }
    }

    /// The bytes to send.
    pub async fn into_bytes(self) -> std::io::Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        match self {
            ProtocolBody::Empty => Ok(Vec::new()),
            ProtocolBody::Bytes(bytes) => Ok(bytes),
            ProtocolBody::File {
                path,
                start,
                length,
            } => {
                let mut file = tokio::fs::File::open(&path).await?;
                if start > 0 {
                    file.seek(std::io::SeekFrom::Start(start)).await?;
                }
                let mut out = Vec::new();
                match length {
                    Some(length) => {
                        file.take(length).read_to_end(&mut out).await?;
                    }
                    None => {
                        file.read_to_end(&mut out).await?;
                    }
                }
                Ok(out)
            }
        }
    }
}

/// The answer to a [`ProtocolRequest`] (the Fetch `Response`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProtocolResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: ProtocolBody,
}

impl ProtocolResponse {
    pub fn new(status: u16, body: ProtocolBody) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
        }
    }

    /// `new Response(text, { status })`.
    pub fn text(status: u16, text: &str) -> Self {
        Self::new(status, ProtocolBody::Bytes(text.as_bytes().to_vec()))
            .with_header("Content-Type", "text/plain;charset=UTF-8")
    }

    /// `new Response('Not found', { status: 404 })`.
    pub fn not_found() -> Self {
        Self::text(404, "Not found")
    }

    /// `headers.set(name, value)`: replaces a header of the same name.
    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.set_header(name, value);
        self
    }

    pub fn set_header(&mut self, name: &str, value: impl Into<String>) {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
        self.headers.push((name.to_string(), value.into()));
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Answers the requests to one custom scheme (`protocol.handle`'s handler). Any
/// `Fn(ProtocolRequest) -> impl Future<Output = ProtocolResponse>` is one.
#[async_trait]
pub trait ProtocolHandler: Send + Sync {
    async fn handle(&self, request: ProtocolRequest) -> ProtocolResponse;
}

#[async_trait]
impl<F, Fut> ProtocolHandler for F
where
    F: Fn(ProtocolRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ProtocolResponse> + Send + 'static,
{
    async fn handle(&self, request: ProtocolRequest) -> ProtocolResponse {
        (self)(request).await
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Tray
// ---------------------------------------------------------------------------------------------------------------

/// One entry of the tray icon's menu (`Menu.buildFromTemplate`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayMenuItem {
    /// Chosen: [`HostEvent::TrayMenuClick`] with `id`.
    Item {
        id: String,
        label: String,
    },
    Separator,
}

impl TrayMenuItem {
    pub fn item(id: &str, label: impl Into<String>) -> Self {
        TrayMenuItem::Item {
            id: id.to_string(),
            label: label.into(),
        }
    }
}

/// `new Tray(icon)` with its tooltip and menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayOptions {
    /// The picture to make the icon from (`resources/icon.png`); the host scales it to 16, 24 and 32 px.
    pub icon: PathBuf,
    pub tooltip: String,
    pub menu: Vec<TrayMenuItem>,
}

// ---------------------------------------------------------------------------------------------------------------
// HostState: what every host keeps, and what the default implementations work on
// ---------------------------------------------------------------------------------------------------------------

/// The part of a host that is plain bookkeeping: listeners, guards, protocol handlers, path overrides, the switches
/// for the web view, the single-instance lock. Every host owns one ([`AppHost::state`]); the default
/// implementations of the traits work on it, and a host implementation reports through it:
///
/// * something happened → [`HostState::emit`] / [`HostState::emit_window`];
/// * a window is asked to close → close it only if [`HostState::close_requested`] is `true`;
/// * a quit is asked for → go on only if [`HostState::before_quit`] is `true`;
/// * a page wants to navigate → let it only if [`HostState::navigation_requested`] is `true`;
/// * a page wants a new window → [`HostState::window_open_requested`];
/// * a key reaches a page → swallow it if [`HostState::input_received`] is `true`;
/// * a custom-scheme request → [`HostState::handle_protocol`].
///
/// Cloning gives another handle to the same state.
#[derive(Clone, Default)]
pub struct HostState {
    inner: Arc<HostStateInner>,
}

#[derive(Default)]
struct HostStateInner {
    next_id: AtomicU64,
    listeners: Mutex<Vec<(u64, HostEventListener)>>,
    close_guards: Mutex<Vec<(u64, WindowId, CloseGuard)>>,
    quit_guards: Mutex<Vec<(u64, QuitGuard)>>,
    navigation_guards: Mutex<Vec<(u64, WindowId, NavigationGuard)>>,
    input_guards: Mutex<Vec<(u64, WindowId, InputGuard)>>,
    window_open_handlers: Mutex<HashMap<WindowId, WindowOpenHandler>>,
    schemes: Mutex<Vec<CustomScheme>>,
    protocols: Mutex<IndexMap<String, Arc<dyn ProtocolHandler>>>,
    paths: Mutex<HashMap<PathName, PathBuf>>,
    switches: Mutex<Vec<(String, Option<String>)>>,
    app_user_model_id: Mutex<Option<String>>,
    single_instance: Mutex<Option<os::SingleInstanceLock>>,
    relaunch: Mutex<Option<Vec<String>>>,
}

impl fmt::Debug for HostState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostState")
            .field("listeners", &self.inner.listeners.lock().len())
            .field("protocols", &self.protocol_schemes())
            .finish()
    }
}

impl HostState {
    pub fn new() -> Self {
        Self::default()
    }

    fn id(&self) -> u64 {
        self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn unsubscribe(
        &self,
        remove: impl FnOnce(&HostStateInner) + Send + Sync + 'static,
    ) -> Unsubscribe {
        let weak: Weak<HostStateInner> = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                remove(&inner);
            }
        })
    }

    // --- events ---------------------------------------------------------------

    /// Hear every [`HostEvent`] (`app.on`, `powerMonitor.on`, `screen.on`, and every window's events).
    pub fn subscribe(&self, listener: HostEventListener) -> Unsubscribe {
        let id = self.id();
        self.inner.listeners.lock().push((id, listener));
        self.unsubscribe(move |inner| inner.listeners.lock().retain(|(other, _)| *other != id))
    }

    /// Hear one window's events (`win.on(...)`, `win.webContents.on(...)`).
    pub fn on_window(
        &self,
        window: WindowId,
        listener: impl Fn(&WindowEvent) + Send + Sync + 'static,
    ) -> Unsubscribe {
        self.subscribe(Arc::new(move |event: &HostEvent| {
            if let HostEvent::Window {
                window: from,
                event,
            } = event
            {
                if *from == window {
                    listener(event);
                }
            }
        }))
    }

    /// Tell every listener. Called by the host implementation (and by tests, to play an event).
    pub fn emit(&self, event: HostEvent) {
        // Outside the lock: a listener may subscribe or unsubscribe.
        let listeners: Vec<HostEventListener> = self
            .inner
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(&event);
        }
        if let HostEvent::Window {
            window,
            event: WindowEvent::Closed,
        } = &event
        {
            self.forget_window(*window);
        }
    }

    /// [`HostState::emit`] of a window's event.
    pub fn emit_window(&self, window: WindowId, event: WindowEvent) {
        self.emit(HostEvent::Window { window, event });
    }

    /// Drop a closed window's guards and handlers.
    pub fn forget_window(&self, window: WindowId) {
        self.inner
            .close_guards
            .lock()
            .retain(|(_, w, _)| *w != window);
        self.inner
            .navigation_guards
            .lock()
            .retain(|(_, w, _)| *w != window);
        self.inner
            .input_guards
            .lock()
            .retain(|(_, w, _)| *w != window);
        self.inner.window_open_handlers.lock().remove(&window);
    }

    // --- guards ---------------------------------------------------------------

    /// `win.on('close', event => ...)`: `guard` returns `true` to keep the window open.
    pub fn on_close(
        &self,
        window: WindowId,
        guard: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Unsubscribe {
        let id = self.id();
        self.inner
            .close_guards
            .lock()
            .push((id, window, Arc::new(guard)));
        self.unsubscribe(move |inner| {
            inner
                .close_guards
                .lock()
                .retain(|(other, _, _)| *other != id)
        })
    }

    /// Host side: the window is asked to close (X, Alt+F4, [`BrowserWindow::close`]). Every guard is asked;
    /// `true`: it may close.
    pub fn close_requested(&self, window: WindowId) -> bool {
        let guards: Vec<CloseGuard> = self
            .inner
            .close_guards
            .lock()
            .iter()
            .filter(|(_, w, _)| *w == window)
            .map(|(_, _, guard)| guard.clone())
            .collect();
        let mut prevented = false;
        for guard in guards {
            prevented |= guard();
        }
        !prevented
    }

    /// `app.on('before-quit', event => ...)`: `guard` runs at every quit request and returns `true` to hold it back.
    pub fn on_before_quit(&self, guard: impl Fn() -> bool + Send + Sync + 'static) -> Unsubscribe {
        let id = self.id();
        self.inner.quit_guards.lock().push((id, Arc::new(guard)));
        self.unsubscribe(move |inner| inner.quit_guards.lock().retain(|(other, _)| *other != id))
    }

    /// Host side: a quit is asked for. Every guard is asked; `true`: the quit goes on.
    pub fn before_quit(&self) -> bool {
        let guards: Vec<QuitGuard> = self
            .inner
            .quit_guards
            .lock()
            .iter()
            .map(|(_, guard)| guard.clone())
            .collect();
        let mut prevented = false;
        for guard in guards {
            prevented |= guard();
        }
        !prevented
    }

    /// `webContents.on('will-navigate' / 'will-redirect', (event, url) => ...)`: `guard` returns `true` to stop the
    /// navigation. It also sees the navigations it lets through.
    pub fn on_navigation(
        &self,
        window: WindowId,
        guard: impl Fn(&NavigationRequest) -> bool + Send + Sync + 'static,
    ) -> Unsubscribe {
        let id = self.id();
        self.inner
            .navigation_guards
            .lock()
            .push((id, window, Arc::new(guard)));
        self.unsubscribe(move |inner| {
            inner
                .navigation_guards
                .lock()
                .retain(|(other, _, _)| *other != id)
        })
    }

    /// Host side: a page wants to navigate. Every guard is asked; `true`: it may.
    pub fn navigation_requested(&self, window: WindowId, request: &NavigationRequest) -> bool {
        let guards: Vec<NavigationGuard> = self
            .inner
            .navigation_guards
            .lock()
            .iter()
            .filter(|(_, w, _)| *w == window)
            .map(|(_, _, guard)| guard.clone())
            .collect();
        let mut prevented = false;
        for guard in guards {
            prevented |= guard(request);
        }
        !prevented
    }

    /// `webContents.on('before-input-event', (event, input) => ...)`: `guard` returns `true` to keep the key from
    /// the page.
    pub fn on_input(
        &self,
        window: WindowId,
        guard: impl Fn(&InputEvent) -> bool + Send + Sync + 'static,
    ) -> Unsubscribe {
        let id = self.id();
        self.inner
            .input_guards
            .lock()
            .push((id, window, Arc::new(guard)));
        self.unsubscribe(move |inner| {
            inner
                .input_guards
                .lock()
                .retain(|(other, _, _)| *other != id)
        })
    }

    /// Host side: a key is about to reach a page. Every guard is asked; `true`: swallow the key.
    pub fn input_received(&self, window: WindowId, input: &InputEvent) -> bool {
        let guards: Vec<InputGuard> = self
            .inner
            .input_guards
            .lock()
            .iter()
            .filter(|(_, w, _)| *w == window)
            .map(|(_, _, guard)| guard.clone())
            .collect();
        let mut prevented = false;
        for guard in guards {
            prevented |= guard(input);
        }
        prevented
    }

    /// `webContents.setWindowOpenHandler(handler)`: one handler a window, a new one replaces it.
    pub fn set_window_open_handler(
        &self,
        window: WindowId,
        handler: impl Fn(&str) -> WindowOpenDecision + Send + Sync + 'static,
    ) {
        self.inner
            .window_open_handlers
            .lock()
            .insert(window, Arc::new(handler));
    }

    /// Host side: a page wants a new window for `url`. Without a handler the answer is `Deny` (PlayOut never lets
    /// a page open a window it did not ask to decide about).
    pub fn window_open_requested(&self, window: WindowId, url: &str) -> WindowOpenDecision {
        let handler = self.inner.window_open_handlers.lock().get(&window).cloned();
        match handler {
            Some(handler) => handler(url),
            None => WindowOpenDecision::Deny,
        }
    }

    // --- protocols ------------------------------------------------------------

    /// The schemes announced with [`WindowHost::register_schemes_as_privileged`].
    pub fn schemes(&self) -> Vec<CustomScheme> {
        self.inner.schemes.lock().clone()
    }

    pub(crate) fn add_schemes(&self, schemes: &[CustomScheme]) {
        let mut known = self.inner.schemes.lock();
        for scheme in schemes {
            known.retain(|s| s.scheme != scheme.scheme);
            known.push(*scheme);
        }
    }

    pub(crate) fn set_protocol(&self, scheme: &str, handler: Arc<dyn ProtocolHandler>) {
        self.inner
            .protocols
            .lock()
            .insert(scheme.to_ascii_lowercase(), handler);
    }

    /// The handler of a scheme, if one is registered.
    pub fn protocol(&self, scheme: &str) -> Option<Arc<dyn ProtocolHandler>> {
        self.inner
            .protocols
            .lock()
            .get(&scheme.to_ascii_lowercase())
            .cloned()
    }

    /// The schemes that have a handler.
    pub fn protocol_schemes(&self) -> Vec<String> {
        self.inner.protocols.lock().keys().cloned().collect()
    }

    /// Host side: answer a request to a custom scheme. `None`: no handler for the scheme of `request.url`.
    pub async fn handle_protocol(&self, request: ProtocolRequest) -> Option<ProtocolResponse> {
        let scheme = request.url.split(':').next()?.to_string();
        let handler = self.protocol(&scheme)?;
        Some(handler.handle(request).await)
    }

    // --- paths, switches, identity -------------------------------------------

    /// A path set with [`AppHost::set_path`].
    pub fn path_override(&self, name: PathName) -> Option<PathBuf> {
        self.inner.paths.lock().get(&name).cloned()
    }

    pub(crate) fn set_path_override(&self, name: PathName, path: &Path) {
        self.inner.paths.lock().insert(name, path.to_path_buf());
    }

    /// The Chromium switches asked for with [`AppHost::append_switch`], for the binary to pass to its web view
    /// (`--name` or `--name=value`).
    pub fn switches(&self) -> Vec<String> {
        self.inner
            .switches
            .lock()
            .iter()
            .map(|(name, value)| match value {
                Some(value) => format!("--{name}={value}"),
                None => format!("--{name}"),
            })
            .collect()
    }

    pub(crate) fn add_switch(&self, name: &str, value: Option<&str>) {
        let mut switches = self.inner.switches.lock();
        switches.retain(|(other, _)| other != name);
        switches.push((name.to_string(), value.map(str::to_string)));
    }

    /// The AppUserModelID in use ([`AppHost::set_app_user_model_id`]), else PlayOut's.
    pub fn app_user_model_id(&self) -> String {
        self.inner
            .app_user_model_id
            .lock()
            .clone()
            .unwrap_or_else(|| APP_USER_MODEL_ID.to_string())
    }

    pub(crate) fn set_app_user_model_id(&self, id: &str) {
        *self.inner.app_user_model_id.lock() = Some(id.to_string());
    }

    /// The arguments [`AppHost::relaunch`] asked the next PlayOut to start with, once. A host that ends the process
    /// itself calls [`os::relaunch_now`] with them just before.
    pub fn take_relaunch(&self) -> Option<Vec<String>> {
        self.inner.relaunch.lock().take()
    }

    pub(crate) fn set_relaunch(&self, args: Vec<String>) {
        *self.inner.relaunch.lock() = Some(args);
    }

    pub(crate) fn single_instance(&self) -> &Mutex<Option<os::SingleInstanceLock>> {
        &self.inner.single_instance
    }
}

// ---------------------------------------------------------------------------------------------------------------
// AppHost
// ---------------------------------------------------------------------------------------------------------------

/// Electron's `app` and `powerMonitor`: identity, folders, life cycle. Everything has a default that needs no
/// window system; a host with windows overrides [`AppHost::quit`] (to close them) and [`AppHost::is_ready`], and
/// reports [`HostEvent::Suspend`], [`HostEvent::Resume`], [`HostEvent::LockScreen`], [`HostEvent::UnlockScreen`]
/// and [`HostEvent::WillQuit`].
#[async_trait]
pub trait AppHost: Send + Sync {
    /// The host's bookkeeping. The one method every host must write.
    fn state(&self) -> &HostState;

    /// `app.getVersion()`: the workspace version.
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    /// `app.isPackaged`: a release build. `is.dev` is the opposite.
    fn is_packaged(&self) -> bool {
        !cfg!(debug_assertions)
    }

    /// `app.isReady()`: windows and dialogs can be shown. Headless: never.
    fn is_ready(&self) -> bool {
        false
    }

    /// `app.whenReady()`. Headless: at once.
    async fn when_ready(&self) {}

    /// `app.getPath(name)`: a path set with [`AppHost::set_path`], else the system's ([`os::default_path`]).
    fn path(&self, name: PathName) -> PathBuf {
        if let Some(path) = self.state().path_override(name) {
            return path;
        }
        if name == PathName::Logs {
            return self.path(PathName::UserData).join("logs");
        }
        os::default_path(name)
    }

    /// `app.setPath(name, path)`.
    fn set_path(&self, name: PathName, path: &Path) {
        self.state().set_path_override(name, path);
    }

    /// `app.getPath('userData')`: where library.json, settings.json, sessions.json and the logs are.
    fn user_data_dir(&self) -> PathBuf {
        self.path(PathName::UserData)
    }

    /// `app.getPath('exe')` / `process.execPath`.
    fn exe_path(&self) -> PathBuf {
        self.path(PathName::Exe)
    }

    /// `app.getAppPath()`: the folder that holds `resources/` (beside the executable; in a development build the
    /// workspace root). There is no asar archive, so `app.asar.unpacked` is this folder too.
    fn app_path(&self) -> PathBuf {
        os::default_app_path()
    }

    /// `join(app.getAppPath(), 'resources')`.
    fn resources_dir(&self) -> PathBuf {
        self.app_path().join("resources")
    }

    /// The address of PlayOut's own document ([`APP_URL`]); a host whose web view names it otherwise says so here.
    fn app_url(&self) -> String {
        APP_URL.to_string()
    }

    /// `process.argv.slice(1)`: the arguments PlayOut was started with.
    fn command_line(&self) -> Vec<String> {
        std::env::args().skip(1).collect()
    }

    /// `app.commandLine.appendSwitch(name, value)`: a Chromium switch for the web view (`force-device-scale-factor`).
    /// Only switches added before the first window is created count.
    fn append_switch(&self, name: &str, value: Option<&str>) {
        self.state().add_switch(name, value);
    }

    /// `electronApp.setAppUserModelId(id)`: the taskbar and notification identity on Windows.
    fn set_app_user_model_id(&self, id: &str) {
        self.state().set_app_user_model_id(id);
        os::set_app_user_model_id(id);
    }

    /// `app.requestSingleInstanceLock()`: `false` when another PlayOut with the same data folder runs (it is told,
    /// and gets [`HostEvent::SecondInstance`]); the caller quits then. The lock is kept until PlayOut ends.
    fn request_single_instance_lock(&self) -> bool {
        let mut held = self.state().single_instance().lock();
        if held.is_some() {
            return true;
        }
        let state = self.state().clone();
        let lock = os::acquire_single_instance(
            &self.user_data_dir(),
            &self.command_line(),
            move |argv, working_directory| {
                state.emit(HostEvent::SecondInstance {
                    argv,
                    working_directory,
                })
            },
        );
        match lock {
            Some(mut lock) => {
                if !lock.hold_electron_lock(&self.user_data_dir()) {
                    // Released before the message: PlayOut may be started again while it is still open.
                    drop(lock);
                    drop(held);
                    os::show_error_box(
                        "PlayOut",
                        "The earlier version of PlayOut is still running, perhaps only as an icon beside the clock. \
                         Both use the same library.\n\nQuit it, then start PlayOut again.",
                    );
                    return false;
                }
                *held = Some(lock);
                true
            }
            None => false,
        }
    }

    /// `app.releaseSingleInstanceLock()`.
    fn release_single_instance_lock(&self) {
        self.state().single_instance().lock().take();
    }

    /// `app.quit()`: ask the quit guards ([`HostState::on_before_quit`]); unless one holds the quit back, close
    /// every window, report [`HostEvent::WillQuit`] and end the process. Never ends the process when a guard said
    /// no: the guard's owner calls `quit()` again when it is done.
    ///
    /// **A host with windows overrides this** (the default has no windows to close).
    fn quit(&self) {
        if !self.state().before_quit() {
            return;
        }
        self.state().emit(HostEvent::WillQuit);
        self.exit(0);
    }

    /// `app.exit(code)`: end the process now, without asking anybody.
    fn exit(&self, code: i32) {
        if let Some(args) = self.state().take_relaunch() {
            os::relaunch_now(&self.exe_path(), &args);
        }
        self.release_single_instance_lock();
        // Node's 'exit' event: it fires for `app.exit` too, which reports no will-quit.
        crate::providers::gog_galaxy_hidden::remove_live_copies_sync();
        std::process::exit(code);
    }

    /// `app.relaunch({ args })`: start PlayOut again when this one ends (`None`: with the same arguments).
    fn relaunch(&self, args: Option<Vec<String>>) {
        self.state()
            .set_relaunch(args.unwrap_or_else(|| self.command_line()));
    }

    /// `app.setLoginItemSettings(settings)`: start PlayOut when the user signs in, or stop doing so. Windows: the
    /// `Run` registry value named after the AppUserModelID, as Electron wrote it. Elsewhere: an error (Linux has
    /// its own autostart entry, `crate::system::linux_autostart`).
    fn set_login_item_settings(&self, settings: &LoginItemSettings) -> anyhow::Result<()> {
        os::set_login_item(
            &self.state().app_user_model_id(),
            &self.exe_path(),
            settings,
        )
    }

    /// `app.getLoginItemSettings({ path, args })`: `open_at_login` says whether the entry for that path and those
    /// arguments is there.
    fn get_login_item_settings(
        &self,
        options: &LoginItemSettings,
    ) -> anyhow::Result<LoginItemSettings> {
        let open_at_login =
            os::get_login_item(&self.state().app_user_model_id(), &self.exe_path(), options)?;
        Ok(LoginItemSettings {
            open_at_login,
            path: options.path.clone(),
            args: options.args.clone(),
        })
    }

    /// `app.getPreferredSystemLanguages()`: the user's display languages, most wanted first (`en-US`, `fr-FR`).
    fn preferred_system_languages(&self) -> Vec<String> {
        os::preferred_system_languages()
    }

    /// `app.getLocale()`: the language the system's own UI is in.
    fn locale(&self) -> String {
        self.preferred_system_languages()
            .into_iter()
            .next()
            .unwrap_or_else(|| "en-US".to_string())
    }

    /// `app.getAppMetrics()`: the memory of PlayOut's processes. The default knows PlayOut's own process only; a
    /// host with a web view adds the web view's processes.
    fn app_metrics(&self) -> Vec<ProcessMetric> {
        os::own_process_metric().into_iter().collect()
    }

    /// `powerMonitor.getSystemIdleState(idleThreshold)`: `Locked` while the lock screen or a screen saver shows,
    /// `Idle` after `idle_threshold_secs` without input.
    fn system_idle_state(&self, idle_threshold_secs: u32) -> IdleState {
        os::system_idle_state(idle_threshold_secs)
    }

    /// `powerMonitor.getSystemIdleTime()`: seconds since the last input (0 when unknown).
    fn system_idle_time(&self) -> u32 {
        os::system_idle_time().unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ShellHost
// ---------------------------------------------------------------------------------------------------------------

/// Electron's `shell`, `clipboard`, `net.isOnline` and `dialog`. Everything but the file picker has a default that
/// asks the operating system directly.
#[async_trait]
pub trait ShellHost: AppHost {
    /// `shell.openExternal(url)`: the address in the user's default program (a browser for http(s), the store
    /// client for `steam://`, ...).
    async fn open_external(&self, url: &str) -> anyhow::Result<()> {
        let url = url.to_string();
        os::run_blocking(move || os::open_external(&url)).await?
    }

    /// `shell.openPath(path)`: the file or folder in its default program. Electron resolved an error text (`''`
    /// when it worked): here that text is the `Err`.
    async fn open_path(&self, path: &Path) -> anyhow::Result<()> {
        let path = path.to_path_buf();
        os::run_blocking(move || os::open_path(&path)).await?
    }

    /// `shell.showItemInFolder(path)`: the file manager, with the item selected.
    fn show_item_in_folder(&self, path: &Path) {
        os::show_item_in_folder(path);
    }

    /// `shell.trashItem(path)`: to the Recycle Bin. Never deletes for good without the user being asked by Windows.
    async fn trash_item(&self, path: &Path) -> anyhow::Result<()> {
        let path = path.to_path_buf();
        os::run_blocking(move || os::trash_item(&path)).await?
    }

    /// `shell.readShortcutLink(path)`: what a Windows shortcut (.lnk) points at; an error when the file is not a
    /// readable shortcut. Blocking (one small file is read): call it through [`os::run_blocking`] from async code.
    ///
    /// The default reads the file itself ([`parse_shortcut_link`]); a host may ask the shell (`IShellLinkW`) instead.
    fn read_shortcut_link(&self, path: &Path) -> anyhow::Result<ShortcutDetails> {
        let data = std::fs::read(path)?;
        parse_shortcut_link(&data, path.parent())
    }

    /// `clipboard.readText()`: `''` when the clipboard holds no text.
    fn clipboard_read_text(&self) -> String {
        os::clipboard_read_text()
    }

    /// `clipboard.writeText(text)`.
    fn clipboard_write_text(&self, text: &str) {
        os::clipboard_write_text(text);
    }

    /// `net.isOnline()`: whether the PC has a network connection that leads somewhere.
    fn is_online(&self) -> bool {
        os::is_online()
    }

    /// `dialog.showErrorBox(title, content)`: a blocking system message box (works before any window exists).
    fn show_error_box(&self, title: &str, content: &str) {
        os::show_error_box(title, content);
    }

    /// `dialog.showOpenDialog([window,] options)`: the native file or folder picker, on `owner` when given.
    ///
    /// **A host with windows overrides this**; headless, the dialog counts as canceled.
    async fn show_open_dialog(
        &self,
        owner: Option<WindowId>,
        options: OpenDialogOptions,
    ) -> anyhow::Result<OpenDialogReturnValue> {
        let _ = (owner, options);
        Ok(OpenDialogReturnValue::canceled())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Windows shortcuts
// ---------------------------------------------------------------------------------------------------------------

/// What a Windows shortcut (.lnk) holds: Electron's `ShortcutDetails`, as `shell.readShortcutLink` answered it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutDetails {
    /// The file or folder the shortcut starts (`''` when the shortcut names none this reader understands).
    pub target: String,
    /// The working directory.
    pub cwd: Option<String>,
    /// The argument string, as the shortcut's properties dialog shows it.
    pub args: Option<String>,
    pub description: Option<String>,
    /// The icon's file.
    pub icon: Option<String>,
}

/// Read a Windows shortcut from the bytes of its .lnk file (the Shell Link Binary File Format, MS-SHLLINK): the
/// target (the link info's local or network path, else the path with environment variables the link carries, else
/// its relative path against `link_dir`, the folder the .lnk is in), the arguments, the working directory, the
/// description and the icon. An error when the bytes are not a shortcut.
///
/// PORT-NOTE: Electron asked the shell (`IShellLinkW::GetPath`); this reads the same file without COM. A shortcut
/// that names its target only as a shell item list (a Control Panel item, a store app) has no path either way.
pub fn parse_shortcut_link(
    data: &[u8],
    link_dir: Option<&Path>,
) -> anyhow::Result<ShortcutDetails> {
    const LINK_CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];
    const HEADER_SIZE: usize = 0x4C;
    const HAS_ID_LIST: u32 = 0x1;
    const HAS_LINK_INFO: u32 = 0x2;
    const HAS_NAME: u32 = 0x4;
    const HAS_RELATIVE_PATH: u32 = 0x8;
    const HAS_WORKING_DIR: u32 = 0x10;
    const HAS_ARGUMENTS: u32 = 0x20;
    const HAS_ICON_LOCATION: u32 = 0x40;
    const IS_UNICODE: u32 = 0x80;
    const FORCE_NO_LINK_INFO: u32 = 0x100;
    /// EnvironmentVariableDataBlock: a path with %VARIABLES% (260 bytes of ANSI, then 520 of UTF-16).
    const ENVIRONMENT_BLOCK: u32 = 0xA000_0001;

    fn u16_at(d: &[u8], at: usize) -> Option<u16> {
        let b = d.get(at..at.checked_add(2)?)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32_at(d: &[u8], at: usize) -> Option<u32> {
        let b = d.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn wide(raw: &[u8]) -> String {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16_lossy(&units)
    }
    /// A string of the system's code page, read as Latin-1 (exact for ASCII; the UTF-16 copy is used when the
    /// link has one).
    fn ansi(raw: &[u8]) -> String {
        raw.iter()
            .take_while(|b| **b != 0)
            .map(|b| *b as char)
            .collect()
    }
    fn wide_at(d: &[u8], at: usize) -> String {
        wide(d.get(at..).unwrap_or_default())
    }
    fn ansi_at(d: &[u8], at: usize) -> String {
        ansi(d.get(at..).unwrap_or_default())
    }
    /// The path of a LinkInfo structure: LocalBasePath + CommonPathSuffix, or the network share + the suffix.
    fn link_info_target(info: &[u8]) -> String {
        let header_size = u32_at(info, 4).unwrap_or(0);
        let info_flags = u32_at(info, 8).unwrap_or(0);
        let offset = |at: usize| u32_at(info, at).unwrap_or(0) as usize;
        let text = |ansi_field: usize, wide_field: usize| -> String {
            if header_size >= 0x24 && offset(wide_field) != 0 {
                wide_at(info, offset(wide_field))
            } else if offset(ansi_field) != 0 {
                ansi_at(info, offset(ansi_field))
            } else {
                String::new()
            }
        };
        let suffix = text(24, 32);
        if info_flags & 0x1 != 0 {
            return format!("{}{suffix}", text(16, 28));
        }
        if info_flags & 0x2 != 0 {
            let net = offset(20);
            let name_offset = offset(net.saturating_add(8));
            let wide_name_offset = offset(net.saturating_add(20));
            let name = if name_offset > 0x14 && wide_name_offset != 0 {
                wide_at(info, net.saturating_add(wide_name_offset))
            } else {
                ansi_at(info, net.saturating_add(name_offset))
            };
            return if suffix.is_empty() {
                name
            } else {
                format!("{}\\{suffix}", name.trim_end_matches('\\'))
            };
        }
        String::new()
    }

    let not_a_shortcut = || anyhow::anyhow!("the file is not a Windows shortcut");
    if u32_at(data, 0) != Some(HEADER_SIZE as u32) || data.get(4..20) != Some(&LINK_CLSID[..]) {
        return Err(not_a_shortcut());
    }
    let flags = u32_at(data, 20).ok_or_else(not_a_shortcut)?;
    let mut at = HEADER_SIZE;
    if flags & HAS_ID_LIST != 0 {
        let size = u16_at(data, at).ok_or_else(not_a_shortcut)? as usize;
        at = at.saturating_add(2 + size);
    }
    let mut target = String::new();
    if flags & HAS_LINK_INFO != 0 {
        let size = u32_at(data, at).ok_or_else(not_a_shortcut)? as usize;
        let info = data
            .get(at..at.saturating_add(size))
            .ok_or_else(not_a_shortcut)?;
        if flags & FORCE_NO_LINK_INFO == 0 {
            target = link_info_target(info);
        }
        at = at.saturating_add(size);
    }
    // The string data, in the format's order: each a character count, then the characters.
    let mut strings: [Option<String>; 5] = Default::default();
    let string_flags = [
        HAS_NAME,
        HAS_RELATIVE_PATH,
        HAS_WORKING_DIR,
        HAS_ARGUMENTS,
        HAS_ICON_LOCATION,
    ];
    for (index, flag) in string_flags.into_iter().enumerate() {
        if flags & flag == 0 {
            continue;
        }
        let count = u16_at(data, at).ok_or_else(not_a_shortcut)? as usize;
        at = at.saturating_add(2);
        let unicode = flags & IS_UNICODE != 0;
        let bytes = if unicode { count * 2 } else { count };
        let raw = data
            .get(at..at.saturating_add(bytes))
            .ok_or_else(not_a_shortcut)?;
        strings[index] = Some(if unicode {
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            raw.iter().map(|b| *b as char).collect()
        });
        at = at.saturating_add(bytes);
    }
    let [description, relative_path, cwd, args, icon] = strings;
    if target.is_empty() {
        // The extra data blocks: each its size, a signature, then its data; a size under 4 ends them.
        while let Some(size) = u32_at(data, at) {
            let size = size as usize;
            if size < 4 {
                break;
            }
            let Some(block) = data.get(at..at.saturating_add(size)) else {
                break;
            };
            if u32_at(block, 4) == Some(ENVIRONMENT_BLOCK) {
                let path = match wide_at(block, 8 + 260) {
                    path if !path.is_empty() => path,
                    _ => ansi(block.get(8..(8 + 260).min(block.len())).unwrap_or_default()),
                };
                target = crate::util::paths::expand_windows_vars(&path);
                break;
            }
            at = at.saturating_add(size);
        }
    }
    if target.is_empty() {
        if let (Some(relative), Some(dir)) = (relative_path.as_deref(), link_dir) {
            if !relative.is_empty() {
                target = crate::util::paths::lexical_normalize(dir.join(relative))
                    .to_string_lossy()
                    .into_owned();
            }
        }
    }
    Ok(ShortcutDetails {
        target,
        cwd,
        args,
        description,
        icon,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// WindowHost
// ---------------------------------------------------------------------------------------------------------------

/// Electron's `screen`, `BrowserWindow`, `webContents`, `WebContentsView`, `session`, `protocol`, `Tray` and
/// `Menu`: everything that needs a window system or a web view. **The binary overrides all of it** except the
/// methods marked "default is complete". The defaults are a host without windows: nothing exists, creating fails.
///
/// The getters (`is_visible`, `bounds`, `url`, ...) are called from any thread, also in the middle of an event
/// listener: a host answers them from state it keeps up to date from its window events, never by waiting on its UI
/// thread. Commands (`show`, `set_bounds`, ...) may be carried out a moment later, in the order they were given.
/// A dead or unknown [`WindowId`] is never an error: getters answer as for a destroyed window, commands do nothing.
#[async_trait]
pub trait WindowHost: AppHost {
    // --- screen ---------------------------------------------------------------

    /// `screen.getAllDisplays()`.
    fn displays(&self) -> Vec<Display> {
        vec![Display::headless()]
    }

    /// `screen.getPrimaryDisplay()`. Default is complete.
    fn primary_display(&self) -> Display {
        let displays = self.displays();
        displays
            .iter()
            .find(|d| d.primary)
            .or(displays.first())
            .cloned()
            .unwrap_or_else(Display::headless)
    }

    /// `screen.getDisplayMatching(rect)`: the display a rectangle (in device-independent pixels) is on. Default is
    /// complete.
    fn display_matching(&self, rect: Bounds) -> Display {
        match_display(&self.displays(), rect).unwrap_or_else(|| self.primary_display())
    }

    /// `screen.screenToDipRect(null, rect)`: physical pixels to device-independent pixels. Default is complete when
    /// [`Display::physical_bounds`] is filled in.
    fn screen_to_dip_rect(&self, rect: Bounds) -> Bounds {
        screen_to_dip_rect_in(&self.displays(), rect)
    }

    // --- windows --------------------------------------------------------------

    /// `new BrowserWindow(options)` / `new WebContentsView(..)`: the window exists when this returns (hidden unless
    /// `options.show`), empty until [`WindowHost::load`]. Reports [`HostEvent::WindowCreated`].
    fn create_window(&self, options: WindowOptions) -> anyhow::Result<WindowId> {
        let _ = options;
        Err(unsupported("a window"))
    }

    /// `BrowserWindow.getAllWindows()`: the top-level windows that exist.
    fn all_windows(&self) -> Vec<WindowId> {
        Vec::new()
    }

    /// `win.getChildWindows()`: the windows whose `parent` it is.
    fn child_windows(&self, window: WindowId) -> Vec<WindowId> {
        let _ = window;
        Vec::new()
    }

    /// `webContents.getAllWebContents()`: every page that exists (windows, child views, offscreen pages).
    fn web_contents_info(&self) -> Vec<WebContentsInfo> {
        Vec::new()
    }

    /// `win.isDestroyed()`: also `true` for an id the host never made.
    fn is_destroyed(&self, window: WindowId) -> bool {
        let _ = window;
        true
    }

    /// `win.loadURL(url)` / `win.loadFile(index.html, { query })`: resolves when the page finished loading; fails
    /// when the load failed or a newer load replaced it ([`LoadError::is_aborted`]).
    async fn load(&self, window: WindowId, content: WindowContent) -> Result<(), LoadError> {
        let _ = window;
        Err(LoadError::failed(content.url(&self.app_url())))
    }

    /// `win.show()`: also brings it to the front and gives it the focus.
    fn show(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.showInactive()`: shown without taking the focus.
    fn show_inactive(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.hide()`.
    fn hide(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.close()`: as if the user closed it; the close guards are asked ([`HostState::close_requested`]).
    fn close(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.destroy()` / `webContents.close()`: gone at once, no guard asked. Reports [`WindowEvent::Closed`].
    fn destroy(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.focus()`.
    fn focus(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.webContents.focus()`: the keyboard goes to this window's page (from a child view laid over it).
    fn focus_page(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.minimize()`.
    fn minimize(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.restore()`: back from minimized.
    fn restore(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.isVisible()`: shown, also when minimized; `false` once hidden.
    fn is_visible(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `win.isMinimized()`.
    fn is_minimized(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `win.isFocused()`.
    fn is_focused(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `win.isFullScreen()`.
    fn is_fullscreen(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `win.setFullScreen(flag)`.
    fn set_fullscreen(&self, window: WindowId, fullscreen: bool) {
        let _ = (window, fullscreen);
    }

    /// `win.setAlwaysOnTop(flag, level)`.
    fn set_always_on_top(&self, window: WindowId, flag: bool, level: Option<AlwaysOnTopLevel>) {
        let _ = (window, flag, level);
    }

    /// `win.setBounds(bounds)` / `view.setBounds(bounds)`: a child view's bounds are inside its parent's page.
    fn set_bounds(&self, window: WindowId, bounds: Bounds) {
        let _ = (window, bounds);
    }

    /// `win.getBounds()`.
    fn bounds(&self, window: WindowId) -> Bounds {
        let _ = window;
        Bounds::default()
    }

    /// `win.setSize(width, height)`.
    fn set_size(&self, window: WindowId, width: i32, height: i32) {
        let bounds = self.bounds(window);
        self.set_bounds(window, Bounds::new(bounds.x, bounds.y, width, height));
    }

    /// `win.getSize()`.
    fn size(&self, window: WindowId) -> Size {
        self.bounds(window).size()
    }

    /// `win.setContentSize(width, height)`: the page's size, whatever frame the window has.
    fn set_content_size(&self, window: WindowId, width: i32, height: i32) {
        let _ = (window, width, height);
    }

    /// `win.getContentSize()`.
    fn content_size(&self, window: WindowId) -> Size {
        let _ = window;
        Size::default()
    }

    /// `win.setFocusable(focusable)`: `false` and clicks never activate the window (`WS_EX_NOACTIVATE`).
    fn set_focusable(&self, window: WindowId, focusable: bool) {
        let _ = (window, focusable);
    }

    /// `win.setSkipTaskbar(skip)`.
    fn set_skip_taskbar(&self, window: WindowId, skip: bool) {
        let _ = (window, skip);
    }

    /// `win.setBackgroundColor(color)` / `view.setBackgroundColor(color)`.
    fn set_background_color(&self, window: WindowId, color: &str) {
        let _ = (window, color);
    }

    /// `hwndOf(win.getNativeWindowHandle())`: the window's HWND as a decimal string, the form the native host's
    /// `foreground().hwnd` has. `None` for a dead window, a child view, an offscreen page, and off Windows.
    fn native_handle(&self, window: WindowId) -> Option<String> {
        let _ = window;
        None
    }

    // --- pages (webContents) --------------------------------------------------

    /// `webContents.getURL()`: `''` before the first load. [`WindowContent::App`] reports [`AppHost::app_url`] plus
    /// its query.
    fn url(&self, window: WindowId) -> String {
        let _ = window;
        String::new()
    }

    /// `webContents.getTitle()`.
    fn title(&self, window: WindowId) -> String {
        let _ = window;
        String::new()
    }

    /// `webContents.isLoading()`.
    fn is_loading(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `navigationHistory.canGoBack()`.
    fn can_go_back(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `navigationHistory.canGoForward()`.
    fn can_go_forward(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `navigationHistory.goBack()`.
    fn go_back(&self, window: WindowId) {
        let _ = window;
    }

    /// `navigationHistory.goForward()`.
    fn go_forward(&self, window: WindowId) {
        let _ = window;
    }

    /// `webContents.reload()`.
    fn reload(&self, window: WindowId) {
        let _ = window;
    }

    /// `navigationHistory.clear()`: no way back to the pages shown before.
    fn clear_history(&self, window: WindowId) {
        let _ = window;
    }

    /// `webContents.getZoomFactor()`: 1 = 100 %.
    fn zoom_factor(&self, window: WindowId) -> f64 {
        let _ = window;
        1.0
    }

    /// `webContents.setBackgroundThrottling(allowed)`: `true` lets the web view slow the page down and drop its
    /// tiles while it is out of sight.
    fn set_background_throttling(&self, window: WindowId, allowed: bool) {
        let _ = (window, allowed);
    }

    /// `webContents.isDevToolsOpened()`.
    fn is_devtools_open(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// `webContents.getOSProcessId()`: the process the page runs in; 0 when unknown.
    fn page_process_id(&self, window: WindowId) -> u32 {
        let _ = window;
        0
    }

    /// `webContents.executeJavaScript(code, true)` / `executeJavaScriptInIsolatedWorld`: run a script in the page
    /// and get its value as JSON (a promise is awaited). Only for pages PlayOut did not write (a store's sign-in
    /// page, a Steam page): PlayOut's own UI is called through the API.
    async fn execute_javascript(&self, window: WindowId, script: &str) -> anyhow::Result<Value> {
        let _ = (window, script);
        Err(unsupported("running a script in a page"))
    }

    /// `webContents.capturePage()`: the page as it is drawn now, in physical pixels.
    async fn capture_page(&self, window: WindowId) -> anyhow::Result<Bitmap> {
        let _ = window;
        Err(unsupported("capturing a page"))
    }

    /// `webContents.setFrameRate(fps)`: how often an offscreen page hands out frames at most.
    fn set_frame_rate(&self, window: WindowId, fps: u32) {
        let _ = (window, fps);
    }

    /// `webContents.startPainting()`: an offscreen page starts reporting [`WindowEvent::Paint`].
    fn start_painting(&self, window: WindowId) {
        let _ = window;
    }

    /// `webContents.stopPainting()`.
    fn stop_painting(&self, window: WindowId) {
        let _ = window;
    }

    /// `webContents.invalidate()`: the next frame of an offscreen page is a whole one, sent even if nothing changed.
    fn invalidate(&self, window: WindowId) {
        let _ = window;
    }

    /// `win.webContents.send(IPC_EVENT_CHANNEL, { event, payload })`: hand an event to the UI running in that
    /// window (it reaches the listeners that UI registered with `PlayOutApi::on`). Windows that do not show
    /// [`WindowContent::App`] never get events.
    fn send_event(&self, window: WindowId, event: &PlayOutEvent) {
        let _ = (window, event);
    }

    // --- sessions -------------------------------------------------------------

    /// Where the web view keeps what it stores (its profile, caches, the partitions): `<userData>/WebView`. Apart
    /// from the files Electron's Chromium left in the data folder of an existing install, which a web view cannot
    /// use. Default is complete.
    fn web_data_dir(&self) -> PathBuf {
        self.user_data_dir().join("WebView")
    }

    /// Where a `persist:` partition keeps its cookies and storage: `<userData>/WebView/Partitions/<name>`. `None`
    /// for an in-memory partition. Default is complete.
    fn partition_data_dir(&self, partition: &str) -> Option<PathBuf> {
        let name = partition.strip_prefix("persist:")?;
        // The name becomes a folder name: nothing that could leave the Partitions folder.
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if safe.is_empty() {
            return None;
        }
        Some(self.web_data_dir().join("Partitions").join(safe))
    }

    /// `session.fromPartition(partition).clearStorageData()`: cookies, storage and caches of a partition are gone.
    /// The default removes the partition's folder, which only works while no page has it open: a host with a web
    /// view clears through the web view.
    async fn clear_partition(&self, partition: &str) -> anyhow::Result<()> {
        let Some(dir) = self.partition_data_dir(partition) else {
            return Ok(());
        };
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(err) if crate::util::fs::is_missing(&err) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// `session.fromPartition(partition).cookies.get({ url })`: the partition's cookies, those sent to `url` when
    /// given. The original never read cookies this way; it is here because a web view shows fewer request headers
    /// than Electron's `webRequest` did (never the `Cookie` header), and a store import may need them.
    async fn cookies(&self, partition: &str, url: Option<&str>) -> anyhow::Result<Vec<CookieInfo>> {
        let _ = (partition, url);
        Err(unsupported("reading a partition's cookies"))
    }

    // --- protocols ------------------------------------------------------------

    /// `protocol.registerSchemesAsPrivileged(schemes)`: announce the custom schemes before any window exists, so
    /// the host hooks them into every web view it makes ([`HostState::schemes`]). Default is complete.
    fn register_schemes_as_privileged(&self, schemes: &[CustomScheme]) {
        self.state().add_schemes(schemes);
    }

    /// `protocol.handle(scheme, handler)`: answer the requests to a custom scheme. The host's web view hands every
    /// such request to [`HostState::handle_protocol`]. Default is complete.
    fn register_protocol(&self, scheme: &str, handler: Arc<dyn ProtocolHandler>) {
        self.state().set_protocol(scheme, handler);
    }

    // --- tray -----------------------------------------------------------------

    /// `new Tray(icon)` + `setToolTip` + `setContextMenu`: fails when there is no tray or the icon cannot be read
    /// (the caller then never hides the window, since nothing could bring it back).
    fn create_tray(&self, options: TrayOptions) -> anyhow::Result<TrayId> {
        let _ = options;
        Err(unsupported("a tray icon"))
    }

    /// `tray.setContextMenu(menu)`.
    fn set_tray_menu(&self, tray: TrayId, menu: Vec<TrayMenuItem>) {
        let _ = (tray, menu);
    }

    /// `tray.destroy()`.
    fn destroy_tray(&self, tray: TrayId) {
        let _ = tray;
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------------------------------------------

/// Everything the backend needs from the program it runs in. Implemented for every type that implements the three
/// parts; pass it around as `Arc<dyn Host>` (the parts' methods can be called on it without importing them).
pub trait Host: AppHost + ShellHost + WindowHost {}

impl<T: AppHost + ShellHost + WindowHost> Host for T {}

/// A host without a window system: the defaults of every trait. Paths, the shell, the clipboard, the single-instance
/// lock and the login item work; there are no windows, no tray and no file picker. What [`host()`] returns until
/// [`set_host`] is called (command-line runs such as `--stream-launch`, and code under test that set no fake).
#[derive(Debug, Default)]
pub struct HeadlessHost {
    state: HostState,
}

impl HeadlessHost {
    pub fn new() -> Self {
        Self::default()
    }
}

impl AppHost for HeadlessHost {
    fn state(&self) -> &HostState {
        &self.state
    }
}

impl ShellHost for HeadlessHost {}

impl WindowHost for HeadlessHost {}

// ---------------------------------------------------------------------------------------------------------------
// The global host
// ---------------------------------------------------------------------------------------------------------------

static HOST: RwLock<Option<Arc<dyn Host>>> = RwLock::new(None);
static HEADLESS: LazyLock<Arc<dyn Host>> = LazyLock::new(|| Arc::new(HeadlessHost::new()));

thread_local! {
    static HOST_OVERRIDE: RefCell<Vec<Arc<dyn Host>>> = const { RefCell::new(Vec::new()) };
}

/// Set the program's host. Called once by the binary, before anything of the backend runs.
pub fn set_host(h: Arc<dyn Host>) {
    *HOST.write() = Some(h);
}

/// The program's host: the one given to [`set_host`], else a [`HeadlessHost`]. On a thread where
/// [`override_host`] is in effect (tests), that host.
pub fn host() -> Arc<dyn Host> {
    if let Some(host) = HOST_OVERRIDE.with(|stack| stack.borrow().last().cloned()) {
        return host;
    }
    if let Some(host) = HOST.read().clone() {
        return host;
    }
    HEADLESS.clone()
}

/// Make [`host()`] return `h` on this thread until the returned guard is dropped. For tests: every `#[test]` and
/// every `#[tokio::test]` (current-thread runtime) runs on its own thread, so tests with different fakes do not
/// see each other's. Not seen by other threads (`spawn_blocking`, a multi-thread runtime's workers): code that
/// must work there takes its `Arc<dyn Host>` as a dependency.
pub fn override_host(h: Arc<dyn Host>) -> HostOverride {
    HOST_OVERRIDE.with(|stack| stack.borrow_mut().push(h));
    HostOverride {
        _not_send: PhantomData,
    }
}

/// Ends an [`override_host`] when dropped.
pub struct HostOverride {
    _not_send: PhantomData<*const ()>,
}

impl Drop for HostOverride {
    fn drop(&mut self) {
        HOST_OVERRIDE.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

// ---------------------------------------------------------------------------------------------------------------
// BrowserWindow: a window as an object
// ---------------------------------------------------------------------------------------------------------------

/// A window of the host as an object, with the methods of Electron's `BrowserWindow` and of its `webContents`:
/// a [`WindowId`] and the host it belongs to. Cheap to clone; two handles of the same window are equal. It does not
/// own the window: dropping it changes nothing, [`BrowserWindow::destroy`] ends the window.
#[derive(Clone)]
pub struct BrowserWindow {
    host: Arc<dyn Host>,
    id: WindowId,
}

impl fmt::Debug for BrowserWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BrowserWindow({})", self.id.0)
    }
}

impl PartialEq for BrowserWindow {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for BrowserWindow {}

impl std::hash::Hash for BrowserWindow {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl BrowserWindow {
    /// `new BrowserWindow(options)` on `host`.
    pub fn create(host: &Arc<dyn Host>, options: WindowOptions) -> anyhow::Result<Self> {
        let id = host.create_window(options)?;
        Ok(Self {
            host: host.clone(),
            id,
        })
    }

    /// The handle of a window that exists already (one reported by [`WindowEvent::ChildWindowCreated`], one of
    /// [`WindowHost::all_windows`]).
    pub fn from_id(host: &Arc<dyn Host>, id: WindowId) -> Self {
        Self {
            host: host.clone(),
            id,
        }
    }

    pub fn id(&self) -> WindowId {
        self.id
    }

    pub fn host(&self) -> &Arc<dyn Host> {
        &self.host
    }

    // --- events and guards ----------------------------------------------------

    /// `win.on(event, ...)` / `win.webContents.on(event, ...)`: every event of this window.
    pub fn on(&self, listener: impl Fn(&WindowEvent) + Send + Sync + 'static) -> Unsubscribe {
        self.host.state().on_window(self.id, listener)
    }

    /// `win.on('close', event => ...)`: `guard` returns `true` to keep the window open.
    pub fn on_close(&self, guard: impl Fn() -> bool + Send + Sync + 'static) -> Unsubscribe {
        self.host.state().on_close(self.id, guard)
    }

    /// `webContents.on('will-navigate' / 'will-redirect', ...)`: `guard` returns `true` to stop the navigation.
    pub fn on_navigation(
        &self,
        guard: impl Fn(&NavigationRequest) -> bool + Send + Sync + 'static,
    ) -> Unsubscribe {
        self.host.state().on_navigation(self.id, guard)
    }

    /// `webContents.on('before-input-event', ...)`: `guard` returns `true` to keep the key from the page.
    pub fn on_input(
        &self,
        guard: impl Fn(&InputEvent) -> bool + Send + Sync + 'static,
    ) -> Unsubscribe {
        self.host.state().on_input(self.id, guard)
    }

    /// `webContents.setWindowOpenHandler(handler)`.
    pub fn set_window_open_handler(
        &self,
        handler: impl Fn(&str) -> WindowOpenDecision + Send + Sync + 'static,
    ) {
        self.host.state().set_window_open_handler(self.id, handler);
    }

    // --- window ---------------------------------------------------------------

    /// `win.isDestroyed()`.
    pub fn is_destroyed(&self) -> bool {
        self.host.is_destroyed(self.id)
    }

    /// `win.loadURL` / `win.loadFile`.
    pub async fn load(&self, content: WindowContent) -> Result<(), LoadError> {
        self.host.load(self.id, content).await
    }

    /// `win.loadURL(url)`.
    pub async fn load_url(&self, url: &str) -> Result<(), LoadError> {
        self.host
            .load(self.id, WindowContent::Url(url.to_string()))
            .await
    }

    pub fn show(&self) {
        self.host.show(self.id)
    }

    pub fn show_inactive(&self) {
        self.host.show_inactive(self.id)
    }

    pub fn hide(&self) {
        self.host.hide(self.id)
    }

    /// `view.setVisible(visible)`.
    pub fn set_visible(&self, visible: bool) {
        if visible {
            self.host.show_inactive(self.id)
        } else {
            self.host.hide(self.id)
        }
    }

    pub fn close(&self) {
        self.host.close(self.id)
    }

    pub fn destroy(&self) {
        self.host.destroy(self.id)
    }

    pub fn focus(&self) {
        self.host.focus(self.id)
    }

    /// `win.webContents.focus()`.
    pub fn focus_page(&self) {
        self.host.focus_page(self.id)
    }

    pub fn minimize(&self) {
        self.host.minimize(self.id)
    }

    pub fn restore(&self) {
        self.host.restore(self.id)
    }

    pub fn is_visible(&self) -> bool {
        self.host.is_visible(self.id)
    }

    pub fn is_minimized(&self) -> bool {
        self.host.is_minimized(self.id)
    }

    pub fn is_focused(&self) -> bool {
        self.host.is_focused(self.id)
    }

    pub fn is_fullscreen(&self) -> bool {
        self.host.is_fullscreen(self.id)
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        self.host.set_fullscreen(self.id, fullscreen)
    }

    pub fn set_always_on_top(&self, flag: bool, level: Option<AlwaysOnTopLevel>) {
        self.host.set_always_on_top(self.id, flag, level)
    }

    pub fn set_bounds(&self, bounds: Bounds) {
        self.host.set_bounds(self.id, bounds)
    }

    pub fn bounds(&self) -> Bounds {
        self.host.bounds(self.id)
    }

    pub fn set_size(&self, width: i32, height: i32) {
        self.host.set_size(self.id, width, height)
    }

    pub fn size(&self) -> Size {
        self.host.size(self.id)
    }

    pub fn set_content_size(&self, width: i32, height: i32) {
        self.host.set_content_size(self.id, width, height)
    }

    pub fn content_size(&self) -> Size {
        self.host.content_size(self.id)
    }

    pub fn set_focusable(&self, focusable: bool) {
        self.host.set_focusable(self.id, focusable)
    }

    pub fn set_skip_taskbar(&self, skip: bool) {
        self.host.set_skip_taskbar(self.id, skip)
    }

    pub fn set_background_color(&self, color: &str) {
        self.host.set_background_color(self.id, color)
    }

    /// `hwndOf(win.getNativeWindowHandle())`.
    pub fn native_handle(&self) -> Option<String> {
        self.host.native_handle(self.id)
    }

    /// `win.getChildWindows()`.
    pub fn child_windows(&self) -> Vec<BrowserWindow> {
        self.host
            .child_windows(self.id)
            .into_iter()
            .map(|id| BrowserWindow::from_id(&self.host, id))
            .collect()
    }

    // --- page -----------------------------------------------------------------

    pub fn url(&self) -> String {
        self.host.url(self.id)
    }

    pub fn title(&self) -> String {
        self.host.title(self.id)
    }

    pub fn is_loading(&self) -> bool {
        self.host.is_loading(self.id)
    }

    pub fn can_go_back(&self) -> bool {
        self.host.can_go_back(self.id)
    }

    pub fn can_go_forward(&self) -> bool {
        self.host.can_go_forward(self.id)
    }

    pub fn go_back(&self) {
        self.host.go_back(self.id)
    }

    pub fn go_forward(&self) {
        self.host.go_forward(self.id)
    }

    pub fn reload(&self) {
        self.host.reload(self.id)
    }

    pub fn clear_history(&self) {
        self.host.clear_history(self.id)
    }

    pub fn zoom_factor(&self) -> f64 {
        self.host.zoom_factor(self.id)
    }

    pub fn set_background_throttling(&self, allowed: bool) {
        self.host.set_background_throttling(self.id, allowed)
    }

    pub fn is_devtools_open(&self) -> bool {
        self.host.is_devtools_open(self.id)
    }

    pub fn page_process_id(&self) -> u32 {
        self.host.page_process_id(self.id)
    }

    pub async fn execute_javascript(&self, script: &str) -> anyhow::Result<Value> {
        self.host.execute_javascript(self.id, script).await
    }

    pub async fn capture_page(&self) -> anyhow::Result<Bitmap> {
        self.host.capture_page(self.id).await
    }

    pub fn set_frame_rate(&self, fps: u32) {
        self.host.set_frame_rate(self.id, fps)
    }

    pub fn start_painting(&self) {
        self.host.start_painting(self.id)
    }

    pub fn stop_painting(&self) {
        self.host.stop_painting(self.id)
    }

    pub fn invalidate(&self) {
        self.host.invalidate(self.id)
    }

    /// `win.webContents.send(IPC_EVENT_CHANNEL, { event, payload })`.
    pub fn send_event(&self, event: &PlayOutEvent) {
        self.host.send_event(self.id, event)
    }
}
