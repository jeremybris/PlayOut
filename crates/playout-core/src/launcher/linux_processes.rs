//! The process list on Linux, read from /proc (the Windows side asks CIM through PowerShell: process_monitor.rs).
//! A game started through Wine or Proton runs as `wine64-preloader` (or the `wine` loader) whatever the game is, so
//! for those processes the name and path come from the command line instead: Wine puts the Windows path of the
//! program first (`Z:\home\me\Games\Foo\Foo.exe`), and drive Z: is the Linux root, so the path maps back to the
//! game's real folder and "is a process running from the install folder" works for Proton games too.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use regex::Regex;

use super::process_monitor::{ProcessMonitorIo, RawCimProcess};

static WINE_LOADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(wine(64)?(-preloader)?|wine-preloader|wine64-preloader)$").expect("static regex")
});
static WINE_DRIVE_Z: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[zZ]:[\\/](.*)$").expect("static regex"));
static EXE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.exe$").expect("static regex"));
static DRIVE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z]:[\\/]").expect("static regex"));
static DELETED_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" \(deleted\)$").expect("static regex"));
static BOOT_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^btime\s+(\d+)").expect("static regex"));
static ALL_DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+$").expect("static regex"));

/// `Z:\home\me\Game\Game.exe` -> `/home/me/Game/Game.exe`; None for other drives (inside the prefix: no real path).
pub fn wine_path_to_linux(windows_path: &str) -> Option<String> {
    let m = WINE_DRIVE_Z.captures(windows_path)?;
    Some(format!("/{}", m[1].replace('\\', "/")))
}

/// What [`parse_proc_stat`] reads from a stat line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcStat {
    pub ppid: i64,
    pub start_ticks: f64,
}

/// JavaScript's `Number(text)` for one whitespace-separated field (`None` = `undefined`, which is NaN).
fn js_number(field: Option<&str>) -> f64 {
    let Some(text) = field else {
        return f64::NAN;
    };
    let text = text.trim();
    if text.is_empty() {
        return 0.0;
    }
    let radix = |digits: &str, radix: u32| -> f64 {
        if digits.is_empty() {
            return f64::NAN;
        }
        match u64::from_str_radix(digits, radix) {
            Ok(value) => value as f64,
            Err(_) => f64::NAN,
        }
    };
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return radix(hex, 16);
    }
    if let Some(octal) = text.strip_prefix("0o").or_else(|| text.strip_prefix("0O")) {
        return radix(octal, 8);
    }
    if let Some(binary) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
        return radix(binary, 2);
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust also reads "inf", "nan" and "infinity", which JavaScript does not: only digits, a sign, a dot and an
    // exponent may be left here.
    if !text
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// The fields of /proc/<pid>/stat that are needed; the command name is in parentheses and may contain anything.
pub fn parse_proc_stat(text: &str) -> Option<ProcStat> {
    let close = text.rfind(')')?;
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // After the name: state(0) ppid(1) ... starttime is field 22 of the line, index 19 here.
    let ppid = js_number(rest.get(1).copied());
    let start_ticks = js_number(rest.get(19).copied());
    if !ppid.is_finite() || ppid.fract() != 0.0 {
        return None;
    }
    Some(ProcStat {
        ppid: ppid as i64,
        start_ticks: if start_ticks.is_finite() {
            start_ticks
        } else {
            0.0
        },
    })
}

/// Where the process list is read from (/proc; a fake in tests). Nothing here fails: an unreadable folder is empty,
/// an unreadable file or link is `None`.
#[async_trait]
pub trait LinuxProcSource: Send + Sync {
    async fn read_dir(&self, path: &str) -> Vec<String>;
    async fn read_text(&self, path: &str) -> Option<String>;
    async fn read_link(&self, path: &str) -> Option<String>;
}

/// The real /proc.
struct DefaultSource;

