// Port of src/main/ipc/register.test.ts.
//
// PORT-NOTE: the original replaced `ipcMain` with a map of channel → handler and the handlers with 227 `vi.fn()`s
// that echoed their arguments. Here the handlers are the real `ApiHandlers` over fake services (a call is seen at
// the service it reaches), `ipcMain` is an `IpcMain` of the test's own, and an invoke is `IpcMain::invoke` with the
// typed call (see register.rs).

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::{ipc_channel, ApiMethod, LaunchGameOptions, API_METHODS};
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, Settings, SourceStatus};
use serde_json::json;

use crate::host::host;
use crate::ipc::handlers::testing::{game, message, unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, AppServices, LibraryApi, ScanApi, SettingsApi};
use crate::ipc::register::{sender_url, IpcMain, IpcMainInvokeEvent, RegisterIpcOptions};
use crate::util::app_origin::{app_origin, is_app_url};

/// The app's own document, as the host names it (the packaged entry of the original).
fn app_url() -> String {
    host().app_url()
}

fn event(url: Option<&str>) -> IpcMainInvokeEvent {
    match url {
        Some(url) => IpcMainInvokeEvent::from_url(url),
        None => IpcMainInvokeEvent::default(),
    }
}

struct FakeSettings {
    calls: Calls,
}

impl SettingsApi for FakeSettings {
    fn get(&self) -> Settings {
        self.calls.push("getSettings");
        default_settings()
    }
}

struct FakeLibrary {
    calls: Calls,
}

impl LibraryApi for FakeLibrary {
    // An owned-only game: launchGame answers "not installed" without reaching another service.
    fn require_game(&self, id: &str) -> anyhow::Result<Game> {
        self.calls.push(format!("launchGame {id}"));
        Ok(game(json!({ "id": id, "installed": false })))
    }
}

struct FailingScan;

#[async_trait]
impl ScanApi for FailingScan {
    async fn source_statuses(&self) -> anyhow::Result<Vec<SourceStatus>> {
        Err(anyhow::anyhow!("disk on fire"))
    }
}

fn fake_handlers() -> (Calls, Arc<crate::ipc::register::ApiHandlers>) {
    let calls = Calls::default();
    let handlers = create_handlers(AppServices {
        settings: Arc::new(FakeSettings {
            calls: calls.clone(),
        }),
        library: Arc::new(FakeLibrary {
            calls: calls.clone(),
        }),
        scan: Arc::new(FailingScan),
        ..unfaked_services()
    });
    (calls, Arc::new(handlers))
}

// --- isAppUrl ------------------------------------------------------------------------------------------------

#[test]
fn accepts_the_packaged_index_html_with_or_without_a_query_hash_and_rejects_everything_else() {
    let origin = "file:///C:/Program%20Files/PlayOut/resources/app.asar/out/renderer/index.html";
    let o = Some(origin);
    assert!(is_app_url(Some(origin), o));
    assert!(is_app_url(Some(&format!("{origin}?mock=1&screen=home")), o));
    assert!(is_app_url(Some(&format!("{origin}#/detail")), o));
    assert!(is_app_url(
        Some("file:///C:/Program Files/PlayOut/resources/app.asar/out/renderer/index.html"),
        o
    ));
    assert!(!is_app_url(
        Some("file:///C:/Users/me/Downloads/evil.html"),
        o
    ));
    assert!(!is_app_url(
        Some("file:///C:/Program%20Files/PlayOut/resources/app.asar/out/renderer/other.html"),
        o
    ));
    assert!(!is_app_url(Some("https://evil.example/"), o));
    assert!(!is_app_url(Some("media://cache/abc.svg"), o));
    assert!(!is_app_url(Some("about:blank"), o));
    assert!(!is_app_url(Some(""), o));
    // `null` and `undefined`.
    assert!(!is_app_url(None, o));
}

#[test]
fn accepts_only_the_dev_server_origin_in_development() {
    let o = Some("http://localhost:5173");
    assert!(is_app_url(Some("http://localhost:5173/"), o));
    assert!(is_app_url(Some("http://localhost:5173/?mock=1"), o));
    assert!(!is_app_url(Some("http://localhost:5174/"), o));
    assert!(!is_app_url(Some("https://localhost:5173/"), o));
    assert!(!is_app_url(Some("http://localhost:5173.evil.example/"), o));
    assert!(!is_app_url(Some("not a url"), o));
}

