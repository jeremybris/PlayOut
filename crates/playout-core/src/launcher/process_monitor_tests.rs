use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::json;

use super::process_monitor::{
    create_process_monitor, find_by_names, find_by_pid, find_descendants, find_under_dir, find_uwp,
    is_pid_alive, is_process_under_dir, normalize_process_name, parse_cim_rows, parse_tasklist_csv,
    raw_cim_rows, uwp_package_name, ProcessInfo, ProcessListOptions, ProcessMonitorIo,
    RawCimProcess,
};
use crate::logger::{create_logger, Logger};

// ---------------------------------------------------------------------------
// Log capture (the TS tests passed a logger made of `vi.fn()`s)
// ---------------------------------------------------------------------------

type Lines = Arc<Mutex<Vec<(tracing::Level, String)>>>;

/// The lines logged on this thread while it lives.
pub(super) struct LogCapture {
    lines: Lines,
    _guard: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    pub(super) fn of(&self, level: tracing::Level) -> Vec<String> {
        self.lines
            .lock()
            .iter()
            .filter(|(l, _)| *l == level)
            .map(|(_, text)| text.clone())
            .collect()
    }

    /// Info, warning and error lines (the session tracker's tests collect those three in one list).
    pub(super) fn logs(&self) -> Vec<String> {
        self.lines
            .lock()
            .iter()
            .filter(|(l, _)| *l <= tracing::Level::INFO)
            .map(|(_, text)| text.clone())
            .collect()
    }
}

