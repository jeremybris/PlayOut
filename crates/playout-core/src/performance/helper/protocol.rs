// The power helper's pipe protocol: one JSON object per line ("\n"), one request at a time, one answer per request.
//
//   {"op":"info"}                              -> {"ok":true,"method":"intel-msr","cpu":"…","minWatts":5,…}
//   {"op":"set","watts":15,"boostWatts":25}    -> {"ok":true,"watts":15,"boostWatts":25}
//   {"op":"restore"}                           -> {"ok":true}
//   {"op":"fpsStart","pids":[1234,5678]}       -> {"ok":true}            (version 2: starts its own PresentMon)
//   {"op":"fps"}                               -> {"ok":true,"fps":58.7,"frameTimeMs":17.0,"pid":1234,"frames":88}
//                                                 ({"ok":true,"fps":null} while no frames came in the last ~1.5 s)
//   {"op":"fpsStop"}                           -> {"ok":true}
//   {"op":"rtssLimit","exe":"Game.exe","fps":60} -> {"ok":true,"exe":"Game.exe","fps":60,"created":true}
//                                                 (version 3: RivaTuner's Profiles\Game.exe.cfg [Framerate] Limit;
//                                                 fps 0 puts back what was there before PlayOut's first change)
//   {"op":"rtssSelf","exe":"PlayOut.exe"}      -> {"ok":true,"changed":true}   (version 3: [Hooking] EnableHooking=0)
//   {"op":"rtssRestore"}                       -> {"ok":true,"restored":3}     (version 3: every limit and exclusion
//                                                 PlayOut wrote put back, before the helper is removed)
//   {"op":"memTrim","pids":[1234],"shell":false,"purgeBelowMb":1024,"createdBefore":1700000000000}
//                                              -> {"ok":true,"id":7}
//                                                 (version 4: starts a memory cleanup in the background, so the pipe
//                                                 keeps answering Dynamic TDP's readings: the working sets of these
//                                                 pids, the modified list, the low-priority standby list, the whole
//                                                 standby list only when less than purgeBelowMb is free by then
//                                                 and the list holds at least that much, and memory combining. A
//                                                 process created at or after createdBefore (Unix ms: when the pid
//                                                 list was read) is left alone)
//   {"op":"memResult"}                         -> {"ok":true,"id":7,"running":true}, then
//                                                 {"ok":true,"id":7,"running":false,"steps":{…}} (version 4)
//   anything that fails                        -> {"ok":false,"error":"…"}
//
// The pipe is \\.\pipe\PlayOutPower-<user SID> (the user who installed the helper, from user.sid); only that user,
// SYSTEM and Administrators may open it (network logons are denied).

use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::memory::{MemoryPassSteps, MemoryStep, MemoryStepState};
use playout_shared::overlay_extras::FRAME_LIMIT_MAX;
use regex::Regex;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::i18n::t_main;
use crate::performance::memory::trim_cs::{
    parse_elapsed_ms, parse_trim_counts, TrimCounts, TRIM_CS_MAX_PIDS,
};
use crate::rtss::memory::is_profile_exe;

pub const HELPER_PROTOCOL_VERSION: i64 = 4;
/// The first version that measures frame rates (fpsStart / fps / fpsStop): what Dynamic TDP needs.
pub const HELPER_FPS_VERSION: i64 = 2;
/// The first version that writes RivaTuner per-game profiles (rtssLimit / rtssSelf): the frame rate limit tile.
pub const HELPER_RTSS_VERSION: i64 = 3;
/// The first version that frees memory system-wide (memTrim / memResult): Settings › System's "Free up memory".
pub const HELPER_MEMORY_VERSION: i64 = 4;

/// Highest frame rate limit the helper accepts (FRAME_LIMIT_MAX in playout_shared::overlay_extras).
pub const MAX_RTSS_FPS: i64 = FRAME_LIMIT_MAX;

/// At most this many pids per fpsStart (the helper refuses more).
pub const MAX_FPS_PIDS: usize = 64;

