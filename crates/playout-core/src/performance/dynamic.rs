//! Dynamic TDP's controller (docs/home-overlay.md, Dynamic TDP): once a second the service hands it the measured
//! frame rate (or None) and it answers with the sustained watts to set, if they change. Pure: the service owns the
//! timer, the helper and the writes (service.rs).
//!
//! - The frame rate is smoothed (an exponential moving average over ~3 s), so one hitch does not move the watts.
//! - Below the target by more than the deadband (2 fps or 5 %, whichever is more) it raises the watts, by up to 5 W
//!   in proportion to the shortfall; above it by more than the deadband it lowers them by 1 W (slow down, fast up: a
//!   missing frame is felt, a spare watt is not).
//! - After a change it waits ~3 s for the frame rate to follow before judging again.
//! - Plateau: when climbing ~6 W gave (almost) no more frames (the GPU, a frame cap or v-sync limits the game), it
//!   goes back to where that climb started (the lowest watts known to reach that frame rate) and remembers the
//!   plateau's frame rate. While the plateau holds it keeps lowering 1 W at a time as long as the frames stay at the
//!   plateau (and steps back up 1 W, remembering that floor, when they drop), so a capped game settles near the least
//!   watts that still hold its cap. It tries climbing again (from there) after a minute; when that retry again gains
//!   nothing, after twice as long each time (at most 10 minutes). A new target, a climb that gains frames, a stretch
//!   without frames, or frames leaving the plateau (above it: the cap lifted; below it at the ceiling's watts: the
//!   load changed) forget the plateau.
//! - No frames for a while (a menu that does not present, a game PresentMon cannot see): it holds, then goes to a
//!   safe middle value.
//! - Always inside the PC's range and the user's optional floor and ceiling; boost = sustained + a margin, capped.
//! - Writes only when the value changes, and at most every `min_write_ms` (ASUS firmware writes are slow).

use playout_shared::overlay::DynamicTdpStatusState;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WattsLimits {
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicConfig {
    pub target_fps: f64,
    /// The range Dynamic TDP may use (the PC's range narrowed by the user's floor and ceiling).
    pub limits: WattsLimits,
    /// The highest boost limit the PC takes.
    pub boost_max: f64,
    /// Boost = sustained + this, watts.
    pub boost_margin: f64,
    /// The moving average's time constant, seconds.
    pub ema_seconds: f64,
    /// How long to wait after a change before judging again, ms.
    pub settle_ms: i64,
    /// The largest single raise, watts.
    pub max_raise: f64,
    /// Each lowering step, watts.
    pub lower_step: f64,
    /// Climbing this many watts without plateau_gain_fps more frames = a plateau.
    pub plateau_watts: f64,
    /// The least gain over plateau_watts that is still worth climbing for (at least this, or 2 % of the target).
    pub plateau_gain_fps: f64,
    /// How long a plateau holds before climbing is tried again, ms (doubled after each fruitless retry).
    pub plateau_retry_ms: i64,
    /// The longest wait between retries, ms.
    pub plateau_retry_max_ms: i64,
    /// No frames for this long: go to the middle of the range, ms.
    pub no_fps_timeout_ms: i64,
    /// At most one write per this many ms (0: no limit).
    pub min_write_ms: i64,
}

pub const DYNAMIC_TICK_MS: i64 = 1_000;

/// `Omit<DynamicConfig, 'targetFps' | 'limits' | 'boostMax'>`: every setting that does not depend on the PC or the
/// user. [`DynamicDefaults::config`] is the TS `{ ...DYNAMIC_DEFAULTS, targetFps, limits, boostMax }`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicDefaults {
    /// Boost = sustained + this, watts.
    pub boost_margin: f64,
    /// The moving average's time constant, seconds.
    pub ema_seconds: f64,
    /// How long to wait after a change before judging again, ms.
    pub settle_ms: i64,
    /// The largest single raise, watts.
    pub max_raise: f64,
    /// Each lowering step, watts.
    pub lower_step: f64,
    /// Climbing this many watts without plateau_gain_fps more frames = a plateau.
    pub plateau_watts: f64,
    /// The least gain over plateau_watts that is still worth climbing for.
    pub plateau_gain_fps: f64,
    /// How long a plateau holds before climbing is tried again, ms.
    pub plateau_retry_ms: i64,
    /// The longest wait between retries, ms.
    pub plateau_retry_max_ms: i64,
    /// No frames for this long: go to the middle of the range, ms.
    pub no_fps_timeout_ms: i64,
    /// At most one write per this many ms (0: no limit).
    pub min_write_ms: i64,
}

