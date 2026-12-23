// Port of src/main/system/perf.test.ts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::perf::{
    cpu_percent_between, create_perf_monitor, parse_gpu, sample_cpu_times, sample_memory, CpuTimes,
    PerfMonitorOptions,
};
use super::ps_worker::{PsRunOptions, PsRunner};
use crate::logger::Logger;

fn times(idle: f64, total: f64) -> CpuTimes {
    CpuTimes { idle, total }
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

// describe('perf arithmetic')

#[test]
fn computes_busy_percent_from_two_cpu_snapshots() {
    assert_eq!(
        cpu_percent_between(times(100.0, 1000.0), times(200.0, 1400.0)),
        Some(75.0)
    );
    assert_eq!(cpu_percent_between(times(0.0, 0.0), times(0.0, 0.0)), None);
    assert_eq!(
        cpu_percent_between(times(0.0, 0.0), times(500.0, 400.0)),
        Some(0.0)
    );
    let s = sample_cpu_times();
    assert!(s.total > 0.0);
    assert!(s.idle > 0.0);
}

#[test]
fn parses_the_gpu_reply() {
    assert_eq!(parse_gpu(&json!({ "gpu": 5 })), Some(5.0));
    assert_eq!(parse_gpu(&json!({ "gpu": 12.345 })), Some(12.3));
    assert_eq!(parse_gpu(&json!({ "gpu": null })), None);
    assert_eq!(parse_gpu(&Value::Null), None);
}

#[test]
fn reads_total_available_and_used_memory_in_mb_without_starting_a_process() {
    let m = sample_memory();
    assert!(m.total_mb > 0.0);
    assert!(m.available_mb > 0.0);
    assert!(m.available_mb <= m.total_mb);
    // Each figure is rounded on its own, so used + available may be 1 MB off the total.
    assert!((m.used_mb + m.available_mb - m.total_mb).abs() <= 1.0);
}

// describe('perf monitor')

#[tokio::test]
async fn samples_cpu_and_memory_without_powershell_and_refreshes_the_gpu_in_the_background() {
    struct Slow(AtomicUsize);
    #[async_trait]
    impl PsRunner for Slow {
        async fn run(
            &self,
            _script: &str,
            _options: Option<PsRunOptions>,
        ) -> anyhow::Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            sleep(20).await;
            Ok(json!({ "gpu": 42 }))
        }
    }
    let ps = Arc::new(Slow(AtomicUsize::new(0)));
    let runner = ps.clone();
    let monitor = create_perf_monitor(PerfMonitorOptions {
        ps: Arc::new(move || runner.clone()),
        log: Logger::silent(),
        cpu_window_ms: Some(50),
        gpu_max_age_ms: Some(10_000),
        gpu_timeout_ms: None,
    });
    let first = monitor.sample().await;
    assert!(first.cpu_percent.expect("a CPU percentage") >= 0.0);
    let total = first.memory_total_mb.expect("the total memory");
    let used = first.memory_used_mb.expect("the used memory");
    assert!(total > 0.0);
    assert!(used > 0.0);
    assert!(used <= total);
    sleep(60).await;
    let second = monitor.sample().await;
    assert_eq!(second.gpu_percent, Some(42.0));
    assert_eq!(ps.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn keeps_sampling_when_the_gpu_probe_fails() {
    struct Failing;
    #[async_trait]
    impl PsRunner for Failing {
        async fn run(
            &self,
            _script: &str,
            _options: Option<PsRunOptions>,
        ) -> anyhow::Result<Value> {
            anyhow::bail!("no counters")
        }
    }
    let monitor = create_perf_monitor(PerfMonitorOptions {
        ps: Arc::new(|| Arc::new(Failing)),
        log: Logger::silent(),
        cpu_window_ms: Some(50),
        gpu_max_age_ms: None,
        gpu_timeout_ms: None,
    });
    let sample = monitor.sample().await;
    assert!(sample.memory_total_mb.expect("the total memory") > 0.0);
    sleep(20).await;
    assert_eq!(monitor.sample().await.gpu_percent, None);
}

// describe.skipIf(!onWindows)('gpu counters on this machine')

#[cfg(windows)]
#[tokio::test]
async fn reports_a_gpu_percentage_or_null() {
    use super::ps_worker::{create_ps_worker, PsWorkerOptions};

    let worker = Arc::new(create_ps_worker(PsWorkerOptions {
        log: Logger::silent(),
        init: None,
        exe: None,
        idle_ms: None,
        keep_warm: None,
    }));
    let runner = worker.clone();
    let monitor = create_perf_monitor(PerfMonitorOptions {
        ps: Arc::new(move || runner.clone()),
        log: Logger::silent(),
        gpu_max_age_ms: None,
        cpu_window_ms: None,
        gpu_timeout_ms: Some(15_000),
    });
    let started = std::time::Instant::now();
    monitor.sample().await;
    // Wait for the background GPU probe (2-3 s on the first WMI call) without hanging if it never answers.
    let mut sample = monitor.sample().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while sample.gpu_percent.is_none() && std::time::Instant::now() < deadline {
        sleep(200).await;
        sample = monitor.sample().await;
    }
    let ms = started.elapsed().as_millis();
    if let Some(gpu) = sample.gpu_percent {
        assert!((0.0..=100.0).contains(&gpu));
    }
    println!("[perf] {sample:?} after {ms} ms");
    worker.dispose();
}