/// At most this many pids per memTrim (the helper refuses the whole request above it).
pub const MAX_TRIM_PIDS: usize = TRIM_CS_MAX_PIDS as usize;
/// The largest purgeBelowMb the helper takes (1 TB).
pub const MAX_PURGE_BELOW_MB: i64 = 1_048_576;

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// A request to the helper. Serialized as the TS object: `op` first, then the fields in this order.
#[derive(Debug, Clone, PartialEq)]
pub enum HelperRequest {
    Info,
    Set {
        watts: Option<f64>,
        boost_watts: Option<f64>,
    },
    Restore,
    FpsStart {
        pids: Vec<i64>,
    },
    Fps,
    FpsStop,
    RtssLimit {
        exe: String,
        fps: i64,
    },
    RtssSelf {
        exe: String,
    },
    RtssRestore,
    MemTrim {
        pids: Vec<i64>,
        shell: bool,
        purge_below_mb: i64,
        created_before: i64,
    },
    MemResult,
}

/// A number as `JSON.stringify` writes it: whole numbers without a fraction, NaN and the infinities as null.
fn js_number(value: f64) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER as f64 {
        return Value::from(value as i64);
    }
    Value::from(value)
}

/// A number as a template string writes it (`${n}`): 'NaN', 'Infinity', whole numbers without a fraction.
fn js_number_text(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_string()
    } else if value.is_infinite() {
        if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
    } else if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

impl HelperRequest {
    /// The request's `op`.
    pub fn op(&self) -> &'static str {
        match self {
            HelperRequest::Info => "info",
            HelperRequest::Set { .. } => "set",
            HelperRequest::Restore => "restore",
            HelperRequest::FpsStart { .. } => "fpsStart",
            HelperRequest::Fps => "fps",
            HelperRequest::FpsStop => "fpsStop",
            HelperRequest::RtssLimit { .. } => "rtssLimit",
            HelperRequest::RtssSelf { .. } => "rtssSelf",
            HelperRequest::RtssRestore => "rtssRestore",
            HelperRequest::MemTrim { .. } => "memTrim",
            HelperRequest::MemResult => "memResult",
        }
    }

    /// The JSON object that goes on the pipe (keys in the TS order).
    pub fn to_value(&self) -> Value {
        let mut o = Map::new();
        o.insert("op".to_string(), Value::from(self.op()));
        match self {
            HelperRequest::Info
            | HelperRequest::Restore
            | HelperRequest::Fps
            | HelperRequest::FpsStop
            | HelperRequest::RtssRestore
            | HelperRequest::MemResult => {}
            HelperRequest::Set { watts, boost_watts } => {
                o.insert("watts".to_string(), watts.map_or(Value::Null, js_number));
                o.insert(
                    "boostWatts".to_string(),
                    boost_watts.map_or(Value::Null, js_number),
                );
            }
            HelperRequest::FpsStart { pids } => {
                o.insert("pids".to_string(), Value::from(pids.clone()));
            }
            HelperRequest::RtssLimit { exe, fps } => {
                o.insert("exe".to_string(), Value::from(exe.as_str()));
                o.insert("fps".to_string(), Value::from(*fps));
            }
            HelperRequest::RtssSelf { exe } => {
                o.insert("exe".to_string(), Value::from(exe.as_str()));
            }
            HelperRequest::MemTrim {
                pids,
                shell,
                purge_below_mb,
                created_before,
            } => {
                o.insert("pids".to_string(), Value::from(pids.clone()));
                o.insert("shell".to_string(), Value::from(*shell));
                o.insert("purgeBelowMb".to_string(), Value::from(*purge_below_mb));
                o.insert("createdBefore".to_string(), Value::from(*created_before));
            }
        }
        Value::Object(o)
    }
}

impl Serialize for HelperRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

/// The frame rate of the measured process with the most presents (rolling ~1.5 s), or fps None without frames.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FpsReading {
    pub fps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_time_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<f64>,
    /// False when the helper's PresentMon is not running (stopped, or every measured process exited).
    pub running: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HelperMethod {
    #[serde(rename = "intel-msr")]
    IntelMsr,
    #[serde(rename = "ryzen-smu")]
    RyzenSmu,
}