impl DynamicDefaults {
    /// The whole configuration: these settings plus the three that depend on the PC and the user.
    pub fn config(&self, target_fps: f64, limits: WattsLimits, boost_max: f64) -> DynamicConfig {
        DynamicConfig {
            target_fps,
            limits,
            boost_max,
            boost_margin: self.boost_margin,
            ema_seconds: self.ema_seconds,
            settle_ms: self.settle_ms,
            max_raise: self.max_raise,
            lower_step: self.lower_step,
            plateau_watts: self.plateau_watts,
            plateau_gain_fps: self.plateau_gain_fps,
            plateau_retry_ms: self.plateau_retry_ms,
            plateau_retry_max_ms: self.plateau_retry_max_ms,
            no_fps_timeout_ms: self.no_fps_timeout_ms,
            min_write_ms: self.min_write_ms,
        }
    }
}

pub const DYNAMIC_DEFAULTS: DynamicDefaults = DynamicDefaults {
    boost_margin: 5.0,
    ema_seconds: 3.0,
    settle_ms: 3_000,
    max_raise: 5.0,
    lower_step: 1.0,
    plateau_watts: 6.0,
    plateau_gain_fps: 1.0,
    plateau_retry_ms: 60_000,
    plateau_retry_max_ms: 600_000,
    no_fps_timeout_ms: 10_000,
    min_write_ms: 0,
};

/// ASUS firmware watts: at most one write every 5 s.
pub const ASUS_MIN_WRITE_MS: i64 = 5_000;

/// Where a climb started, and the frame rate there.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicClimb {
    pub from_watts: f64,
    pub fps: f64,
}

/// A plateau in force: no climbing above `watts` until `at` + `retry_ms`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicCeiling {
    pub watts: f64,
    pub at: i64,
    pub retry_ms: i64,
}

/// The last plateau found: its frame rate, the lowest watts known to still hold it and the wait before the next
/// retry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicPlateau {
    pub fps: f64,
    pub floor: f64,
    pub retry_ms: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicState {
    /// The sustained limit in force (or about to be written on the first step).
    pub watts: f64,
    pub written: bool,
    /// The smoothed frame rate; None until frames come (and again after the no-frames timeout).
    pub ema: Option<f64>,
    /// The last raw sample (for the readout).
    pub fps: Option<f64>,
    pub started_at: i64,
    pub last_sample_at: Option<i64>,
    pub last_change_at: Option<i64>,
    pub last_write_at: Option<i64>,
    /// Where the current climb started, and the frame rate there.
    pub climb: Option<DynamicClimb>,
    /// A plateau in force: no climbing above `watts` until `at` + `retry_ms`.
    pub ceiling: Option<DynamicCeiling>,
    /// The last plateau found (kept across a retry, so a fruitless one waits longer): its frame rate, the lowest
    /// watts known to still hold it (`floor`, raised when a step down lost frames) and the wait before the next
    /// retry.
    pub plateau: Option<DynamicPlateau>,
    /// The target the plateau and climb were judged against.
    pub target: f64,
    pub phase: DynamicTdpStatusState,
}

/// The limits to write: sustained and boost, watts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicWrite {
    pub watts: f64,
    pub boost_watts: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicStepResult {
    pub state: DynamicState,
    /// The limits to write now, or None to leave them.
    pub write: Option<DynamicWrite>,
}

