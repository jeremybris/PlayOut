use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use parking_lot::Mutex;
use playout_shared::types::PerfSample;
use serde_json::Value;

use super::ps_worker::{PsRunOptions, PsRunner};
use crate::logger::Logger;

/// CPU % and memory come from the system for free (docs/research/electron-stack.md section 6.8: the processors'
/// idle/total delta, and the available physical memory of GlobalMemoryStatusEx, the same figure as
/// Win32_OperatingSystem.FreePhysicalMemory). GPU % is the sum of the 3D engine counters, ~300 ms warm but 2-3 s on
/// the first WMI call, so it is refreshed in the background and the last value is reported.
const GPU_SCRIPT: &str = r#"
$rows = @(Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -ErrorAction SilentlyContinue |
  Where-Object { $_.Name -like '*engtype_3D' } | Select-Object UtilizationPercentage)
if ($rows.Count -eq 0) { @{ gpu = $null } } else { @{ gpu = [double](($rows | Measure-Object UtilizationPercentage -Sum).Sum) } }
"#;

/// JS `Math.round`: to the nearest whole number, halves up.
pub(super) fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// A percentage with one decimal.
fn percent(value: f64) -> f64 {
    js_round(value.clamp(0.0, 100.0) * 10.0) / 10.0
}

/// `new Date().toISOString()`.
pub(super) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `Date.now()`.
pub(super) fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Milliseconds since the start, summed over the logical processors.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CpuTimes {
    pub idle: f64,
    pub total: f64,
}

/// Node's `os.cpus()` summed up: idle, and user + nice + sys + idle + irq. All zero where the system does not say
/// (neither Windows nor Linux).
pub fn sample_cpu_times() -> CpuTimes {
    os::cpu_times()
}

/// Busy percentage between two samples; `None` when no time elapsed.
pub fn cpu_percent_between(previous: CpuTimes, current: CpuTimes) -> Option<f64> {
    let total = current.total - previous.total;
    if total <= 0.0 {
        return None;
    }
    let idle = current.idle - previous.idle;
    Some(percent((1.0 - idle / total) * 100.0))
}

pub fn parse_gpu(raw: &Value) -> Option<f64> {
    raw.get("gpu")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(percent)
}

/// Physical memory, MB.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MemorySample {
    pub total_mb: f64,
    /// What Windows calls "available": free memory plus the cache it gives up at once.
    pub available_mb: f64,
    pub used_mb: f64,
}

const MB: f64 = 1_048_576.0;

/// Node's `os.totalmem()` and `os.freemem()`, in bytes.
pub(super) fn memory_bytes() -> (f64, f64) {
    os::memory_bytes()
}

/// `os.totalmem()` / `os.freemem()`: no process is started, so it can be read as often as needed.
pub fn sample_memory() -> MemorySample {
    let (total, free) = memory_bytes();
    MemorySample {
        total_mb: js_round(total / MB),
        available_mb: js_round(free / MB),
        used_mb: js_round((total - free) / MB),
    }
}

/// What libuv (Node's `os` module) asks the system.
#[cfg(windows)]
mod os {
    use std::ffi::c_void;

    use super::CpuTimes;

    /// SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION; times in 100 ns, the kernel's includes the idle time.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcessorPerformance {
        idle: i64,
        kernel: i64,
        user: i64,
        dpc: i64,
        interrupt: i64,
        interrupt_count: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(
            class: i32,
            information: *mut c_void,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
    }

    const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: i32 = 8;
    /// The most processors one processor group (what the call reports) can have.
    const MAX_PROCESSORS: usize = 64;

    pub fn cpu_times() -> CpuTimes {
        let mut rows = [ProcessorPerformance::default(); MAX_PROCESSORS];
        let mut returned = 0u32;
        // SAFETY: the buffer is as long as the length says; the call fills in whole rows and says how much it wrote.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                rows.as_mut_ptr().cast(),
                std::mem::size_of_val(&rows) as u32,
                &mut returned,
            )
        };
        if status < 0 {
            return CpuTimes::default();
        }
        let count = returned as usize / std::mem::size_of::<ProcessorPerformance>();
        let mut times = CpuTimes::default();
        for row in rows.iter().take(count) {
            times.idle += row.idle as f64 / 10_000.0;
            times.total += (row.user + row.kernel + row.interrupt) as f64 / 10_000.0;
        }
        times
    }

    pub fn memory_bytes() -> (f64, f64) {
        let mut status = MemoryStatusEx {
            length: std::mem::size_of::<MemoryStatusEx>() as u32,
            ..Default::default()
        };
        // SAFETY: `length` tells the call which structure this is.
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
            return (0.0, 0.0);
        }
        (status.total_phys as f64, status.avail_phys as f64)
    }
}

#[cfg(not(windows))]
mod os {
    use super::CpuTimes;

    /// The clock ticks of /proc/stat in milliseconds.
    fn tick_ms() -> f64 {
        // SAFETY: a plain question about the system.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        1000.0 / if ticks > 0 { ticks as f64 } else { 100.0 }
    }