impl HelperMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            HelperMethod::IntelMsr => "intel-msr",
            HelperMethod::RyzenSmu => "ryzen-smu",
        }
    }
}

impl std::fmt::Display for HelperMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for HelperMethod {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "intel-msr" => Ok(HelperMethod::IntelMsr),
            "ryzen-smu" => Ok(HelperMethod::RyzenSmu),
            other => Err(anyhow::anyhow!("unknown HelperMethod: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HelperInfo {
    /// Always true (an answer that is not ok is an error, never a HelperInfo).
    pub ok: bool,
    /// None when the helper found no method on this CPU (see message).
    pub method: Option<HelperMethod>,
    pub cpu: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_watts: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_watts: Option<f64>,
    /// Package power now (Intel: from the energy counter; AMD: the PM table), watts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_watts: Option<f64>,
    /// The sustained and boost limits in force now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watts: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_watts: Option<f64>,
    /// Intel: MSR 0x610's lock bit is set, the limits cannot be changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub version: i64,
}

/// The helper's answer: `{ ok: true, ... }` with whatever else it says (the `ok` key stays in the map), or
/// `{ ok: false, error }`.
#[derive(Debug, Clone, PartialEq)]
pub enum HelperResponse {
    Ok(IndexMap<String, Value>),
    Error { error: String },
}

impl HelperResponse {
    /// The answer's `ok`.
    pub fn ok(&self) -> bool {
        matches!(self, HelperResponse::Ok(_))
    }

    /// A parsed JSON value as an answer (what [`parse_response`] does after reading the line): an object with a
    /// boolean `ok`; anything else is not the helper's.
    pub fn from_value(value: Value) -> anyhow::Result<HelperResponse> {
        let Value::Object(o) = value else {
            return Err(anyhow::anyhow!(t_main(
                "mainPerformance.helper.unexpected",
                None
            )));
        };
        match o.get("ok") {
            Some(Value::Bool(true)) => Ok(HelperResponse::Ok(o.into_iter().collect())),
            Some(Value::Bool(false)) => Ok(HelperResponse::Error {
                error: match o.get("error") {
                    Some(Value::String(error)) => error.clone(),
                    _ => t_main("mainPerformance.helper.failed", None),
                },
            }),
            _ => Err(anyhow::anyhow!(t_main(
                "mainPerformance.helper.unexpected",
                None
            ))),
        }
    }

    /// The answer as the JSON object it came as.
    pub fn to_value(&self) -> Value {
        match self {
            HelperResponse::Ok(o) => {
                Value::Object(o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            }
            HelperResponse::Error { error } => {
                let mut o = Map::new();
                o.insert("ok".to_string(), Value::Bool(false));
                o.insert("error".to_string(), Value::from(error.as_str()));
                Value::Object(o)
            }
        }
    }

    /// The fields of an ok answer; the helper's error otherwise (`if (!res.ok) throw new Error(res.error)`).
    fn fields(&self) -> anyhow::Result<&IndexMap<String, Value>> {
        match self {
            HelperResponse::Ok(o) => Ok(o),
            HelperResponse::Error { error } => Err(anyhow::anyhow!(error.clone())),
        }
    }
}

impl Serialize for HelperResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

// JS's `\d` is ASCII only.
static SID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^S-1-5-21(-[0-9]+){3,4}$|^S-1-5-[0-9]+$").expect("a valid pattern")
});

pub fn helper_pipe_name(sid: &str) -> anyhow::Result<String> {
    if !SID.is_match(sid) {
        return Err(anyhow::anyhow!("Not a user SID: {sid}"));
    }
    Ok(format!("PlayOutPower-{sid}"))
}

pub fn helper_pipe_path(sid: &str) -> anyhow::Result<String> {
    Ok(format!("\\\\.\\pipe\\{}", helper_pipe_name(sid)?))
}

pub fn encode_request(req: &HelperRequest) -> String {
    format!("{}\n", req.to_value())
}

/// Longest line accepted; a helper answer is a few hundred bytes.
pub const MAX_LINE: usize = 64 * 1024;

/// What JavaScript's `String.prototype.trim` removes (white space and line terminators).
fn is_js_white_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Splits a byte stream into lines (UTF-8, "\n" or "\r\n"), keeping a partial line between chunks. A line longer
/// than MAX_LINE fails: the other end is not the helper.
#[derive(Debug, Default)]
pub struct LineDecoder {
    buffer: String,
    /// The bytes of a character cut by the end of the last chunk (`TextDecoder`'s `stream: true`).
    pending: Vec<u8>,
    /// The decoder has produced text: a byte order mark is only dropped at the very start of the stream.
    started: bool,
}

impl LineDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// The streaming UTF-8 decode of `TextDecoder('utf-8')`: invalid bytes become U+FFFD, a character cut by the
    /// end of the chunk waits for the next one, and a leading byte order mark is dropped.
    fn decode(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        let bytes = std::mem::take(&mut self.pending);
        let mut out = String::new();
        let mut rest: &[u8] = &bytes;
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    rest = &[];
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    // Valid by from_utf8's own answer.
                    out.push_str(&String::from_utf8_lossy(&rest[..valid]));
                    match err.error_len() {
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid + bad..];
                        }
                        None => {
                            self.pending = rest[valid..].to_vec();
                            rest = &[];
                        }
                    }
                }
            }
        }
        if !self.started && !out.is_empty() {
            self.started = true;
            if let Some(without_bom) = out.strip_prefix('\u{FEFF}') {
                return without_bom.to_string();
            }
        }
        out
    }

    fn take_lines(&mut self) -> anyhow::Result<Vec<String>> {
        let mut lines: Vec<String> = Vec::new();
        while let Some(i) = self.buffer.find('\n') {
            let line = &self.buffer[..i];
            let line = line.strip_suffix('\r').unwrap_or(line);
            if !line.trim_matches(is_js_white_space).is_empty() {
                lines.push(line.to_string());
            }
            self.buffer.drain(..=i);
        }
        // `buffer.length` counts UTF-16 units, never more than the UTF-8 bytes.
        if self.buffer.len() > MAX_LINE && self.buffer.encode_utf16().count() > MAX_LINE {
            self.buffer.clear();
            return Err(anyhow::anyhow!(t_main(
                "mainPerformance.helper.lineTooLong",
                None
            )));
        }
        Ok(lines)
    }

    /// A chunk of bytes from the pipe; the complete lines it ends.
    pub fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<String>> {
        let text = self.decode(chunk);
        self.buffer.push_str(&text);
        self.take_lines()
    }

    /// The same for a chunk that is already text (the TS `push(chunk: string)`).
    pub fn push_str(&mut self, chunk: &str) -> anyhow::Result<Vec<String>> {
        self.buffer.push_str(chunk);
        self.take_lines()
    }
}