/// JS `Math.round`: halves go up.
fn js_round(v: f64) -> f64 {
    (v + 0.5).floor()
}

fn clamp(v: f64, l: &WattsLimits) -> f64 {
    l.max.min(l.min.max(js_round(v)))
}

/// The user's optional floor and ceiling for Dynamic TDP (`{ minWatts, maxWatts }`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicUserLimits {
    #[serde(default)]
    pub min_watts: Option<f64>,
    #[serde(default)]
    pub max_watts: Option<f64>,
}

/// The PC's range narrowed by the user's floor and ceiling (ignored when outside it; a floor above the ceiling wins).
pub fn dynamic_limits(device: &WattsLimits, user: &DynamicUserLimits) -> WattsLimits {
    let min = device.min.ceil();
    let max = min.max(device.max.floor());
    let lo = match user.min_watts {
        Some(v) => max.min(min.max(v)),
        None => min,
    };
    let hi = match user.max_watts {
        Some(v) => max.min(min.max(v)),
        None => max,
    };
    WattsLimits {
        min: lo,
        max: lo.max(hi),
    }
}

pub fn middle_watts(l: &WattsLimits) -> f64 {
    js_round((l.min + l.max) / 2.0)
}

/// `Pick<DynamicConfig, 'boostMax' | 'boostMargin'>`: what [`boost_for`] reads.
pub trait BoostLimits {
    fn boost_max(&self) -> f64;
    fn boost_margin(&self) -> f64;
}

impl BoostLimits for DynamicConfig {
    fn boost_max(&self) -> f64 {
        self.boost_max
    }
    fn boost_margin(&self) -> f64 {
        self.boost_margin
    }
}

/// Just the two boost settings, for callers without a whole [`DynamicConfig`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BoostConfig {
    pub boost_max: f64,
    pub boost_margin: f64,
}

impl BoostLimits for BoostConfig {
    fn boost_max(&self) -> f64 {
        self.boost_max
    }
    fn boost_margin(&self) -> f64 {
        self.boost_margin
    }
}

pub fn boost_for(watts: f64, cfg: &impl BoostLimits) -> f64 {
    watts.max(cfg.boost_max().min(watts + cfg.boost_margin()))
}

pub fn deadband(target_fps: f64) -> f64 {
    2f64.max(target_fps * 0.05)
}

/// A fresh controller: starts at `start_watts` (default the middle of the range), written on the first step.
pub fn create_dynamic_state(
    limits: &WattsLimits,
    target_fps: f64,
    now: i64,
    start_watts: Option<f64>,
) -> DynamicState {
    DynamicState {
        watts: clamp(start_watts.unwrap_or_else(|| middle_watts(limits)), limits),
        written: false,
        ema: None,
        fps: None,
        started_at: now,
        last_sample_at: None,
        last_change_at: None,
        last_write_at: None,
        climb: None,
        ceiling: None,
        plateau: None,
        target: target_fps,
        phase: DynamicTdpStatusState::Measuring,
    }
}

/// One tick in progress: the state being built and what the TS closures (`change`, `hold`, `plateauFound`) closed
/// over.
struct Step<'a> {
    s: DynamicState,
    now: i64,
    cfg: &'a DynamicConfig,
}