    pub fn cpu_times() -> CpuTimes {
        let mut times = CpuTimes::default();
        // Not on macOS: there is no /proc, so CPU usage is not shown there.
        let Ok(stat) = std::fs::read_to_string("/proc/stat") else {
            return times;
        };
        let tick = tick_ms();
        for line in stat.lines() {
            // "cpu0 user nice system idle iowait irq ..."; the first line, "cpu", is their sum.
            let mut fields = line.split_whitespace();
            let is_processor = fields.next().is_some_and(|name| {
                name.strip_prefix("cpu")
                    .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
            });
            if !is_processor {
                continue;
            }
            let ticks: Vec<f64> = fields.filter_map(|field| field.parse().ok()).collect();
            let field = |index: usize| ticks.get(index).copied().unwrap_or(0.0) * tick;
            times.idle += field(3);
            times.total += field(0) + field(1) + field(2) + field(3) + field(5);
        }
        times
    }

    pub fn memory_bytes() -> (f64, f64) {
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let bytes = |name: &str| -> Option<f64> {
            let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
            let kb: f64 = line.split_whitespace().next()?.parse().ok()?;
            Some(kb * 1024.0)
        };
        let free = bytes("MemAvailable:").or_else(|| bytes("MemFree:"));
        (bytes("MemTotal:").unwrap_or(0.0), free.unwrap_or(0.0))
    }
}

pub struct PerfMonitorOptions {
    pub ps: Arc<dyn Fn() -> Arc<dyn PsRunner> + Send + Sync>,
    pub log: Logger,
    /// Reuse a GPU reading younger than this (default 2 s).
    pub gpu_max_age_ms: Option<i64>,
    /// Minimum gap between the two CPU snapshots when no earlier one exists (default 250 ms).
    pub cpu_window_ms: Option<u64>,
    /// Default 8 s.
    pub gpu_timeout_ms: Option<u64>,
}

const MIN_CPU_WINDOW_MS: i64 = 100;

#[derive(Default)]
struct PerfState {
    /// When the last CPU snapshot was taken, and it.
    last_cpu: Option<(i64, CpuTimes)>,
    /// When the GPU was read last, and what it said.
    gpu: Option<(i64, Option<f64>)>,
    gpu_in_flight: bool,
    gpu_unsupported: bool,
}

pub struct PerfMonitor {
    options: PerfMonitorOptions,
    state: Arc<Mutex<PerfState>>,
}

pub fn create_perf_monitor(options: PerfMonitorOptions) -> PerfMonitor {
    PerfMonitor {
        options,
        state: Arc::default(),
    }
}

impl PerfMonitor {
    /// Ask for the GPU usage in the background, unless that is under way.
    fn refresh_gpu(&self) {
        {
            let mut state = self.state.lock();
            if state.gpu_in_flight {
                return;
            }
            state.gpu_in_flight = true;
        }
        let ps = (self.options.ps)();
        let log = self.options.log.clone();
        let options = PsRunOptions {
            timeout_ms: Some(self.options.gpu_timeout_ms.unwrap_or(8_000)),
        };
        let state = self.state.clone();
        tokio::spawn(async move {
            let asked = ps.run(GPU_SCRIPT, Some(options));
            let value = match crate::main_process::caught(asked).await {
                Ok(raw) => {
                    let value = parse_gpu(&raw);
                    if value.is_none()
                        && !std::mem::replace(&mut state.lock().gpu_unsupported, true)
                    {
                        log.info(
                            "GPU engine counters are not available; GPU usage will not be shown",
                        );
                    }
                    value
                }
                Err(err) => {
                    log.warn(format!("GPU usage probe failed: {err}"));
                    None
                }
            };
            let mut state = state.lock();
            state.gpu = Some((now_ms(), value));
            state.gpu_in_flight = false;
        });
    }

    async fn cpu_percent(&self) -> Option<f64> {
        let now = now_ms();
        let recent = self.state.lock().last_cpu;
        let previous = match recent {
            Some((at, times)) if now - at >= MIN_CPU_WINDOW_MS => times,
            // Nothing usable to diff against: take two snapshots a short window apart.
            _ => {
                let times = sample_cpu_times();
                let window = self.options.cpu_window_ms.unwrap_or(250);
                tokio::time::sleep(Duration::from_millis(window)).await;
                times
            }
        };
        let current = sample_cpu_times();
        self.state.lock().last_cpu = Some((now_ms(), current));
        cpu_percent_between(previous, current)
    }

    pub async fn sample(&self) -> PerfSample {
        let refresh = {
            let state = self.state.lock();
            let max_age = self.options.gpu_max_age_ms.unwrap_or(2_000);
            let stale = state.gpu.is_none_or(|(at, _)| now_ms() - at > max_age);
            stale && !state.gpu_unsupported
        };
        // The GPU probe refreshes behind the cached value and never delays a sample: the first sample of a
        // session reports gpu_percent None and the panel's next poll (a second later) shows the number.
        if refresh {
            self.refresh_gpu();
        }
        let cpu_percent = self.cpu_percent().await;
        let memory = sample_memory();
        let gpu_percent = self.state.lock().gpu.and_then(|(_, value)| value);
        PerfSample {
            cpu_percent,
            memory_used_mb: Some(memory.used_mb),
            memory_total_mb: Some(memory.total_mb),
            gpu_percent,
            updated_at: now_iso(),
        }
    }
}
