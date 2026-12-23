//! Filters > Reviews: score bands of the review score a game page shows (Steam's percent positive, else IGDB's user
//! rating out of 100; GameMetadata.review_score), best first. The port of lib/reviews.ts.

use playout_shared::types::GameMetadata;

/// The Filters > Reviews sub-menu's "All Reviews" value; every other value is a REVIEW_BANDS id.
pub const ALL_REVIEWS: &str = "all";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewBand {
    pub id: &'static str,
    /// Numbers only ("95-100"), the same in every language.
    pub label: &'static str,
    /// Inclusive.
    pub min: f64,
    /// Exclusive, except the top band's 100, which is in it.
    pub max: f64,
}

const fn band(id: &'static str, label: &'static str, min: f64, max: f64) -> ReviewBand {
    ReviewBand {
        id,
        label,
        min,
        max,
    }
}

/// The bands of Filters > Reviews, best first; a score's lower bound is in its band.
pub const REVIEW_BANDS: &[ReviewBand] = &[
    band("r95", "95-100", 95.0, 100.0),
    band("r90", "90-95", 90.0, 95.0),
    band("r85", "85-90", 85.0, 90.0),
    band("r80", "80-85", 80.0, 85.0),
    band("r75", "75-80", 75.0, 80.0),
    band("r70", "70-75", 70.0, 75.0),
    band("r60", "60-70", 60.0, 70.0),
    band("r40", "40-60", 40.0, 60.0),
    band("r0", "0-40", 0.0, 40.0),
];

/// Whether `id` is a REVIEW_BANDS id (a saved tab's choice this version knows).
///
/// PORT-NOTE: the TypeScript took `unknown` and answered false for anything but a string; the lists it is asked about
/// hold strings only here.
pub fn is_review_band_id(id: &str) -> bool {
    REVIEW_BANDS.iter().any(|b| b.id == id)
}

/// A band's label ("95-100"); the id itself for one this version does not know.
pub fn review_band_label(id: &str) -> String {
    REVIEW_BANDS
        .iter()
        .find(|b| b.id == id)
        .map_or(id, |b| b.label)
        .to_string()
}

/// The REVIEW_BANDS id of a score out of 100, nothing rounded; `None` for no score (missing, NaN, below 0 or above
/// 100).
pub fn review_band_of(score: Option<f64>) -> Option<&'static str> {
    let score = score.filter(|score| (0.0..=100.0).contains(score))?;
    if score == 100.0 {
        return Some(REVIEW_BANDS[0].id);
    }
    REVIEW_BANDS
        .iter()
        .find(|b| score >= b.min && score < b.max)
        .map(|b| b.id)
}

/// The review score a game page shows (ActionBar's Reviews stat): `review_score.score` (Steam's percent positive, else
/// IGDB's user rating out of 100), never the scrapers' `rating`. `None` when the page shows none ('—': missing,
/// not a number, or 0 and below).
pub fn review_score_of(meta: &GameMetadata) -> Option<f64> {
    meta.review_score
        .as_ref()?
        .score
        .filter(|score| score.is_finite() && *score > 0.0)
}

/// A card's review score for Sort > Reviews, with the review count of the same game (0 when it has none).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewValue {
    pub score: f64,
    pub count: i64,
}

/// Sort > Reviews: the score a game page shows (review_score_of) and how many reviews it is from
/// (`review_score.count`, 0 when missing); `None` when the page shows no score.
pub fn review_value_of(meta: &GameMetadata) -> Option<ReviewValue> {
    let score = review_score_of(meta)?;
    let count = meta.review_score.as_ref().and_then(|review| review.count);
    Some(ReviewValue {
        score,
        count: count.unwrap_or(0).max(0),
    })
}
