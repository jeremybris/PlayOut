use playout_shared::memory::MemoryPassReason;

use super::planner::{
    cooldown_ms, is_memory_low, low_memory_threshold_mb, pass_ended, pass_skipped, plan_pass,
    session_ended, session_started, standby_purge_below_mb, PassOutcome, PlannerDecision,
    PlannerInput, PlannerState, PlannerWhy, COOLDOWN_MS, EPISODE_RECOVERY_MS,
    INITIAL_PLANNER_STATE, LOW_YIELD_COOLDOWN_MS, LOW_YIELD_MB, PRESSURE_COOLDOWNS_MS, SAMPLE_MS,
    SESSION_DELAY_MS, SESSION_MIN_GAP_MS, SKIP_BACKOFF_MS,
};

const T0: i64 = 1_000_000;
const GB: f64 = 1024.0;

/// 16 GB with plenty available, the setting on, nothing running.
fn input() -> PlannerInput {
    PlannerInput {
        now: T0,
        enabled: true,
        paused: false,
        running: false,
        available_mb: 8.0 * GB,
        total_mb: 16.0 * GB,
    }
}

fn input_at(now: i64) -> PlannerInput {
    PlannerInput { now, ..input() }
}

fn low() -> PlannerInput {
    PlannerInput {
        available_mb: 1500.0,
        ..input()
    }
}

fn low_at(now: i64) -> PlannerInput {
    PlannerInput { now, ..low() }
}

fn skip(why: PlannerWhy) -> PlannerDecision {
    PlannerDecision::Skip { why }
}

fn run(reason: MemoryPassReason) -> PlannerDecision {
    PlannerDecision::Run { reason }
}

fn outcome(reason: MemoryPassReason, standby_purged: Option<bool>) -> Option<PassOutcome> {
    Some(PassOutcome {
        reason: Some(reason),
        standby_purged,
    })
}

// low memory threshold

#[test]
fn is_15_percent_of_the_total_or_2_gb_whichever_is_larger_capped_at_30_percent_on_small_pcs_and_at_4_gb(
) {
    assert_eq!(low_memory_threshold_mb(4.0 * GB), 1229.0);
    assert_eq!(low_memory_threshold_mb(8.0 * GB), 2048.0);
    assert_eq!(low_memory_threshold_mb(16.0 * GB), 2458.0);
    assert_eq!(low_memory_threshold_mb(24.0 * GB), 3686.0);
    // 15 % of a big PC is many GB nothing misses: 9.5 GB available of 64 GB is not memory pressure.
    assert_eq!(low_memory_threshold_mb(32.0 * GB), 4096.0);
    assert_eq!(low_memory_threshold_mb(64.0 * GB), 4096.0);
    assert_eq!(low_memory_threshold_mb(128.0 * GB), 4096.0);
    assert!(!is_memory_low(9.5 * GB, 64.0 * GB));
    assert!(is_memory_low(4095.0, 128.0 * GB));
    assert_eq!(low_memory_threshold_mb(0.0), 0.0);
    assert_eq!(low_memory_threshold_mb(f64::NAN), 0.0);
}

#[test]
fn calls_memory_low_only_under_the_threshold() {
    assert!(is_memory_low(2457.0, 16.0 * GB));
    assert!(!is_memory_low(2458.0, 16.0 * GB));
    assert!(!is_memory_low(f64::NAN, 16.0 * GB));
    assert!(!is_memory_low(100.0, 0.0));
}

