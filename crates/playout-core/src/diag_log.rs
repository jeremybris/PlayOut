// A plain diagnostic log written synchronously, for problems the regular log cannot show: a scan that stalls, a
// main process that freezes, a store file that will not save. Each line is on disk the moment it is written, so the
// log survives a frozen app that is killed. One file per topic in userData/logs, rotated at 5 MB.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Local};
use parking_lot::Mutex;

const MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Default)]
struct DiagState {
    ready: bool,
    written: u64,
}

/// A diagnostic log. Cloning gives another handle on the same file (they share the size count).
#[derive(Debug, Clone)]
pub struct DiagLog {
    /// The file the lines go to ('' for [`NO_DIAG`]).
    pub file: String,
    /// None: a log that writes nowhere.
    state: Option<Arc<Mutex<DiagState>>>,
}

pub(crate) fn stamp(date: &DateTime<Local>) -> String {
    date.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

/// The name the previous file is kept under: `x.log` → `x.old.log` (JS `file.replace(/\.log$/, '') + '.old.log'`).
pub(crate) fn old_file(file: &str) -> String {
    format!("{}.old.log", file.strip_suffix(".log").unwrap_or(file))
}

impl DiagLog {
    /// Append one line ("2026-11-03 19:46:22.294 <text>"). Never fails.
    pub fn line(&self, text: &str) {
        let Some(state) = &self.state else { return };
        // The lock is held over the write, so lines of two threads never interleave and the rotation happens once.
        let mut state = state.lock();
        // A diagnostic log must never break the app.
        let _ = self.write_line(&mut state, text);
    }

    /// The file the lines go to, as a path.
    pub fn file(&self) -> &Path {
        Path::new(&self.file)
    }

    fn write_line(&self, state: &mut DiagState, text: &str) -> std::io::Result<()> {
        let file = Path::new(&self.file);
        if !state.ready {
            if let Some(dir) = file.parent() {
                if !dir.as_os_str().is_empty() {
                    fs::create_dir_all(dir)?;
                }
            }
            state.written = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
            state.ready = true;
        }
        if state.written > MAX_BYTES {
            // Keep the previous file as .old.log: the run before is often the one that went wrong.
            // (Fails when another process holds it: keep appending.)
            let _ = fs::rename(file, old_file(&self.file));
            state.written = 0;
        }
        let out = format!("{} {}\n", stamp(&Local::now()), text);
        // Opened, written and closed for every line (Node's appendFileSync): the line is handed to the system at
        // once, and the file can be renamed or deleted between two lines.
        let mut handle = OpenOptions::new().create(true).append(true).open(file)?;
        handle.write_all(out.as_bytes())?;
        state.written += out.len() as u64;
        Ok(())
    }
}

pub fn create_diag_log(file: impl AsRef<Path>) -> DiagLog {
    DiagLog {
        file: file.as_ref().to_string_lossy().into_owned(),
        state: Some(Arc::new(Mutex::new(DiagState::default()))),
    }
}

/// A log that writes nowhere (tests).
pub const NO_DIAG: DiagLog = DiagLog {
    file: String::new(),
    state: None,
};
