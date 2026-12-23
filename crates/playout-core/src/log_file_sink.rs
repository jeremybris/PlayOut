// The regular log's file writer. electron-log's own file transport opened the file once, and if that first open failed
// (a lock, an antivirus scan, a folder that is not there yet) it kept a dead file for the life of the process: every
// later line was dropped and the only complaint went to the console, which a packaged app does not have. This sink
// appends each line on its own, so a failed write costs that one line only, and it reports the first failure of a
// streak and the recovery after it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;

/// Resolved on every write until it returns a path: userData may not be final when the first line is logged.
pub type ResolveLogPath = Box<dyn Fn() -> Option<PathBuf> + Send + Sync>;
/// Told when writing starts failing (with the error) and when it works again.
pub type LogTroubleReporter = Box<dyn Fn(&str) + Send + Sync>;

pub struct LogFileSinkOptions {
    /// Resolved on every write until it returns a path: userData may not be final when the first line is logged.
    pub resolve_path: ResolveLogPath,
    pub max_bytes: u64,
    /// Told when writing starts failing (with the error) and when it works again.
    pub on_trouble: LogTroubleReporter,
}

struct SinkState {
    file: Option<PathBuf>,
    /// The file's size; `None`: not known (the folder and the size are checked on the next write).
    size: Option<u64>,
    failing: bool,
    failed_writes: u64,
    streak: u64,
}

/// The regular log's file: one append a line.
pub struct LogFileSink {
    options: LogFileSinkOptions,
    state: Mutex<SinkState>,
}

pub fn create_log_file_sink(options: LogFileSinkOptions) -> LogFileSink {
    LogFileSink {
        options,
        state: Mutex::new(SinkState {
            file: None,
            size: None,
            failing: false,
            failed_writes: 0,
            streak: 0,
        }),
    }
}

/// `target.replace(/\.log$/, '') + '.old.log'`.
fn old_log_path(target: &Path) -> PathBuf {
    let text = target.to_string_lossy();
    let stem = text.strip_suffix(".log").unwrap_or(&text);
    PathBuf::from(format!("{stem}.old.log"))
}

impl LogFileSink {
    fn resolve(&self, state: &mut SinkState) -> Option<PathBuf> {
        if state.file.is_none() {
            state.file = (self.options.resolve_path)();
        }
        state.file.clone()
    }

    /// The file this sink writes, or `None` when it cannot be resolved yet.
    pub fn path(&self) -> Option<PathBuf> {
        let mut state = self.state.lock();
        self.resolve(&mut state)
    }

    /// Lines lost since the sink started.
    pub fn failed_writes(&self) -> u64 {
        self.state.lock().failed_writes
    }

    fn append(&self, state: &mut SinkState, target: &Path, line: &str) -> std::io::Result<()> {
        let mut size = match state.size {
            Some(size) => size,
            None => {
                if let Some(dir) = target.parent() {
                    fs::create_dir_all(dir)?;
                }
                let size = fs::metadata(target).map(|m| m.len()).unwrap_or(0);
                state.size = Some(size);
                size
            }
        };
        if size > self.options.max_bytes {
            // Held by another process: keep appending.
            let _ = fs::rename(target, old_log_path(target));
            size = 0;
            state.size = Some(0);
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(target)?;
        file.write_all(line.as_bytes())?;
        state.size = Some(size + line.len() as u64);
        Ok(())
    }

    /// Append one line (a newline is added). Never fails.
    pub fn write(&self, text: &str) {
        // Reported after the lock is released: the reporter may log, and a log line comes back here.
        let mut report: Option<String> = None;
        {
            let mut state = self.state.lock();
            let Some(target) = self.resolve(&mut state) else {
                return;
            };
            let line = format!("{text}\n");
            match self.append(&mut state, &target, &line) {
                Ok(()) => {
                    if state.failing {
                        state.failing = false;
                        report = Some(format!(
                            "regular log {} is writable again ({} line(s) lost)",
                            target.display(),
                            state.streak
                        ));
                        state.streak = 0;
                    }
                }
                Err(err) => {
                    state.failed_writes += 1;
                    state.streak += 1;
                    // Re-check the folder and size on the next write: the folder may have been removed.
                    state.size = None;
                    if !state.failing {
                        state.failing = true;
                        report = Some(format!(
                            "regular log {} cannot be written: {err}",
                            target.display()
                        ));
                    }
                }
            }
        }
        if let Some(text) = report {
            // A reporter must never break logging.
            let _ = crate::main_process::catch_panic(|| (self.options.on_trouble)(&text));
        }
    }
}