struct CaptureSubscriber {
    lines: Lines,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.lines
            .lock()
            .push((*event.metadata().level(), visitor.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger whose lines are collected (on this thread) until the capture is dropped.
pub(super) fn capturing_logger(scope: &str) -> (Logger, LogCapture) {
    let log = create_logger(scope);
    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(CaptureSubscriber {
        lines: lines.clone(),
    });
    (
        log,
        LogCapture {
            lines,
            _guard: guard,
        },
    )
}

// ---------------------------------------------------------------------------

fn proc_() -> ProcessInfo {
    ProcessInfo {
        pid: 0,
        parent_pid: Some(4),
        name: "x.exe".into(),
        path: None,
        session_id: 1,
        created_at: None,
    }
}

fn named(pid: u32, parent_pid: Option<u32>, name: &str) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent_pid,
        name: name.into(),
        ..proc_()
    }
}

fn pids(list: &[ProcessInfo]) -> Vec<u32> {
    list.iter().map(|p| p.pid).collect()
}

// --- process list parsing ---

#[test]
fn parses_cim_rows_and_tolerates_nulls() {
    let rows = raw_cim_rows(&json!([
        {
            "ProcessId": 10,
            "ParentProcessId": 4,
            "Name": "a.exe",
            "ExecutablePath": "C:\\a\\a.exe",
            "SessionId": 1
        },
        { "ProcessId": 11, "ParentProcessId": null, "Name": null, "ExecutablePath": null, "SessionId": null },
        {
            "ProcessId": "bad",
            "ParentProcessId": 1,
            "Name": "n",
            "ExecutablePath": null,
            "SessionId": 1
        }
    ]));
    let list = parse_cim_rows(&rows);
    assert_eq!(
        list,
        vec![
            ProcessInfo {
                pid: 10,
                parent_pid: Some(4),
                name: "a.exe".into(),
                path: Some("C:\\a\\a.exe".into()),
                session_id: 1,
                created_at: None
            },
            ProcessInfo {
                pid: 11,
                parent_pid: None,
                name: String::new(),
                path: None,
                session_id: -1,
                created_at: None
            }
        ]
    );
    assert_eq!(
        parse_cim_rows(&[RawCimProcess {
            process_id: 12,
            parent_process_id: Some(4),
            name: Some("b.exe".into()),
            executable_path: None,
            session_id: Some(1),
            created: Some(1793359190124)
        }])[0]
            .created_at,
        Some(1793359190124)
    );
    // PowerShell emits a lone row as an object, and nothing at all as null.
    assert_eq!(raw_cim_rows(&json!({ "ProcessId": 7 })).len(), 1);
    assert!(raw_cim_rows(&json!(null)).is_empty());
}

#[test]
fn parses_tasklist_csv_output_and_skips_noise_lines() {
    let text = [
        "",
        "\"Image Name\",\"PID\",\"Session Name\",\"Session#\",\"Mem Usage\"",
        "\"System Idle Process\",\"0\",\"Services\",\"0\",\"8 K\"",
        "\"node.exe\",\"9260\",\"Console\",\"1\",\"67,440 K\"",
        "INFO: No tasks are running which match the specified criteria.",
        "\"Some Game.exe\",\"1234\",\"Console\",\"1\",\"1,234,567 K\"",
    ]
    .join("\r\n");
    let row = |pid: u32, name: &str, session_id: i64| ProcessInfo {
        pid,
        parent_pid: None,
        name: name.into(),
        path: None,
        session_id,
        created_at: None,
    };
    assert_eq!(
        parse_tasklist_csv(&text),
        vec![
            row(0, "System Idle Process", 0),
            row(9260, "node.exe", 1),
            row(1234, "Some Game.exe", 1),
        ]
    );
}

// --- process predicates ---

fn predicate_list() -> Vec<ProcessInfo> {
    let with_path = |pid: u32, name: &str, path: Option<&str>| ProcessInfo {
        pid,
        name: name.into(),
        path: path.map(str::to_string),
        ..proc_()
    };
    vec![
        with_path(100, "Fallout.exe", Some("C:\\Games\\Fallout\\Fallout.exe")),
        with_path(101, "Fallout2.exe", Some("C:\\Games\\Fallout 2\\Fallout2.exe")),
        ProcessInfo {
            session_id: 0,
            ..with_path(102, "svc.exe", Some("C:\\Games\\Fallout\\svc.exe"))
        },
        with_path(103, "protected.exe", None),
        with_path(
            104,
            "Notepad.exe",
            Some("C:\\Program Files\\WindowsApps\\Microsoft.WindowsNotepad_11.2607.14.0_x64__8wekyb3d8bbwe\\Notepad\\Notepad.exe"),
        ),
        with_path(105, "GAME.EXE", Some("d:/games/other/GAME.EXE")),
    ]
}

#[test]
fn normalizes_process_names() {
    assert_eq!(normalize_process_name("Game.EXE"), "game");
    assert_eq!(normalize_process_name("C:\\x\\Game.exe"), "game");
    assert_eq!(normalize_process_name("  game "), "game");
    assert_eq!(normalize_process_name("game.exe.exe"), "game.exe");
}

#[test]
fn matches_processes_under_a_directory_case_insensitively_without_prefix_bleed() {
    let list = predicate_list();
    assert_eq!(
        pids(&find_under_dir(&list, "c:\\games\\fallout")),
        vec![100]
    );
    assert_eq!(
        pids(&find_under_dir(&list, "C:\\Games\\Fallout\\")),
        vec![100]
    );
    assert_eq!(
        pids(&find_under_dir(&list, "C:\\Games\\Fallout 2")),
        vec![101]
    );
    assert_eq!(pids(&find_under_dir(&list, "D:\\Games")), vec![105]);
    assert!(is_process_under_dir(&list, "C:\\Games"));
    assert!(!is_process_under_dir(&list, "C:\\Nope"));
    assert!(!is_process_under_dir(&list, ""));
}

#[test]
fn ignores_session_0_services_and_processes_without_a_path_for_directory_matches() {
    let list = predicate_list();
    assert!(!find_under_dir(&list, "C:\\Games\\Fallout")
        .iter()
        .any(|p| p.pid == 102));
    assert!(!find_under_dir(&list, "C:\\").iter().any(|p| p.pid == 103));
}

#[test]
fn matches_by_name_with_or_without_exe_case_insensitively() {
    let list = predicate_list();
    assert_eq!(pids(&find_by_names(&list, &["fallout"])), vec![100]);
    assert_eq!(
        pids(&find_by_names(&list, &["FALLOUT2.EXE", "game"])),
        vec![101, 105]
    );
    assert_eq!(find_by_names(&list, &["svc"]), vec![]);
    assert_eq!(find_by_names::<&str>(&list, &[]), vec![]);
}

#[test]
fn finds_by_pid() {
    let list = predicate_list();
    assert_eq!(
        find_by_pid(&list, 104).map(|p| p.name.as_str()),
        Some("Notepad.exe")
    );
    assert!(find_by_pid(&list, 1).is_none());
}

#[test]
fn matches_packaged_apps_by_package_family_name() {
    let list = predicate_list();
    assert_eq!(
        uwp_package_name("Microsoft.WindowsNotepad_8wekyb3d8bbwe"),
        "Microsoft.WindowsNotepad"
    );
    assert_eq!(uwp_package_name("NoHash"), "NoHash");
    assert_eq!(
        pids(&find_uwp(&list, "Microsoft.WindowsNotepad_8wekyb3d8bbwe")),
        vec![104]
    );
    assert_eq!(
        pids(&find_uwp(&list, "microsoft.windowsnotepad_8wekyb3d8bbwe")),
        vec![104]
    );
    assert_eq!(
        find_uwp(&list, "Microsoft.WindowsNote_8wekyb3d8bbwe"),
        vec![]
    );
    assert_eq!(find_uwp(&list, "Fallout_abc"), vec![]);
}

#[test]
fn walks_descendants_through_parent_links_dead_roots_included() {
    let tree = vec![
        named(10, Some(1), "explorer.exe"),
        named(20, Some(999), "game.exe"),
        named(21, Some(20), "helper.exe"),
        named(22, Some(21), "grandchild.exe"),
        named(30, Some(30), "self.exe"),
        named(40, None, "unknown.exe"),
    ];
    assert_eq!(
        pids(&find_descendants(&tree, [999], None)),
        vec![20, 21, 22]
    );
    assert_eq!(pids(&find_descendants(&tree, [21], None)), vec![21, 22]);
    assert_eq!(pids(&find_descendants(&tree, [10, 40], None)), vec![10, 40]);
    assert_eq!(find_descendants(&tree, [5], None), vec![]);
}

#[test]
fn never_returns_session_0_processes_or_excluded_anchors_but_still_links_through_them() {
    let service = |pid: u32, parent: u32, name: &str| ProcessInfo {
        session_id: 0,
        ..named(pid, Some(parent), name)
    };
    let tree = vec![
        // A service that was handed the dead game's pid: must not count as the game, nor adopt its children.
        service(999, 1, "svchost.exe"),
        named(20, Some(999), "game.exe"),
        named(21, Some(20), "helper.exe"),
        service(60, 999, "svc-child.exe"),
    ];
    assert_eq!(pids(&find_descendants(&tree, [999], None)), vec![20, 21]);
    // An excluded (already dead) pid reused by a user process is an anchor only.
    let reused = vec![
        named(999, Some(1), "RuntimeBroker.exe"),
        named(20, Some(999), "game.exe"),
    ];
    let exclude: HashSet<u32> = HashSet::from([999]);
    assert_eq!(
        pids(&find_descendants(&reused, [999], Some(&exclude))),
        vec![20]
    );
    assert_eq!(pids(&find_descendants(&reused, [999], None)), vec![999, 20]);
}

// --- process monitor ---

#[derive(Default)]
struct CountingIo {
    cim_calls: AtomicUsize,
    task_calls: AtomicUsize,
}

#[async_trait]
impl ProcessMonitorIo for CountingIo {
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>> {
        self.cim_calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(Some(vec![RawCimProcess {
            process_id: 7,
            parent_process_id: Some(1),
            name: Some("a.exe".into()),
            executable_path: Some("C:\\a.exe".into()),
            session_id: Some(1),
            created: None,
        }]))
    }

