use playout_shared::hltb_time::hltb_time_hours;
use playout_shared::translate_vars;
use playout_shared::types::Game;

use crate::i18n::tv;

/// The HowLongToBeat time the H.L.T.B. filter, sort and the game page go by, in hours: "Main Story", else "Solo" for a
/// game without a Main Story time. HLTB's pages lead with Main Story for compilations too ("Single-Player: 113 - 303
/// Hours" for Kingdom Hearts HD 1.5 + 2.5 ReMIX, whose Solo is 158 hours), so a combined game is no exception. None
/// when HLTB has neither. The rule is shared hltb_time.rs's, which the core's H.L.T.B. sort lookups use too.
pub fn hltb_hours(game: &Game) -> Option<f64> {
    hltb_time_hours(game.metadata.hltb.as_ref())
}

/// Whether `hltb_hours` is HLTB's Solo time (no Main Story time; the game page labels it "Solo").
pub fn hltb_uses_solo(game: &Game) -> bool {
    game.metadata.hltb.as_ref().is_some_and(|hltb| {
        hltb.solo.is_some_and(|solo| solo != 0.0 && !solo.is_nan()) && hltb.main.is_none()
    })
}

/// The Filters > H.L.T.B. sub-menu's "All Times" value; every other value is an HLTB_BUCKETS id.
pub const ALL_HLTB: &str = "all";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HltbBucket {
    pub id: &'static str,
    range: &'static str,
    pub min: f64,
    pub max: f64,
}

impl HltbBucket {
    /// Read in the language shown ("0-3 Hours").
    pub fn label(&self) -> String {
        tv("lib.hltb.hours", translate_vars! { "range" => self.range })
    }
}

const fn band(id: &'static str, range: &'static str, min: f64, max: f64) -> HltbBucket {
    HltbBucket {
        id,
        range,
        min,
        max,
    }
}

/// Time bands of Filters > H.L.T.B., shortest first; `max` is exclusive.
pub const HLTB_BUCKETS: &[HltbBucket] = &[
    band("h-0-3", "0-3", 0.0, 3.0),
    band("h-3-10", "3-10", 3.0, 10.0),
    band("h-10-20", "10-20", 10.0, 20.0),
    band("h-20-50", "20-50", 20.0, 50.0),
    band("h-50-100", "50-100", 50.0, 100.0),
    band("h-100", "100+", 100.0, f64::INFINITY),
];

/// The HLTB_BUCKETS id of a time in hours; None for an unknown time.
pub fn hltb_bucket_of(hours: Option<f64>) -> Option<&'static str> {
    let hours = hours.filter(|hours| *hours > 0.0)?;
    HLTB_BUCKETS
        .iter()
        .find(|b| hours >= b.min && hours < b.max)
        .map(|b| b.id)
}
