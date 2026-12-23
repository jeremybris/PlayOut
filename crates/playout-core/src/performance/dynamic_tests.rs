use playout_shared::overlay::DynamicTdpStatusState as Phase;

use super::dynamic::{
    boost_for, create_dynamic_state, deadband, dynamic_limits, dynamic_step, middle_watts,
    BoostConfig, DynamicCeiling, DynamicClimb, DynamicConfig, DynamicPlateau, DynamicState,
    DynamicUserLimits, DynamicWrite, WattsLimits, DYNAMIC_DEFAULTS,
};

const RANGE: WattsLimits = WattsLimits {
    min: 5.0,
    max: 30.0,
};

fn cfg() -> DynamicConfig {
    DYNAMIC_DEFAULTS.config(60.0, RANGE, 30.0)
}

struct Run {
    state: DynamicState,
    writes: Vec<f64>,
    end: i64,
}

/// Runs ticks once a second from `start`, feeding fps(watts) each time; returns the last state and the writes.
fn run(
    state: DynamicState,
    fps: impl Fn(f64) -> Option<f64>,
    seconds: i64,
    c: &DynamicConfig,
    start: i64,
) -> Run {
    let mut writes = Vec::new();
    let mut s = state;
    let mut t = start;
    for _ in 0..seconds {
        let r = dynamic_step(&s, fps(s.watts), t, c);
        s = r.state;
        if let Some(w) = r.write {
            writes.push(w.watts);
        }
        t += 1_000;
    }
    Run {
        state: s,
        writes,
        end: t,
    }
}

fn max_of(values: &[f64]) -> f64 {
    values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
}

fn user(min_watts: Option<f64>, max_watts: Option<f64>) -> DynamicUserLimits {
    DynamicUserLimits {
        min_watts,
        max_watts,
    }
}

// --- dynamic TDP limits ---

#[test]
fn narrows_the_pc_range_with_the_user_floor_and_ceiling_and_stays_inside_it() {
    assert_eq!(dynamic_limits(&RANGE, &user(None, None)), RANGE);
    assert_eq!(
        dynamic_limits(&RANGE, &user(Some(8.0), Some(20.0))),
        WattsLimits {
            min: 8.0,
            max: 20.0
        }
    );
    assert_eq!(dynamic_limits(&RANGE, &user(Some(3.0), Some(90.0))), RANGE);
    // A floor above the ceiling wins.
    assert_eq!(
        dynamic_limits(&RANGE, &user(Some(25.0), Some(10.0))),
        WattsLimits {
            min: 25.0,
            max: 25.0
        }
    );
    assert_eq!(middle_watts(&RANGE), 18.0);
    let boost = BoostConfig {
        boost_max: 30.0,
        boost_margin: 5.0,
    };
    assert_eq!(boost_for(20.0, &boost), 25.0);
    assert_eq!(boost_for(28.0, &boost), 30.0);
    assert_eq!(boost_for(30.0, &boost), 30.0);
    assert_eq!(deadband(60.0), 3.0);
    assert_eq!(deadband(30.0), 2.0);
}

// --- dynamic TDP step ---

#[test]
fn writes_the_start_value_on_the_first_tick_the_middle_or_the_value_given_with_boost() {
    let r = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, None),
        None,
        0,
        &cfg(),
    );
    assert_eq!(
        r.write,
        Some(DynamicWrite {
            watts: 18.0,
            boost_watts: 23.0
        })
    );
    assert_eq!(r.state.phase, Phase::Measuring);
    let given = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(12.0)),
        Some(60.0),
        0,
        &cfg(),
    );
    assert_eq!(given.write.map(|w| w.watts), Some(12.0));
}

