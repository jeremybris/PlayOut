//! `DesktopHost`: the program's implementation of `playout_core::host::Host`.
//!
//! The getters answer from [`Shared`], on any thread. The commands are queued for the UI thread and run there in the
//! order they were given.

use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{anyhow, Context};
use async_trait::async_trait;
use playout_core::host::{
    os, AlwaysOnTopLevel, AppHost, Bitmap, Bounds, CookieInfo, Display, HostEvent, HostState,
    LoadError, OpenDialogOptions, OpenDialogReturnValue, ProcessMetric, ShellHost, Size, TrayId,
    TrayMenuItem, TrayOptions, WebContentsInfo, WebPreferences, WindowContent, WindowHost,
    WindowId, WindowKind, WindowOptions,
};
use playout_shared::types::PlayOutEvent;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use super::shared::{LoadWaiter, Shared};
use super::shell::{parse_color, Shell};
use super::tray::TrayPicture;
use super::ui::{self, Ui};
use super::{com, dialogs, displays, offscreen, processes};

/// How long making the tray icon may take before it counts as failed.
const TRAY_WAIT: Duration = Duration::from_secs(10);
/// A quit whose windows do not close ends the process anyway.
const QUIT_DEADLINE: Duration = Duration::from_secs(15);

pub struct DesktopHost {
    shared: Arc<Shared>,
}

impl DesktopHost {
    /// `start_ui` is told when the event loop is needed.
    pub fn new(runtime: Handle, start_ui: mpsc::Sender<()>) -> Self {
        Self {
            shared: Shared::new(runtime, start_ui),
        }
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Give a window its id and make it known; the caller has it made.
    pub fn announce_window(&self, options: &WindowOptions) -> WindowId {
        let window = WindowId::next();
        ui::note_window(&self.shared, window, options);
        self.shared.state.emit(HostEvent::WindowCreated { window });
        window
    }

    /// Run `command` with a window on the UI thread, unless the window is gone by then.
    fn with_window(&self, window: WindowId, command: impl FnOnce(&Ui, &Shell) + Send + 'static) {
        if self.is_destroyed(window) {
            return;
        }
        self.shared.post(move |ui| {
            if let Some(shell) = ui.shell(window) {
                command(ui, &shell);
            }
        });
    }

    fn read<T: Default>(
        &self,
        window: WindowId,
        read: impl FnOnce(&super::shared::WindowInfo) -> T,
    ) -> T {
        self.shared.read(window, read).unwrap_or_default()
    }

    /// Ask a window's web view something and wait for the answer.
    async fn ask<T: Send + 'static>(
        &self,
        window: WindowId,
        ask: impl FnOnce(
                &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2,
                oneshot::Sender<anyhow::Result<T>>,
            ) + Send
            + 'static,
    ) -> anyhow::Result<T> {
        let (sender, answer) = oneshot::channel();
        self.shared.post(move |ui| {
            // Without a page the sender is dropped, which is the answer.
            if let Some(core) = ui.core(window) {
                ask(&core, sender);
            }
        });
        answer
            .await
            .map_err(|_| anyhow!("the page is gone (Object has been destroyed)"))?
    }

    /// An open window whose page is in `partition`.
    fn window_of_partition(&self, partition: &str) -> Option<WindowId> {
        self.shared
            .windows
            .lock()
            .iter()
            .find(|(_, w)| w.partition.as_deref() == Some(partition) && !w.url.is_empty())
            .map(|(id, _)| *id)
    }

    /// Run `f` with a window in `partition`: one that is open, else a hidden one made for it.
    async fn in_partition<T>(
        &self,
        partition: &str,
        f: impl AsyncFnOnce(WindowId) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        if let Some(window) = self.window_of_partition(partition) {
            return f(window).await;
        }
        let window = self.create_window(WindowOptions {
            label: "session".to_string(),
            show: false,
            web_preferences: WebPreferences {
                partition: Some(partition.to_string()),
                ..WebPreferences::default()
            },
            ..WindowOptions::default()
        })?;
        let loaded = self
            .load(window, WindowContent::Url("about:blank".to_string()))
            .await;
        let result = match loaded {
            Ok(()) => f(window).await,
            Err(err) => Err(err.into()),
        };
        self.destroy(window);
        result
    }
}