#[async_trait]
impl LinuxProcSource for DefaultSource {
    async fn read_dir(&self, path: &str) -> Vec<String> {
        let mut names = Vec::new();
        let Ok(mut entries) = tokio::fs::read_dir(path).await else {
            return names;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names
    }

    async fn read_text(&self, path: &str) -> Option<String> {
        let bytes = tokio::fs::read(path).await.ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn read_link(&self, path: &str) -> Option<String> {
        let target = tokio::fs::read_link(path).await.ok()?;
        Some(target.to_string_lossy().into_owned())
    }
}

fn default_source() -> Arc<dyn LinuxProcSource> {
    Arc::new(DefaultSource)
}

/// Kernel clock ticks per second (USER_HZ); 100 on every Linux architecture PlayOut ships for.
const TICKS_PER_SECOND: f64 = 100.0;

async fn boot_time_ms(source: &dyn LinuxProcSource) -> Option<i64> {
    let stat = source.read_text("/proc/stat").await?;
    let m = BOOT_TIME.captures(&stat)?;
    let seconds: i64 = m[1].parse().ok()?;
    seconds.checked_mul(1000)
}

/// What is after the last of `separators` in a path (the whole text when it has none).
fn after_last_separator(text: &str, separators: &[char]) -> String {
    match text.rfind(separators) {
        Some(at) => text[at + 1..].to_string(),
        None => text.to_string(),
    }
}

async fn read_process(
    source: &dyn LinuxProcSource,
    pid: i64,
    boot_ms: Option<i64>,
) -> Option<RawCimProcess> {
    let stat_text = source
        .read_text(&format!("/proc/{pid}/stat"))
        .await
        .unwrap_or_default();
    let stat = parse_proc_stat(&stat_text)?;
    let comm = source
        .read_text(&format!("/proc/{pid}/comm"))
        .await
        .unwrap_or_default()
        .trim()
        .to_string();
    // Unreadable for other users' processes and gone for kernel threads: those keep a name and no path.
    let mut path = source.read_link(&format!("/proc/{pid}/exe")).await;
    if let Some(found) = path.as_mut().filter(|found| !found.is_empty()) {
        *found = DELETED_SUFFIX.replace(found, "").into_owned();
    }
    let mut name = match path.as_deref().filter(|found| !found.is_empty()) {
        Some(found) => after_last_separator(found, &['/']),
        None => comm.clone(),
    };
    if WINE_LOADER.is_match(&name) || EXE_SUFFIX.is_match(&comm) {
        let cmdline = source
            .read_text(&format!("/proc/{pid}/cmdline"))
            .await
            .unwrap_or_default();
        let first = cmdline.split('\0').next().unwrap_or_default();
        if EXE_SUFFIX.is_match(first) || DRIVE_PATH.is_match(first) {
            let real = wine_path_to_linux(first);
            let program = after_last_separator(first, &['\\', '/']);
            if !program.is_empty() {
                name = program;
            }
            // A program inside the prefix (C:\…) has no path of its own on Linux: only its name is known.
            path = real;
        }
    }
    let created = match boot_ms {
        Some(boot_ms) if stat.start_ticks > 0.0 => {
            // Math.round.
            let ms = boot_ms as f64 + (stat.start_ticks / TICKS_PER_SECOND) * 1000.0;
            Some((ms + 0.5).floor() as i64)
        }
        _ => None,
    };
    Some(RawCimProcess {
        process_id: pid as _,
        parent_process_id: Some(stat.ppid as _),
        name: Some(name),
        executable_path: path,
        // Windows' session 0 holds services, which never count as a game; Linux has no such split.
        session_id: Some(1),
        created: created.map(|ms| ms as _),
    })
}

/// Every process of /proc as the rows the process monitor parses (parse_cim_rows). `None`: the real /proc.
pub async fn list_linux_processes(source: Option<Arc<dyn LinuxProcSource>>) -> Vec<RawCimProcess> {
    let source = source.unwrap_or_else(default_source);
    let source: &dyn LinuxProcSource = source.as_ref();
    let boot_ms = boot_time_ms(source).await;
    let pids: Vec<i64> = source
        .read_dir("/proc")
        .await
        .iter()
        .filter(|name| ALL_DIGITS.is_match(name))
        .filter_map(|name| name.parse::<i64>().ok())
        .collect();
    let rows = futures::future::join_all(
        pids.into_iter()
            .map(|pid| read_process(source, pid, boot_ms)),
    )
    .await;
    rows.into_iter().flatten().collect()
}

/// The process monitor's IO on Linux: /proc for both the full list and the names-only fallback.
pub struct LinuxProcessIo {
    source: Arc<dyn LinuxProcSource>,
}

#[async_trait]
impl ProcessMonitorIo for LinuxProcessIo {
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>> {
        Ok(Some(list_linux_processes(Some(self.source.clone())).await))
    }

    async fn run_tasklist(&self) -> anyhow::Result<String> {
        // The names-only fallback of Windows (tasklist's CSV): the same rows in that format.
        let rows = list_linux_processes(Some(self.source.clone())).await;
        Ok(rows
            .iter()
            .map(|r| {
                format!(
                    "\"{}\",\"{}\",\"Console\",\"1\",\"0 K\"",
                    r.name.as_deref().unwrap_or_default(),
                    r.process_id
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

/// The process monitor's IO on Linux (`None`: the real /proc).
pub fn create_linux_process_io(source: Option<Arc<dyn LinuxProcSource>>) -> LinuxProcessIo {
    LinuxProcessIo {
        source: source.unwrap_or_else(default_source),
    }
}