impl Step<'_> {
    fn change(mut self, next: f64, phase: DynamicTdpStatusState) -> DynamicStepResult {
        let cfg = self.cfg;
        let now = self.now;
        let watts = clamp(next, &cfg.limits);
        if self.s.written && watts == self.s.watts {
            self.s.phase = phase;
            return DynamicStepResult {
                state: self.s,
                write: None,
            };
        }
        if self.s.written && cfg.min_write_ms > 0 {
            if let Some(last_write_at) = self.s.last_write_at {
                if now - last_write_at < cfg.min_write_ms {
                    // Too soon for this backend: judge again on a later tick.
                    self.s.phase = DynamicTdpStatusState::Settling;
                    return DynamicStepResult {
                        state: self.s,
                        write: None,
                    };
                }
            }
        }
        self.s.watts = watts;
        self.s.written = true;
        self.s.last_write_at = Some(now);
        self.s.last_change_at = Some(now);
        self.s.phase = phase;
        DynamicStepResult {
            state: self.s,
            write: Some(DynamicWrite {
                watts,
                boost_watts: boost_for(watts, cfg),
            }),
        }
    }

    fn hold(mut self, phase: DynamicTdpStatusState) -> DynamicStepResult {
        // The first step always writes the start value (and a range change moves a value now outside it).
        if !self.s.written || clamp(self.s.watts, &self.cfg.limits) != self.s.watts {
            let watts = self.s.watts;
            return self.change(watts, phase);
        }
        self.s.phase = phase;
        DynamicStepResult {
            state: self.s,
            write: None,
        }
    }

    /// The climb gained nothing: back to where it started, and no climbing above that until the retry.
    fn plateau_found(mut self, climb: DynamicClimb) -> DynamicStepResult {
        let cfg = self.cfg;
        let l = &cfg.limits;
        // A plateau already known = this was a retry that gained nothing: wait longer before the next one.
        let retry_ms = match self.s.plateau {
            Some(p) => cfg.plateau_retry_max_ms.min(p.retry_ms * 2),
            None => cfg.plateau_retry_ms,
        };
        let from_watts = clamp(climb.from_watts, l);
        self.s.plateau = Some(DynamicPlateau {
            fps: climb.fps.max(self.s.plateau.map_or(0.0, |p| p.fps)),
            floor: from_watts.min(self.s.plateau.map_or(l.min, |p| p.floor)),
            retry_ms,
        });
        self.s.ceiling = Some(DynamicCeiling {
            watts: from_watts,
            at: self.now,
            retry_ms,
        });
        self.s.climb = None;
        self.change(from_watts, DynamicTdpStatusState::Plateau)
    }
}