#[async_trait]
impl AppHost for DesktopHost {
    fn state(&self) -> &HostState {
        &self.shared.state
    }

    fn is_ready(&self) -> bool {
        *self.shared.ready.borrow()
    }

    async fn when_ready(&self) {
        self.shared.need_ui();
        let mut ready = self.shared.ready.subscribe();
        let _ = ready.wait_for(|ready| *ready).await;
    }

    fn quit(&self) {
        if !self.shared.state.before_quit() {
            return;
        }
        if !self.shared.has_ui() {
            // Nothing was ever shown (a second PlayOut that only woke the first).
            self.shared.state.emit(HostEvent::WillQuit);
            self.exit(0);
            return;
        }
        self.shared.post(Ui::quit);
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(QUIT_DEADLINE);
            if shared.quitting.load(Ordering::SeqCst) {
                // Node's 'exit' event: the end of the quit, which reports will-quit, was never reached.
                playout_core::providers::gog_galaxy_hidden::remove_live_copies_sync();
                std::process::exit(0);
            }
        });
    }

    fn app_metrics(&self) -> Vec<ProcessMetric> {
        os::own_process_metric()
            .into_iter()
            .chain(processes::metrics(&self.shared))
            .collect()
    }
}

#[async_trait]
impl ShellHost for DesktopHost {
    async fn show_open_dialog(
        &self,
        owner: Option<WindowId>,
        options: OpenDialogOptions,
    ) -> anyhow::Result<OpenDialogReturnValue> {
        let owner = owner.map(|owner| self.read(owner, |w| w.hwnd)).unwrap_or(0);
        dialogs::open(owner, options).await
    }
}

#[async_trait]
impl WindowHost for DesktopHost {
    fn displays(&self) -> Vec<Display> {
        let displays = displays::displays();
        if displays.is_empty() {
            return vec![Display::headless()];
        }
        displays
    }

    // --- windows ----------------------------------------------------------------

    fn create_window(&self, options: WindowOptions) -> anyhow::Result<WindowId> {
        if self.shared.quitting.load(Ordering::SeqCst) {
            return Err(anyhow!("PlayOut is quitting"));
        }
        if options.kind == WindowKind::Offscreen && !offscreen::is_supported() {
            return Err(anyhow!("this Windows cannot capture an offscreen page"));
        }
        let window = self.announce_window(&options);
        self.shared.post(move |ui| ui.create(window, options));
        Ok(window)
    }

    fn all_windows(&self) -> Vec<WindowId> {
        self.shared
            .windows
            .lock()
            .iter()
            .filter(|(_, w)| w.kind != WindowKind::ChildView)
            .map(|(id, _)| *id)
            .collect()
    }

    fn child_windows(&self, window: WindowId) -> Vec<WindowId> {
        self.shared
            .windows
            .lock()
            .iter()
            .filter(|(_, w)| w.parent == Some(window) && w.kind == WindowKind::Window)
            .map(|(id, _)| *id)
            .collect()
    }

    fn web_contents_info(&self) -> Vec<WebContentsInfo> {
        self.shared
            .windows
            .lock()
            .iter()
            .map(|(id, w)| WebContentsInfo {
                window: *id,
                pid: w.page_pid,
                url: w.url.clone(),
                r#type: w.kind.web_contents_type().to_string(),
            })
            .collect()
    }

    fn is_destroyed(&self, window: WindowId) -> bool {
        !self.shared.windows.lock().contains_key(&window)
    }

