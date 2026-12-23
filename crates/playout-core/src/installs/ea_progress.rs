//! EA app install progress (grade: measured, docs/research/store-accounts.md §6.4): %LOCALAPPDATA%\Electronic
//! Arts\EA Desktop\Logs\EADesktopVerbose.log carries one `getDownloadProgress` line per second (bytes, rate, ETA),
//! the `sendInstallStatus` JSON with QUEUED / ACTIVE / INSTALLED, and `installedStatus=[Installed]` at the end. The
//! UI uses the storefront offer while the service renames the job to the legacy offer, so slug and software id
//! match too.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use futures::FutureExt;
use playout_shared::types::InstallState;
use regex::Regex;
use tokio::sync::Mutex;

use super::log_tail::{create_log_tail, CreateLogTailOptions, LogTail};
use super::tracker::{InstallProbe, ProbeResult};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EaInstallIds {
    /// Legacy offer id (`Origin.OFR.50.0001139`).
    pub offer_id: Option<String>,
    /// `product.gameSlug` / `baseSlug`.
    pub slug: Option<String>,
    pub software_id: Option<String>,
    pub content_id: Option<String>,
}

/// `EaInstallState.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EaInstallStatus {
    #[default]
    None,
    Queued,
    Active,
    Installed,
    Cancelled,
}

impl EaInstallStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            EaInstallStatus::None => "none",
            EaInstallStatus::Queued => "queued",
            EaInstallStatus::Active => "active",
            EaInstallStatus::Installed => "installed",
            EaInstallStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EaInstallState {
    pub status: EaInstallStatus,
    pub bytes_done: i64,
    /// Estimated from rate and time remaining; 0 when unknown.
    pub bytes_total: i64,
    pub lines: i64,
}

pub fn empty_ea_state() -> EaInstallState {
    EaInstallState::default()
}

fn mentions(line: &str, ids: &EaInstallIds) -> bool {
    let lower = line.to_lowercase();
    [&ids.offer_id, &ids.slug, &ids.software_id, &ids.content_id]
        .into_iter()
        .flatten()
        // `k.length > 2`: UTF-16 units.
        .filter(|key| key.encode_utf16().count() > 2)
        .any(|key| lower.contains(&key.to_lowercase()))
}

static PROGRESS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"received download progress downloaded = \[([0-9]+)\], Kb/s = \[([0-9.]+)\], timeRemaining = \[([0-9.]+)\], offer = \[([^\]]+)\]",
    )
    .expect("PROGRESS_RE")
});
static STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""installStatusString"\s*:\s*"([A-Za-z0-9_]+)""#).expect("STATUS_RE")
});
static INSTALLED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"installedStatus=\[([A-Za-z0-9_]+)\]").expect("INSTALLED_RE"));

/// JavaScript's `Number(text)` for a run of digits and dots: NaN when it is not one number ("1.2.3", ".").
fn js_number(text: &str) -> f64 {
    if !text.bytes().any(|b| b.is_ascii_digit()) {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// Feed one log line; returns true when it concerned this install.
pub fn apply_ea_log_line(state: &mut EaInstallState, line: &str, ids: &EaInstallIds) -> bool {
    if !mentions(line, ids) {
        return false;
    }
    if let Some(m) = PROGRESS_RE.captures(line) {
        let done = js_number(&m[1]);
        let rate = js_number(&m[2]) * 1000.0;
        let remaining = js_number(&m[3]);
        state.bytes_done = done as i64;
        if rate > 0.0 && remaining > 0.0 {
            // Math.round: halves go up.
            let estimate = (done + rate * remaining + 0.5).floor() as i64;
            state.bytes_total = state.bytes_total.max(estimate);
        }
        if state.status != EaInstallStatus::Installed {
            state.status = EaInstallStatus::Active;
        }
        state.lines += 1;
        return true;
    }
    if let Some(m) = INSTALLED_RE.captures(line) {
        let value = m[1].to_lowercase();
        match value.as_str() {
            "installed" => state.status = EaInstallStatus::Installed,
            "queued" => state.status = EaInstallStatus::Queued,
            "active" => state.status = EaInstallStatus::Active,
            "notinstalled" if state.status != EaInstallStatus::None => {
                state.status = EaInstallStatus::Cancelled
            }
            _ => {}
        }
        state.lines += 1;
        return true;
    }
    if let Some(m) = STATUS_RE.captures(line) {
        let value = m[1].to_uppercase();
        match value.as_str() {
            "QUEUED" => state.status = EaInstallStatus::Queued,
            "ACTIVE" => state.status = EaInstallStatus::Active,
            "INSTALLED" => state.status = EaInstallStatus::Installed,
            _ => {}
        }
        state.lines += 1;
        return true;
    }
    false
}

pub fn progress_from_ea_state(state: &EaInstallState) -> Option<ProbeResult> {
    let fingerprint = format!(
        "{}:{}:{}",
        state.status.as_str(),
        state.bytes_done,
        state.lines
    );
    match state.status {
        EaInstallStatus::None => None,
        EaInstallStatus::Queued => Some(ProbeResult {
            state: Some(InstallState::Queued),
            fingerprint,
            ..Default::default()
        }),
        EaInstallStatus::Active => {
            let mut result = ProbeResult {
                state: Some(InstallState::Downloading),
                fingerprint,
                ..Default::default()
            };
            if state.bytes_done > 0 {
                result.bytes_done = Some(state.bytes_done);
            }
            if state.bytes_total > state.bytes_done {
                result.bytes_total = Some(state.bytes_total);
                result.percent =
                    Some((state.bytes_done as f64 / state.bytes_total as f64 * 100.0).min(99.0));
            }
            Some(result)
        }
        EaInstallStatus::Installed => Some(ProbeResult {
            state: Some(InstallState::Installing),
            percent: Some(100.0),
            complete: Some(true),
            fingerprint,
            ..Default::default()
        }),
        EaInstallStatus::Cancelled => Some(ProbeResult {
            cancelled: Some(true),
            fingerprint,
            ..Default::default()
        }),
    }
}

#[derive(Clone, Default)]
pub struct EaProbeDeps {
    pub ids: EaInstallIds,
    pub log_file: PathBuf,
    pub tail: Option<Arc<dyn LogTail>>,
}

pub fn create_ea_probe(deps: EaProbeDeps) -> InstallProbe {
    let tail = deps
        .tail
        .clone()
        .unwrap_or_else(|| create_log_tail(&deps.log_file, CreateLogTailOptions::default()));
    let ids = Arc::new(deps.ids);
    let state = Arc::new(Mutex::new(empty_ea_state()));
    Arc::new(move || {
        let tail = tail.clone();
        let ids = ids.clone();
        let state = state.clone();
        async move {
            // One probe at a time: the lines of two reads must reach the state in order.
            let mut state = state.lock().await;
            for line in tail.read_new().await {
                apply_ea_log_line(&mut state, &line, &ids);
            }
            progress_from_ea_state(&state)
        }
        .boxed()
    })
}