#[test]
fn raises_in_proportion_to_the_shortfall_at_most_5_w_then_waits_for_the_frames_to_follow() {
    // The start value goes in at 0 s; judging starts once it settled (3 s).
    let mut s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(10.0)),
        Some(30.0),
        0,
        &cfg(),
    )
    .state;
    assert_eq!(
        dynamic_step(&s, Some(30.0), 2_000, &cfg()).state.phase,
        Phase::Settling
    );
    // Half the target: the full 5 W.
    let r = dynamic_step(&s, Some(30.0), 3_000, &cfg());
    assert_eq!(
        r.write,
        Some(DynamicWrite {
            watts: 15.0,
            boost_watts: 20.0
        })
    );
    assert_eq!(r.state.phase, Phase::Raising);
    s = r.state;
    // Settling: no change for ~3 s even though the frames are still short.
    for t in [4_000, 5_000, 5_900] {
        let x = dynamic_step(&s, Some(30.0), t, &cfg());
        assert_eq!(x.write, None);
        assert_eq!(x.state.phase, Phase::Settling);
        s = x.state;
    }
    assert_eq!(
        dynamic_step(&s, Some(30.0), 6_000, &cfg())
            .write
            .map(|w| w.watts),
        Some(20.0)
    );

    // A small shortfall (4 fps): 2 W.
    let near = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(10.0)),
        Some(56.0),
        0,
        &cfg(),
    )
    .state;
    assert_eq!(
        dynamic_step(&near, Some(56.0), 3_000, &cfg())
            .write
            .map(|w| w.watts),
        Some(12.0)
    );
}

#[test]
fn lowers_1_w_at_a_time_above_the_target_and_holds_inside_the_deadband() {
    let s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(20.0)),
        Some(90.0),
        0,
        &cfg(),
    )
    .state;
    let r = dynamic_step(&s, Some(90.0), 3_000, &cfg());
    assert_eq!(
        r.write,
        Some(DynamicWrite {
            watts: 19.0,
            boost_watts: 24.0
        })
    );
    assert_eq!(r.state.phase, Phase::Lowering);

    let in_band = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(20.0)),
        Some(61.0),
        0,
        &cfg(),
    )
    .state;
    for f in [58.0, 61.0, 62.5, 57.5] {
        let x = dynamic_step(
            &DynamicState {
                ema: Some(f),
                ..in_band
            },
            Some(f),
            3_000,
            &cfg(),
        );
        assert_eq!(x.write, None);
        assert_eq!(x.state.phase, Phase::Holding);
    }
}

#[test]
fn settles_near_the_watts_where_the_target_is_met() {
    // A game that runs at 4 fps per watt: 60 fps needs 15 W.
    let first = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(6.0)),
        Some(24.0),
        0,
        &cfg(),
    )
    .state;
    let Run { state, .. } = run(first, |w| Some(w * 4.0), 120, &cfg(), 1_000);
    assert!(state.watts >= 14.0);
    assert!(state.watts <= 16.0);
    assert!((state.ema.unwrap() - 60.0).abs() <= deadband(60.0) + 4.0);
}

#[test]
fn smooths_the_frame_rate_a_short_dip_does_not_move_the_watts() {
    let mut s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(15.0)),
        Some(60.0),
        0,
        &cfg(),
    )
    .state;
    let mut t = 1_000;
    while t <= 5_000 {
        s = dynamic_step(&s, Some(60.0), t, &cfg()).state;
        t += 1_000;
    }
    let r = dynamic_step(&s, Some(50.0), 6_000, &cfg());
    assert!(r.state.ema.unwrap() > 57.0);
    assert_eq!(r.write, None);
    assert_eq!(r.state.phase, Phase::Holding);
}

#[test]
fn stops_climbing_at_a_plateau_more_watts_no_more_frames_and_tries_again_later_or_for_a_new_target()
{
    // The game is capped at 45 fps by the GPU, whatever the watts (45 fps from 12 W on).
    let first = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(12.0)),
        Some(45.0),
        0,
        &cfg(),
    )
    .state;
    let capped = |w: f64| Some(45f64.min(w * 4.0));
    let Run { state, end, .. } = run(first, capped, 40, &cfg(), 1_000);
    assert_eq!(state.phase, Phase::Plateau);
    assert!(state.ceiling.is_some());
    // toBeCloseTo(45, 0)
    assert!((state.plateau.unwrap().fps - 45.0).abs() < 0.5);
    // Back where the climb started, not left at the top.
    assert_eq!(state.watts, 12.0);
    // Held until a minute after the plateau was found.
    let ceiling_at = state.ceiling.unwrap().at;
    let left = (ceiling_at + 60_000 - end).div_euclid(1_000);
    assert!(left > 5);
    let held = run(state, capped, left, &cfg(), end);
    assert_eq!(held.writes, Vec::<f64>::new());
    assert_eq!(held.state.phase, Phase::Plateau);
    // A minute later it climbs again, from the plateau's watts.
    let later = dynamic_step(&held.state, Some(45.0), ceiling_at + 60_000, &cfg());
    assert_eq!(later.state.ceiling, None);
    assert_eq!(later.state.phase, Phase::Raising);
    assert!(later.write.unwrap().watts <= 12.0 + 5.0);
    // A new target forgets the plateau at once.
    let retarget = dynamic_step(
        &held.state,
        Some(25.0),
        held.end,
        &DynamicConfig {
            target_fps: 30.0,
            ..cfg()
        },
    );
    assert_eq!(retarget.state.ceiling, None);
    assert_eq!(retarget.state.plateau, None);
}

