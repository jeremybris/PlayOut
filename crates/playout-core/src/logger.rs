// The regular log (`<userData>/logs/main.log`) and the console. The original used electron-log; here every line goes
// through `tracing`, and this module owns the sink: one `tracing` subscriber that formats a line the way electron-log
// did, prints it and appends it to the file through `log_file_sink` (one append a line, so a failed write costs that
// line only).

use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::{span, Event, Level, Metadata, Subscriber};

use crate::host::host;
use crate::log_file_sink::{create_log_file_sink, LogFileSink, LogFileSinkOptions};
use crate::main_process::catch_panic;

/// electron-log itself was exported as `log`; its counterpart is `tracing` (`log::info!(..)`).
pub use tracing as log;

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static SINK: OnceLock<LogFileSink> = OnceLock::new();

const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Lines kept for the mirror until the start-up connects it to the diagnostic log (the first lines come before that).
const MIRROR_BUFFER: usize = 200;

type Mirror = Arc<dyn Fn(&str) + Send + Sync>;
static MIRROR: Mutex<Option<Mirror>> = Mutex::new(None);
static PENDING: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn to_mirror(text: &str) {
    // Called outside the lock: the mirror writes a file, and must never be able to block logging on itself.
    let mirror = MIRROR.lock().clone();
    match mirror {
        Some(mirror) => {
            // Never break logging.
            let _ = catch_panic(|| mirror(text));
        }
        None => {
            let mut pending = PENDING.lock();
            if pending.len() < MIRROR_BUFFER {
                pending.push(text.to_string());
            }
        }
    }
}

/// Send warnings, errors and regular-log write trouble to `f` (the diagnostic log, written with plain appends): a
/// second copy of what matters most, in case the regular log cannot be written. Lines logged before this call are
/// delivered now.
pub fn mirror_log_to(f: impl Fn(&str) + Send + Sync + 'static) {
    *MIRROR.lock() = Some(Arc::new(f));
    let pending: Vec<String> = std::mem::take(&mut *PENDING.lock());
    for text in pending {
        to_mirror(&text);
    }
}

fn user_data_log_path() -> Option<PathBuf> {
    // Resolved on the first write, not when the logger starts: mock runs move userData before the start-up.
    // PORT-NOTE: TS wrote no file outside Electron (unit tests); the crate's own tests write none either.
    if cfg!(test) || is_cargo_test_program() {
        return None;
    }
    Some(host().user_data_dir().join("logs").join("main.log"))
}

/// Whether this program is a test program of cargo (`target/<profile>/deps/<name>-<hash>`): the tests of the other
/// crates use this crate as it is built for the app, and must not write into the log of the user's own PlayOut.
fn is_cargo_test_program() -> bool {
    cfg!(debug_assertions)
        && std::env::current_exe().is_ok_and(|exe| {
            exe.parent()
                .and_then(std::path::Path::file_name)
                .is_some_and(|folder| folder == "deps")
        })
}

/// Whether the console shows debug lines (`NODE_ENV === 'development'`; here also a debug build).
fn console_debug() -> bool {
    cfg!(debug_assertions) || std::env::var("NODE_ENV").is_ok_and(|v| v == "development")
}

/// The longest scope name given to [`create_logger`] so far (electron-log's `maxLabelLength`).
static MAX_LABEL_LENGTH: AtomicUsize = AtomicUsize::new(0);

/// electron-log's `{scope}`: ` (name)`, padded so that the texts after it line up; blanks for a line without one.
fn scope_text(label: &str, label_length: usize) -> String {
    if label.is_empty() {
        return if label_length > 0 {
            " ".repeat(label_length + 3)
        } else {
            String::new()
        };
    }
    format!(
        "{:<width$}",
        format!(" ({label})"),
        width = label_length + 3
    )
}

/// electron-log's level names.
fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        _ => "silly",
    }
}

/// The parts of one log event: its text, the scope a [`Logger`] gave it, and any other fields (`name=value`).
#[derive(Default)]
struct LineVisitor {
    scope: Option<String>,
    message: String,
    fields: String,
}

impl LineVisitor {
    fn field(&mut self, name: &str, value: fmt::Arguments<'_>) {
        if !self.fields.is_empty() {
            self.fields.push(' ');
        }
        let _ = write!(self.fields, "{name}={value}");
    }

    fn text(&self) -> String {
        match (self.message.is_empty(), self.fields.is_empty()) {
            (_, true) => self.message.clone(),
            (true, false) => self.fields.clone(),
            (false, false) => format!("{} {}", self.message, self.fields),
        }
    }
}

impl Visit for LineVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message.push_str(value),
            "scope" => self.scope = Some(value.to_string()),
            name => self.field(name, format_args!("{value}")),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            "message" => {
                let _ = write!(self.message, "{value:?}");
            }
            "scope" => self.scope = Some(format!("{value:?}").trim_matches('"').to_string()),
            name => self.field(name, format_args!("{value:?}")),
        }
    }
}

/// The scope of a line logged with the `tracing` macros directly: its module, without the crate's name.
fn scope_of_target(target: &str) -> &str {
    target
        .strip_prefix("playout_core::")
        .or_else(|| target.strip_prefix("playout_"))
        .unwrap_or(target)
}

/// The `tracing` subscriber of the app: the console and the regular log's file.
struct LogSubscriber {
    next_span: AtomicU64,
    console_debug: bool,
}

