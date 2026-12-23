//! What the host asks of WebView2 directly, past wry: keys before the page gets them, navigation, permissions,
//! downloads, requests, scripts with a result, pictures of the page.
//!
//! Every function here runs on the UI thread. The handlers hold the host's state and the window's id, never the web
//! view itself (it would keep itself alive).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, Context};
use base64::Engine;
use indexmap::IndexMap;
use playout_core::host::{
    Bitmap, InputEvent, InputKind, LoadError, MouseInputKind, NavigationRequest, RequestDetails,
    WebPreferences, WindowEvent, WindowId, WindowOpenDecision,
};
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, AcceleratorKeyPressedEventHandler,
    AddScriptToExecuteOnDocumentCreatedCompletedHandler,
    CallDevToolsProtocolMethodCompletedHandler, ContentLoadingEventHandler,
    DOMContentLoadedEventHandler, DocumentTitleChangedEventHandler, DownloadStartingEventHandler,
    HistoryChangedEventHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, PermissionRequestedEventHandler, ProcessFailedEventHandler,
    SourceChangedEventHandler, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
    ZoomFactorChangedEventHandler,
};
use windows::core::{Interface, BOOL, HSTRING, PWSTR};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VIRTUAL_KEY, VK_CONTROL, VK_F4, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

use super::shared::Shared;
use super::ui;
use crate::keys::dom_key;
use crate::url_filter;

type WinResult<T> = windows::core::Result<T>;

/// A string WebView2 hands out through an out parameter.
fn text(read: impl FnOnce(*mut PWSTR) -> WinResult<()>) -> WinResult<String> {
    let mut value = PWSTR::null();
    read(&mut value)?;
    Ok(take_pwstr(value))
}

fn flag(read: impl FnOnce(*mut BOOL) -> WinResult<()>) -> WinResult<bool> {
    let mut value = BOOL::default();
    read(&mut value)?;
    Ok(value.as_bool())
}

// ---------------------------------------------------------------------------------------------------------------
// The DevTools protocol: calls with an answer
// ---------------------------------------------------------------------------------------------------------------

/// Call a DevTools protocol method. `done` gets the answer; it is dropped uncalled when the page goes away first.
pub fn devtools(
    core: &ICoreWebView2,
    method: &str,
    parameters: &Value,
    done: impl FnOnce(anyhow::Result<Value>) + 'static,
) {
    let done = Rc::new(Cell::new(Some(done)));
    let answer = done.clone();
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
        move |result: WinResult<()>, body: String| {
            if let Some(done) = answer.take() {
                done(match result {
                    Ok(()) => serde_json::from_str(&body).map_err(Into::into),
                    // A refused call says why in its body.
                    Err(err) => Err(anyhow!("{} {body}", err.message())),
                });
            }
            Ok(())
        },
    ));
    // SAFETY: a call on a live object of this thread; the strings outlive it.
    let called = unsafe {
        core.CallDevToolsProtocolMethod(
            &HSTRING::from(method),
            &HSTRING::from(parameters.to_string()),
            &handler,
        )
    };
    if let Err(err) = called {
        if let Some(done) = done.take() {
            done(Err(err.into()));
        }
    }
}

/// `webContents.executeJavaScript(script, true)`: the script's value as JSON, a promise awaited, its error thrown.
pub fn evaluate(
    core: &ICoreWebView2,
    script: &str,
    done: impl FnOnce(anyhow::Result<Value>) + 'static,
) {
    let parameters = json!({
        "expression": script,
        "awaitPromise": true,
        "returnByValue": true,
        "userGesture": true,
    });
    devtools(core, "Runtime.evaluate", &parameters, move |answer| {
        done(answer.and_then(script_value))
    });
}

