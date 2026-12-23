//! The port of reviews.test.ts.

use std::collections::HashSet;

use playout_shared::types::{GameMetadata, GameMetadataReviewScore};
use serde_json::{json, Value};

use super::band_icon::{star_clip_top, star_fill, star_visible_fill_below, STAR_INNER};
use super::reviews::{
    is_review_band_id, review_band_label, review_band_of, review_score_of, review_value_of,
    ReviewValue, REVIEW_BANDS,
};

fn close_to(actual: f64, expected: f64, digits: i32) -> bool {
    (actual - expected).abs() < 10f64.powi(-digits) / 2.0
}

// --- REVIEW_BANDS ------------------------------------------------------------------------------------------------

#[test]
fn lists_the_nine_bands_best_first() {
    let labels: Vec<&str> = REVIEW_BANDS.iter().map(|b| b.label).collect();
    assert_eq!(
        labels,
        ["95-100", "90-95", "85-90", "80-85", "75-80", "70-75", "60-70", "40-60", "0-40"]
    );
    let ids: HashSet<&str> = REVIEW_BANDS.iter().map(|b| b.id).collect();
    assert_eq!(ids.len(), 9);
    assert!(is_review_band_id("r95"));
    assert!(!is_review_band_id("95-100"));
    // The original's `isReviewBandId(95)`: only strings can be asked about here.
    assert!(!is_review_band_id("95"));
    assert_eq!(review_band_label("r60"), "60-70");
    assert_eq!(review_band_label("unknown"), "unknown");
}

// --- review_band_of ----------------------------------------------------------------------------------------------

#[test]
fn puts_a_lower_bound_in_its_band_and_the_top_score_in_the_top_band() {
    for (score, label) in [
        (100.0, "95-100"),
        (95.0, "95-100"),
        (94.9, "90-95"),
        (90.0, "90-95"),
        (89.99, "85-90"),
        (85.0, "85-90"),
        (80.0, "80-85"),
        (75.0, "75-80"),
        (74.5, "70-75"),
        (70.0, "70-75"),
        (69.9, "60-70"),
        (60.0, "60-70"),
        (59.9, "40-60"),
        (40.0, "40-60"),
        (39.9, "0-40"),
        (0.0, "0-40"),
    ] {
        assert_eq!(
            review_band_of(Some(score))
                .map(review_band_label)
                .as_deref(),
            Some(label),
            "{score}"
        );
    }
}

#[test]
fn has_no_band_for_no_score() {
    assert_eq!(review_band_of(None), None);
    for score in [f64::NAN, 101.0, 100.01, -1.0, f64::INFINITY] {
        assert_eq!(review_band_of(Some(score)), None, "{score}");
    }
}

// --- review_score_of ---------------------------------------------------------------------------------------------

fn meta(value: Value) -> GameMetadata {
    serde_json::from_value(value).expect("metadata")
}

#[test]
fn is_the_game_pages_score_review_score_score_never_the_scrapers_rating() {
    let score = |value: Value| review_score_of(&meta(value));
    assert_eq!(
        score(json!({ "reviewScore": { "source": "steam", "score": 93 } })),
        Some(93.0)
    );
    assert_eq!(
        score(json!({ "reviewScore": { "source": "igdb", "score": 71.4 } })),
        Some(71.4)
    );
    assert_eq!(score(json!({})), None);
    assert_eq!(score(json!({ "rating": 88 })), None);
    assert_eq!(score(json!({ "reviewScore": { "source": "steam" } })), None);
    // The page shows '—' for these.
    assert_eq!(score(json!({ "reviewScore": { "score": 0 } })), None);
    let nan = GameMetadata {
        review_score: Some(GameMetadataReviewScore {
            score: Some(f64::NAN),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(review_score_of(&nan), None);
}

/// Added with the port: the original had no test of reviewValueOf here.
#[test]
fn counts_the_reviews_of_a_shown_score() {
    let value = |value: Value| review_value_of(&meta(value));
    assert_eq!(
        value(json!({ "reviewScore": { "score": 93, "count": 1200 } })),
        Some(ReviewValue {
            score: 93.0,
            count: 1200
        })
    );
    for count in [json!({ "score": 93 }), json!({ "score": 93, "count": -4 })] {
        assert_eq!(
            value(json!({ "reviewScore": count })),
            Some(ReviewValue {
                score: 93.0,
                count: 0
            })
        );
    }
    assert_eq!(value(json!({ "reviewScore": { "count": 1200 } })), None);
}

// --- star_fill ---------------------------------------------------------------------------------------------------

#[test]
fn fills_the_best_band_completely_and_each_lower_band_one_ninth_less_a_sliver_for_the_lowest() {
    let n = REVIEW_BANDS.len();
    let fills: Vec<f64> = (0..n)
        .map(|i| star_fill((n - i) as f64, n as f64))
        .collect();
    assert_eq!(fills[0], 1.0);
    assert!(close_to(fills[8], 1.0 / 9.0, 2));
    for pair in fills.windows(2) {
        assert!(close_to(pair[0] - pair[1], 1.0 / 9.0, 2));
    }
    assert!(close_to(star_fill(0.0, 9.0), 1.0 / 9.0, 2));
    assert_eq!(star_fill(12.0, 9.0), 1.0);
}

// --- star_clip_top -----------------------------------------------------------------------------------------------

#[test]
fn shows_an_equal_step_more_of_the_inside_the_outline_leaves_showing_for_each_better_band() {
    let n = REVIEW_BANDS.len();
    let tops: Vec<f64> = (0..n)
        .map(|i| star_clip_top((n - i) as f64, n as f64))
        .collect();
    assert_eq!(tops[0], 0.0);
    let highest = STAR_INNER.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let lowest = STAR_INNER
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max);
    // The lowest band's fill reaches above the inner feet (the part the outline does not cover).
    assert!(tops[8] < lowest - 0.5);
    for i in 1..n {
        assert!(tops[i] > tops[i - 1]);
        assert!(close_to(
            star_visible_fill_below(tops[i]),
            (n - i) as f64 / n as f64,
            3
        ));
    }
    // The inner star sits inside the outer one, by about half the outline's width at the flat edges.
    assert!(highest > 1.6);
    assert!(lowest < 20.61);
}
