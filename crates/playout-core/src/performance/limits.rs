// Watts as a backend may set them, and the range a profile's watts are clamped to.

use playout_shared::overlay::WattsBackendStatus;

/// Watts as a backend may set them: integers inside its range, boost at least 1 W above sustained.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WattsRange {
    pub min: f64,
    pub max: f64,
}

/// The most watts a profile can hold: the settings schema (store/settings_schema) accepts `watts` and `boostWatts`
/// up to 200. A backend's range can go further (an Intel desktop part without PMAX reports TDP x 2.5, e.g. 312 W
/// for a 125 W TDP), so every maxWatts a backend reports is capped here; otherwise the Custom profile editor would
/// offer, and try to save, values the settings store rejects.
pub const SETTINGS_MAX_WATTS: f64 = 200.0;

/// What [`cap_range`] reads and writes: a status with an optional `minWatts` / `maxWatts`
/// (the TS `T extends { minWatts?: number; maxWatts?: number }`).
pub trait WattsLimits {
    fn min_watts(&self) -> Option<f64>;
    fn max_watts(&self) -> Option<f64>;
    fn set_min_watts(&mut self, watts: Option<f64>);
    fn set_max_watts(&mut self, watts: Option<f64>);
}

impl WattsLimits for WattsBackendStatus {
    fn min_watts(&self) -> Option<f64> {
        self.min_watts
    }
    fn max_watts(&self) -> Option<f64> {
        self.max_watts
    }
    fn set_min_watts(&mut self, watts: Option<f64>) {
        self.min_watts = watts;
    }
    fn set_max_watts(&mut self, watts: Option<f64>) {
        self.max_watts = watts;
    }
}

/// `Math.min`: NaN when either is NaN.
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

/// `Math.max`: NaN when either is NaN.
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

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

/// A backend's minWatts / maxWatts as reported to the renderer: max capped at SETTINGS_MAX_WATTS, min kept below it.
pub fn cap_range<T: WattsLimits>(mut status: T) -> T {
    let Some(max) = status.max_watts() else {
        return status;
    };
    let max_watts = js_min(SETTINGS_MAX_WATTS, max);
    let min_watts = status.min_watts().map(|min| js_min(min, max_watts));
    status.set_max_watts(Some(max_watts));
    if let Some(min_watts) = min_watts {
        status.set_min_watts(Some(min_watts));
    }
    status
}

pub fn clamp_watts(value: f64, range: &WattsRange) -> f64 {
    js_min(range.max, js_max(range.min, js_round(value)))
}

/// What [`resolve_limits`] answers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedLimits {
    pub watts: Option<f64>,
    pub boost_watts: Option<f64>,
}

/// Clamp a profile's watts to the backend's range. None stays None (that limit is left alone). When both are set,
/// boost is kept at least 1 W above sustained (Intel's guidance for PL2 vs PL1; harmless on AMD), lowering sustained
/// when both sit at the top of the range.
pub fn resolve_limits(
    watts: Option<f64>,
    boost_watts: Option<f64>,
    range: &WattsRange,
) -> ResolvedLimits {
    if range.max < range.min {
        return ResolvedLimits {
            watts: None,
            boost_watts: None,
        };
    }
    let mut pl1 = watts
        .filter(|w| w.is_finite())
        .map(|w| clamp_watts(w, range));
    let mut pl2 = boost_watts
        .filter(|w| w.is_finite())
        .map(|w| clamp_watts(w, range));
    if let (Some(sustained), Some(boost)) = (pl1, pl2) {
        if boost < sustained + 1.0 {
            if sustained + 1.0 <= range.max {
                pl2 = Some(sustained + 1.0);
            } else {
                pl2 = Some(range.max);
                pl1 = Some(js_max(range.min, range.max - 1.0));
            }
        }
    }
    ResolvedLimits {
        watts: pl1,
        boost_watts: pl2,
    }
}
