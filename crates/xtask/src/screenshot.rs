//! `cargo xtask screenshot [library detail ...] [--no-build]` (the port of scripts/screenshot.mjs).
//!
//! Build the app and capture each UI screen with the mock API. Output: docs/screenshots/<screen>.png (1920x1080).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Result};

use crate::dist::{cargo, run_command};

/// The screens the app can show for a capture (`--screen=<name>`).
pub const SCREENS: [&str; 13] = [
    "library",
    "library-large",
    "library-settings",
    "detail",
    "detail-install",
    "detail-installing",
    "addgames",
    "settings",
    "settings-metadata",
    "settings-streaming",
    "search",
    "empty",
    "quickpanel",
];

/// `new Date(ms).toISOString()`.
fn iso(ms: f64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| "Invalid Date".to_string())
}

/// The modification time of a file in ms since the epoch, or `None` when it does not exist.
pub fn file_time_ms(target: &Path) -> Option<f64> {
    let modified = std::fs::metadata(target).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs_f64()
            * 1000.0,
    )
}

/// Fails unless `target` exists and was written at or after `started_at` (ms since the epoch); `file_time` reads
/// a file's time (`None`: no such file), [`file_time_ms`] for the real file system.
///
/// A capture run that cannot get PlayOut's single-instance lock (another PlayOut is open) quits with exit code 0
/// without writing anything, so the exit code alone cannot tell a skipped capture from a successful one.
pub fn assert_captured_with(
    target: &Path,
    started_at: f64,
    file_time: &dyn Fn(&Path) -> Option<f64>,
) -> Result<()> {
    let Some(mtime) = file_time(target) else {
        // PORT-NOTE: "`cargo run`" stands where the original named `npm run dev`.
        bail!(
            "{} was not written. Is another PlayOut instance (or `cargo run`) running? Mock runs need the \
             single-instance lock.",
            target.display()
        );
    };
    if mtime < started_at {
        bail!(
            "{} was not updated (file time {} predates this run). Is another PlayOut instance running?",
            target.display(),
            iso(mtime)
        );
    }
    Ok(())
}

/// [`assert_captured_with`] on the real file system.
pub fn assert_captured(target: &Path, started_at: f64) -> Result<()> {
    assert_captured_with(target, started_at, &file_time_ms)
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// The screens to capture for the command's arguments: those named, all when none is; an unknown name is refused
/// (a name the app does not know opens the Library and would be written as <name>.png).
pub fn wanted_screens(args: &[String]) -> Result<Vec<String>> {
    let wanted: Vec<String> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .collect();
    let screens = if wanted.is_empty() {
        SCREENS.iter().map(|s| s.to_string()).collect()
    } else {
        wanted
    };
    let unknown: Vec<&str> = screens
        .iter()
        .filter(|s| !SCREENS.contains(&s.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        bail!(
            "unknown screen(s): {} (known: {})",
            unknown.join(", "),
            SCREENS.join(", ")
        );
    }
    Ok(screens)
}

/// The program the captures run: the development build of crates/playout (as the original ran the unpackaged
/// app), `target/debug/playout[.exe]`.
pub fn program(root: &Path) -> PathBuf {
    let base = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    base.join("debug").join(if cfg!(windows) {
        "playout.exe"
    } else {
        "playout"
    })
}

/// The command.
pub fn run(root: &Path, args: &[String]) -> Result<bool> {
    let screens = wanted_screens(args)?;
    let skip_build = args.iter().any(|a| a == "--no-build");
    let program = program(root);
    if !skip_build || !program.exists() {
        run_command(cargo().current_dir(root).args(["build", "-p", "playout"]))?;
    }
    for screen in screens {
        let target = root
            .join("docs")
            .join("screenshots")
            .join(format!("{screen}.png"));
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        println!("capturing {screen} -> {}", target.display());
        // File times have coarser resolution than the clock on some file systems; allow a 2 s skew.
        let started_at = now_ms() - 2000.0;
        run_command(Command::new(&program).current_dir(root).args([
            "--mock".to_string(),
            format!("--screen={screen}"),
            format!("--screenshot={}", target.display()),
        ]))?;
        assert_captured(&target, started_at)?;
    }
    println!("done");
    Ok(true)
}
