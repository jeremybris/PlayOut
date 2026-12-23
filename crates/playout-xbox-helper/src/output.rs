//! Machine-readable output: one JSON object per line on stdout (PlayOut parses every stdout line as JSON).
//! Everything else the helper says goes to stderr.
//!
//! The lines are written by hand so that they read exactly as the original's `Utf8JsonWriter` lines did
//! (compact, fields in the order they are written, `JavaScriptEncoder.UnsafeRelaxedJsonEscaping`).

use std::io::Write;
use std::sync::Mutex;

struct State {
    last_percent: i32,
    last_phase: Option<String>,
    stages: i32,
    stage: i32,
    last_overall: i32,
}

static STATE: Mutex<State> =
    Mutex::new(State { last_percent: -1, last_phase: None, stages: 1, stage: 0, last_overall: 0 });

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The fields of one JSON object, in the order they are written.
pub struct JsonObject {
    text: String,
    first: bool,
}

impl JsonObject {
    fn new() -> Self {
        JsonObject { text: String::from("{"), first: true }
    }

    fn name(&mut self, name: &str) {
        if !self.first {
            self.text.push(',');
        }
        self.first = false;
        escape_into(&mut self.text, name);
        self.text.push(':');
    }

    pub fn string(&mut self, name: &str, value: &str) {
        self.name(name);
        escape_into(&mut self.text, value);
    }

    pub fn string_or_null(&mut self, name: &str, value: Option<&str>) {
        match value {
            Some(value) => self.string(name, value),
            None => self.null(name),
        }
    }

    pub fn number(&mut self, name: &str, value: i64) {
        self.name(name);
        self.text.push_str(&value.to_string());
    }

    pub fn unsigned(&mut self, name: &str, value: u64) {
        self.name(name);
        self.text.push_str(&value.to_string());
    }

    pub fn boolean(&mut self, name: &str, value: bool) {
        self.name(name);
        self.text.push_str(if value { "true" } else { "false" });
    }

    pub fn null(&mut self, name: &str) {
        self.name(name);
        self.text.push_str("null");
    }

    /// A nested object.
    pub fn object(&mut self, name: &str, body: impl FnOnce(&mut JsonObject)) {
        self.name(name);
        let mut inner = JsonObject::new();
        body(&mut inner);
        self.text.push_str(&inner.finish());
    }

    fn finish(mut self) -> String {
        self.text.push('}');
        self.text
    }
}

/// Code points the relaxed .NET encoder escapes although they are in the BMP: controls, format characters,
/// separators other than the plain space, private use and non-characters.
/// PORT-NOTE: .NET also escapes the code points Unicode has not assigned; without a Unicode table those are
/// written as they are here (still valid JSON, and they decode to the same text).
fn must_escape(c: char) -> bool {
    let u = c as u32;
    matches!(u,
        0x00..=0x1F | 0x7F..=0x9F                       // Cc
        | 0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x890..=0x891 | 0x8E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB                               // Cf
        | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000 // Zs but U+0020
        | 0x2028 | 0x2029                               // Zl, Zp
        | 0xE000..=0xF8FF                               // Co
        | 0xFDD0..=0xFDEF | 0xFFFE | 0xFFFF             // non-characters
    ) || u > 0xFFFF // every supplementary character is written as its surrogate pair
}

fn escape_into(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if must_escape(c) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04X}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Writes one object as one line.
pub fn line(body: impl FnOnce(&mut JsonObject)) {
    let mut object = JsonObject::new();
    body(&mut object);
    let mut text = object.finish();
    text.push_str(if cfg!(windows) { "\r\n" } else { "\n" });
    let _gate = state();
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    // A closed stdout (the caller went away) is not something to report anywhere.
    let _ = handle.write_all(text.as_bytes());
    let _ = handle.flush();
}

/// How many phases the command runs (trim, verify, chd, verify = 4): each phase change is the next stage, and
/// every progress line carries `stage`, `stages` and `overall` (0-100 across all stages, never going back), so
/// the caller's bar does not restart at each phase.
pub fn stages(count: i32) {
    state().stages = count.max(1);
}

/// Writes a progress line when the phase changes or the whole percent moves.
pub fn progress(phase: &str, percent: f64) {
    let whole = if percent.is_nan() { 0 } else { percent.floor().clamp(0.0, 100.0) as i32 };
    let (stage, stages, overall);
    {
        let mut s = state();
        let same_phase = s.last_phase.as_deref() == Some(phase);
        if same_phase && whole <= s.last_percent {
            return;
        }
        if !same_phase {
            s.stage = (s.stage + 1).min(s.stages);
        }
        s.last_phase = Some(phase.to_string());
        s.last_percent = whole;
        stage = s.stage.max(1);
        stages = s.stages;
        s.last_overall = s.last_overall.max(((stage - 1) * 100 + whole) / stages);
        overall = s.last_overall;
    }

    line(|w| {
        w.string("type", "progress");
        w.string("phase", phase);
        w.number("percent", whole as i64);
        w.number("stage", stage as i64);
        w.number("stages", stages as i64);
        w.number("overall", overall as i64);
    });
}

/// A phase whose length is unknown (validation, hashing): percent stays at 0.
pub fn phase(phase: &str) {
    progress(phase, 0.0);
}

/// The error line. `refused` marks a refusal of the input itself (not an Xbox image, damaged, wrong kind):
/// asking again gives the same answer. Without it the failure may be passing (I/O, disk space).
pub fn error(message: &str, refused: bool) {
    line(|w| {
        w.string("type", "error");
        w.string("message", message);
        if refused {
            w.boolean("refused", true);
        }
    });
}

pub fn done(fields: impl FnOnce(&mut JsonObject)) {
    line(|w| {
        w.string("type", "done");
        fields(w);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn escaped(value: &str) -> String {
        let mut out = String::new();
        escape_into(&mut out, value);
        out
    }

    #[test]
    fn escapes_like_the_relaxed_dotnet_encoder() {
        assert_eq!(escaped("a'b<c>&+"), "\"a'b<c>&+\"");
        assert_eq!(escaped("C:\\x \"y\""), "\"C:\\\\x \\\"y\\\"\"");
        assert_eq!(escaped("t\tn\nr\r\u{1}"), "\"t\\tn\\nr\\r\\u0001\"");
        assert_eq!(escaped("Halo: Test \u{2122} Edition caf\u{e9}"), "\"Halo: Test \u{2122} Edition caf\u{e9}\"");
        assert_eq!(escaped("\u{1F600}\u{a0}\u{7f}"), "\"\\uD83D\\uDE00\\u00A0\\u007F\"");
    }

    #[test]
    fn objects_keep_field_order_and_nest() {
        let mut o = JsonObject::new();
        o.string("type", "done");
        o.number("n", -3);
        o.null("xgd");
        o.object("hunkCodecs", |c| c.number("lzma", 7));
        o.boolean("ok", true);
        assert_eq!(o.finish(), r#"{"type":"done","n":-3,"xgd":null,"hunkCodecs":{"lzma":7},"ok":true}"#);
    }
}