/// The value in an answer of `Runtime.evaluate`.
pub fn script_value(answer: Value) -> anyhow::Result<Value> {
    if let Some(thrown) = answer.get("exceptionDetails") {
        let message = thrown
            .pointer("/exception/description")
            .or_else(|| thrown.pointer("/exception/value"))
            .or_else(|| thrown.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("the script failed");
        return Err(anyhow!("{message}"));
    }
    // `undefined` has no value: null, as a missing value is for the callers.
    Ok(answer
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

/// `webContents.capturePage()`: the page as drawn, in physical pixels.
pub fn capture(core: &ICoreWebView2, done: impl FnOnce(anyhow::Result<Bitmap>) + 'static) {
    devtools(
        core,
        "Page.captureScreenshot",
        &json!({ "format": "png" }),
        move |answer| done(answer.and_then(|answer| decode_picture(&answer))),
    );
}

fn decode_picture(answer: &Value) -> anyhow::Result<Bitmap> {
    let data = answer
        .get("data")
        .and_then(Value::as_str)
        .context("the web view gave no picture")?;
    let png = base64::engine::general_purpose::STANDARD.decode(data)?;
    let picture = image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.to_rgba8();
    let (width, height) = picture.dimensions();
    let mut bgra = picture.into_raw();
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Bitmap {
        width,
        height,
        bgra,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// Every page
// ---------------------------------------------------------------------------------------------------------------

fn pressed(key: VIRTUAL_KEY) -> bool {
    // SAFETY: no preconditions.
    unsafe { GetKeyState(i32::from(key.0)) < 0 }
}

/// A key for the window's guards (`before-input-event`); `true`: the page must not get it.
pub fn key_guarded(shared: &Shared, window: WindowId, virtual_key: u32, down: bool) -> bool {
    let shift = pressed(VK_SHIFT);
    let Some(key) = dom_key(virtual_key, shift) else {
        return false;
    };
    let input = InputEvent {
        kind: if down {
            InputKind::KeyDown
        } else {
            InputKind::KeyUp
        },
        key,
        alt: pressed(VK_MENU),
        control: pressed(VK_CONTROL),
        shift,
        meta: pressed(VK_LWIN) || pressed(VK_RWIN),
    };
    shared.state.input_received(window, &input)
}

/// Keys and new windows, for both kinds of page.
pub fn watch_page(
    shared: &Arc<Shared>,
    window: WindowId,
    controller: &ICoreWebView2Controller,
    core: &ICoreWebView2,
) -> WinResult<()> {
    let mut token = 0i64;
    // SAFETY: registrations on live objects of this thread; the arguments of each event are valid while its handler
    // runs, and longer only under a deferral.
    unsafe {
        let host = shared.clone();
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                args.KeyEventKind(&mut kind)?;
                let down = kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                    || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN;
                let mut key = 0;
                args.VirtualKey(&mut key)?;
                if key_guarded(&host, window, key, down) {
                    args.SetHandled(true)?;
                } else if down && key == u32::from(VK_F4.0) && pressed(VK_MENU) {
                    // The page has the keyboard, so the window's own Alt+F4 never happens.
                    args.SetHandled(true)?;
                    host.post(move |ui| ui.close_requested(window));
                }
                Ok(())
            })),
            &mut token,
        )?;

        let host = shared.clone();
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let url = text(|out| args.Uri(out))?;
                let decision = host.state.window_open_requested(window, &url);
                args.SetHandled(true)?;
                if decision == WindowOpenDecision::Allow {
                    // The window is made after this event: a web view cannot be created inside one.
                    let deferral = args.GetDeferral()?;
                    ui::later(move |ui| {
                        ui.open_popup(window, &args);
                        let _ = deferral.Complete();
                    });
                }
                Ok(())
            })),
            &mut token,
        )?;

        let host = shared.clone();
        core.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut kind)?;
                let gone = matches!(
                    kind,
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                        | COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                );
                if gone {
                    let reason = args
                        .cast::<ICoreWebView2ProcessFailedEventArgs2>()
                        .and_then(|args| {
                            let mut reason = COREWEBVIEW2_PROCESS_FAILED_REASON::default();
                            args.Reason(&mut reason)?;
                            Ok(failure_reason(reason))
                        })
                        .unwrap_or("crashed");
                    // Listeners may destroy the window: not from inside its own web view's event.
                    host.clone().post(move |ui| {
                        ui.shared.emit(
                            window,
                            WindowEvent::RenderProcessGone {
                                reason: reason.to_string(),
                            },
                        );
                    });
                }
                Ok(())
            })),
            &mut token,
        )?;

        let host = shared.clone();
        controller.add_ZoomFactorChanged(
            &ZoomFactorChangedEventHandler::create(Box::new(move |controller, _| {
                if let Some(controller) = controller {
                    let mut zoom = 1.0;
                    controller.ZoomFactor(&mut zoom)?;
                    host.update(window, |w| w.zoom = zoom);
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Electron's names (`RenderProcessGoneDetails.reason`).
fn failure_reason(reason: COREWEBVIEW2_PROCESS_FAILED_REASON) -> &'static str {
    match reason {
        COREWEBVIEW2_PROCESS_FAILED_REASON_TERMINATED => "killed",
        COREWEBVIEW2_PROCESS_FAILED_REASON_LAUNCH_FAILED => "launch-failed",
        COREWEBVIEW2_PROCESS_FAILED_REASON_OUT_OF_MEMORY => "oom",
        COREWEBVIEW2_PROCESS_FAILED_REASON_PROFILE_DELETED => "abnormal-exit",
        _ => "crashed",
    }
}

/// PlayOut's own page may do what a page can ask for: it is the program itself.
pub fn allow_permissions(core: &ICoreWebView2) -> WinResult<()> {
    set_permissions(core, COREWEBVIEW2_PERMISSION_STATE_ALLOW)
}

fn set_permissions(core: &ICoreWebView2, answer: COREWEBVIEW2_PERMISSION_STATE) -> WinResult<()> {
    let mut token = 0i64;
    // SAFETY: as in `watch_page`.
    unsafe {
        core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    args.SetState(answer)?;
                }
                Ok(())
            })),
            &mut token,
        )
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Pages of an address
// ---------------------------------------------------------------------------------------------------------------

/// What a web view that shows addresses remembers between its events.
#[derive(Default)]
pub struct Navigation {
    /// The next navigation is the host's own (`loadURL`, `reload`, `goBack`): the guards are not asked, as Electron
    /// raised `will-navigate` for what the page did only. Holds the load it belongs to.
    own: Cell<Option<u64>>,
    /// The navigation a `load` waits for, and that load's generation.
    awaited: Cell<Option<(u64, u64)>>,
    /// The main frame's navigations under way (a redirect raises `NavigationStarting` again).
    current: Cell<u64>,
    /// The navigation a guard stopped: for the backend it never began.
    refused: Cell<Option<u64>>,
    first_shown: Cell<bool>,
    url: RefCell<String>,
}

impl Navigation {
    /// The next navigation is the host's, for the load `generation`.
    pub fn expect(&self, generation: u64) {
        self.own.set(Some(generation));
    }
}

/// Chromium's number and name for WebView2's reason of a failed load.
fn load_error(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> (i32, &'static str) {
    match status {
        COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED => (-3, "ERR_ABORTED"),
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => (-7, "ERR_TIMED_OUT"),
        COREWEBVIEW2_WEB_ERROR_STATUS_UNEXPECTED_ERROR => (-9, "ERR_UNEXPECTED"),
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET => (-101, "ERR_CONNECTION_RESET"),
        COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT => (-102, "ERR_CONNECTION_REFUSED"),
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED => (-103, "ERR_CONNECTION_ABORTED"),
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => (-105, "ERR_NAME_NOT_RESOLVED"),
        COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED => (-106, "ERR_INTERNET_DISCONNECTED"),
        COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE => (-109, "ERR_ADDRESS_UNREACHABLE"),
        COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS => {
            (-117, "ERR_BAD_SSL_CLIENT_AUTH_CERT")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT => {
            (-200, "ERR_CERT_COMMON_NAME_INVALID")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED => (-201, "ERR_CERT_DATE_INVALID"),
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED => (-206, "ERR_CERT_REVOKED"),
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID => (-207, "ERR_CERT_INVALID"),
        COREWEBVIEW2_WEB_ERROR_STATUS_REDIRECT_FAILED => (-310, "ERR_TOO_MANY_REDIRECTS"),
        COREWEBVIEW2_WEB_ERROR_STATUS_ERROR_HTTP_INVALID_SERVER_RESPONSE => {
            (-320, "ERR_INVALID_RESPONSE")
        }
        _ => (-2, "ERR_FAILED"),
    }
}

/// Ask WebView2 whether the page can go back and forward and note it; `true` when that is news.
fn refresh_history(shared: &Shared, window: WindowId, core: &ICoreWebView2) -> WinResult<bool> {
    // SAFETY: calls on a live object of this thread; the out parameters are locals.
    let (back, forward) = unsafe {
        (
            flag(|out| core.CanGoBack(out))?,
            flag(|out| core.CanGoForward(out))?,
        )
    };
    Ok(shared.note_history(window, back, forward))
}

/// Hook up a web view that shows addresses: its navigation, title, history, permissions, downloads and requests.
/// `committed` runs when the first document of the web view starts to show.
pub fn watch_navigation(
    shared: &Arc<Shared>,
    window: WindowId,
    core: &ICoreWebView2,
    preferences: &WebPreferences,
    navigation: &Rc<Navigation>,
    committed: impl Fn() + 'static,
) -> WinResult<()> {
    let mut token = 0i64;
    // SAFETY: as in `watch_page`.
    unsafe {
        let (host, nav) = (shared.clone(), navigation.clone());
        core.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let url = text(|out| args.Uri(out))?;
                let redirected = flag(|out| args.IsRedirected(out))?;
                let mut id = 0;
                args.NavigationId(&mut id)?;
                let own = if redirected { None } else { nav.own.take() };
                if let Some(generation) = own {
                    nav.awaited.set(Some((id, generation)));
                } else {
                    let request = NavigationRequest {
                        url: url.clone(),
                        is_main_frame: true,
                        is_redirect: redirected,
                    };
                    if !host.state.navigation_requested(window, &request) {
                        nav.refused.set(Some(id));
                        args.SetCancel(true)?;
                        return Ok(());
                    }
                }
                *nav.url.borrow_mut() = url.clone();
                if redirected {
                    host.emit(
                        window,
                        WindowEvent::DidRedirectNavigation {
                            url,
                            is_main_frame: true,
                        },
                    );
                    return Ok(());
                }
                nav.current.set(id);
                let was_loading = host.update(window, |w| std::mem::replace(&mut w.loading, true));
                if was_loading == Some(false) {
                    host.emit(window, WindowEvent::DidStartLoading);
                }
                host.emit(
                    window,
                    WindowEvent::DidStartNavigation {
                        url,
                        is_main_frame: true,
                        is_same_document: false,
                    },
                );
                Ok(())
            })),
            &mut token,
        )?;

        let host = shared.clone();
        core.add_FrameNavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let url = text(|out| args.Uri(out))?;
                let is_redirect = flag(|out| args.IsRedirected(out))?;
                // Electron raised `will-navigate` for the main frame only, `will-redirect` for every frame.
                if is_redirect {
                    let request = NavigationRequest {
                        url: url.clone(),
                        is_main_frame: false,
                        is_redirect,
                    };
                    if !host.state.navigation_requested(window, &request) {
                        return args.SetCancel(true);
                    }
                    host.emit(
                        window,
                        WindowEvent::DidRedirectNavigation {
                            url,
                            is_main_frame: false,
                        },
                    );
                } else {
                    host.emit(
                        window,
                        WindowEvent::DidStartNavigation {
                            url,
                            is_main_frame: false,
                            is_same_document: false,
                        },
                    );
                }
                Ok(())
            })),
            &mut token,
        )?;

        let (host, nav) = (shared.clone(), navigation.clone());
        core.add_ContentLoading(
            &ContentLoadingEventHandler::create(Box::new(move |core, args| {
                let (Some(core), Some(args)) = (core, args) else {
                    return Ok(());
                };
                committed();
                if flag(|out| args.IsErrorPage(out))? {
                    return Ok(());
                }
                let source = text(|out| core.Source(out))?;
                // A `data:` address is not told here; it is the one that was asked for.
                let url = if source.is_empty() {
                    nav.url.borrow().clone()
                } else {
                    source
                };
                *nav.url.borrow_mut() = url.clone();
                host.update(window, |w| w.url = url.clone());
                host.emit(window, WindowEvent::DidNavigate { url });
                Ok(())
            })),
            &mut token,
        )?;

        let host = shared.clone();
        core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |core, args| {
                let (Some(core), Some(args)) = (core, args) else {
                    return Ok(());
                };
                if !flag(|out| args.IsNewDocument(out))? {
                    let url = text(|out| core.Source(out))?;
                    host.update(window, |w| w.url = url.clone());
                    // Listeners read these at the event. Where WebView2 has not settled them yet, HistoryChanged
                    // follows and says so.
                    let _ = refresh_history(&host, window, &core);
                    host.emit(
                        window,
                        WindowEvent::DidNavigateInPage {
                            url,
                            is_main_frame: true,
                        },
                    );
                }
                Ok(())
            })),
            &mut token,
        )?;

        let host = shared.clone();
        core.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |core, _| {
                if let Some(core) = core {
                    if refresh_history(&host, window, &core)? {
                        host.emit(window, WindowEvent::HistoryChanged);
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        let host = shared.clone();
        core.add_DocumentTitleChanged(
            &DocumentTitleChangedEventHandler::create(Box::new(move |core, _| {
                if let Some(core) = core {
                    let title = text(|out| core.DocumentTitle(out))?;
                    host.update(window, |w| w.title = title.clone());
                    ui::with_ui(|ui| ui.page_title(window, &title));
                    host.emit(window, WindowEvent::PageTitleUpdated { title });
                }
                Ok(())
            })),
            &mut token,
        )?;

        let nav = navigation.clone();
        core.cast::<ICoreWebView2_2>()?.add_DOMContentLoaded(
            &DOMContentLoadedEventHandler::create(Box::new(move |_, _| {
                if !nav.first_shown.replace(true) {
                    ui::with_ui(|ui| ui.ready_to_show(window));
                }
                Ok(())
            })),
            &mut token,
        )?;

        let (host, nav) = (shared.clone(), navigation.clone());
        core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |core, args| {
                let Some(args) = args else { return Ok(()) };
                let mut id = 0;
                args.NavigationId(&mut id)?;
                if nav.refused.get() == Some(id) && nav.current.get() != id {
                    nav.refused.set(None);
                    return Ok(());
                }
                let mut loaded = flag(|out| args.IsSuccess(out))?;
                let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                args.WebErrorStatus(&mut status)?;
                if !loaded {
                    // A page the server sent with an error status (404) is a page that loaded, as in Electron.
                    let mut http = 0;
                    if let Ok(args) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                        args.HttpStatusCode(&mut http)?;
                    }
                    loaded = http != 0 && status == COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN;
                }
                let url = nav.url.borrow().clone();
                let (code, name) = load_error(status);
                if loaded {
                    host.emit(window, WindowEvent::DidFinishLoad);
                } else {
                    host.emit(
                        window,
                        WindowEvent::DidFailLoad {
                            error_code: code,
                            error_description: name.to_string(),
                            url: url.clone(),
                            is_main_frame: true,
                        },
                    );
                }
                // A navigation that another one replaced leaves the page loading.
                if nav.current.get() == id {
                    host.update(window, |w| w.loading = false);
                    host.emit(window, WindowEvent::DidStopLoading);
                }
                if let Some((awaited, generation)) = nav.awaited.get() {
                    if awaited == id {
                        nav.awaited.set(None);
                        host.finish_load(
                            window,
                            generation,
                            if loaded {
                                Ok(())
                            } else {
                                Err(LoadError {
                                    code,
                                    description: name.to_string(),
                                    url,
                                })
                            },
                        );
                    }
                }
                if let Some(core) = core {
                    super::processes::refresh(&host, window, &core);
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    if preferences.deny_permissions {
        set_permissions(core, COREWEBVIEW2_PERMISSION_STATE_DENY)?;
    }
    if preferences.block_downloads {
        block_downloads(shared, window, core)?;
    }
    if !preferences.request_filter.is_empty() {
        watch_requests(shared, window, core, &preferences.request_filter)?;
    }
    Ok(())
}

/// Cancel every download and report its address.
fn block_downloads(shared: &Arc<Shared>, window: WindowId, core: &ICoreWebView2) -> WinResult<()> {
    let mut token = 0i64;
    let host = shared.clone();
    // SAFETY: as in `watch_page`.
    unsafe {
        core.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                args.SetCancel(true)?;
                args.SetHandled(true)?;
                let operation = args.DownloadOperation()?;
                let url = text(|out| operation.Uri(out))?;
                host.emit(window, WindowEvent::DownloadRequested { url });
                Ok(())
            })),
            &mut token,
        )
    }
}

