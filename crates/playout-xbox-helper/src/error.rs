//! The helper's failures, and how each one reads on the error line.
//!
//! The C# original told its exceptions apart by type (`UserError`, `XisoFormatException`,
//! `OperationCanceledException`, everything else); this enum carries the same distinction.

use std::fmt;
use std::io;
use std::sync::Mutex;

/// A failure of a command.
#[derive(Debug)]
pub enum HelperError {
    /// A failure to report as-is (bad input, failed verification): no diagnostics on stderr, exit code 1,
    /// `"refused":true` on the error line (C# `UserError`).
    User(String),
    /// The image is structurally not what it should be (C# `XisoFormatException`): refused as well.
    Format(String),
    /// Ctrl+C (C# `OperationCanceledException`): exit code 3.
    Cancelled,
    /// An I/O failure (C# `IOException` and friends): it may pass, so it is not a refusal.
    Io(io::Error),
    /// Any other failure, named as the C# exception type was (`InvalidDataException`, ...).
    Other { kind: &'static str, message: String },
}

pub type Result<T> = std::result::Result<T, HelperError>;

impl HelperError {
    pub fn user(message: impl Into<String>) -> Self {
        HelperError::User(message.into())
    }

    pub fn format(message: impl Into<String>) -> Self {
        HelperError::Format(message.into())
    }

    pub fn invalid_data(message: impl Into<String>) -> Self {
        HelperError::Other { kind: "InvalidDataException", message: message.into() }
    }

    pub fn io_message(message: impl Into<String>) -> Self {
        HelperError::Other { kind: "IOException", message: message.into() }
    }

    pub fn other(kind: &'static str, message: impl Into<String>) -> Self {
        HelperError::Other { kind, message: message.into() }
    }

    /// A refusal of the input (its error line carries `"refused":true`): the same input is refused again.
    pub fn is_refusal(&self) -> bool {
        matches!(self, HelperError::User(_) | HelperError::Format(_))
    }

    /// The message of the error line.
    pub fn describe(&self) -> String {
        match self {
            HelperError::User(message) => message.clone(),
            HelperError::Format(message) => {
                format!("the image is damaged or not an Xbox image: {message}")
            }
            // NOT-PORTED: the original's "a file of the Xbox helper is missing (Vendored*.dll ...)" case: this
            // helper is one executable with no library beside it, so that failure cannot happen.
            HelperError::Io(error) if is_disk_full(error) => format!("not enough disk space: {error}"),
            HelperError::Io(error) => format!("IOException: {error}{}", library_detail()),
            HelperError::Cancelled => "cancelled".to_string(),
            HelperError::Other { kind, message } => format!("{kind}: {message}{}", library_detail()),
        }
    }
}

impl fmt::Display for HelperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HelperError::User(message) => write!(f, "UserError: {message}"),
            HelperError::Format(message) => write!(f, "XisoFormatException: {message}"),
            HelperError::Cancelled => f.write_str("OperationCanceledException"),
            HelperError::Io(error) => write!(f, "IOException: {error}"),
            HelperError::Other { kind, message } => write!(f, "{kind}: {message}"),
        }
    }
}

impl std::error::Error for HelperError {}

impl From<io::Error> for HelperError {
    fn from(error: io::Error) -> Self {
        // Malformed data found while reading is not an I/O failure (the original's InvalidDataException).
        if error.kind() == io::ErrorKind::InvalidData && error.raw_os_error().is_none() {
            return HelperError::Other { kind: "InvalidDataException", message: error.to_string() };
        }
        HelperError::Io(error)
    }
}

/// ERROR_DISK_FULL (0x70) and ERROR_HANDLE_DISK_FULL (0x27) on Windows, as the original tested through the
/// exception's HResult; ENOSPC elsewhere.
fn is_disk_full(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    match error.raw_os_error() {
        Some(code) if cfg!(windows) => code == 0x70 || code == 0x27,
        Some(code) => code == 28,
        None => false,
    }
}

// ---------------------------------------------------------------- library diagnostics

/// The last few errors and warnings of the image code (the original collected XISOSharp's log through
/// `Logger.ForwardError` / `ForwardWarning`): they explain a failure that only has a generic message.
static LIBRARY_ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn remember_library_error(text: &str) {
    let line = text.trim();
    if line.is_empty() {
        return;
    }
    // stderr carries the free-form diagnostics, as the library's own log did.
    eprintln!("{line}");
    let mut errors = LIBRARY_ERRORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    errors.push(line.to_string());
    if errors.len() > 8 {
        errors.remove(0);
    }
}

pub fn library_detail() -> String {
    let errors = LIBRARY_ERRORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if errors.is_empty() {
        String::new()
    } else {
        format!(" ({})", errors.join("; "))
    }
}

// ---------------------------------------------------------------- cancellation

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The C# `CancellationToken`: set by Ctrl+C, checked by every long loop.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        CancelToken(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// `ThrowIfCancellationRequested`.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(HelperError::Cancelled)
        } else {
            Ok(())
        }
    }
}