/// One tick: `fps` is the frame rate measured over the last ~1.5 s, or None when no frames came.
pub fn dynamic_step(
    prev: &DynamicState,
    fps: Option<f64>,
    now: i64,
    cfg: &DynamicConfig,
) -> DynamicStepResult {
    let mut step = Step { s: *prev, now, cfg };
    let l = &cfg.limits;

    // A new target: what was learned about climbing no longer applies.
    if step.s.target != cfg.target_fps {
        step.s.target = cfg.target_fps;
        step.s.climb = None;
        step.s.ceiling = None;
        step.s.plateau = None;
    }
    // The retry: climbing is allowed again (from the watts in force); the plateau's memory stays.
    if let Some(ceiling) = step.s.ceiling {
        if now - ceiling.at >= ceiling.retry_ms {
            step.s.ceiling = None;
        }
    }

    // --- the sample ---
    let ema = match fps {
        Some(fps) if fps.is_finite() && fps > 0.0 => {
            let dt = step
                .s
                .last_sample_at
                .map(|last| (now - last) as f64 / 1000.0);
            let ema = match (dt, step.s.ema) {
                (Some(dt), Some(ema)) => {
                    let alpha = 1.0 - (-dt.max(0.0) / cfg.ema_seconds).exp();
                    ema + alpha * (fps - ema)
                }
                // No earlier sample (alpha 1), or no average yet.
                (None, Some(ema)) => ema + (fps - ema),
                (_, None) => fps,
            };
            step.s.ema = Some(ema);
            step.s.fps = Some(fps);
            step.s.last_sample_at = Some(now);
            ema
        }
        _ => {
            step.s.fps = None;
            let since = now - step.s.last_sample_at.unwrap_or(step.s.started_at);
            if since >= cfg.no_fps_timeout_ms {
                step.s.ema = None;
                step.s.climb = None;
                step.s.ceiling = None;
                step.s.plateau = None;
                return step.change(middle_watts(l), DynamicTdpStatusState::NoFps);
            }
            let phase = if step.s.phase == DynamicTdpStatusState::NoFps {
                DynamicTdpStatusState::NoFps
            } else {
                DynamicTdpStatusState::Measuring
            };
            return step.hold(phase);
        }
    };

    // The first step only puts the start value in; judging starts with the frames that follow it.
    if !step.s.written {
        let watts = step.s.watts;
        return step.change(watts, DynamicTdpStatusState::Measuring);
    }
    if let Some(last_change_at) = step.s.last_change_at {
        if now - last_change_at < cfg.settle_ms {
            return step.hold(DynamicTdpStatusState::Settling);
        }
    }

    let band = deadband(cfg.target_fps);
    let min_gain = cfg.plateau_gain_fps.max(cfg.target_fps * 0.02);
    if ema < cfg.target_fps - band {
        if let (Some(ceiling), Some(p)) = (step.s.ceiling, step.s.plateau) {
            // The frames left the plateau: above it (the cap lifted) or below it at the ceiling's watts (the load
            // changed). What the plateau taught no longer applies: forget it and climb normally.
            if ema > p.fps + min_gain || (ema < p.fps - min_gain && step.s.watts >= ceiling.watts) {
                step.s.plateau = None;
                step.s.ceiling = None;
                step.s.climb = None;
            }
        }
        if let (Some(ceiling), Some(p)) = (step.s.ceiling, step.s.plateau) {
            // Below the target, but more watts do not help: hold the plateau's frames with the fewest watts.
            if step.s.watts > ceiling.watts {
                return step.change(ceiling.watts, DynamicTdpStatusState::Plateau);
            }
            if ema >= p.fps - min_gain {
                if step.s.watts > l.min.max(p.floor) {
                    let next = step.s.watts - cfg.lower_step;
                    return step.change(next, DynamicTdpStatusState::Lowering);
                }
                return step.hold(DynamicTdpStatusState::Plateau);
            }
            // The frames dropped under the plateau: that step down was one too many.
            if step.s.watts < ceiling.watts {
                let back = ceiling.watts.min(step.s.watts + cfg.lower_step);
                step.s.plateau = Some(DynamicPlateau {
                    floor: p.floor.max(back),
                    ..p
                });
                return step.change(back, DynamicTdpStatusState::Raising);
            }
            return step.hold(DynamicTdpStatusState::Plateau);
        }
        if step.s.watts >= l.max {
            // The top reached on a climb that gained nothing either: a plateau too.
            if let Some(climb) = step.s.climb {
                if step.s.watts - climb.from_watts >= (cfg.plateau_watts / 2.0).ceil()
                    && ema - climb.fps < min_gain
                {
                    return step.plateau_found(climb);
                }
            }
            step.s.climb = None;
            return step.hold(DynamicTdpStatusState::Max);
        }
        if let Some(climb) = step.s.climb {
            if step.s.watts - climb.from_watts >= cfg.plateau_watts {
                if ema - climb.fps < min_gain {
                    return step.plateau_found(climb);
                }
                // More watts brought frames: whatever limited the game before does not any more.
                step.s.plateau = None;
                step.s.climb = Some(DynamicClimb {
                    from_watts: step.s.watts,
                    fps: ema,
                });
            }
        }
        if step.s.climb.is_none() {
            step.s.climb = Some(DynamicClimb {
                from_watts: step.s.watts,
                fps: ema,
            });
        }
        let shortfall = (cfg.target_fps - ema) / cfg.target_fps;
        let raise = cfg.max_raise.min(1f64.max((shortfall * 25.0).ceil()));
        let next = l.max.min(step.s.watts + raise);
        return step.change(next, DynamicTdpStatusState::Raising);
    }
    step.s.climb = None;
    if ema > cfg.target_fps + band {
        if step.s.watts <= l.min {
            return step.hold(DynamicTdpStatusState::Min);
        }
        let next = step.s.watts - cfg.lower_step;
        return step.change(next, DynamicTdpStatusState::Lowering);
    }
    step.hold(DynamicTdpStatusState::Holding)
}