#[test]
fn asks_for_the_full_standby_purge_under_a_lower_line_of_its_own_once_per_low_memory_episode() {
    assert_eq!(standby_purge_below_mb(8.0 * GB, None), 1024.0);
    assert_eq!(standby_purge_below_mb(16.0 * GB, None), 1229.0);
    assert_eq!(standby_purge_below_mb(64.0 * GB, None), 2048.0);
    assert_eq!(standby_purge_below_mb(128.0 * GB, None), 2048.0);
    assert_eq!(standby_purge_below_mb(0.0, None), 0.0);
    for total in [8.0, 16.0, 64.0].map(|g| g * GB) {
        assert!(standby_purge_below_mb(total, None) < low_memory_threshold_mb(total));
    }

    let mut state = plan_pass(INITIAL_PLANNER_STATE, &low()).state;
    assert_eq!(standby_purge_below_mb(16.0 * GB, Some(&state)), 1229.0);
    // A pass that did not purge leaves the purge available; one that did uses it up.
    state = pass_ended(
        state,
        T0,
        300.0,
        outcome(MemoryPassReason::Pressure, Some(false)),
    );
    assert_eq!(standby_purge_below_mb(16.0 * GB, Some(&state)), 1229.0);
    state = pass_ended(
        state,
        T0 + COOLDOWN_MS,
        300.0,
        outcome(MemoryPassReason::Pressure, Some(true)),
    );
    assert_eq!(standby_purge_below_mb(16.0 * GB, Some(&state)), 0.0);
    state = pass_ended(
        state,
        T0 + 20 * 60_000,
        300.0,
        outcome(MemoryPassReason::Pressure, None),
    );
    assert_eq!(standby_purge_below_mb(16.0 * GB, Some(&state)), 0.0);
    // Memory recovered for long enough: a new episode may purge again.
    let calm = T0 + 20 * 60_000 + EPISODE_RECOVERY_MS;
    state = plan_pass(state, &low_at(T0 + 20 * 60_000)).state;
    state = plan_pass(state, &input_at(calm - 1)).state;
    assert_eq!(standby_purge_below_mb(16.0 * GB, Some(&state)), 0.0);
    state = plan_pass(state, &input_at(calm)).state;
    assert!(!state.episode_purged);
    assert_eq!(state.episode_passes, 0);
    assert_eq!(state.last_low_at, None);
    assert_eq!(standby_purge_below_mb(16.0 * GB, Some(&state)), 1229.0);
}

// planPass

#[test]
fn never_runs_with_the_setting_off_and_forgets_a_waiting_game_start() {
    let waiting = session_started(INITIAL_PLANNER_STATE, T0);
    let r = plan_pass(
        waiting,
        &PlannerInput {
            enabled: false,
            now: T0 + SESSION_DELAY_MS,
            ..low()
        },
    );
    assert_eq!(r.decision, skip(PlannerWhy::Off));
    assert_eq!(r.state.session_due_at, None);
}

#[test]
fn never_runs_on_a_timer_alone_with_enough_memory_nothing_happens_however_long_ago_the_last_pass_was(
) {
    let state = pass_ended(INITIAL_PLANNER_STATE, T0, 900.0, None);
    for later in [COOLDOWN_MS, LOW_YIELD_COOLDOWN_MS, 24 * 3_600_000] {
        assert_eq!(
            plan_pass(state, &input_at(T0 + later)).decision,
            skip(PlannerWhy::Enough)
        );
    }
}

#[test]
fn runs_for_low_memory_then_not_again_before_the_cooldown() {
    let first = plan_pass(INITIAL_PLANNER_STATE, &low());
    assert_eq!(first.decision, run(MemoryPassReason::Pressure));
    let after = pass_ended(first.state, T0 + 2_000, 900.0, None);
    assert_eq!(
        plan_pass(after, &low_at(T0 + 2_000 + COOLDOWN_MS - 1)).decision,
        skip(PlannerWhy::Cooldown)
    );
    assert_eq!(
        plan_pass(after, &low_at(T0 + 2_000 + COOLDOWN_MS)).decision,
        run(MemoryPassReason::Pressure)
    );
}

#[test]
fn waits_much_longer_after_a_pass_that_freed_almost_nothing_so_it_never_thrashes() {
    let poor = pass_ended(INITIAL_PLANNER_STATE, T0, LOW_YIELD_MB - 1.0, None);
    assert_eq!(cooldown_ms(&poor), LOW_YIELD_COOLDOWN_MS);
    assert_eq!(
        plan_pass(poor, &low_at(T0 + COOLDOWN_MS)).decision,
        skip(PlannerWhy::Cooldown)
    );
    assert!(plan_pass(poor, &low_at(T0 + LOW_YIELD_COOLDOWN_MS))
        .decision
        .run());
    assert_eq!(
        cooldown_ms(&pass_ended(INITIAL_PLANNER_STATE, T0, LOW_YIELD_MB, None)),
        COOLDOWN_MS
    );
    // A negative reading (memory went down during the pass) counts as nothing freed.
    assert_eq!(
        pass_ended(INITIAL_PLANNER_STATE, T0, -300.0, None).last_freed_mb,
        Some(0.0)
    );
}

