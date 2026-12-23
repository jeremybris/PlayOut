// logs/memory.log: how much memory PlayOut's own processes use (the app's process, the web view's GPU, page and
// utility processes), every 5 minutes and when a game starts or ends. It saves nothing by itself; it is how a change
// that should lower PlayOut's RAM use is checked on a real PC, and how a regression shows up. Child processes PlayOut
// starts (PowerShell workers, emulators, games) are not in it.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use parking_lot::Mutex;

use crate::diag_log::DiagLog;
use crate::host::ProcessMetric;

/// `ProcessMemoryMetric.memory`. Figures are in kilobytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    /// KB.
    pub working_set_size: i64,
    /// KB; Windows only (`None` on Linux).
    pub private_bytes: Option<i64>,
}

/// The part of a process metric (`app_metrics()`) logged here. Memory figures are in kilobytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessMemoryMetric {
    pub pid: u32,
    /// Browser (the main process), Tab (a renderer), GPU, Utility, ...
    pub r#type: String,
    /// A utility process's name (Network Service, Audio Service ...).
    pub name: Option<String>,
    pub memory: ProcessMemory,
}

impl From<ProcessMetric> for ProcessMemoryMetric {
    fn from(metric: ProcessMetric) -> Self {
        ProcessMemoryMetric {
            pid: metric.pid,
            r#type: metric.r#type,
            name: metric.name,
            memory: ProcessMemory {
                working_set_size: metric.memory.working_set_size,
                private_bytes: metric.memory.private_bytes,
            },
        }
    }
}

/// `process.memoryUsage()` of the main process, the parts logged (bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    pub rss: u64,
    pub heap_used: u64,
    pub heap_total: u64,
    pub external: u64,
}

pub struct MemoryLogDeps {
    pub log: DiagLog,
    /// The host's `app_metrics()`.
    pub metrics: Box<dyn Fn() -> Vec<ProcessMemoryMetric> + Send + Sync>,
    /// The memory use of the main process (bytes).
    pub usage: Box<dyn Fn() -> MemoryUsage + Send + Sync>,
    /// What each renderer pid shows ("main window", "overlay" ...), so the two app renderers can be told apart.
    pub labels: Option<Box<dyn Fn() -> IndexMap<u32, String> + Send + Sync>>,
    pub interval_ms: Option<u64>,
}

const DEFAULT_INTERVAL_MS: u64 = 5 * 60_000;

/// JS `x.toFixed(0)`: to the nearest integer, a half away from zero.
fn to_fixed0(value: f64) -> String {
    if value < 0.0 {
        return format!("-{}", to_fixed0(-value));
    }
    format!("{}", (value + 0.5).floor())
}

fn mb_of_kb(kb: i64) -> String {
    to_fixed0(kb as f64 / 1024.0)
}

fn mb_of_bytes(bytes: u64) -> String {
    to_fixed0(bytes as f64 / (1024.0 * 1024.0))
}

