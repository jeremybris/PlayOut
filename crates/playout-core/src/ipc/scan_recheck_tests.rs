// Port of src/main/ipc/scan-recheck.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::PlayOutApi;
use playout_shared::types::{ScanResult, SourceId};
use tokio::sync::Notify;

use crate::ipc::handlers::testing::{unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, AppServices, ScanApi, StreamingApi};

struct FakeScan {
    order: Calls,
    result: ScanResult,
}

#[async_trait]
impl ScanApi for FakeScan {
    async fn run(&self, _ids: Option<&[SourceId]>) -> anyhow::Result<ScanResult> {
        self.order.push("scan");
        Ok(self.result.clone())
    }
}

struct FakeStreaming {
    order: Calls,
    /// Set: the hosts' scan does not end before it is notified.
    release: Option<Arc<Notify>>,
}

#[async_trait]
impl StreamingApi for FakeStreaming {
    async fn scan_hosts(&self) -> anyhow::Result<()> {
        self.order.push("hosts");
        if let Some(release) = &self.release {
            release.notified().await;
        }
        Ok(())
    }
}

// PORT-NOTE: the original's fake metadata service had a `recheckNameMatches` that must never be called; the
// handlers' view of the metadata service (`MetadataApi`) has no such method here, so a scan cannot reach it.
fn services(order: &Calls, result: ScanResult, release: Option<Arc<Notify>>) -> AppServices {
    AppServices {
        scan: Arc::new(FakeScan {
            order: order.clone(),
            result,
        }),
        streaming: Arc::new(FakeStreaming {
            order: order.clone(),
            release,
        }),
        ..unfaked_services()
    }
}

#[tokio::test]
async fn never_re_checks_the_games_matched_by_name_only_refresh_metadata_changes_them_one_sources_scan_stays_on_this_pc(
) {
    let order = Calls::default();
    let result = ScanResult {
        added: 1,
        ..Default::default()
    };
    let answered = create_handlers(services(&order, result.clone(), None))
        .scan_sources(Some(&[SourceId::Steam]))
        .await
        .unwrap();
    assert_eq!(answered, result);
    assert_eq!(order.all(), vec!["scan"]);
}

#[tokio::test]
async fn has_the_hosts_rescan_too_on_a_full_scan_without_waiting_for_them() {
    let order = Calls::default();
    let release = Arc::new(Notify::new());
    let s = services(&order, ScanResult::default(), Some(release.clone()));
    create_handlers(s).scan_sources(None).await.unwrap();
    assert_eq!(order.all(), vec!["hosts", "scan"]);
    release.notify_one();
}