/// The 30 s sampler over `minutes`, with available memory from `available_at`; every pass takes 2 s and frees
/// `freed_mb`. Returns when each pass for low memory started, in minutes from the start.
fn simulate(minutes: i64, available_at: impl Fn(f64) -> f64, freed_mb: f64) -> Vec<f64> {
    let mut state = INITIAL_PLANNER_STATE;
    let mut starts: Vec<f64> = Vec::new();
    let mut t = 0;
    while t <= minutes * 60_000 {
        let r = plan_pass(
            state,
            &PlannerInput {
                now: T0 + t,
                available_mb: available_at(t as f64 / 60_000.0),
                ..input()
            },
        );
        state = r.state;
        if r.decision.run() {
            assert_eq!(r.decision.reason(), Some(MemoryPassReason::Pressure));
            starts.push(t as f64 / 60_000.0);
            state = pass_ended(
                state,
                T0 + t + 2_000,
                freed_mb,
                outcome(MemoryPassReason::Pressure, None),
            );
        }
        t += SAMPLE_MS;
    }
    starts
}

fn gaps_of(starts: &[f64]) -> Vec<i64> {
    starts
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).floor() as i64)
        .collect()
}

#[test]
fn backs_off_while_memory_stays_low_although_every_pass_frees_something_3_10_then_30_minutes() {
    // Background apps page back in between passes, so each pass "frees" 300 MB and memory is low again.
    let starts = simulate(120, |_| 1500.0, 300.0);
    let gaps = gaps_of(&starts);
    assert_eq!(starts[0], 0.0);
    assert_eq!(gaps, vec![3, 10, 30, 30, 30]);
    assert_eq!(
        PRESSURE_COOLDOWNS_MS,
        &[3 * 60_000, 10 * 60_000, 30 * 60_000]
    );
}

#[test]
fn backs_off_as_well_when_each_pass_lifts_memory_over_the_line_for_a_moment() {
    // Enough for the first minute after every third minute, low otherwise: the episode never ends.
    let starts = simulate(
        60,
        |minute| if minute % 3.0 < 1.0 { 3000.0 } else { 1500.0 },
        1500.0,
    );
    let gaps = gaps_of(&starts);
    assert_eq!(gaps.len(), 3);
    assert!(gaps[0] >= 3);
    assert!(gaps[1] >= 10);
    assert!(gaps[2] >= 30);
}

#[test]
fn starts_with_the_short_cooldown_again_once_memory_has_recovered_for_a_while() {
    let mut state = INITIAL_PLANNER_STATE;
    let mut now = T0;
    for _ in 0..3 {
        state = plan_pass(state, &low_at(now)).state;
        state = pass_ended(state, now, 300.0, outcome(MemoryPassReason::Pressure, None));
        now += cooldown_ms(&state);
    }
    assert_eq!(cooldown_ms(&state), 30 * 60_000);
    // Still low at the end of that cooldown, then not low, but not for long enough yet: the episode is still open.
    state = plan_pass(state, &low_at(now - 1)).state;
    assert_eq!(state.last_low_at, Some(now - 1));
    state = plan_pass(state, &input_at(now)).state;
    state = plan_pass(state, &input_at(now + EPISODE_RECOVERY_MS - 2)).state;
    assert_eq!(cooldown_ms(&state), 30 * 60_000);
    state = plan_pass(state, &input_at(now + EPISODE_RECOVERY_MS)).state;
    assert_eq!(state.episode_passes, 0);
    assert_eq!(cooldown_ms(&state), COOLDOWN_MS);
    // The button's and a game start's passes do not count as passes for low memory.
    let manual = pass_ended(
        pass_ended(
            INITIAL_PLANNER_STATE,
            T0,
            300.0,
            outcome(MemoryPassReason::Manual, None),
        ),
        T0,
        300.0,
        outcome(MemoryPassReason::Session, None),
    );
    assert_eq!(manual.episode_passes, 0);
    assert_eq!(cooldown_ms(&manual), COOLDOWN_MS);
    // A pass that freed almost nothing never shortens a longer episode cooldown.
    assert_eq!(
        cooldown_ms(&PlannerState {
            episode_passes: 5,
            last_freed_mb: Some(0.0),
            ..state
        }),
        30 * 60_000
    );
    assert_eq!(
        cooldown_ms(&PlannerState {
            episode_passes: 1,
            last_freed_mb: Some(0.0),
            ..state
        }),
        LOW_YIELD_COOLDOWN_MS
    );
}