/// One line: the total, the main process's heap, then every process largest first, e.g.
/// `memory (periodic): total 1180 MB working set, 950 MB private; main heap 120/160 MB, rss 280 MB, external 40 MB |
/// GPU 4412 502/610 MB | Tab 4410 "main window" 208/190 MB | ...` (working set / private).
pub fn format_memory_line(
    reason: &str,
    metrics: &[ProcessMemoryMetric],
    usage: &MemoryUsage,
    labels: Option<&IndexMap<u32, String>>,
) -> String {
    let mut sorted: Vec<&ProcessMemoryMetric> = metrics.iter().collect();
    // Stable, as Array.sort is.
    sorted.sort_by(|a, b| b.memory.working_set_size.cmp(&a.memory.working_set_size));
    let total_ws: i64 = sorted.iter().map(|m| m.memory.working_set_size).sum();
    let has_private = sorted.iter().any(|m| m.memory.private_bytes.is_some());
    let total_private: i64 = sorted
        .iter()
        .map(|m| m.memory.private_bytes.unwrap_or(0))
        .sum();
    let total = format!("total {} MB working set", mb_of_kb(total_ws))
        + &if has_private {
            format!(", {} MB private", mb_of_kb(total_private))
        } else {
            String::new()
        };
    let heap = format!(
        "main heap {}/{} MB, rss {} MB, external {} MB",
        mb_of_bytes(usage.heap_used),
        mb_of_bytes(usage.heap_total),
        mb_of_bytes(usage.rss),
        mb_of_bytes(usage.external)
    );
    let processes: Vec<String> = sorted
        .iter()
        .map(|m| {
            let what = labels
                .and_then(|l| l.get(&m.pid))
                .map(String::as_str)
                .or(m.name.as_deref())
                // `what ? ... : ''`: an empty name is no name.
                .filter(|w| !w.is_empty());
            let mem = match m.memory.private_bytes {
                Some(private) => format!(
                    "{}/{} MB",
                    mb_of_kb(m.memory.working_set_size),
                    mb_of_kb(private)
                ),
                None => format!("{} MB", mb_of_kb(m.memory.working_set_size)),
            };
            let what = what.map(|w| format!(" \"{w}\"")).unwrap_or_default();
            format!("{} {}{what} {mem}", m.r#type, m.pid)
        })
        .collect();
    format!(
        "memory ({reason}): {total}; {heap} | {}",
        processes.join(" | ")
    )
}

/// The running memory log.
#[derive(Clone)]
pub struct MemoryLog {
    deps: Arc<MemoryLogDeps>,
    timer: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl MemoryLog {
    /// Write a line now (`reason`: "game started", ...). Never fails.
    pub fn note(&self, reason: &str) {
        note(&self.deps, reason);
    }

    pub fn stop(&self) {
        if let Some(timer) = self.timer.lock().take() {
            timer.abort();
        }
    }
}

fn note(deps: &MemoryLogDeps, reason: &str) {
    // A diagnostic must never break the app (TS: try/catch around everything, a failing `metrics()` included).
    let _ = crate::main_process::catch_panic(|| {
        let labels = deps.labels.as_ref().map(|labels| labels());
        deps.log.line(&format_memory_line(
            reason,
            &(deps.metrics)(),
            &(deps.usage)(),
            labels.as_ref(),
        ));
    });
}

/// Log PlayOut's memory every `interval_ms` (5 minutes) and on `note()`. The timer does not keep the app alive.
/// Outside a tokio runtime there is no timer: only `note()` writes.
pub fn start_memory_log(deps: MemoryLogDeps) -> MemoryLog {
    let deps = Arc::new(deps);
    let every = Duration::from_millis(deps.interval_ms.unwrap_or(DEFAULT_INTERVAL_MS).max(1));
    let timer = tokio::runtime::Handle::try_current().ok().map(|handle| {
        let deps = deps.clone();
        handle.spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                note(&deps, "periodic");
            }
        })
    });
    MemoryLog {
        deps,
        timer: Arc::new(Mutex::new(timer)),
    }
}

/// A web contents as `renderer_labels` sees it: its renderer's pid, its URL and its type ('window', 'webview' ...).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RendererInfo {
    pub pid: u32,
    pub url: String,
    pub r#type: String,
}

/// Name each renderer pid by what it shows: PlayOut's own page is "main window", or "overlay" with the overlay query;
/// the parked main window's dark page is "parked main window"; anything else (the web viewer, a sign-in window) is
/// "web page". Only these words are logged, never the URL.
pub fn renderer_labels(
    contents: &[RendererInfo],
    is_app: impl Fn(&str) -> bool,
) -> IndexMap<u32, String> {
    let mut labels: IndexMap<u32, String> = IndexMap::new();
    for c in contents {
        if c.pid == 0 {
            continue;
        }
        let what: String = if is_app(&c.url) {
            // Not a URL: the main window.
            let overlay = url::Url::parse(&c.url).is_ok_and(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "overlay")
                    .is_some_and(|(_, v)| v == "1")
            });
            String::from(if overlay { "overlay" } else { "main window" })
        } else if c.r#type == "window" && c.url.starts_with("data:") {
            // The main window's page unloaded to save memory (window_park.rs).
            "parked main window".to_string()
        } else if c.r#type != "window" {
            c.r#type.clone()
        } else {
            "web page".to_string()
        };
        let label = match labels.get(&c.pid) {
            Some(before) if !before.is_empty() && *before != what => format!("{before} + {what}"),
            _ => what,
        };
        labels.insert(c.pid, label);
    }
    labels
}