    async fn run_tasklist(&self) -> anyhow::Result<String> {
        self.task_calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(10)).await;
        Ok("\"a.exe\",\"7\",\"Console\",\"1\",\"1 K\"\r\n".to_string())
    }
}

#[tokio::test]
async fn coalesces_concurrent_polls_into_one_command_and_reuses_recent_results_on_request() {
    let io = Arc::new(CountingIo::default());
    let monitor = create_process_monitor(&Logger::silent(), Some(io.clone()));
    let (a, b, c) = tokio::join!(
        monitor.list(None),
        monitor.list(None),
        monitor.list_names(None)
    );
    assert_eq!(io.cim_calls.load(Ordering::SeqCst), 1);
    // Names come from the same CIM poll while PowerShell works; tasklist is only the fallback.
    assert_eq!(io.task_calls.load(Ordering::SeqCst), 0);
    // PORT-NOTE: TS asserted the very same array (`toBe`); the lists are handed out as copies here.
    let (a, b, c) = (a.unwrap(), b.unwrap(), c.unwrap());
    assert_eq!(a, b);
    assert_eq!(c, a);
    monitor.list(None).await.unwrap();
    assert_eq!(io.cim_calls.load(Ordering::SeqCst), 2);
    monitor
        .list(Some(ProcessListOptions {
            max_age_ms: Some(10_000),
        }))
        .await
        .unwrap();
    assert_eq!(io.cim_calls.load(Ordering::SeqCst), 2);
}