    async fn load(&self, window: WindowId, content: WindowContent) -> Result<(), LoadError> {
        let url = content.url(&self.app_url());
        let (done, loaded) = oneshot::channel();
        let started = self.shared.update(window, |w| {
            w.generation += 1;
            let waiter = LoadWaiter {
                generation: w.generation,
                url: url.clone(),
                done,
            };
            (w.generation, w.waiter.replace(waiter))
        });
        let Some((generation, replaced)) = started else {
            return Err(LoadError::failed(url));
        };
        if let Some(replaced) = replaced {
            let _ = replaced.done.send(Err(LoadError::aborted(replaced.url)));
        }
        let address = url.clone();
        self.shared
            .post(move |ui| ui.load(window, generation, content, address));
        match loaded.await {
            Ok(result) => result,
            // The window was closed meanwhile.
            Err(_) => Err(LoadError::aborted(url)),
        }
    }

    fn show(&self, window: WindowId) {
        self.shared.update(window, |w| w.visible = true);
        self.with_window(window, |ui, shell| {
            shell.show(ui, shell.options.kind == WindowKind::Window);
        });
    }

    fn show_inactive(&self, window: WindowId) {
        self.shared.update(window, |w| w.visible = true);
        self.with_window(window, |ui, shell| shell.show(ui, false));
    }

    fn hide(&self, window: WindowId) {
        self.shared.update(window, |w| w.visible = false);
        self.with_window(window, |ui, shell| shell.hide(ui));
    }

    fn close(&self, window: WindowId) {
        self.with_window(window, move |ui, _| ui.close_requested(window));
    }

    fn destroy(&self, window: WindowId) {
        // Also a window that is not made yet.
        if !self.is_destroyed(window) {
            self.shared.post(move |ui| ui.destroy(window));
        }
    }

    fn focus(&self, window: WindowId) {
        self.with_window(window, |_, shell| shell.focus());
    }

    fn focus_page(&self, window: WindowId) {
        self.with_window(window, |_, shell| shell.focus_page());
    }

    fn minimize(&self, window: WindowId) {
        self.with_window(window, |_, shell| shell.minimize());
    }

    fn restore(&self, window: WindowId) {
        self.with_window(window, |_, shell| shell.restore());
    }

    fn is_visible(&self, window: WindowId) -> bool {
        self.read(window, |w| w.visible)
    }

    fn is_minimized(&self, window: WindowId) -> bool {
        self.read(window, |w| w.minimized)
    }

    fn is_focused(&self, window: WindowId) -> bool {
        self.read(window, |w| w.focused)
    }

    fn is_fullscreen(&self, window: WindowId) -> bool {
        self.read(window, |w| w.fullscreen)
    }

    fn set_fullscreen(&self, window: WindowId, fullscreen: bool) {
        self.shared.update(window, |w| w.fullscreen = fullscreen);
        self.with_window(window, move |ui, shell| {
            shell.set_fullscreen(ui, fullscreen)
        });
    }

    fn set_always_on_top(&self, window: WindowId, flag: bool, level: Option<AlwaysOnTopLevel>) {
        // Windows has one topmost band for programs: every level is that one.
        let _ = level;
        self.with_window(window, move |_, shell| shell.set_always_on_top(flag));
    }

    fn set_bounds(&self, window: WindowId, bounds: Bounds) {
        self.with_window(window, move |_, shell| shell.set_bounds(bounds));
    }

    fn bounds(&self, window: WindowId) -> Bounds {
        self.read(window, |w| w.bounds)
    }

    fn set_content_size(&self, window: WindowId, width: i32, height: i32) {
        self.with_window(window, move |_, shell| {
            shell.set_content_size(width, height)
        });
    }

    fn content_size(&self, window: WindowId) -> Size {
        self.read(window, |w| w.content_size)
    }

    fn set_focusable(&self, window: WindowId, focusable: bool) {
        self.with_window(window, move |_, shell| shell.set_focusable(focusable));
    }

    fn set_skip_taskbar(&self, window: WindowId, skip: bool) {
        self.with_window(window, move |ui, shell| shell.set_skip_taskbar(ui, skip));
    }

    fn set_background_color(&self, window: WindowId, color: &str) {
        if let Some(color) = parse_color(color) {
            self.with_window(window, move |_, shell| shell.set_background(color));
        }
    }

