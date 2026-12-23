//! Add/Remove Programs entries: the shared building block of the store providers (Battle.net, EA, Epic, Ubisoft)
//! per docs/research/playnite-stores.md. One cached read serves every provider during a scan (port of
//! `src/main/system/uninstall.ts`).

use std::sync::{Arc, LazyLock};

use futures::future::{join_all, BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::registry::{
    read_registry_key, ReadRegistryKeyOptions, RegistryHive, RegistryKey, RegistryValue,
    RegistryView,
};
use crate::logger::{create_logger, Logger};

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("system:uninstall"));

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UninstallEntry {
    /// Registry subkey name, e.g. 'Battle.net' or '{C05D8CDB-...}'.
    pub key_name: String,
    /// HKLM or HKCU.
    pub hive: RegistryHive,
    pub view: RegistryView,
    pub display_name: String,
    pub install_location: String,
    pub uninstall_string: String,
    pub publisher: String,
    pub display_icon: String,
    pub display_version: String,
}

const UNINSTALL_PATH: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall";
const UNINSTALL_CACHE_MS: i64 = 15_000;

const SOURCES: [(RegistryHive, RegistryView); 3] = [
    (RegistryHive::Hklm, RegistryView::X64),
    (RegistryHive::Hklm, RegistryView::X86),
    (RegistryHive::Hkcu, RegistryView::Default),
];

fn value_string(key: &RegistryKey, name: &str) -> String {
    key.values
        .get(name)
        .and_then(|value: &RegistryValue| value.to_text(" "))
        .unwrap_or_default()
}

pub fn uninstall_entries_from_key(
    key: &RegistryKey,
    hive: RegistryHive,
    view: RegistryView,
) -> Vec<UninstallEntry> {
    key.subkeys
        .iter()
        .map(|sub| UninstallEntry {
            key_name: sub.leaf.clone(),
            hive,
            view,
            display_name: value_string(sub, "DisplayName"),
            install_location: value_string(sub, "InstallLocation"),
            uninstall_string: value_string(sub, "UninstallString"),
            publisher: value_string(sub, "Publisher"),
            display_icon: value_string(sub, "DisplayIcon"),
            display_version: value_string(sub, "DisplayVersion"),
        })
        .collect()
}

/// The options of [`read_uninstall_entries`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadUninstallEntriesOptions {
    /// Reuse a read younger than this (default 15 s).
    pub max_age_ms: Option<i64>,
    /// Fail when any hive could not be read.
    pub complete: Option<bool>,
}

/// How [`UninstallReader`] reads a key: `read_registry_key`, or a test's stand-in.
pub(super) type ReadKey = Arc<
    dyn Fn(
            RegistryHive,
            &'static str,
            ReadRegistryKeyOptions,
        ) -> BoxFuture<'static, anyhow::Result<Option<RegistryKey>>>
        + Send
        + Sync,
>;

struct UninstallRead {
    entries: Vec<UninstallEntry>,
    failed: Vec<String>,
}

type SharedRead = Shared<BoxFuture<'static, Arc<UninstallRead>>>;

struct CachedRead {
    /// Epoch milliseconds.
    at: i64,
    read: SharedRead,
}

/// The cached read and where it comes from.
///
/// PORT-NOTE: module-level state in TypeScript, whose tests replaced the registry module; this is that seam.
pub(super) struct UninstallReader {
    read_key: ReadKey,
    cache: Mutex<Option<CachedRead>>,
}

async fn read_source(
    read_key: ReadKey,
    hive: RegistryHive,
    view: RegistryView,
) -> Result<Vec<UninstallEntry>, String> {
    let options = ReadRegistryKeyOptions {
        view: Some(view),
        depth: Some(1),
        timeout_ms: Some(30_000),
    };
    match read_key(hive, UNINSTALL_PATH, options).await {
        Ok(Some(key)) => Ok(uninstall_entries_from_key(&key, hive, view)),
        // HKLM's Uninstall key exists on every Windows: no answer there (PowerShell's empty or unparsable output
        // also reads as None) is a failed read, not an empty hive. HKCU's may really be missing.
        Ok(None) if hive == RegistryHive::Hklm => Err(format!("{hive}/{view}")),
        Ok(None) => Ok(Vec::new()),
        Err(err) => {
            LOG.warn(format!("uninstall entries {hive}/{view} failed: {err}"));
            Err(format!("{hive}/{view}"))
        }
    }
}

impl UninstallReader {
    pub(super) fn new(read_key: ReadKey) -> Self {
        UninstallReader {
            read_key,
            cache: Mutex::new(None),
        }
    }

    /// Start the read as a task of its own: like the original's promise it goes on when whoever asked gives up. A
    /// half-done read left in the cache would keep its PowerShell slots, and every other script waiting for one.
    fn start_read(&self) -> SharedRead {
        let read_key = self.read_key.clone();
        let read = crate::main_process::spawn_awaited(async move {
            let lists =
                join_all(SOURCES.map(|(hive, view)| read_source(read_key.clone(), hive, view)))
                    .await;
            let mut read = UninstallRead {
                entries: Vec::new(),
                failed: Vec::new(),
            };
            for list in lists {
                match list {
                    Ok(entries) => read.entries.extend(entries),
                    Err(source) => read.failed.push(source),
                }
            }
            read
        });
        async move {
            Arc::new(read.await.unwrap_or_else(|err| {
                // The task panicked, or its runtime is gone: nothing was read.
                LOG.warn(format!("uninstall entries failed: {err}"));
                UninstallRead {
                    entries: Vec::new(),
                    failed: SOURCES
                        .iter()
                        .map(|(hive, view)| format!("{hive}/{view}"))
                        .collect(),
                }
            }))
        }
        .boxed()
        .shared()
    }

    pub(super) async fn read_entries(
        &self,
        options: ReadUninstallEntriesOptions,
    ) -> anyhow::Result<Vec<UninstallEntry>> {
        let max_age = options.max_age_ms.unwrap_or(UNINSTALL_CACHE_MS);
        let read = {
            let now = chrono::Utc::now().timestamp_millis();
            let mut cache = self.cache.lock();
            match cache.as_ref().filter(|cached| now - cached.at < max_age) {
                Some(cached) => cached.read.clone(),
                None => {
                    let read = self.start_read();
                    *cache = Some(CachedRead {
                        at: now,
                        read: read.clone(),
                    });
                    read
                }
            }
        };
        let read = read.await;
        if options.complete.unwrap_or(false) && !read.failed.is_empty() {
            anyhow::bail!(
                "uninstall entries {} could not be read",
                read.failed.join(", ")
            );
        }
        Ok(read.entries.clone())
    }

    pub(super) fn reset(&self) {
        *self.cache.lock() = None;
    }
}

static READER: LazyLock<UninstallReader> = LazyLock::new(|| {
    UninstallReader::new(Arc::new(|hive, path, options| {
        async move { Ok(read_registry_key(hive, path, options).await) }.boxed()
    }))
});

/// All Add/Remove Programs entries: HKLM in the 64-bit and 32-bit (WOW6432Node) views plus HKCU. Three PowerShell
/// calls, cached for a few seconds because several providers ask for the same list during one scan. A hive that
/// cannot be read adds nothing; with `complete` the read fails instead, for callers that act on an entry being
/// absent (a partial list would make a still-installed program look gone).
pub async fn read_uninstall_entries(
    options: ReadUninstallEntriesOptions,
) -> anyhow::Result<Vec<UninstallEntry>> {
    READER.read_entries(options).await
}

/// Test hook: forget the cached read.
pub fn reset_uninstall_entries_cache() {
    READER.reset();
}