/// Not in TS: a promise there runs to its end by itself, a Rust future only while something polls it.
#[tokio::test(start_paused = true)]
async fn finishes_a_poll_whose_caller_went_away() {
    let io = Arc::new(CountingIo::default());
    let monitor = create_process_monitor(&Logger::silent(), Some(io.clone()));
    let given_up = tokio::time::timeout(Duration::from_millis(5), monitor.list(None)).await;
    assert!(given_up.is_err());
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The abandoned poll is over: a new one does not join it.
    monitor.list(None).await.unwrap();
    assert_eq!(io.cim_calls.load(Ordering::SeqCst), 2);
}

#[derive(Default)]
struct FailingCimIo {
    task_calls: AtomicUsize,
}

#[async_trait]
impl ProcessMonitorIo for FailingCimIo {
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>> {
        Err(anyhow!("PowerShell worker exited before answering"))
    }

    async fn run_tasklist(&self) -> anyhow::Result<String> {
        self.task_calls.fetch_add(1, Ordering::SeqCst);
        Ok("\"game.exe\",\"4321\",\"Console\",\"1\",\"1 K\"\r\n".to_string())
    }
}

#[tokio::test]
async fn falls_back_to_tasklist_for_names_when_the_cim_poll_fails() {
    let io = Arc::new(FailingCimIo::default());
    let (log, capture) = capturing_logger("launcher");
    let monitor = create_process_monitor(&log, Some(io.clone()));
    let err = monitor.list(None).await.unwrap_err();
    assert!(err.to_string().contains("worker exited"), "{err}");
    let names = monitor.list_names(None).await.unwrap();
    assert_eq!(io.task_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        names,
        vec![ProcessInfo {
            pid: 4321,
            parent_pid: None,
            name: "game.exe".into(),
            path: None,
            session_id: 1,
            created_at: None
        }]
    );
    assert!(capture
        .of(tracing::Level::WARN)
        .iter()
        .any(|w| w.contains("falling back to tasklist")));
}

struct EmptyIo;

#[async_trait]
impl ProcessMonitorIo for EmptyIo {
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>> {
        Ok(None)
    }

    async fn run_tasklist(&self) -> anyhow::Result<String> {
        Ok("ERROR: something".to_string())
    }
}

#[tokio::test]
async fn reports_a_failed_poll_as_an_error() {
    let monitor = create_process_monitor(&Logger::silent(), Some(Arc::new(EmptyIo)));
    let err = monitor.list(None).await.unwrap_err();
    assert!(err.to_string().contains("unavailable"), "{err}");
    let err = monitor.list_names(None).await.unwrap_err();
    assert!(err.to_string().contains("no processes"), "{err}");
}