#[test]
fn does_not_ask_again_at_every_sample_after_a_pass_that_could_not_decide_what_to_trim() {
    let skipped = pass_skipped(INITIAL_PLANNER_STATE, T0);
    // Not a pass: no cooldown is recorded, only the short wait.
    assert_eq!(skipped.last_pass_at, None);
    for later in [SAMPLE_MS, 2 * SAMPLE_MS, SKIP_BACKOFF_MS - 1] {
        assert_eq!(
            plan_pass(skipped, &low_at(T0 + later)).decision,
            skip(PlannerWhy::Cooldown)
        );
    }
    assert_eq!(
        plan_pass(skipped, &low_at(T0 + SKIP_BACKOFF_MS)).decision,
        run(MemoryPassReason::Pressure)
    );
    // A game's own pass is not held back by it, and a pass that ran clears it.
    let due = session_started(skipped, T0 - SESSION_DELAY_MS);
    assert_eq!(
        plan_pass(due, &low_at(T0 + 1)).decision,
        run(MemoryPassReason::Session)
    );
    assert_eq!(pass_ended(skipped, T0 + 5, 300.0, None).blocked_until, None);
}

#[test]
fn runs_one_pass_after_a_game_starts_once_the_delay_has_passed_with_enough_memory_too() {
    let state = session_started(INITIAL_PLANNER_STATE, T0);
    assert_eq!(state.session_due_at, Some(T0 + SESSION_DELAY_MS));
    let early = plan_pass(state, &low_at(T0 + SESSION_DELAY_MS - 1));
    // Not even for low memory: the launch itself is left alone.
    assert_eq!(early.decision, skip(PlannerWhy::Waiting));
    let due = plan_pass(early.state, &input_at(T0 + SESSION_DELAY_MS));
    assert_eq!(due.decision, run(MemoryPassReason::Session));
    assert_eq!(due.state.session_due_at, None);
    // One pass only.
    assert_eq!(
        plan_pass(due.state, &input_at(T0 + SESSION_DELAY_MS + 1)).decision,
        skip(PlannerWhy::Enough)
    );
}

#[test]
fn drops_the_game_start_pass_when_one_just_ran_or_the_game_ended_first() {
    let just_ran = session_started(pass_ended(INITIAL_PLANNER_STATE, T0, 900.0, None), T0);
    let r = plan_pass(just_ran, &input_at(T0 + SESSION_DELAY_MS));
    assert!(SESSION_DELAY_MS < SESSION_MIN_GAP_MS);
    assert_eq!(r.decision, skip(PlannerWhy::Enough));
    assert_eq!(r.state.session_due_at, None);

    let ended = session_ended(session_started(INITIAL_PLANNER_STATE, T0));
    assert_eq!(ended.session_due_at, None);
    assert_eq!(
        plan_pass(ended, &input_at(T0 + SESSION_DELAY_MS)).decision,
        skip(PlannerWhy::Enough)
    );
    assert_eq!(session_ended(INITIAL_PLANNER_STATE), INITIAL_PLANNER_STATE);
}

#[test]
fn never_overlaps_a_running_pass_and_never_runs_while_paused_a_due_game_pass_waits() {
    let due = PlannerState {
        session_due_at: Some(T0),
        ..INITIAL_PLANNER_STATE
    };
    for (paused, running, why) in [
        (false, true, PlannerWhy::Running),
        (true, false, PlannerWhy::Paused),
        (true, true, PlannerWhy::Paused),
    ] {
        let r = plan_pass(
            due,
            &PlannerInput {
                paused,
                running,
                ..low_at(T0 + 5)
            },
        );
        assert_eq!(r.decision, skip(why));
        assert_eq!(r.state.session_due_at, Some(T0));
    }
    assert_eq!(
        plan_pass(due, &low_at(T0 + 5)).decision,
        run(MemoryPassReason::Session)
    );
}