/// `webRequest.onBeforeRequest` and `onBeforeSendHeaders` for the addresses `patterns` name: looked at, never changed.
fn watch_requests(
    shared: &Arc<Shared>,
    window: WindowId,
    core: &ICoreWebView2,
    patterns: &[String],
) -> WinResult<()> {
    let mut token = 0i64;
    let host = shared.clone();
    let wanted = patterns.to_vec();
    // SAFETY: as in `watch_page`.
    unsafe {
        let filters: HashSet<String> = patterns
            .iter()
            .flat_map(|pattern| url_filter::web_view_filters(pattern))
            .collect();
        for filter in filters {
            core.AddWebResourceRequestedFilter(
                &HSTRING::from(filter),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            )?;
        }
        core.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let request = args.Request()?;
                let url = text(|out| request.Uri(out))?;
                if !wanted.iter().any(|p| url_filter::matches(p, &url)) {
                    return Ok(());
                }
                host.emit(
                    window,
                    WindowEvent::Request(RequestDetails {
                        url: url.clone(),
                        request_headers: None,
                    }),
                );
                let mut headers = IndexMap::new();
                let each = request.Headers()?.GetIterator()?;
                let mut more = flag(|out| each.HasCurrentHeader(out))?;
                while more {
                    let (mut name, mut value) = (PWSTR::null(), PWSTR::null());
                    each.GetCurrentHeader(&mut name, &mut value)?;
                    headers.insert(take_pwstr(name), take_pwstr(value));
                    more = flag(|out| each.MoveNext(out))?;
                }
                host.emit(
                    window,
                    WindowEvent::Request(RequestDetails {
                        url,
                        request_headers: Some(headers),
                    }),
                );
                Ok(())
            })),
            &mut token,
        )
    }
}