    fn native_handle(&self, window: WindowId) -> Option<String> {
        self.shared
            .read(window, |w| (w.kind == WindowKind::Window).then_some(w.hwnd))
            .flatten()
            .filter(|hwnd| *hwnd != 0)
            .map(|hwnd| hwnd.to_string())
    }

    // --- pages --------------------------------------------------------------------

    fn url(&self, window: WindowId) -> String {
        self.read(window, |w| w.url.clone())
    }

    fn title(&self, window: WindowId) -> String {
        self.read(window, |w| w.title.clone())
    }

    fn is_loading(&self, window: WindowId) -> bool {
        self.read(window, |w| w.loading)
    }

    fn can_go_back(&self, window: WindowId) -> bool {
        self.read(window, |w| w.can_go_back)
    }

    fn can_go_forward(&self, window: WindowId) -> bool {
        self.read(window, |w| w.can_go_forward)
    }

    fn go_back(&self, window: WindowId) {
        self.with_window(window, |_, shell| {
            if let Some(page) = &*shell.page.borrow() {
                // SAFETY: a call on a live object of the UI thread.
                page.step(|core| unsafe { core.GoBack() });
            }
        });
    }

    fn go_forward(&self, window: WindowId) {
        self.with_window(window, |_, shell| {
            if let Some(page) = &*shell.page.borrow() {
                // SAFETY: as in `go_back`.
                page.step(|core| unsafe { core.GoForward() });
            }
        });
    }

    fn reload(&self, window: WindowId) {
        // Read before the queue: a load asked for after this one comes after it.
        let next = self.shared.update(window, |w| {
            w.generation += 1;
            (w.generation, w.url.clone(), w.waiter.take())
        });
        let Some((generation, url, replaced)) = next else {
            return;
        };
        if let Some(replaced) = replaced {
            let _ = replaced.done.send(Err(LoadError::aborted(replaced.url)));
        }
        self.with_window(window, move |ui, shell| {
            let page = shell.page.borrow().clone();
            match page {
                // The UI's page starts again from nothing, as a reloaded renderer did.
                Some(page) if page.is_app() => {
                    ui.load(window, generation, WindowContent::app(), url)
                }
                // SAFETY: as in `go_back`.
                Some(page) => page.step(|core| unsafe { core.Reload() }),
                None => {}
            }
        });
    }

    fn clear_history(&self, window: WindowId) {
        self.shared.post(move |ui| {
            if let Some(core) = ui.core(window) {
                com::devtools(&core, "Page.resetNavigationHistory", &json!({}), |_| {});
            }
        });
    }

    fn zoom_factor(&self, window: WindowId) -> f64 {
        self.shared.read(window, |w| w.zoom).unwrap_or(1.0)
    }

    fn set_background_throttling(&self, window: WindowId, allowed: bool) {
        self.with_window(window, move |_, shell| {
            shell.throttle.set(allowed);
            shell.update_activity();
        });
    }

    fn page_process_id(&self, window: WindowId) -> u32 {
        self.read(window, |w| w.page_pid)
    }

    async fn execute_javascript(&self, window: WindowId, script: &str) -> anyhow::Result<Value> {
        let script = script.to_string();
        self.ask(window, move |core, done| {
            com::evaluate(core, &script, move |value| {
                let _ = done.send(value);
            })
        })
        .await
    }

    async fn capture_page(&self, window: WindowId) -> anyhow::Result<Bitmap> {
        self.ask(window, |core, done| {
            com::capture(core, move |picture| {
                let _ = done.send(picture);
            })
        })
        .await
    }

    fn set_frame_rate(&self, window: WindowId, fps: u32) {
        self.shared.post(move |ui| ui.set_frame_rate(window, fps));
    }

    fn start_painting(&self, window: WindowId) {
        self.shared.post(move |ui| ui.start_painting(window));
    }

    fn stop_painting(&self, window: WindowId) {
        self.shared.post(move |ui| ui.stop_painting(window));
    }

