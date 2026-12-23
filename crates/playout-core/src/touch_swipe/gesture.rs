//! Recognises a swipe from the left in the touch watcher's lines (script.rs): a touch that goes down in the left half
//! of its monitor and moves right far enough, quickly and mostly sideways. One swipe fires once, when it has gone far
//! enough (the finger need not lift first), and then nothing fires for SWIPE_COOLDOWN_MS, so one finger seen twice
//! (raw input and the mouse hook) or a quick second flick never opens the overlay twice.

use std::str::FromStr;

use anyhow::anyhow;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::text::js_trim;

/// Which of the watcher's two sources saw a touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TouchSource {
    #[serde(rename = "raw")]
    Raw,
    #[serde(rename = "mouse")]
    Mouse,
}

impl TouchSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            TouchSource::Raw => "raw",
            TouchSource::Mouse => "mouse",
        }
    }
}

impl std::fmt::Display for TouchSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TouchSource {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "raw" => Ok(TouchSource::Raw),
            "mouse" => Ok(TouchSource::Mouse),
            other => Err(anyhow!("unknown TouchSource: {other}")),
        }
    }
}

/// One line of the watcher. Positions are in pixels from the monitor's top-left corner; `ms` is the watcher's clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum TouchLine {
    #[serde(rename = "ready")]
    Ready { touch: bool },
    #[serde(rename = "info")]
    Info { text: String },
    #[serde(rename = "down")]
    Down {
        x: i64,
        y: i64,
        width: i64,
        height: i64,
        ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<TouchSource>,
    },
    #[serde(rename = "move")]
    Move { x: i64, y: i64, ms: i64 },
    #[serde(rename = "up")]
    Up { ms: i64 },
}

/// `/^-?\d+$/`, as a number.
// PORT-NOTE: a number past 64 bits (which the watcher cannot write: it prints C# ints and longs) is noise here, where
// JavaScript rounded it.
fn num(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// One stdout line of the watcher, or `None` for anything else (PowerShell noise).
pub fn parse_touch_line(line: &str) -> Option<TouchLine> {
    let text = js_trim(line);
    if text.starts_with('{') {
        let v: Value = serde_json::from_str(text).ok()?;
        if v.get("ready") == Some(&Value::Bool(true)) {
            return Some(TouchLine::Ready {
                touch: v.get("touch") == Some(&Value::Bool(true)),
            });
        }
        return v
            .get("info")
            .and_then(Value::as_str)
            .map(|info| TouchLine::Info {
                text: info.to_string(),
            });
    }
    let mut rest: Vec<&str> = text.split(' ').collect();
    // split always gives at least one piece.
    let k = rest.remove(0);
    // A down line may end with its source.
    let mut source = None;
    if k == "d" && rest.len() == 6 {
        source = Some(match rest.pop() {
            Some("r") => TouchSource::Raw,
            Some("m") => TouchSource::Mouse,
            _ => return None,
        });
    }
    let n: Vec<i64> = rest.into_iter().map(num).collect::<Option<_>>()?;
    match (k, n.as_slice()) {
        ("d", &[x, y, width, height, ms]) if width > 0 && height > 0 => Some(TouchLine::Down {
            x,
            y,
            width,
            height,
            ms,
            source,
        }),
        ("m", &[x, y, ms]) => Some(TouchLine::Move { x, y, ms }),
        ("u", &[ms]) => Some(TouchLine::Up { ms }),
        _ => None,
    }
}

/// How far in a swipe may start: this share of the monitor's width (the whole left half).
pub const SWIPE_EDGE: f64 = 0.5;
/// How far right it must go: this share of the monitor's width.
pub const SWIPE_DISTANCE: f64 = 0.1;
/// Within this long of going down (ms).
pub const SWIPE_MAX_MS: i64 = 900;
/// Sideways enough: the vertical drift may be at most this share of the distance moved right.
pub const SWIPE_MAX_SLOPE: f64 = 0.7;
/// After a swipe, none fires for this long (ms, the watcher's clock).
pub const SWIPE_COOLDOWN_MS: i64 = 1000;

struct Stroke {
    x: i64,
    y: i64,
    width: i64,
    ms: i64,
}

#[derive(Default)]
struct RecognizerState {
    stroke: Option<Stroke>,
    last_swipe: Option<i64>,
}

impl RecognizerState {
    /// The touch moved: `true` when that makes it a swipe that counts.
    fn check(&mut self, x: i64, y: i64, ms: i64) -> bool {
        let Some(stroke) = &self.stroke else {
            return false;
        };
        if ms.saturating_sub(stroke.ms) > SWIPE_MAX_MS {
            self.stroke = None;
            return false;
        }
        let dx = x as f64 - stroke.x as f64;
        let dy = (y as f64 - stroke.y as f64).abs();
        if dx < stroke.width as f64 * SWIPE_DISTANCE || dy > dx * SWIPE_MAX_SLOPE {
            return false;
        }
        self.stroke = None;
        if self
            .last_swipe
            .is_some_and(|last| ms >= last && ms.saturating_sub(last) < SWIPE_COOLDOWN_MS)
        {
            return false;
        }
        self.last_swipe = Some(ms);
        true
    }
}

/// Follows the watcher's lines and calls back for each swipe.
pub struct SwipeRecognizer {
    on_swipe: Box<dyn Fn() + Send + Sync>,
    state: Mutex<RecognizerState>,
}

impl SwipeRecognizer {
    pub fn feed(&self, line: &TouchLine) {
        let swiped = {
            let mut state = self.state.lock();
            match *line {
                TouchLine::Down {
                    x, y, width, ms, ..
                } => {
                    state.stroke = (x as f64 <= width as f64 * SWIPE_EDGE).then_some(Stroke {
                        x,
                        y,
                        width,
                        ms,
                    });
                    false
                }
                TouchLine::Move { x, y, ms } => state.check(x, y, ms),
                TouchLine::Info { .. } => false,
                TouchLine::Up { .. } | TouchLine::Ready { .. } => {
                    state.stroke = None;
                    false
                }
            }
        };
        // Outside the lock: the callback may do anything.
        if swiped {
            (self.on_swipe)();
        }
    }
}

pub fn create_swipe_recognizer(on_swipe: impl Fn() + Send + Sync + 'static) -> SwipeRecognizer {
    SwipeRecognizer {
        on_swipe: Box::new(on_swipe),
        state: Mutex::new(RecognizerState::default()),
    }
}