#[test]
fn a_30_fps_capped_game_settles_near_the_least_watts_that_hold_30_fps_not_at_the_maximum() {
    // 4 fps per watt up to a 30 fps cap: 30 fps from 8 W on.
    let capped = |w: f64| Some(30f64.min(w * 4.0));
    let first = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, None),
        Some(30.0),
        0,
        &cfg(),
    )
    .state;
    let Run { state, writes, .. } = run(first, capped, 180, &cfg(), 1_000);
    assert!(max_of(&writes) < 30.0);
    assert!(state.watts >= 8.0);
    assert!(state.watts <= 9.0);
    assert!(state.plateau.unwrap().floor >= 8.0);
    // Over half an hour it stays low: the retries climb from there, gain nothing and come back.
    let mut ticks: Vec<f64> = Vec::new();
    let mut s = state;
    let mut t = 181_000;
    while t < 181_000 + 1_800_000 {
        s = dynamic_step(&s, capped(s.watts), t, &cfg()).state;
        ticks.push(s.watts);
        t += 1_000;
    }
    assert!(ticks.iter().sum::<f64>() / (ticks.len() as f64) < 11.0);
    assert!(max_of(&ticks) < 30.0);
}

#[test]
fn waits_twice_as_long_after_each_retry_that_gains_nothing_at_most_10_minutes() {
    let capped = |w: f64| Some(30f64.min(w * 4.0));
    let mut s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, None),
        Some(30.0),
        0,
        &cfg(),
    )
    .state;
    let mut waits: Vec<i64> = Vec::new();
    let mut last: Option<i64> = None;
    let mut t = 1_000;
    while t < 3_600_000 {
        s = dynamic_step(&s, capped(s.watts), t, &cfg()).state;
        let r = s.ceiling.map(|c| c.retry_ms);
        if let Some(r) = r {
            if Some(r) != last {
                waits.push(r);
            }
        }
        last = r.or(last);
        t += 1_000;
    }
    assert_eq!(
        waits.iter().copied().take(5).collect::<Vec<_>>(),
        vec![60_000, 120_000, 240_000, 480_000, 600_000]
    );
    assert_eq!(waits.iter().copied().max(), Some(600_000));
}

#[test]
fn climbs_again_within_a_few_ticks_when_a_capped_cutscene_ends_frames_above_the_plateau() {
    // A 30 fps cutscene for 5 minutes: it settles on a plateau near 8 W.
    let cutscene = |w: f64| Some(30f64.min(w * 4.0));
    let first = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, None),
        Some(30.0),
        0,
        &cfg(),
    )
    .state;
    let scene = run(first, cutscene, 300, &cfg(), 1_000);
    assert!(scene.state.plateau.is_some());
    assert!(scene.state.ceiling.is_some());
    let ceiling_watts = scene.state.ceiling.unwrap().watts;
    // Uncapped gameplay that needs more watts (60 fps at 12 W): it climbs again at once, not after the retry.
    let gameplay = |w: f64| Some(w * 5.0);
    let after = run(scene.state, gameplay, 8, &cfg(), scene.end);
    assert_eq!(after.state.plateau, None);
    assert_eq!(after.state.ceiling, None);
    assert!(max_of(&after.writes) > ceiling_watts);
    let settled = run(after.state, gameplay, 60, &cfg(), after.end);
    assert!(settled.state.watts >= 11.0);
    assert!(settled.state.watts <= 14.0);
}

