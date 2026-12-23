//! `cargo xtask bench-art [300|3000]` (the port of scripts/bench-art.mjs): the simulated-clock benchmark of the
//! art pipeline (docs/ARCHITECTURE.md §4.6 "Art pipeline", §7).
//!
//! Runs playout-core's `scrapers::metadata_service_bench_tests` (the port of
//! src/main/scrapers/metadata-service.bench.test.ts) with PLAYOUT_BENCH=1 for the 300-game library and then the
//! 3,000-game one (both rows of the acceptance table; a number argument or PLAYOUT_BENCH_GAMES runs only that
//! size), prints the before/after tables and asserts the acceptance numbers. No network, no user data.

use std::path::Path;

use anyhow::{Context, Result};

use crate::dist::cargo;

/// The test module the benchmark lives in.
pub const BENCH_TEST: &str = "scrapers::metadata_service_bench_tests";

/// The library sizes to run: the one named by the first argument or by PLAYOUT_BENCH_GAMES, else both.
pub fn sizes(first_arg: Option<&str>, env_games: Option<&str>) -> Vec<String> {
    match first_arg.or(env_games) {
        Some(only) => vec![only.to_string()],
        None => vec!["300".to_string(), "3000".to_string()],
    }
}

/// The command; returns the exit code (0, or that of the last size that failed).
pub fn run(root: &Path, args: &[String]) -> Result<i32> {
    let env_games = std::env::var("PLAYOUT_BENCH_GAMES").ok();
    let mut exit = 0;
    for games in sizes(args.first().map(String::as_str), env_games.as_deref()) {
        let status = cargo()
            .current_dir(root)
            .args([
                "test",
                "-p",
                "playout-core",
                "--lib",
                BENCH_TEST,
                "--",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("PLAYOUT_BENCH", "1")
            .env("PLAYOUT_BENCH_GAMES", &games)
            .status()
            .context("cannot run cargo test")?;
        let code = status.code().unwrap_or(1);
        if code != 0 {
            exit = code;
        }
    }
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_both_sizes_unless_one_is_named() {
        assert_eq!(sizes(None, None), vec!["300", "3000"]);
        assert_eq!(sizes(Some("300"), Some("3000")), vec!["300"]);
        assert_eq!(sizes(None, Some("3000")), vec!["3000"]);
    }
}
