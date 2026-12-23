// Port of src/main/ipc/memory.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::{PlayOutApi, API_METHODS};
use playout_shared::memory::MemoryStatus;
use serde_json::json;

use crate::ipc::handlers::testing::{message, unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, OverlayApi};

fn status() -> MemoryStatus {
    serde_json::from_value(json!({
        "enabled": true,
        "running": false,
        "systemWide": "missing",
        "last": {
            "at": "2026-11-22T10:00:00.000Z",
            "reason": "manual",
            "tier": "user",
            "beforeAvailableMb": 2140,
            "afterAvailableMb": 2780,
            "freedMb": 640,
            "trimmed": 41,
            "skipped": 118,
            "denied": 62,
            "steps": { "workingSets": { "state": "done" } }
        }
    }))
    .expect("a memory status")
}

fn status_without_last() -> MemoryStatus {
    MemoryStatus {
        last: None,
        ..status()
    }
}

struct FakeOverlay {
    calls: Calls,
    status: MemoryStatus,
    free_now: Result<MemoryStatus, String>,
}

#[async_trait]
impl OverlayApi for FakeOverlay {
    fn memory_status(&self) -> MemoryStatus {
        self.calls.push("status");
        self.status.clone()
    }

    async fn memory_free_now(&self) -> anyhow::Result<MemoryStatus> {
        self.calls.push("freeNow");
        self.free_now.clone().map_err(anyhow::Error::msg)
    }
}

fn handlers(status: MemoryStatus, free_now: Result<MemoryStatus, String>) -> (Calls, ApiHandlers) {
    let calls = Calls::default();
    let h = create_handlers(AppServices {
        overlay: Arc::new(FakeOverlay {
            calls: calls.clone(),
            status,
            free_now,
        }),
        ..unfaked_services()
    });
    (calls, h)
}

#[test]
fn are_part_of_the_bridge() {
    assert!(API_METHODS.contains(&"getMemoryStatus"));
    assert!(API_METHODS.contains(&"freeMemoryNow"));
}

#[tokio::test]
async fn answer_with_the_service_status_and_run_a_pass_from_the_button() {
    let (memory, h) = handlers(status_without_last(), Ok(status()));
    assert_eq!(h.get_memory_status().await.unwrap(), status_without_last());
    assert_eq!(h.free_memory_now().await.unwrap(), status());
    assert_eq!(memory.of("freeNow").len(), 1);
}

// PORT-NOTE: the original called the handler with arguments it does not take (`{ pids: [4], aggressive: true },
// 'explorer.exe'`) and checked none reached the service. `free_memory_now` has no parameters here, so there is
// nothing a caller could pass: what is left is that the service is asked with nothing.
#[tokio::test]
async fn takes_nothing_from_the_caller_what_is_trimmed_is_decided_in_main() {
    let (memory, h) = handlers(status(), Ok(status()));
    h.free_memory_now().await.unwrap();
    assert_eq!(memory.all(), vec!["freeNow"]);
}

#[tokio::test]
async fn passes_on_why_a_pass_cannot_run() {
    let (_memory, h) = handlers(
        status(),
        Err("Memory cleanup is not available right now.".to_string()),
    );
    assert_eq!(
        message(h.free_memory_now().await),
        "Memory cleanup is not available right now."
    );
}