#[test]
fn defaults_to_the_packaged_renderer_entry_next_to_the_main_bundle() {
    // PORT-NOTE: the packaged entry is the host's app URL here (there is no out/renderer/index.html file).
    let app_url = app_url();
    assert_eq!(app_origin(), app_url);
    assert!(is_app_url(Some(&app_url), None));
    assert!(!is_app_url(Some("https://evil.example/"), None));
}

// --- registerIpc ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn dispatches_invokes_from_the_app_document_and_rejects_every_other_sender_before_the_handler_runs(
) {
    let (calls, handlers) = fake_handlers();
    let ipc = IpcMain::new();
    ipc.register(handlers, RegisterIpcOptions::default());
    let channels = ipc.channels();
    assert_eq!(channels.len(), API_METHODS.len());
    assert!(channels.contains(&ipc_channel(ApiMethod::GetSettings)));
    assert!(channels.contains(&ipc_channel(ApiMethod::LaunchGame)));
    let app_url = app_url();

    let get_settings = |from: IpcMainInvokeEvent| {
        let ipc = &ipc;
        async move {
            ipc.invoke(&from, ApiMethod::GetSettings, |api| async move {
                api.get_settings().await
            })
            .await
        }
    };
    let launch = |from: IpcMainInvokeEvent, options: Option<LaunchGameOptions>| {
        let ipc = &ipc;
        async move {
            ipc.invoke(&from, ApiMethod::LaunchGame, |api| async move {
                api.launch_game("game-1", options).await
            })
            .await
        }
    };

    assert_eq!(
        get_settings(event(Some(&format!("{app_url}?mock=1"))))
            .await
            .unwrap(),
        default_settings()
    );
    let launched = launch(
        event(Some(&app_url)),
        Some(LaunchGameOptions {
            emulator_id: Some("x".to_string()),
            launch_option_id: None,
        }),
    )
    .await
    .unwrap();
    assert!(!launched.ok);

    assert_eq!(
        message(get_settings(event(Some("https://evil.example/"))).await),
        "Unauthorized"
    );
    assert_eq!(
        message(launch(event(Some("file:///C:/Users/me/Downloads/drop.html")), None).await),
        "Unauthorized"
    );
    // A frame that is gone (`senderFrame: null`) and an event without one (`{}`).
    assert_eq!(sender_url(&event(None)), "");
    assert_eq!(message(get_settings(event(None)).await), "Unauthorized");
    assert_eq!(
        message(get_settings(IpcMainInvokeEvent::default()).await),
        "Unauthorized"
    );
    assert_eq!(calls.of("getSettings").len(), 1);
    assert_eq!(calls.of("launchGame").len(), 1);
}

#[tokio::test]
async fn honours_a_custom_trust_predicate_and_still_cleans_handler_errors() {
    // PORT-NOTE: `getLibrary` cannot fail here (the library's snapshot is infallible); the failing handler is
    // `getSources`, whose service answers with the same error.
    let (_calls, handlers) = fake_handlers();
    let ipc = IpcMain::new();
    ipc.register(
        handlers,
        RegisterIpcOptions {
            is_trusted_sender: Some(Arc::new(|url: &str| url == "app://trusted")),
        },
    );
    let get_sources = |from: IpcMainInvokeEvent| {
        let ipc = &ipc;
        async move {
            ipc.invoke(&from, ApiMethod::GetSources, |api| async move {
                api.get_sources().await
            })
            .await
        }
    };
    assert_eq!(
        message(get_sources(event(Some("app://trusted"))).await),
        "disk on fire"
    );
    assert_eq!(
        message(get_sources(event(Some(&app_url()))).await),
        "Unauthorized"
    );
}

// PORT-NOTE: added. A handler that threw rejected its call; here it panics, which must not reach the panic hook.
#[tokio::test]
async fn a_handler_that_panics_fails_its_call_only() {
    let (_calls, handlers) = fake_handlers();
    let ipc = IpcMain::new();
    ipc.register(handlers, RegisterIpcOptions::default());
    let from = event(Some(&app_url()));
    let failed = ipc
        .invoke::<(), _, _>(&from, ApiMethod::GetSources, |_api| async {
            assert!(playout_shared::panics::is_caught());
            tokio::task::yield_now().await;
            assert!(playout_shared::panics::is_caught());
            panic!("not a function")
        })
        .await;
    assert_eq!(message(failed), "not a function");
}