pub fn parse_response(line: &str) -> anyhow::Result<HelperResponse> {
    let value: Value = serde_json::from_str(line)
        .map_err(|_| anyhow::anyhow!(t_main("mainPerformance.helper.notJson", None)))?;
    HelperResponse::from_value(value)
}

/// `typeof v === 'number' && Number.isFinite(v) ? v : undefined` (a JSON number is always finite).
fn finite_or_undefined(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// `typeof v === 'number' && Number.isInteger(v) ? v : undefined`.
fn integer_or_undefined(v: Option<&Value>) -> Option<i64> {
    let Some(Value::Number(n)) = v else {
        return None;
    };
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    // 60.0 is a whole number to JavaScript; so is anything too large for an i64 (kept at the i64's end).
    n.as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
        .map(|f| f as i64)
}

fn non_empty_string(v: Option<&Value>) -> Option<&str> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    }
}

/// Pids worth sending: whole, above the idle and System processes, no repeats, at most MAX_FPS_PIDS.
///
/// PORT-NOTE: the pids are whole numbers by type here (u32 or i64, whichever the caller has).
pub fn clean_pids<P: Copy + Into<i64>>(pids: &[P]) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for p in pids {
        let p: i64 = (*p).into();
        if p > 4 && p <= 0xffff_ffff && !out.contains(&p) {
            out.push(p);
        }
    }
    out.truncate(MAX_FPS_PIDS);
    out
}

