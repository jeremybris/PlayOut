// Port of src/main/system/ps-worker.test.ts.

use std::fmt::Write as _;
use std::sync::Arc;

use parking_lot::Mutex;
use tracing::Level;

use super::ps_worker::{unavailable_ps_worker, PsError, PsErrorCode, PsRunner};
use crate::logger::{create_logger, Logger};

// --- a logger whose lines the test reads (`{ debug: vi.fn(), ... }`) ---

/// The lines logged on this thread while this is held.
pub(super) struct Logs {
    lines: Arc<Mutex<Vec<(Level, String)>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Logs {
    pub(super) fn of(&self, level: Level) -> Vec<String> {
        self.lines
            .lock()
            .iter()
            .filter(|(l, _)| *l == level)
            .map(|(_, text)| text.clone())
            .collect()
    }
}

struct Capture(Arc<Mutex<Vec<(Level, String)>>>);

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().push((*event.metadata().level(), message.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger whose lines are collected (on this thread) until the capture is dropped.
pub(super) fn capture_logs() -> (Logger, Logs) {
    let log = create_logger("system-test");
    let lines: Arc<Mutex<Vec<(Level, String)>>> = Arc::default();
    let guard = tracing::subscriber::set_default(Capture(lines.clone()));
    (
        log,
        Logs {
            lines,
            _guard: guard,
        },
    )
}

// PORT-NOTE: added. The worker of a system without PowerShell, and the code of an error behind the PsRunner trait.
#[tokio::test]
async fn a_system_without_powershell_answers_unavailable() {
    let worker = unavailable_ps_worker();
    assert!(!worker.is_running());
    let runner: Arc<dyn PsRunner> = Arc::new(worker);
    let err = runner.run("1", None).await.unwrap_err();
    let err = err.downcast_ref::<PsError>().expect("a PsError");
    assert_eq!(err.code, PsErrorCode::Unavailable);
}

// describe('powershell worker')
#[cfg(windows)]
mod powershell_worker {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use futures::future::join_all;
    use serde_json::{json, Value};
    use tracing::Level;

    use super::super::ps_worker::{
        create_ps_worker, PsErrorCode, PsRunOptions, PsWorker, PsWorkerOptions,
    };
    use super::capture_logs;
    use crate::logger::Logger;

    fn options() -> PsWorkerOptions {
        PsWorkerOptions::new(Logger::silent())
    }

    fn timeout(ms: u64) -> Option<PsRunOptions> {
        Some(PsRunOptions {
            timeout_ms: Some(ms),
        })
    }

    async fn answer(worker: &PsWorker, script: &str) -> Value {
        worker.run(script, None).await.expect(script)
    }

    async fn sleep(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    #[tokio::test]
    async fn answers_scripts_from_one_warm_process_and_reports_script_errors() {
        let w = create_ps_worker(PsWorkerOptions {
            init: Some("$global:PlayOutTestInit = 41".to_string()),
            ..options()
        });
        let t0 = Instant::now();
        assert_eq!(answer(&w, "1 + 1").await, json!(2));
        let cold = t0.elapsed();
        assert!(w.is_running());

        let t1 = Instant::now();
        assert_eq!(answer(&w, "$global:PlayOutTestInit + 1").await, json!(42));
        let warm = t1.elapsed();
        assert!(warm < cold, "warm {warm:?}, cold {cold:?}");

        assert_eq!(answer(&w, "$null").await, Value::Null);
        assert_eq!(
            answer(&w, "@{ a = 1; b = 'x' }").await,
            json!({ "a": 1, "b": "x" })
        );
        assert_eq!(answer(&w, "1, 2, 3").await, json!([1, 2, 3]));
        assert_eq!(
            answer(&w, "'Command & Conquer™'").await,
            json!("Command & Conquer™")
        );

        let err = w.run("throw 'boom'", None).await.unwrap_err();
        assert_eq!(err.code, PsErrorCode::Script);
        assert_eq!(err.message, "boom");
        // The process survives a script error.
        assert_eq!(answer(&w, "5").await, json!(5));
        println!("[ps-worker] cold {cold:?}, warm {warm:?}");
    }

    #[tokio::test]
    async fn serialises_concurrent_runs_in_order() {
        let w = create_ps_worker(options());
        let results = join_all((1..=5).map(|n| {
            let w = w.clone();
            async move { answer(&w, &format!("Start-Sleep -Milliseconds 20; {n}")).await }
        }))
        .await;
        assert_eq!(results, [1, 2, 3, 4, 5].map(|n| json!(n)));
    }

    #[tokio::test]
    async fn times_out_a_stuck_script_restarts_the_process_and_keeps_serving() {
        let w = create_ps_worker(options());
        assert_eq!(answer(&w, "1").await, json!(1));
        let t0 = Instant::now();
        let err = w
            .run("Start-Sleep -Seconds 30", timeout(500))
            .await
            .unwrap_err();
        assert_eq!(err.code, PsErrorCode::Timeout);
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(w.run("2", timeout(15_000)).await, Ok(json!(2)));
    }

    #[tokio::test]
    async fn rejects_everything_after_dispose() {
        let w = create_ps_worker(options());
        assert_eq!(answer(&w, "1").await, json!(1));
        w.dispose();
        assert!(!w.is_running());
        let err = w.run("1", None).await.unwrap_err();
        assert_eq!(err.code, PsErrorCode::Disposed);
    }

    #[tokio::test]
    async fn closes_an_idle_process_without_counting_it_as_a_crash_and_starts_a_new_one_for_the_next_run(
    ) {
        let (log, logs) = capture_logs();
        let w = create_ps_worker(PsWorkerOptions {
            init: Some("$global:PlayOutIdleInit = 1".to_string()),
            idle_ms: Some(300),
            ..PsWorkerOptions::new(log)
        });
        // More idle closes than the crash limit, within its minute: still no cooldown, and init runs every time.
        for _ in 0..4 {
            assert_eq!(answer(&w, "$global:PlayOutIdleInit + 1").await, json!(2));
            assert!(w.is_running());
            sleep(600).await;
            assert!(!w.is_running());
        }
        assert_eq!(logs.of(Level::WARN), Vec::<String>::new());
        // Not disposed: it keeps serving.
        assert_eq!(answer(&w, "3").await, json!(3));
    }

    #[tokio::test]
    async fn never_closes_while_a_command_runs_nor_while_keep_warm_says_so() {
        let warm = Arc::new(AtomicBool::new(true));
        let w = create_ps_worker(PsWorkerOptions {
            idle_ms: Some(200),
            keep_warm: Some({
                let warm = warm.clone();
                Arc::new(move || warm.load(Ordering::SeqCst))
            }),
            ..options()
        });
        // The command outlasts idle_ms: the process is busy, not idle.
        assert_eq!(
            answer(&w, "Start-Sleep -Milliseconds 700; 4").await,
            json!(4)
        );
        sleep(500).await;
        assert!(w.is_running());
        warm.store(false, Ordering::SeqCst);
        sleep(500).await;
        assert!(!w.is_running());
    }

    #[tokio::test]
    async fn falls_back_to_one_shot_processes_when_the_executable_cannot_be_spawned_repeatedly() {
        let w = create_ps_worker(PsWorkerOptions {
            exe: Some("playout-no-such-powershell.exe".to_string()),
            ..options()
        });
        // Three failed spawns within a minute trigger the cooldown; the queued job then runs in a fresh process.
        assert_eq!(w.run("7", timeout(15_000)).await, Ok(json!(7)));
        assert!(!w.is_running());
    }
}
