// When a memory cleanup pass runs. Pure: the service gives it the clock and the memory reading and does what it
// answers. A pass is never periodic: trimmed programs page their memory back in when they are used again, so a pass
// only runs when it is worth that (a game starts, or available memory is low), and never twice in a short time.

use playout_shared::memory::MemoryPassReason;
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

/// How often available memory is sampled while the setting is on.
pub const SAMPLE_MS: i64 = 30_000;
/// A game's start is left alone for this long before its pass.
pub const SESSION_DELAY_MS: i64 = 20_000;
/// The pass after a game's start is skipped when one ran this recently.
pub const SESSION_MIN_GAP_MS: i64 = 60_000;
/// Between two passes for low memory: after the first, the second and every later pass of one low-memory episode.
/// Memory that stays low although passes run is a game that needs it, not something another pass fixes: the passes
/// get rarer instead of trimming the same background programs every few minutes.
pub const PRESSURE_COOLDOWNS_MS: &[i64] = &[3 * 60_000, 10 * 60_000, 30 * 60_000];
/// Between two passes for low memory (the first step of PRESSURE_COOLDOWNS_MS).
pub const COOLDOWN_MS: i64 = 3 * 60_000;
/// Between two passes for low memory when the last one freed almost nothing (it would not help now either).
pub const LOW_YIELD_COOLDOWN_MS: i64 = 10 * 60_000;
/// "Almost nothing".
pub const LOW_YIELD_MB: f64 = 150.0;
/// A low-memory episode is over once memory has not been low for this long: the cooldowns start short again.
pub const EPISODE_RECOVERY_MS: i64 = 10 * 60_000;
/// After a pass for low memory that could not decide what to trim (pass_skipped): not asked again for this long.
pub const SKIP_BACKOFF_MS: i64 = 2 * 60_000;
/// A pass that has not ended after this long is given up on.
pub const PASS_TIMEOUT_MS: i64 = 60_000;

const LOW_SHARE: f64 = 0.15;
const LOW_FLOOR_MB: f64 = 2048.0;
/// On small PCs the 2 GB floor would be most of the memory: never more than this share of the total.
const LOW_CAP_SHARE: f64 = 0.3;
/// On big PCs 15 % is many GB that nothing misses: never more than this.
const LOW_CAP_MB: f64 = 4096.0;
/// The whole standby cache is dropped only with less free memory than this share of the "low" line.
const STANDBY_SHARE: f64 = 0.5;

/// `Math.round`: halves go up (towards +Infinity), unlike `f64::round`.
fn js_round(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// Available memory under this is "low": 15 % of the total or 2 GB, whichever is larger, but never more than 30 % of
/// the total nor more than 4 GB (4 GB PC: 1.2 GB; 8 GB: 2 GB; 16 GB: 2.4 GB; 32 GB and above: 4 GB).
pub fn low_memory_threshold_mb(total_mb: f64) -> f64 {
    if !total_mb.is_finite() || total_mb <= 0.0 {
        return 0.0;
    }
    js_round(
        (total_mb * LOW_SHARE)
            .max(LOW_FLOOR_MB)
            .min(total_mb * LOW_CAP_SHARE)
            .min(LOW_CAP_MB),
    )
}

pub fn is_memory_low(available_mb: f64, total_mb: f64) -> bool {
    available_mb.is_finite()
        && available_mb >= 0.0
        && available_mb < low_memory_threshold_mb(total_mb)
}

/// What the planner remembers between calls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlannerState {
    /// When the last pass ended, and what it freed; None before the first.
    pub last_pass_at: Option<i64>,
    pub last_freed_mb: Option<f64>,
    /// When the pass of the game that just started is due; None when none is waiting.
    pub session_due_at: Option<i64>,
    /// When memory was last seen low; None when no low-memory episode is open.
    pub last_low_at: Option<i64>,
    /// Passes for low memory in the open episode (they lengthen the cooldown).
    pub episode_passes: u32,
    /// The whole standby cache was dropped in the open episode: not again until memory has recovered.
    pub episode_purged: bool,
    /// No pass for low memory before this (pass_skipped); None when nothing holds it back.
    pub blocked_until: Option<i64>,
}

pub const INITIAL_PLANNER_STATE: PlannerState = PlannerState {
    last_pass_at: None,
    last_freed_mb: None,
    session_due_at: None,
    last_low_at: None,
    episode_passes: 0,
    episode_purged: false,
    blocked_until: None,
};

