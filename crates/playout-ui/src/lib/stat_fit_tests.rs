//! The port of statFit.test.ts.

use super::stat_fit::{drop_up_to, fit_plan, FitItem, FitMeasure, FitPlan};

fn kept(width: f64) -> FitItem {
    FitItem { width, drop: None }
}

fn ranked(width: f64, rank: u32) -> FitItem {
    FitItem {
        width,
        drop: Some(rank),
    }
}

/// The game page's stats: play time, achievements, then divider + Main story, review score, Main + extras and
/// Completionist, dropped from the right.
fn row() -> Vec<FitItem> {
    vec![
        kept(150.0),
        kept(120.0),
        ranked(1.0, 4),
        ranked(100.0, 4),
        ranked(80.0, 3),
        ranked(110.0, 2),
        ranked(120.0, 1),
    ]
}
const GAP: f64 = 30.0;
/// Everything: 681 px of stats and 6 gaps of 30.
const FULL: f64 = 681.0 + 6.0 * 30.0;

// --- drop_up_to --------------------------------------------------------------------------------------------------

#[test]
fn keeps_every_stat_that_fits() {
    assert_eq!(drop_up_to(&row(), GAP, FULL), 0);
    assert_eq!(drop_up_to(&row(), GAP, 2000.0), 0);
}

#[test]
fn drops_from_the_right_one_rank_at_a_time_only_as_far_as_needed() {
    assert_eq!(drop_up_to(&row(), GAP, FULL - 1.0), 1);
    assert_eq!(drop_up_to(&row(), GAP, FULL - 150.0), 1);
    assert_eq!(drop_up_to(&row(), GAP, FULL - 151.0), 2);
    // Main story and its divider go together, last.
    assert_eq!(
        drop_up_to(&row(), GAP, 150.0 + 120.0 + 30.0 + 1.0 + 100.0 + 60.0),
        3
    );
    assert_eq!(drop_up_to(&row(), GAP, 150.0 + 120.0 + 30.0), 4);
}

#[test]
fn drops_every_rank_when_even_the_kept_stats_do_not_fit() {
    assert_eq!(drop_up_to(&row(), GAP, 50.0), 4);
}

#[test]
fn tolerates_sub_pixel_rounding() {
    assert_eq!(drop_up_to(&row(), GAP, FULL - 0.4), 0);
}

#[test]
fn handles_a_row_with_nothing_to_drop() {
    assert_eq!(drop_up_to(&[kept(100.0)], 10.0, 50.0), 0);
    assert_eq!(drop_up_to(&[], 10.0, 50.0), 0);
}

// --- fit_plan ----------------------------------------------------------------------------------------------------

// The game page's stats on a 16:10 screen with a split Play button: achievements, divider, play time, review score
// (rank 2), Players (rank 1). Compact: shorter play time and review score, half the gap.
fn normal() -> FitMeasure {
    FitMeasure {
        items: vec![
            kept(111.0),
            kept(1.0),
            kept(157.0),
            ranked(88.0, 2),
            ranked(112.0, 1),
        ],
        gap: 25.4,
    }
}

fn compact() -> FitMeasure {
    FitMeasure {
        items: vec![
            kept(111.0),
            kept(1.0),
            kept(111.0),
            ranked(55.0, 2),
            ranked(112.0, 1),
        ],
        gap: 12.7,
    }
}

fn plan(up_to: u32, compact: bool) -> FitPlan {
    FitPlan { up_to, compact }
}

fn planned(available: f64) -> FitPlan {
    fit_plan(&normal(), Some(&compact()), available)
}

#[test]
fn keeps_everything_as_it_is_when_it_fits_and_leaves_players_out_before_going_compact() {
    assert_eq!(planned(2000.0), plan(0, false));
    assert_eq!(planned(440.0), plan(1, false));
}

#[test]
fn goes_compact_rather_than_leaving_the_review_score_out() {
    assert_eq!(planned(325.0), plan(1, true));
}

#[test]
fn leaves_the_review_score_out_only_when_even_compact_does_not_fit() {
    assert_eq!(planned(260.0), plan(2, true));
    assert_eq!(planned(10.0), plan(2, true));
    assert_eq!(fit_plan(&normal(), None, 325.0), plan(2, false));
}

#[test]
fn never_brings_a_stat_back_once_it_was_left_out_a_narrow_players_stat() {
    let narrow = |mut m: FitMeasure| {
        for item in &mut m.items {
            if item.drop == Some(1) {
                item.width = 40.0;
            }
        }
        m
    };
    // Normal without Players: 433.2; compact with it: 368.8. Between the two, Players stays out.
    assert_eq!(
        fit_plan(&narrow(normal()), Some(&narrow(compact())), 400.0),
        plan(1, true)
    );
}
