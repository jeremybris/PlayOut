//! GOG Galaxy install progress (grade: measured by file count, docs/research/store-accounts.md §3.4): the
//! `ProductInstall (<id>)` job in %ProgramData%\GOG.com\Galaxy\logs\GalaxyClient.log goes Scheduled -> Running ->
//! "Initializing download ... files to download <F>" -> one "Marking file ... as complete." per file -> "Writing
//! ...goggame-galaxyFileList.ini" -> "Changing installation state of product <id> from none to installed".

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use futures::FutureExt;
use playout_shared::types::InstallState;
use regex::Regex;
use tokio::sync::Mutex;

use super::log_tail::{create_log_tail, CreateLogTailOptions, LogTail};
use super::tracker::{InstallProbe, ProbeResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GalaxyPhase {
    #[default]
    None,
    Scheduled,
    Running,
    Finalizing,
    Installed,
    Uninstalled,
}

impl GalaxyPhase {
    pub const fn as_str(&self) -> &'static str {
        match self {
            GalaxyPhase::None => "none",
            GalaxyPhase::Scheduled => "scheduled",
            GalaxyPhase::Running => "running",
            GalaxyPhase::Finalizing => "finalizing",
            GalaxyPhase::Installed => "installed",
            GalaxyPhase::Uninstalled => "uninstalled",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GalaxyInstallState {
    pub phase: GalaxyPhase,
    pub files_total: i64,
    pub files_done: i64,
    /// `uncompressed size <B>` of the download, when the log said.
    pub bytes_total: i64,
    /// Log lines seen for this product (part of the fingerprint).
    pub lines: i64,
}

pub fn empty_galaxy_state() -> GalaxyInstallState {
    GalaxyInstallState::default()
}

/// The patterns of one product id.
///
/// PORT-NOTE: TS built these with `new RegExp` for every line; here they are compiled once per product id and kept
/// (compiling a pattern costs far more in the regex crate than in V8, and a probe feeds every new log line).
struct GalaxyPatterns {
    job: Regex,
    download: Regex,
    installing: Regex,
    file_list: Regex,
    installed: Regex,
    uninstalling: Regex,
}

/// Patterns of more product ids than this are not kept (a watch uses one id for its whole life).
const MAX_CACHED_PATTERNS: usize = 64;

static PATTERNS: LazyLock<parking_lot::Mutex<HashMap<String, Arc<GalaxyPatterns>>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

static FILE_COMPLETE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Marking file '.*' as complete\.").expect("FILE_COMPLETE_RE"));

/// `None` when the product id makes a pattern the regex crate refuses (too large): no line can match it then.
fn patterns_for(product_id: &str) -> Option<Arc<GalaxyPatterns>> {
    if let Some(found) = PATTERNS.lock().get(product_id) {
        return Some(found.clone());
    }
    // escapeRe: the id is matched as plain text.
    let id = regex::escape(product_id);
    let build = || -> Result<GalaxyPatterns, regex::Error> {
        Ok(GalaxyPatterns {
            job: Regex::new(&format!(
                r"ProductInstall \({id}\) id: [0-9]+ state: ([A-Za-z0-9_]+)"
            ))?,
            download: Regex::new(&format!(
                r"Initializing download for product {id} .*?files to download ([0-9]+)(?: \(uncompressed size ([0-9]+)\))?"
            ))?,
            installing: Regex::new(&format!(
                r"Storing new ProductState for product {id} => operation state: installing"
            ))?,
            file_list: Regex::new(&format!(
                r"Writing .*goggame-galaxyFileList\.ini for gameId {id}(?-u:\b)"
            ))?,
            installed: Regex::new(&format!(
                r"Changing installation state of product {id} from [A-Za-z0-9_]+ to installed"
            ))?,
            uninstalling: Regex::new(&format!(
                r"(Scheduling game {id} \({id}\) uninstallation|Changing operation state of product {id} from [A-Za-z0-9_]+ to uninstalling)"
            ))?,
        })
    };
    let built = Arc::new(build().ok()?);
    let mut cache = PATTERNS.lock();
    if cache.len() >= MAX_CACHED_PATTERNS {
        cache.clear();
    }
    cache.insert(product_id.to_string(), built.clone());
    Some(built)
}

/// `Number(digits)`.
fn js_integer(digits: &str) -> i64 {
    digits
        .parse::<i64>()
        .unwrap_or_else(|_| digits.parse::<f64>().map_or(0, |n| n as i64))
}

/// Feed one log line; returns true when it concerned this product.
pub fn apply_galaxy_log_line(state: &mut GalaxyInstallState, line: &str, product_id: &str) -> bool {
    if let Some(patterns) = patterns_for(product_id) {
        if let Some(m) = patterns.job.captures(line) {
            let job = m[1].to_lowercase();
            if job == "scheduled" {
                state.phase = GalaxyPhase::Scheduled;
            } else if job == "running" {
                if state.phase != GalaxyPhase::Finalizing {
                    state.phase = GalaxyPhase::Running;
                }
            } else if job == "completed" && state.phase != GalaxyPhase::Installed {
                state.phase = GalaxyPhase::Finalizing;
            }
            state.lines += 1;
            return true;
        }
        if let Some(m) = patterns.download.captures(line) {
            state.files_total = js_integer(&m[1]);
            if let Some(bytes) = m.get(2).filter(|bytes| !bytes.as_str().is_empty()) {
                state.bytes_total = js_integer(bytes.as_str());
            }
            if matches!(state.phase, GalaxyPhase::None | GalaxyPhase::Scheduled) {
                state.phase = GalaxyPhase::Running;
            }
            state.lines += 1;
            return true;
        }
        if patterns.installing.is_match(line) {
            if state.phase == GalaxyPhase::None {
                state.phase = GalaxyPhase::Scheduled;
            }
            state.lines += 1;
            return true;
        }
        if patterns.file_list.is_match(line) {
            state.phase = GalaxyPhase::Finalizing;
            state.lines += 1;
            return true;
        }
        if patterns.installed.is_match(line) {
            state.phase = GalaxyPhase::Installed;
            state.lines += 1;
            return true;
        }
        if patterns.uninstalling.is_match(line) {
            state.phase = GalaxyPhase::Uninstalled;
            state.lines += 1;
            return true;
        }
    }
    // Per-file lines carry no product id: they count while this product's job is the one running.
    if state.phase == GalaxyPhase::Running && FILE_COMPLETE_RE.is_match(line) {
        state.files_done += 1;
        state.lines += 1;
        return true;
    }
    false
}

pub fn progress_from_galaxy_state(state: &GalaxyInstallState) -> Option<ProbeResult> {
    let fingerprint = format!(
        "{}:{}/{}:{}",
        state.phase.as_str(),
        state.files_done,
        state.files_total,
        state.lines
    );
    match state.phase {
        GalaxyPhase::None => None,
        GalaxyPhase::Scheduled => Some(ProbeResult {
            state: Some(InstallState::Queued),
            fingerprint,
            ..Default::default()
        }),
        GalaxyPhase::Running => {
            if state.files_total > 0 {
                return Some(ProbeResult {
                    state: Some(InstallState::Downloading),
                    percent: Some(
                        (state.files_done as f64 / state.files_total as f64 * 100.0).min(99.0),
                    ),
                    // `state.bytesTotal || undefined`
                    bytes_total: (state.bytes_total != 0).then_some(state.bytes_total),
                    fingerprint,
                    ..Default::default()
                });
            }
            Some(ProbeResult {
                state: Some(InstallState::Downloading),
                fingerprint,
                ..Default::default()
            })
        }
        GalaxyPhase::Finalizing => Some(ProbeResult {
            state: Some(InstallState::Installing),
            percent: Some(99.0),
            fingerprint,
            ..Default::default()
        }),
        GalaxyPhase::Installed => Some(ProbeResult {
            state: Some(InstallState::Installing),
            percent: Some(100.0),
            complete: Some(true),
            fingerprint,
            ..Default::default()
        }),
        GalaxyPhase::Uninstalled => Some(ProbeResult {
            cancelled: Some(true),
            fingerprint,
            ..Default::default()
        }),
    }
}

#[derive(Clone, Default)]
pub struct GogProbeDeps {
    pub product_id: String,
    pub log_file: PathBuf,
    pub tail: Option<Arc<dyn LogTail>>,
}

pub fn create_gog_probe(deps: GogProbeDeps) -> InstallProbe {
    let tail = deps
        .tail
        .clone()
        .unwrap_or_else(|| create_log_tail(&deps.log_file, CreateLogTailOptions::default()));
    let product_id: Arc<str> = Arc::from(deps.product_id.as_str());
    let state = Arc::new(Mutex::new(empty_galaxy_state()));
    Arc::new(move || {
        let tail = tail.clone();
        let product_id = product_id.clone();
        let state = state.clone();
        async move {
            // One probe at a time: the lines of two reads must reach the state in order.
            let mut state = state.lock().await;
            for line in tail.read_new().await {
                apply_galaxy_log_line(&mut state, &line, &product_id);
            }
            progress_from_galaxy_state(&state)
        }
        .boxed()
    })
}