impl Subscriber for LogSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        // PlayOut's own lines only (electron-log saw nothing of the libraries): the HTTP client and the runtime log
        // through `tracing` as well, at a volume that would bury the app's.
        metadata.target().starts_with("playout") && *metadata.level() <= Level::DEBUG
    }

    // Spans carry nothing the log shows: they get an id and are otherwise ignored.
    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed).max(1))
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        let metadata = event.metadata();
        let level = *metadata.level();
        let mut visitor = LineVisitor::default();
        event.record(&mut visitor);
        let scope = visitor
            .scope
            .clone()
            .unwrap_or_else(|| scope_of_target(metadata.target()).to_string());
        let text = visitor.text();
        let name = level_name(&level);
        let scope = scope_text(&scope, MAX_LABEL_LENGTH.load(Ordering::Relaxed));
        let now = chrono::Local::now();

        // Console: '[{h}:{i}:{s}.{ms}] [{level}] {scope} {text}', debug lines in development only. Not in the
        // crate's own tests, where it would only be noise.
        if !cfg!(test) && (level <= Level::INFO || self.console_debug) {
            // Not `eprintln!`: it panics when the console it writes to is gone (a closed pipe), and a line that
            // cannot be shown must never break the app.
            let _ = writeln!(
                std::io::stderr(),
                "[{}] [{name}] {scope} {text}",
                now.format("%H:%M:%S%.3f")
            );
        }

        // File: electron-log's file format, '[{y}-{m}-{d} {h}:{i}:{s}.{ms}] [{level}]{scope} {text}', level info.
        if level <= Level::INFO {
            let line = format!(
                "[{}] [{name}]{scope} {text}",
                now.format("%Y-%m-%d %H:%M:%S%.3f")
            );
            if let Some(sink) = SINK.get() {
                sink.write(&line);
            }
            if level <= Level::WARN {
                to_mirror(&line);
            }
        }
    }
}

/// Initialise the log once (file + console). Safe to call repeatedly, and before the host is set.
pub fn init_logger() {
    if INITIALIZED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = SINK.set(create_log_file_sink(LogFileSinkOptions {
        resolve_path: Box::new(user_data_log_path),
        max_bytes: MAX_BYTES,
        on_trouble: Box::new(to_mirror),
    }));
    // Fails when the program (a test harness, an embedding binary) installed a subscriber of its own: its choice.
    let _ = tracing::subscriber::set_global_default(LogSubscriber {
        next_span: AtomicU64::new(1),
        console_debug: console_debug(),
    });
}

/// Where the regular log is written (for the diagnostic log's first line); `None` when it is written nowhere.
pub fn log_file_path() -> Option<PathBuf> {
    SINK.get().and_then(LogFileSink::path)
}

/// A scoped logger (electron-log's `log.scope(scope)`): every line carries the scope's name.
///
/// PORT-NOTE: the TS methods took any number of values of any type (`log.warn('text', err)`); these take one
/// message, and [`Logger::warn_with`] / [`Logger::error_with`] take the error that followed it.
#[derive(Debug, Clone)]
pub struct Logger {
    scope: Arc<str>,
    silent: bool,
}

impl Logger {
    /// A logger that writes nowhere (what the tests mocked `createLogger` with).
    pub fn silent() -> Self {
        Logger {
            scope: Arc::from(""),
            silent: true,
        }
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn debug(&self, message: impl fmt::Display) {
        if !self.silent {
            tracing::debug!(scope = &*self.scope, "{message}");
        }
    }

    pub fn info(&self, message: impl fmt::Display) {
        if !self.silent {
            tracing::info!(scope = &*self.scope, "{message}");
        }
    }

    pub fn warn(&self, message: impl fmt::Display) {
        if !self.silent {
            tracing::warn!(scope = &*self.scope, "{message}");
        }
    }

    pub fn error(&self, message: impl fmt::Display) {
        if !self.silent {
            tracing::error!(scope = &*self.scope, "{message}");
        }
    }

    /// `log.warn(message, err)`.
    pub fn warn_with(&self, message: impl fmt::Display, err: impl fmt::Display) {
        if !self.silent {
            tracing::warn!(scope = &*self.scope, "{message} {err}");
        }
    }

    /// `log.error(message, err)`.
    pub fn error_with(&self, message: impl fmt::Display, err: impl fmt::Display) {
        if !self.silent {
            tracing::error!(scope = &*self.scope, "{message} {err}");
        }
    }
}

pub fn create_logger(scope: &str) -> Logger {
    init_logger();
    MAX_LABEL_LENGTH.fetch_max(scope.encode_utf16().count(), Ordering::Relaxed);
    Logger {
        scope: Arc::from(scope),
        silent: false,
    }
}

#[cfg(test)]
mod tests {
    use super::{is_cargo_test_program, scope_text};

    #[test]
    fn a_test_program_is_known_as_one() {
        assert!(is_cargo_test_program());
    }

    /// electron-log's `formatScope` with `labelPadding` on.
    #[test]
    fn pads_the_scope_to_the_longest_name() {
        assert_eq!(scope_text("tray", 6), " (tray)  ");
        assert_eq!(scope_text("window", 6), " (window)");
        assert_eq!(scope_text("longer-name", 6), " (longer-name)");
        assert_eq!(scope_text("", 6), "         ");
        assert_eq!(scope_text("", 0), "");
    }
}
