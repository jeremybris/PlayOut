use std::path::Path;
use std::time::Duration;

use indexmap::IndexMap;

use crate::diag_log::{create_diag_log, NO_DIAG};
use crate::memory_log::{
    format_memory_line, renderer_labels, start_memory_log, MemoryLogDeps, MemoryUsage,
    ProcessMemory, ProcessMemoryMetric, RendererInfo,
};

const MB: u64 = 1024 * 1024;

fn usage() -> MemoryUsage {
    MemoryUsage {
        rss: 280 * MB,
        heap_used: 120 * MB,
        heap_total: 160 * MB,
        external: 40 * MB,
    }
}

fn metric(
    pid: u32,
    kind: &str,
    name: Option<&str>,
    working_set_size: i64,
    private_bytes: Option<i64>,
) -> ProcessMemoryMetric {
    ProcessMemoryMetric {
        pid,
        r#type: kind.to_string(),
        name: name.map(str::to_string),
        memory: ProcessMemory {
            working_set_size,
            private_bytes,
        },
    }
}

/// The lines of a diagnostic log file, without their time stamps ("2026-11-03 19:46:22.294 <text>").
/// PORT-NOTE: the TS test passed a fake log object; `DiagLog` is a concrete type here, so the lines are read back.
fn lines_of(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(|line| line.splitn(3, ' ').nth(2).unwrap_or("").to_string())
        .collect()
}

#[test]
fn converts_kb_to_mb_sorts_the_processes_and_names_the_renderers() {
    let labels: IndexMap<u32, String> = IndexMap::from([(12, "main window".to_string())]);
    let line = format_memory_line(
        "game started",
        &[
            metric(10, "Browser", None, 276 * 1024, Some(250 * 1024)),
            metric(11, "GPU", None, 502 * 1024, Some(600 * 1024)),
            metric(12, "Tab", None, 208 * 1024, Some(190 * 1024)),
            metric(
                13,
                "Utility",
                Some("Network Service"),
                30 * 1024,
                Some(20 * 1024),
            ),
        ],
        &usage(),
        Some(&labels),
    );
    assert_eq!(
        line,
        "memory (game started): total 1016 MB working set, 1060 MB private; main heap 120/160 MB, rss 280 MB, \
         external 40 MB | GPU 11 502/600 MB | Browser 10 276/250 MB | Tab 12 \"main window\" 208/190 MB | \
         Utility 13 \"Network Service\" 30/20 MB"
    );
}

#[test]
fn leaves_private_bytes_out_where_the_system_has_none_linux() {
    let line = format_memory_line(
        "periodic",
        &[metric(1, "Browser", None, 100 * 1024, None)],
        &usage(),
        None,
    );
    assert!(line.contains("total 100 MB working set;"));
    assert!(line.contains("| Browser 1 100 MB"));
}

#[test]
fn tells_the_main_window_the_overlay_and_other_pages_apart_without_logging_urls() {
    let is_app = |url: &str| url.starts_with("file:///app/index.html");
    let info = |pid: u32, url: &str, kind: &str| RendererInfo {
        pid,
        url: url.to_string(),
        r#type: kind.to_string(),
    };
    let labels = renderer_labels(
        &[
            info(1, "file:///app/index.html", "window"),
            info(2, "file:///app/index.html?overlay=1", "window"),
            info(3, "https://example.com/login", "window"),
            info(4, "https://example.com/", "webview"),
            info(5, "data:text/html;charset=utf-8,%3C!doctype", "window"),
            info(0, "file:///app/index.html", "window"),
        ],
        is_app,
    );
    let listed: Vec<(u32, &str)> = labels.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(
        listed,
        vec![
            (1, "main window"),
            (2, "overlay"),
            (3, "web page"),
            (4, "webview"),
            (5, "parked main window"),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn writes_a_line_every_interval_and_on_note_and_never_throws() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("memory.log");
    let memory = start_memory_log(MemoryLogDeps {
        log: create_diag_log(&file),
        metrics: Box::new(|| vec![metric(1, "Browser", None, 1024, None)]),
        usage: Box::new(usage),
        labels: None,
        interval_ms: Some(1000),
    });
    tokio::time::sleep(Duration::from_millis(2500)).await;
    memory.note("game ended");
    let lines = lines_of(&file);
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("memory (periodic)"));
    assert!(lines[2].starts_with("memory (game ended)"));
    memory.stop();
    tokio::time::sleep(Duration::from_millis(5000)).await;
    assert_eq!(lines_of(&file).len(), 3);

    let broken = start_memory_log(MemoryLogDeps {
        log: NO_DIAG,
        metrics: Box::new(|| panic!("no metrics")),
        usage: Box::new(usage),
        labels: None,
        interval_ms: None,
    });
    broken.note("x");
    broken.stop();
}