/// Report the user's mouse buttons and letter keys in the page (`before-mouse-event`, and the part of
/// `before-input-event` WebView2 has no event for: it announces only keys that write nothing).
///
/// The page's window belongs to another process, so a script in the page watches for them. It runs before the page's
/// own scripts and names each message with a token the page cannot know; events a script made up are not trusted
/// (`isTrusted`) and are left out.
pub fn watch_gestures(
    shared: &Arc<Shared>,
    window: WindowId,
    core: &ICoreWebView2,
    token: &str,
) -> WinResult<()> {
    let script = format!(
        "(() => {{ const post = window.chrome.webview.postMessage.bind(window.chrome.webview);\
         const say = (what) => (e) => {{ if (e.isTrusted) post('{token}:' + what(e)); }};\
         addEventListener('mousedown', say(() => 'down'), true);\
         addEventListener('mouseup', say(() => 'up'), true);\
         addEventListener('keydown', say((e) => 'key' + (e.key.length === 1 ? e.key : '')), true); }})()"
    );
    let mut registration = 0i64;
    let (host, prefix) = (shared.clone(), format!("{token}:"));
    // SAFETY: as in `watch_page`.
    unsafe {
        core.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                // Not a string: the page's own message, which nobody listens to.
                let Ok(message) = text(|out| args.TryGetWebMessageAsString(out)) else {
                    return Ok(());
                };
                let Some(what) = message.strip_prefix(&prefix) else {
                    return Ok(());
                };
                match what {
                    "down" => host.emit(
                        window,
                        WindowEvent::MouseInput {
                            kind: MouseInputKind::MouseDown,
                        },
                    ),
                    "up" => host.emit(
                        window,
                        WindowEvent::MouseInput {
                            kind: MouseInputKind::MouseUp,
                        },
                    ),
                    other => {
                        if let Some(key) = other.strip_prefix("key").filter(|key| !key.is_empty()) {
                            let _ = host.state.input_received(
                                window,
                                &InputEvent {
                                    kind: InputKind::KeyDown,
                                    key: key.to_string(),
                                    alt: false,
                                    control: false,
                                    shift: false,
                                    meta: false,
                                },
                            );
                        }
                    }
                }
                Ok(())
            })),
            &mut registration,
        )?;
        core.AddScriptToExecuteOnDocumentCreated(
            &HSTRING::from(script),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))),
        )
    }
}

/// Forget everything the page's session stored: cookies, storage, caches.
pub fn clear_profile(
    core: &ICoreWebView2,
    done: impl FnOnce(anyhow::Result<()>) + 'static,
) -> WinResult<()> {
    // SAFETY: calls on live objects of this thread.
    unsafe {
        let profile = core.cast::<ICoreWebView2_13>()?.Profile()?;
        profile
            .cast::<ICoreWebView2Profile2>()?
            .ClearBrowsingDataAll(&webview2_com::ClearBrowsingDataCompletedHandler::create(
                Box::new(move |result| {
                    done(result.map_err(Into::into));
                    Ok(())
                }),
            ))
    }
}
