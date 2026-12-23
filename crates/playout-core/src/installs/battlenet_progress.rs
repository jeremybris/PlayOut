//! Battle.net install progress (grade: measured, docs/research/store-accounts.md §5.4): the Agent's product.db
//! (protobuf, schema in providers/battlenet.rs) lists the product with `cached_product_state.update_progress` while
//! it downloads and `base_product_state.playable` once it is done; a handshake in `active_installs` means queued.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::types::InstallState;
use prost::Message;
use serde::{Deserialize, Serialize};

use super::tracker::{InstallProbe, ProbeResult};

/// `product_operations.active_operation`: the enum's number, or its name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ActiveOperation {
    Number(i64),
    Name(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BaseProductStateView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_complete: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateProgressView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_to_download: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_remaining: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedProductStateView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_product_state: Option<BaseProductStateView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_progress: Option<UpdateProgressView>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProductOperationsView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_operation: Option<ActiveOperation>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProductInstallView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_product_state: Option<CachedProductStateView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_operations: Option<ProductOperationsView>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActiveInstallView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
}

/// The decoded fields this reader looks at (protobufjs `toObject` with `longs: Number`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProductDbView {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub product_installs: Vec<ProductInstallView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_installs: Vec<ActiveInstallView>,
}

// The part of the ProductDb schema (providers/battlenet.rs, PRODUCT_DB_PROTO) this reader decodes. Every scalar is
// `optional`, so a field the file does not carry stays `None`: what protobufjs' `toObject({ defaults: false })`
// gave, where a field absent from the bytes was absent from the object (and `progress`, `active_operation` are told
// apart from an explicit 0). Fields not listed here are skipped by the decoder.
pub(crate) mod wire {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProductDb {
        #[prost(message, repeated, tag = "1")]
        pub product_installs: Vec<ProductInstall>,
        #[prost(message, repeated, tag = "2")]
        pub active_installs: Vec<InstallHandshake>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProductInstall {
        #[prost(string, optional, tag = "1")]
        pub uid: Option<String>,
        #[prost(string, optional, tag = "2")]
        pub product_code: Option<String>,
        #[prost(message, optional, tag = "3")]
        pub settings: Option<UserSettings>,
        #[prost(message, optional, tag = "4")]
        pub cached_product_state: Option<CachedProductState>,
        #[prost(message, optional, tag = "5")]
        pub product_operations: Option<ProductOperations>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct UserSettings {
        #[prost(string, optional, tag = "1")]
        pub install_path: Option<String>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct CachedProductState {
        #[prost(message, optional, tag = "1")]
        pub base_product_state: Option<BaseProductState>,
        #[prost(message, optional, tag = "4")]
        pub update_progress: Option<UpdateProgress>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct BaseProductState {
        #[prost(bool, optional, tag = "1")]
        pub installed: Option<bool>,
        #[prost(bool, optional, tag = "2")]
        pub playable: Option<bool>,
        #[prost(bool, optional, tag = "3")]
        pub update_complete: Option<bool>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct UpdateProgress {
        #[prost(double, optional, tag = "2")]
        pub progress: Option<f64>,
        #[prost(uint64, optional, tag = "4")]
        pub total_to_download: Option<u64>,
        #[prost(uint64, optional, tag = "5")]
        pub download_remaining: Option<u64>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProductOperations {
        /// `enum Operation { UPDATE = 0; BACKFILL = 1; REPAIR = 2; NONE = -1; }` as its number.
        #[prost(int32, optional, tag = "1")]
        pub active_operation: Option<i32>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct InstallHandshake {
        #[prost(string, optional, tag = "1")]
        pub product: Option<String>,
        #[prost(string, optional, tag = "2")]
        pub uid: Option<String>,
    }
}

impl From<wire::ProductDb> for ProductDbView {
    fn from(db: wire::ProductDb) -> Self {
        ProductDbView {
            product_installs: db
                .product_installs
                .into_iter()
                .map(|install| ProductInstallView {
                    uid: install.uid,
                    product_code: install.product_code,
                    cached_product_state: install.cached_product_state.map(|cached| {
                        CachedProductStateView {
                            base_product_state: cached.base_product_state.map(|base| {
                                BaseProductStateView {
                                    installed: base.installed,
                                    playable: base.playable,
                                    update_complete: base.update_complete,
                                }
                            }),
                            update_progress: cached.update_progress.map(|progress| {
                                UpdateProgressView {
                                    progress: progress.progress,
                                    total_to_download: progress.total_to_download,
                                    download_remaining: progress.download_remaining,
                                }
                            }),
                        }
                    }),
                    product_operations: install.product_operations.map(|operations| {
                        ProductOperationsView {
                            active_operation: operations
                                .active_operation
                                .map(|operation| ActiveOperation::Number(i64::from(operation))),
                        }
                    }),
                })
                .collect(),
            active_installs: db
                .active_installs
                .into_iter()
                .map(|handshake| ActiveInstallView {
                    product: handshake.product,
                    uid: handshake.uid,
                })
                .collect(),
        }
    }
}

/// Decode the bytes of product.db into the fields this reader looks at; an error for a torn or foreign file.
pub fn decode_product_db_view(bytes: &[u8]) -> Result<ProductDbView, prost::DecodeError> {
    wire::ProductDb::decode(bytes).map(ProductDbView::from)
}

const OPERATION_UPDATE: i64 = 0;

fn matches_uid(candidate: Option<&str>, uid: &str) -> bool {
    let Some(candidate) = candidate.filter(|candidate| !candidate.is_empty()) else {
        return false;
    };
    let a = candidate.to_lowercase();
    let b = uid.to_lowercase();
    a == b || a.starts_with(&format!("{b}_"))
}

/// JavaScript's `String(number)` for the numbers of a fingerprint.
fn js_number_string(number: f64) -> String {
    if number.is_nan() {
        "NaN".to_string()
    } else if number.is_infinite() {
        if number > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        }
        .to_string()
    } else if number.fract() == 0.0 && number.abs() < 1e21 {
        format!("{}", number as i128)
    } else {
        number.to_string()
    }
}

/// `Math.max(0, bytes)` of a count that fits the progress fields.
fn as_bytes(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// Map the decoded database to the state of one product (by Agent uid, exact or `<uid>_<region>`).
pub fn progress_from_product_db(
    db: &ProductDbView,
    uid: &str,
    seen_before: bool,
) -> Option<ProbeResult> {
    let installs = &db.product_installs;
    let wanted = uid.to_lowercase();
    let install = installs
        .iter()
        .find(|p| p.uid.as_deref().unwrap_or("").to_lowercase() == wanted)
        .or_else(|| installs.iter().find(|p| matches_uid(p.uid.as_deref(), uid)));
    let Some(install) = install else {
        let handshake = db
            .active_installs
            .iter()
            .any(|h| matches_uid(h.uid.as_deref(), uid) || matches_uid(h.product.as_deref(), uid));
        if handshake {
            return Some(ProbeResult {
                state: Some(InstallState::Queued),
                fingerprint: "handshake".to_string(),
                ..Default::default()
            });
        }
        return seen_before.then(|| ProbeResult {
            cancelled: Some(true),
            fingerprint: "gone".to_string(),
            ..Default::default()
        });
    };
    let cached = install.cached_product_state.as_ref();
    let base = cached
        .and_then(|cached| cached.base_product_state.clone())
        .unwrap_or_default();
    let progress = cached
        .and_then(|cached| cached.update_progress.clone())
        .unwrap_or_default();
    let operation = install
        .product_operations
        .as_ref()
        .and_then(|operations| operations.active_operation.as_ref());
    let updating = match operation {
        Some(ActiveOperation::Number(number)) => *number == OPERATION_UPDATE,
        Some(ActiveOperation::Name(name)) => name == "UPDATE",
        None => false,
    };
    let total = progress.total_to_download.unwrap_or(0);
    let remaining = progress.download_remaining.unwrap_or(0);
    let fraction = progress.progress;
    let installed = base.installed == Some(true);
    let playable = base.playable == Some(true);
    // `[...].join(':')`: an undefined part is empty.
    let fingerprint = [
        if installed { "1" } else { "0" }.to_string(),
        if playable { "1" } else { "0" }.to_string(),
        match operation {
            Some(ActiveOperation::Number(number)) => number.to_string(),
            Some(ActiveOperation::Name(name)) => name.clone(),
            None => String::new(),
        },
        fraction.map(js_number_string).unwrap_or_default(),
        total.to_string(),
        remaining.to_string(),
    ]
    .join(":");
    if playable {
        return Some(ProbeResult {
            state: Some(InstallState::Installing),
            percent: Some(100.0),
            complete: Some(true),
            fingerprint,
            ..Default::default()
        });
    }
    let percent = match fraction {
        Some(fraction) if fraction > 0.0 => Some((fraction * 100.0).min(99.0)),
        _ if total > 0 => {
            Some(((total as f64 - remaining as f64) / total as f64 * 100.0).min(99.0))
        }
        _ => None,
    };
    if !updating && percent.is_none() {
        return Some(ProbeResult {
            state: Some(InstallState::Queued),
            fingerprint,
            ..Default::default()
        });
    }
    let mut result = ProbeResult {
        state: Some(match percent {
            None => InstallState::Queued,
            Some(percent) if percent == 0.0 => InstallState::Queued,
            Some(_) => InstallState::Downloading,
        }),
        percent,
        fingerprint,
        ..Default::default()
    };
    if total > 0 {
        result.bytes_total = Some(as_bytes(total));
        result.bytes_done = Some(as_bytes(total.saturating_sub(remaining)));
    }
    Some(result)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BattlenetProbeDeps {
    pub uid: String,
    pub db_path: PathBuf,
}

pub fn create_battlenet_probe(deps: BattlenetProbeDeps) -> InstallProbe {
    let deps = Arc::new(deps);
    let seen = Arc::new(AtomicBool::new(false));
    Arc::new(move || {
        let deps = deps.clone();
        let seen = seen.clone();
        async move {
            let buffer = tokio::fs::read(&deps.db_path).await.ok()?;
            // The Agent rewrites the file in place; a torn read is retried on the next probe.
            let view = decode_product_db_view(&buffer).ok()?;
            let result = progress_from_product_db(&view, &deps.uid, seen.load(Ordering::SeqCst));
            if let Some(result) = &result {
                if result.cancelled != Some(true) {
                    seen.store(true, Ordering::SeqCst);
                }
            }
            result
        }
        .boxed()
    })
}