    fn invalidate(&self, window: WindowId) {
        self.shared.post(move |ui| ui.invalidate(window));
    }

    fn send_event(&self, window: WindowId, event: &PlayOutEvent) {
        let hub = self.shared.read(window, |w| w.events.clone()).flatten();
        if let Some(hub) = hub {
            hub.emit(event);
        }
    }

    // --- sessions --------------------------------------------------------------------

    async fn clear_partition(&self, partition: &str) -> anyhow::Result<()> {
        if self.window_of_partition(partition).is_none() {
            // Nothing has it open: its folder goes, unless the web view that had it is still ending.
            match self.partition_data_dir(partition) {
                None => return Ok(()),
                Some(dir) => match tokio::fs::remove_dir_all(&dir).await {
                    Ok(()) => return Ok(()),
                    Err(err) if playout_core::util::fs::is_missing(&err) => return Ok(()),
                    Err(_) => {}
                },
            }
        }
        self.in_partition(partition, async |window| {
            self.ask(window, |core, done| {
                let done = std::rc::Rc::new(std::cell::Cell::new(Some(done)));
                let cleared = done.clone();
                let asked = com::clear_profile(core, move |result| {
                    if let Some(done) = cleared.take() {
                        let _ = done.send(result);
                    }
                });
                if let Err(err) = asked {
                    if let Some(done) = done.take() {
                        let _ = done.send(Err(err.into()));
                    }
                }
            })
            .await
        })
        .await
    }

    async fn cookies(&self, partition: &str, url: Option<&str>) -> anyhow::Result<Vec<CookieInfo>> {
        let (method, parameters) = match url {
            Some(url) => ("Network.getCookies", json!({ "urls": [url] })),
            None => ("Network.getAllCookies", json!({})),
        };
        let answer = self
            .in_partition(partition, async |window| {
                self.ask(window, move |core, done| {
                    com::devtools(core, method, &parameters, move |answer| {
                        let _ = done.send(answer);
                    })
                })
                .await
            })
            .await?;
        let cookies = answer
            .get("cookies")
            .and_then(Value::as_array)
            .context("the web view gave no cookies")?;
        Ok(cookies.iter().map(cookie_of).collect())
    }

    // --- tray -------------------------------------------------------------------------

    fn create_tray(&self, options: TrayOptions) -> anyhow::Result<TrayId> {
        let picture = TrayPicture::read(&options.icon)?;
        let tray = TrayId::next();
        let make = move |ui: &Ui| ui.create_tray(tray, picture, &options.tooltip, &options.menu);
        if ui::with_ui(|_| ()).is_some() {
            // On the UI thread already: waiting for it would be waiting for ourselves.
            ui::with_ui(make).context("the UI thread ended")??;
            return Ok(tray);
        }
        let (sender, made) = mpsc::channel();
        self.shared.post(move |ui| {
            let _ = sender.send(make(ui));
        });
        made.recv_timeout(TRAY_WAIT)
            .context("the tray icon was not made in time")??;
        Ok(tray)
    }

    fn set_tray_menu(&self, tray: TrayId, menu: Vec<TrayMenuItem>) {
        self.shared.post(move |ui| ui.set_tray_menu(tray, &menu));
    }

    fn destroy_tray(&self, tray: TrayId) {
        self.shared.post(move |ui| ui.destroy_tray(tray));
    }
}

/// A cookie of the DevTools protocol as Electron's.
fn cookie_of(cookie: &Value) -> CookieInfo {
    let text = |name: &str| cookie.get(name).and_then(Value::as_str).map(str::to_string);
    let flag = |name: &str| cookie.get(name).and_then(Value::as_bool).unwrap_or(false);
    CookieInfo {
        name: text("name").unwrap_or_default(),
        value: text("value").unwrap_or_default(),
        domain: text("domain"),
        path: text("path"),
        secure: flag("secure"),
        http_only: flag("httpOnly"),
        // -1: a session cookie.
        expiration_date: cookie
            .get("expires")
            .and_then(Value::as_f64)
            .filter(|expires| *expires >= 0.0),
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