pub fn parse_fps(res: &HelperResponse) -> anyhow::Result<FpsReading> {
    let o = res.fields()?;
    let fps = finite_or_undefined(o.get("fps"));
    let running = o.get("running") != Some(&Value::Bool(false));
    let Some(fps) = fps.filter(|fps| *fps > 0.0) else {
        return Ok(FpsReading {
            fps: None,
            frame_time_ms: None,
            pid: None,
            frames: None,
            running,
        });
    };
    Ok(FpsReading {
        fps: Some(fps),
        frame_time_ms: finite_or_undefined(o.get("frameTimeMs")),
        pid: integer_or_undefined(o.get("pid")),
        frames: finite_or_undefined(o.get("frames")),
        running,
    })
}

pub fn parse_info(res: &HelperResponse) -> anyhow::Result<HelperInfo> {
    let o = res.fields()?;
    let method = match o.get("method") {
        Some(Value::String(m)) if m == "intel-msr" => Some(HelperMethod::IntelMsr),
        Some(Value::String(m)) if m == "ryzen-smu" => Some(HelperMethod::RyzenSmu),
        _ => None,
    };
    // PORT-NOTE: the version is an i64 here; a fractional one (never sent) is cut down to the whole version below
    // it, which every `version >= N` gate reads the same way.
    let version = match o.get("version") {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.floor() as i64))
            .unwrap_or(0),
        _ => 0,
    };
    Ok(HelperInfo {
        ok: true,
        method,
        cpu: match o.get("cpu") {
            Some(Value::String(cpu)) => cpu.clone(),
            _ => String::new(),
        },
        min_watts: finite_or_undefined(o.get("minWatts")),
        max_watts: finite_or_undefined(o.get("maxWatts")),
        current_watts: finite_or_undefined(o.get("currentWatts")),
        watts: finite_or_undefined(o.get("watts")),
        boost_watts: finite_or_undefined(o.get("boostWatts")),
        locked: if o.get("locked") == Some(&Value::Bool(true)) {
            Some(true)
        } else {
            None
        },
        message: non_empty_string(o.get("message")).map(str::to_string),
        version,
    })
}

fn is_rtss_fps_number(fps: i64) -> bool {
    (0..=MAX_RTSS_FPS).contains(&fps)
}

/// A frame rate limit the helper takes: a whole number from 0 (put back) to MAX_RTSS_FPS.
pub fn is_rtss_fps(fps: &Value) -> bool {
    integer_or_undefined(Some(fps)).is_some_and(is_rtss_fps_number)
}

/// Checks an rtssLimit request before it is sent (the helper checks it again).
pub fn rtss_limit_request(exe: &str, fps: i64) -> anyhow::Result<HelperRequest> {
    if !is_profile_exe(exe) {
        return Err(anyhow::anyhow!("Not a program name: {exe}"));
    }
    if !is_rtss_fps_number(fps) {
        return Err(anyhow::anyhow!("Not a frame rate limit: {fps}"));
    }
    Ok(HelperRequest::RtssLimit {
        exe: exe.to_string(),
        fps,
    })
}