#[test]
fn climbs_again_within_a_few_ticks_when_the_load_changes_frames_below_the_plateau_at_its_ceiling() {
    let s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(10.0)),
        Some(30.0),
        0,
        &cfg(),
    )
    .state;
    let at_ceiling = DynamicState {
        plateau: Some(DynamicPlateau {
            fps: 30.0,
            floor: 10.0,
            retry_ms: 600_000,
        }),
        ceiling: Some(DynamicCeiling {
            watts: 10.0,
            at: 5_000,
            retry_ms: 600_000,
        }),
        climb: None,
        watts: 10.0,
        ema: Some(30.0),
        last_sample_at: Some(9_000),
        last_change_at: Some(5_000),
        ..s
    };
    // A heavier scene: 20 fps at 10 W, 60 fps needs 30 W.
    let heavy = |w: f64| Some(w * 2.0);
    let r = run(at_ceiling, heavy, 8, &cfg(), 10_000);
    assert_eq!(r.state.plateau, None);
    assert!(max_of(&r.writes) > 10.0);
}

#[test]
fn a_climb_that_gains_frames_forgets_the_plateau() {
    let s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(10.0)),
        Some(40.0),
        0,
        &cfg(),
    )
    .state;
    let with_plateau = DynamicState {
        plateau: Some(DynamicPlateau {
            fps: 40.0,
            floor: 10.0,
            retry_ms: 240_000,
        }),
        ceiling: None,
        climb: Some(DynamicClimb {
            from_watts: 10.0,
            fps: 40.0,
        }),
        watts: 16.0,
        ema: Some(50.0),
        ..s
    };
    let r = dynamic_step(&with_plateau, Some(50.0), 10_000, &cfg());
    assert_eq!(r.state.plateau, None);
    assert_eq!(r.state.phase, Phase::Raising);
}

#[test]
fn holds_without_frames_then_goes_to_the_middle_of_the_range() {
    let mut s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(28.0)),
        Some(60.0),
        0,
        &cfg(),
    )
    .state;
    s = dynamic_step(&s, Some(60.0), 1_000, &cfg()).state;
    let mut t = 2_000;
    while t < 11_000 {
        let r = dynamic_step(&s, None, t, &cfg());
        assert_eq!(r.write, None);
        s = r.state;
        t += 1_000;
    }
    let r = dynamic_step(&s, None, 11_000, &cfg());
    assert_eq!(
        r.write,
        Some(DynamicWrite {
            watts: 18.0,
            boost_watts: 23.0
        })
    );
    assert_eq!(r.state.phase, Phase::NoFps);
    assert_eq!(r.state.ema, None);
    assert_eq!(dynamic_step(&r.state, None, 12_000, &cfg()).write, None);
    // Before any frame the timeout counts from the start.
    let fresh = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(28.0)),
        None,
        0,
        &cfg(),
    )
    .state;
    assert_eq!(
        dynamic_step(&fresh, None, 10_000, &cfg())
            .write
            .map(|w| w.watts),
        Some(18.0)
    );
}

#[test]
fn stays_inside_the_range_holds_at_the_maximum_and_the_minimum_follows_a_narrowed_range() {
    let top = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(30.0)),
        Some(20.0),
        0,
        &cfg(),
    )
    .state;
    let r = dynamic_step(&top, Some(20.0), 3_000, &cfg());
    assert_eq!(r.write, None);
    assert_eq!(r.state.phase, Phase::Max);
    let bottom = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(5.0)),
        Some(200.0),
        0,
        &cfg(),
    )
    .state;
    assert_eq!(
        dynamic_step(&bottom, Some(200.0), 3_000, &cfg())
            .state
            .phase,
        Phase::Min
    );
    // The user lowered the ceiling under the value in force: it moves at once.
    let narrowed = dynamic_step(
        &top,
        Some(60.0),
        1_000,
        &DynamicConfig {
            limits: WattsLimits {
                min: 5.0,
                max: 20.0,
            },
            ..cfg()
        },
    );
    assert_eq!(narrowed.write.map(|w| w.watts), Some(20.0));
}

#[test]
fn writes_at_most_every_min_write_ms_asus_firmware() {
    let c = DynamicConfig {
        min_write_ms: 5_000,
        ..cfg()
    };
    let mut s = dynamic_step(
        &create_dynamic_state(&RANGE, 60.0, 0, Some(20.0)),
        Some(120.0),
        0,
        &c,
    )
    .state;
    let mut times: Vec<i64> = Vec::new();
    let mut t = 1_000;
    while t <= 20_000 {
        let r = dynamic_step(&s, Some(120.0), t, &c);
        if r.write.is_some() {
            times.push(t);
        }
        s = r.state;
        t += 1_000;
    }
    for i in 1..times.len() {
        assert!(times[i] - times[i - 1] >= 5_000);
    }
    assert!(!times.is_empty());
}