impl Default for PlannerState {
    fn default() -> Self {
        INITIAL_PLANNER_STATE
    }
}

/// A game started: its pass is due after SESSION_DELAY_MS (replacing one still waiting).
pub fn session_started(state: PlannerState, now: i64) -> PlannerState {
    PlannerState {
        session_due_at: Some(now + SESSION_DELAY_MS),
        ..state
    }
}

/// The game ended before its pass: nothing waits any more.
pub fn session_ended(state: PlannerState) -> PlannerState {
    PlannerState {
        session_due_at: None,
        ..state
    }
}

/// What a pass was, for the cooldowns: why it ran and whether it dropped the whole standby cache.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PassOutcome {
    pub reason: Option<MemoryPassReason>,
    pub standby_purged: Option<bool>,
}

/// A pass ended (any reason, also a manual one): the cooldowns count from here. A pass for low memory counts towards
/// the open episode, so the next one waits longer.
pub fn pass_ended(
    state: PlannerState,
    now: i64,
    freed_mb: f64,
    outcome: Option<PassOutcome>,
) -> PlannerState {
    let outcome = outcome.unwrap_or_default();
    PlannerState {
        last_pass_at: Some(now),
        // `Math.max(0, freedMb)`: NaN stays NaN.
        last_freed_mb: Some(if freed_mb.is_nan() {
            f64::NAN
        } else {
            freed_mb.max(0.0)
        }),
        episode_passes: state.episode_passes
            + u32::from(outcome.reason == Some(MemoryPassReason::Pressure)),
        episode_purged: state.episode_purged || outcome.standby_purged == Some(true),
        blocked_until: None,
        ..state
    }
}

/// A pass for low memory did nothing because it could not tell what to leave alone (the game's programs or the
/// window in front were unknown): not a pass (no cooldown), but it is not tried again at every sample either.
pub fn pass_skipped(state: PlannerState, now: i64) -> PlannerState {
    PlannerState {
        blocked_until: Some(now + SKIP_BACKOFF_MS),
        ..state
    }
}

/// The cooldown after the last pass: longer with every pass for low memory in the same episode (3, 10, 30 minutes),
/// and at least LOW_YIELD_COOLDOWN_MS when the last pass freed almost nothing.
pub fn cooldown_ms(state: &PlannerState) -> i64 {
    let step =
        (state.episode_passes.saturating_sub(1) as usize).min(PRESSURE_COOLDOWNS_MS.len() - 1);
    let episode = PRESSURE_COOLDOWNS_MS
        .get(step)
        .copied()
        .unwrap_or(COOLDOWN_MS);
    match state.last_freed_mb {
        Some(freed) if freed < LOW_YIELD_MB => episode.max(LOW_YIELD_COOLDOWN_MS),
        _ => episode,
    }
}

/// Memory was read: a low reading opens or continues the episode; enough of it for long enough closes it.
fn episode_after(state: PlannerState, now: i64, low: bool) -> PlannerState {
    if low {
        return PlannerState {
            last_low_at: Some(now),
            ..state
        };
    }
    match state.last_low_at {
        Some(last_low_at) if now - last_low_at >= EPISODE_RECOVERY_MS => PlannerState {
            last_low_at: None,
            episode_passes: 0,
            episode_purged: false,
            ..state
        },
        _ => state,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlannerInput {
    pub now: i64,
    /// settings.performance.memory.enabled.
    pub enabled: bool,
    /// The PC is going to sleep, or PlayOut is quitting.
    pub paused: bool,
    /// A pass is running (passes never overlap).
    pub running: bool,
    pub available_mb: f64,
    pub total_mb: f64,
}

/// Why no pass starts now (`why` of a [`PlannerDecision`] that does not run).
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlannerWhy {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "paused")]
    Paused,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "waiting")]
    Waiting,
    #[serde(rename = "enough")]
    Enough,
    #[serde(rename = "cooldown")]
    Cooldown,
}

impl PlannerWhy {
    pub fn as_str(&self) -> &'static str {
        match self {
            PlannerWhy::Off => "off",
            PlannerWhy::Paused => "paused",
            PlannerWhy::Running => "running",
            PlannerWhy::Waiting => "waiting",
            PlannerWhy::Enough => "enough",
            PlannerWhy::Cooldown => "cooldown",
        }
    }
}