pub fn rtss_self_request(exe: &str) -> anyhow::Result<HelperRequest> {
    if !is_profile_exe(exe) {
        return Err(anyhow::anyhow!("Not a program name: {exe}"));
    }
    Ok(HelperRequest::RtssSelf {
        exe: exe.to_string(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RtssLimitResult {
    pub exe: String,
    pub fps: i64,
    /// The profile file did not exist before PlayOut's first limit for this program.
    pub created: bool,
}

pub fn parse_rtss_limit(
    res: &HelperResponse,
    exe: &str,
    fps: i64,
) -> anyhow::Result<RtssLimitResult> {
    let o = res.fields()?;
    Ok(RtssLimitResult {
        exe: non_empty_string(o.get("exe")).unwrap_or(exe).to_string(),
        fps: integer_or_undefined(o.get("fps"))
            .filter(|fps| is_rtss_fps_number(*fps))
            .unwrap_or(fps),
        created: o.get("created") == Some(&Value::Bool(true)),
    })
}

/// What [`parse_rtss_restore`] answers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RtssRestoreResult {
    pub restored: i64,
}

/// rtssRestore's answer: how many profiles were put back; fails with the helper's error.
pub fn parse_rtss_restore(res: &HelperResponse) -> anyhow::Result<RtssRestoreResult> {
    let o = res.fields()?;
    Ok(RtssRestoreResult {
        restored: integer_or_undefined(o.get("restored"))
            .filter(|n| *n >= 0)
            .unwrap_or(0),
    })
}

/// What [`parse_rtss_self`] answers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RtssSelfResult {
    pub changed: bool,
}

pub fn parse_rtss_self(res: &HelperResponse) -> anyhow::Result<RtssSelfResult> {
    let o = res.fields()?;
    Ok(RtssSelfResult {
        changed: o.get("changed") == Some(&Value::Bool(true)),
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MemoryTrimOptions {
    /// explorer.exe may be trimmed (the running game is in front); the helper refuses it otherwise.
    pub shell: bool,
    /// When the process list the pids come from was read (epoch milliseconds): the helper leaves every process
    /// created at or after it alone, so a process id reused since then is never trimmed.
    pub created_before: i64,
    /// Drop the whole standby cache when less than this is free (not merely available: the cache itself counts as
    /// available) after the earlier steps and the cache holds at least this much; 0: never.
    pub purge_below_mb: f64,
}

/// Checks a memTrim request before it is sent (the helper checks it again and refuses the whole request): whole pids
/// above 4, no repeats, at most MAX_TRIM_PIDS; a whole purgeBelowMb from 0 to MAX_PURGE_BELOW_MB; createdBefore a
/// whole number of milliseconds above 0.
///
/// PORT-NOTE: the pids are whole numbers by type here (u32 or i64, whichever the caller has), and they are always a
/// list: the TS checks for a fractional pid, a pid that is not a number and "not a list" have nothing to refuse.
pub fn mem_trim_request<P: Copy + Into<i64>>(
    pids: &[P],
    options: &MemoryTrimOptions,
) -> anyhow::Result<HelperRequest> {
    let mut clean: Vec<i64> = Vec::new();
    for p in pids {
        let p: i64 = (*p).into();
        if p <= 4 || p > 0x7fff_ffff {
            return Err(anyhow::anyhow!("Not a process id: {p}"));
        }
        if !clean.contains(&p) {
            clean.push(p);
        }
    }
    if clean.len() > MAX_TRIM_PIDS {
        return Err(anyhow::anyhow!("Too many processes to trim at once."));
    }
    let below = options.purge_below_mb;
    if !below.is_finite()
        || below.fract() != 0.0
        || below < 0.0
        || below > MAX_PURGE_BELOW_MB as f64
    {
        return Err(anyhow::anyhow!(
            "Not a memory amount: {}",
            js_number_text(below)
        ));
    }
    let before = options.created_before;
    if before > MAX_SAFE_INTEGER || before <= 0 {
        return Err(anyhow::anyhow!("Not a time: {before}"));
    }
    Ok(HelperRequest::MemTrim {
        pids: clean,
        shell: options.shell,
        purge_below_mb: below as i64,
        created_before: before,
    })
}

/// What the helper answers a memTrim while its last cleanup is still running (csharp.rs Mem.Busy).
pub const HELPER_MEMORY_BUSY: &str = "A memory cleanup is already running.";

/// The helper is, or may still be, running a memory cleanup that this request did not get the result of: it was busy
/// with an earlier one, or the one just started was lost or did not end in time. Nobody else may trim meanwhile.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct HelperMemoryBusyError {
    pub message: String,
    /// The TS `ErrorOptions.cause`.
    #[source]
    pub cause: Option<anyhow::Error>,
}

impl HelperMemoryBusyError {
    pub fn new(message: impl Into<String>, cause: Option<anyhow::Error>) -> Self {
        HelperMemoryBusyError {
            message: message.into(),
            cause,
        }
    }
}

/// What [`parse_mem_start`] answers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemStart {
    pub id: i64,
}

/// memTrim's answer: the id memResult reports this cleanup under.
pub fn parse_mem_start(res: &HelperResponse) -> anyhow::Result<MemStart> {
    let o = match res {
        HelperResponse::Ok(o) => o,
        HelperResponse::Error { error } => {
            if error == HELPER_MEMORY_BUSY {
                return Err(HelperMemoryBusyError::new(error.clone(), None).into());
            }
            return Err(anyhow::anyhow!(error.clone()));
        }
    };
    match integer_or_undefined(o.get("id")).filter(|id| *id > 0) {
        Some(id) => Ok(MemStart { id }),
        None => Err(anyhow::anyhow!(t_main(
            "mainPerformance.memory.helperDidNotStart",
            None
        ))),
    }
}

/// What the helper's cleanup did: the steps in order, and the working-set counts.
#[derive(Debug, Clone, PartialEq)]
pub struct HelperMemoryResult {
    pub steps: MemoryPassSteps,
    pub counts: TrimCounts,
    /// How long the whole cleanup took in the helper; absent when the helper did not say.
    pub total_ms: Option<i64>,
}

/// memResult's answer: the cleanup `id` is still running, or what it did.
#[derive(Debug, Clone, PartialEq)]
pub struct HelperMemoryState {
    pub id: i64,
    pub running: bool,
    pub result: Option<HelperMemoryResult>,
}

static NULL: Value = Value::Null;

/// `o[key]` of something that may not be an object (undefined reads as null here).
fn field<'a>(raw: &'a Value, key: &str) -> &'a Value {
    raw.as_object().and_then(|o| o.get(key)).unwrap_or(&NULL)
}

fn parse_step(raw: &Value) -> Option<MemoryStep> {
    let o = raw.as_object()?;
    let state = match o.get("state") {
        Some(Value::String(s)) if s == "done" => MemoryStepState::Done,
        Some(Value::String(s)) if s == "failed" => MemoryStepState::Failed,
        Some(Value::String(s)) if s == "skipped" => MemoryStepState::Skipped,
        _ => return None,
    };
    // A skipped step took no time; a missing or invalid "ms" (a helper from before timings) leaves the step as it is.
    let ms = if state == MemoryStepState::Skipped {
        None
    } else {
        parse_elapsed_ms(o.get("ms").unwrap_or(&NULL))
    };
    Some(MemoryStep {
        state,
        detail: non_empty_string(o.get("detail")).map(str::to_string),
        ms,
    })
}

/// The steps of a finished cleanup; a step the helper did not report is 'failed' (never taken as done).
pub fn parse_mem_steps(raw: &Value) -> HelperMemoryResult {
    let missing = MemoryStep {
        state: MemoryStepState::Failed,
        detail: Some(t_main("mainPerformance.memory.notReported", None)),
        ms: None,
    };
    let step = |name: &str| parse_step(field(raw, name)).unwrap_or_else(|| missing.clone());
    let steps = MemoryPassSteps {
        working_sets: step("workingSets"),
        modified_list: Some(step("modifiedList")),
        low_priority_standby: Some(step("lowPriorityStandby")),
        standby: Some(step("standby")),
        combine: Some(step("combine")),
    };
    HelperMemoryResult {
        steps,
        counts: parse_trim_counts(field(raw, "workingSets")),
        total_ms: parse_elapsed_ms(field(raw, "totalMs")),
    }
}

pub fn parse_mem_result(res: &HelperResponse) -> anyhow::Result<HelperMemoryState> {
    let o = res.fields()?;
    let id = integer_or_undefined(o.get("id")).unwrap_or(0);
    if o.get("running") == Some(&Value::Bool(true)) {
        return Ok(HelperMemoryState {
            id,
            running: true,
            result: None,
        });
    }
    // `typeof steps === 'object'`: an array counts too (every step of it reads as not reported).
    match o.get("steps") {
        Some(steps) if steps.is_object() || steps.is_array() => Ok(HelperMemoryState {
            id,
            running: false,
            result: Some(parse_mem_steps(steps)),
        }),
        _ => Ok(HelperMemoryState {
            id,
            running: false,
            result: None,
        }),
    }
}