/// TS: "finds this node process by pid ..."; here the process is the test binary.
#[cfg(windows)]
#[tokio::test(flavor = "current_thread")]
async fn finds_this_process_by_pid_in_the_real_cim_list_and_in_the_tasklist_list() {
    use super::process_monitor::run_tasklist;

    let (log, capture) = capturing_logger("launcher");
    let monitor = create_process_monitor(&log, None);
    let exe = std::env::current_exe().unwrap();
    let exe_name = exe.file_name().unwrap().to_string_lossy().to_lowercase();
    let now_ms = || chrono::Utc::now().timestamp_millis();
    let started = now_ms();

    let t0 = std::time::Instant::now();
    let list = monitor.list(None).await.unwrap();
    let cim_ms = t0.elapsed().as_millis();
    let t0b = std::time::Instant::now();
    let again = monitor.list(None).await.unwrap();
    let warm_ms = t0b.elapsed().as_millis();
    assert!(again.len() > 20);
    let me = find_by_pid(&list, std::process::id()).expect("this process is in the list");
    assert_eq!(me.name.to_lowercase(), exe_name);
    assert_eq!(
        me.path.as_ref().map(|p| p.to_lowercase()),
        Some(exe.to_string_lossy().to_lowercase())
    );
    assert_ne!(me.session_id, 0);
    assert!(me.parent_pid.unwrap_or(0) > 0);
    // Creation time arrives as epoch ms: this test binary started within the last hour, and not in the future.
    let created_at = me.created_at.expect("a creation time");
    assert!(created_at > started - 60 * 60_000);
    assert!(created_at <= now_ms() + 5_000);
    assert!(list.len() > 20);

    let t1 = std::time::Instant::now();
    let names = parse_tasklist_csv(&run_tasklist().await.unwrap());
    let task_ms = t1.elapsed().as_millis();
    let me_by_name = find_by_pid(&names, std::process::id());
    assert_eq!(
        me_by_name.map(|p| p.name.to_lowercase()),
        Some(exe_name.clone())
    );
    let stem = exe.file_stem().unwrap().to_string_lossy().into_owned();
    assert!(find_by_names(&names, &[stem])
        .iter()
        .any(|p| p.pid == std::process::id()));
    monitor.dispose();
    assert!(capture
        .of(tracing::Level::DEBUG)
        .iter()
        .any(|d| d.contains("closing the idle powershell worker")));
    println!(
        "[process-monitor] cim via worker: {} processes in {cim_ms} ms cold, {warm_ms} ms warm; tasklist: {} in {task_ms} ms",
        list.len(),
        names.len()
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "current_thread")]
async fn closes_the_powershell_worker_after_the_idle_period_and_restarts_it_on_demand() {
    use super::process_monitor::create_worker_io;

    let (log, capture) = capturing_logger("launcher");
    let io = create_worker_io(&log, Some(100));
    let debug = |needle: &str| {
        capture
            .of(tracing::Level::DEBUG)
            .iter()
            .filter(|d| d.contains(needle))
            .count()
    };
    let me = std::process::id();
    let rows = io.query_processes().await.unwrap();
    assert!(rows.is_some_and(|rows| rows.iter().any(|r| r.process_id == me)));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(debug("closing the idle powershell worker"), 1);
    let rows_again = io.query_processes().await.unwrap();
    assert!(rows_again.is_some_and(|rows| rows.iter().any(|r| r.process_id == me)));
    assert_eq!(debug("starting the powershell worker"), 2);
    io.dispose();
}

#[test]
fn checks_pid_liveness_without_spawning() {
    assert!(is_pid_alive(std::process::id()));
    assert!(!is_pid_alive(0));
    // PORT-NOTE: TS also checked -1; a pid is unsigned here.
    let mut command = if cfg!(windows) {
        let mut c = std::process::Command::new(
            std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string()),
        );
        c.args(["/d", "/c", "exit"]);
        c
    } else {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "exit"]);
        c
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().unwrap();
    let pid = child.id();
    assert!(is_pid_alive(pid));
    child.wait().unwrap();
    assert!(!is_pid_alive(pid));
}