impl std::str::FromStr for PlannerWhy {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(PlannerWhy::Off),
            "paused" => Ok(PlannerWhy::Paused),
            "running" => Ok(PlannerWhy::Running),
            "waiting" => Ok(PlannerWhy::Waiting),
            "enough" => Ok(PlannerWhy::Enough),
            "cooldown" => Ok(PlannerWhy::Cooldown),
            other => Err(anyhow::anyhow!("unknown PlannerWhy: {other}")),
        }
    }
}

/// `{ run: false, why }` or `{ run: true, reason }` (the reason is never 'manual').
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannerDecision {
    Skip { why: PlannerWhy },
    Run { reason: MemoryPassReason },
}

impl PlannerDecision {
    /// The TS `decision.run`.
    pub fn run(&self) -> bool {
        matches!(self, PlannerDecision::Run { .. })
    }

    /// The reason of a pass that starts; None when none does.
    pub fn reason(&self) -> Option<MemoryPassReason> {
        match self {
            PlannerDecision::Run { reason } => Some(*reason),
            PlannerDecision::Skip { .. } => None,
        }
    }

    /// Why no pass starts; None when one does.
    pub fn why(&self) -> Option<PlannerWhy> {
        match self {
            PlannerDecision::Skip { why } => Some(*why),
            PlannerDecision::Run { .. } => None,
        }
    }
}

impl Serialize for PlannerDecision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        match self {
            PlannerDecision::Skip { why } => {
                map.serialize_entry("run", &false)?;
                map.serialize_entry("why", why)?;
            }
            PlannerDecision::Run { reason } => {
                map.serialize_entry("run", &true)?;
                map.serialize_entry("reason", reason)?;
            }
        }
        map.end()
    }
}

/// What [`plan_pass`] answers: the decision, and the state to keep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlannedPass {
    pub decision: PlannerDecision,
    pub state: PlannerState,
}

fn skip(why: PlannerWhy, state: PlannerState) -> PlannedPass {
    PlannedPass {
        decision: PlannerDecision::Skip { why },
        state,
    }
}

/// Whether a pass should start now, and the state to keep. A due session pass comes first (dropped, not postponed,
/// when it cannot run or one ran within SESSION_MIN_GAP_MS); otherwise only low memory starts one, and only after
/// the cooldown, which grows while memory stays low (cooldown_ms).
pub fn plan_pass(state: PlannerState, input: &PlannerInput) -> PlannedPass {
    let now = input.now;
    if !input.enabled {
        return skip(PlannerWhy::Off, session_ended(state));
    }
    let low = is_memory_low(input.available_mb, input.total_mb);
    let mut state = episode_after(state, now, low);
    if input.paused {
        return skip(PlannerWhy::Paused, state);
    }
    if input.running {
        return skip(PlannerWhy::Running, state);
    }
    if let Some(session_due_at) = state.session_due_at {
        if now < session_due_at {
            return skip(PlannerWhy::Waiting, state);
        }
        let next = PlannerState {
            session_due_at: None,
            ..state
        };
        let recent = state
            .last_pass_at
            .is_some_and(|last_pass_at| now - last_pass_at < SESSION_MIN_GAP_MS);
        if !recent {
            return PlannedPass {
                decision: PlannerDecision::Run {
                    reason: MemoryPassReason::Session,
                },
                state: next,
            };
        }
        state = next;
    }
    if !low {
        return skip(PlannerWhy::Enough, state);
    }
    if state
        .last_pass_at
        .is_some_and(|last_pass_at| now - last_pass_at < cooldown_ms(&state))
    {
        return skip(PlannerWhy::Cooldown, state);
    }
    if state
        .blocked_until
        .is_some_and(|blocked_until| now < blocked_until)
    {
        return skip(PlannerWhy::Cooldown, state);
    }
    PlannedPass {
        decision: PlannerDecision::Run {
            reason: MemoryPassReason::Pressure,
        },
        state,
    }
}

/// The free memory (zeroed and free pages, not "available" memory: the cache itself counts as available) under which
/// the helper also drops the whole standby cache, when the cache holds at least as much: half the "low" line, read
/// after the steps before it. Dropping the cache cannot raise available memory, it only frees pages ahead of time,
/// and the game reads its files from it: so at most once per low-memory episode, and never when the cache is small
/// (nothing to gain). 0 (never) when the total is unknown or this episode already had its purge.
pub fn standby_purge_below_mb(total_mb: f64, state: Option<&PlannerState>) -> f64 {
    if state.is_some_and(|state| state.episode_purged) {
        return 0.0;
    }
    js_round(low_memory_threshold_mb(total_mb) * STANDBY_SHARE)
}
