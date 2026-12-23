// Port of src/main/ipc/install-queue.test.ts.

use std::sync::Arc;

use playout_shared::api::PlayOutApi;

use crate::ipc::handlers::testing::{unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, InstallsApi};

struct FakeInstalls {
    calls: Calls,
}

impl InstallsApi for FakeInstalls {
    fn pause_install(&self, id: Option<&str>) {
        self.calls.push(format!("pauseInstall {id:?}"));
    }

    fn resume_install(&self, id: Option<&str>) {
        self.calls.push(format!("resumeInstall {id:?}"));
    }
}

fn services() -> (Calls, ApiHandlers) {
    let calls = Calls::default();
    let handlers = create_handlers(AppServices {
        installs: Arc::new(FakeInstalls {
            calls: calls.clone(),
        }),
        ..unfaked_services()
    });
    (calls, handlers)
}

#[tokio::test]
async fn pass_a_game_id_a_store_id_or_a_remote_id_or_null_for_every_game() {
    let (installs, handlers) = services();
    handlers.pause_install(Some("steam:620")).await.unwrap();
    handlers.pause_install(None).await.unwrap();
    handlers
        .resume_install(Some("remote:host-1:rom:snes:mmx"))
        .await
        .unwrap();
    handlers.resume_install(None).await.unwrap();
    assert_eq!(
        installs.of("pauseInstall"),
        vec!["pauseInstall Some(\"steam:620\")", "pauseInstall None"]
    );
    assert_eq!(
        installs.of("resumeInstall"),
        vec![
            "resumeInstall Some(\"remote:host-1:rom:snes:mmx\")",
            "resumeInstall None"
        ]
    );
}

#[tokio::test]
async fn refuses_anything_else() {
    let (installs, handlers) = services();
    // PORT-NOTE: the original also sent `42`, `undefined` and an object: not values of `Option<&str>`.
    let long = "x".repeat(601);
    for bad in ["", long.as_str()] {
        assert!(handlers.pause_install(Some(bad)).await.is_err());
        assert!(handlers.resume_install(Some(bad)).await.is_err());
    }
    assert!(installs.is_empty());
}
