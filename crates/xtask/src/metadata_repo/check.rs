//! `cargo xtask metadata-repo check [--root <folder holding the files>] <changed path> ...` (the port of
//! metadata-repo/scripts/check.mjs).
//!
//! Validates the files a pull request changes (the check workflow passes their paths): every games/<key>.json
//! must match schema.json and carry its file name as key; every recomps/<owner>__<repo>.json must match
//! recomp-schema.json and name its repository; config.json's relayUrl must be an https URL.
//!
//! A suggestion may change nothing but its own kind of file:
//! - a recompilation suggestion (head branch suggest/recomp/..., or labelled 'recomp-suggestion') only
//!   recomps/*.json;
//! - any other suggestion (head branch suggest/..., or labelled 'suggestion') only games/*.json.
//! The head branch decides as well as the label: the relay adds the label after opening the pull request, and a
//! label that failed to go on must not leave a suggestion unrestricted.
//!
//! Environment: CHECK_HEAD_REF (the pull request's head branch), CHECK_SUGGESTION=1 ('suggestion' label),
//! CHECK_RECOMP_SUGGESTION=1 ('recomp-suggestion' label). --root defaults to the repository template.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use super::validate::{validate_game_file, validate_recomp_file};

/// What is known about the pull request being checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckOptions {
    /// The pull request's head branch.
    pub head_ref: String,
    /// It carries the 'suggestion' label.
    pub suggestion: bool,
    /// It carries the 'recomp-suggestion' label.
    pub recomp_suggestion: bool,
}

/// The kind of suggestion a pull request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    Recomp,
    Game,
}

impl SuggestionKind {
    /// The original's name of the kind: 'recomp' or 'game'.
    pub fn as_str(self) -> &'static str {
        match self {
            SuggestionKind::Recomp => "recomp",
            SuggestionKind::Game => "game",
        }
    }
}

/// Which kind of suggestion a pull request is: recomp, game or `None` (the owner's own).
pub fn suggestion_kind(opts: &CheckOptions) -> Option<SuggestionKind> {
    if opts.head_ref.starts_with("suggest/recomp/") || opts.recomp_suggestion {
        return Some(SuggestionKind::Recomp);
    }
    if opts.head_ref.starts_with("suggest/") || opts.suggestion {
        return Some(SuggestionKind::Game);
    }
    None
}

/// One problem of a changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub file: String,
    pub error: String,
}

/// `/^<folder>\/[^/]+\.json$/`
fn is_json_in(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|stem| !stem.is_empty() && !stem.contains('/'))
}

/// Problems of the changed `paths` in `root` (deleted files are fine).
pub fn check_files(root: &Path, paths: &[String], opts: &CheckOptions) -> Vec<Problem> {
    let kind = suggestion_kind(opts);
    let mut problems = Vec::new();
    let mut problem = |file: &str, error: String| {
        problems.push(Problem {
            file: file.to_string(),
            error,
        })
    };
    for path in paths {
        let file = root.join(path);
        let is_game = is_json_in(path, "games");
        let is_recomp = is_json_in(path, "recomps");
        if kind == Some(SuggestionKind::Game) && !is_game {
            problem(
                path,
                "a suggestion may only change games/<key>.json files".to_string(),
            );
            continue;
        }
        if kind == Some(SuggestionKind::Recomp) && !is_recomp {
            problem(
                path,
                "a recompilation suggestion may only change recomps/<owner>__<repo>.json files"
                    .to_string(),
            );
            continue;
        }
        if !file.exists() {
            continue;
        }
        // PORT-NOTE: a file that exists but cannot be read is a problem of that file (the original threw).
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(err) => {
                problem(path, format!("cannot be read ({err})"));
                continue;
            }
        };
        if is_game {
            for error in validate_game_file(path, &text).errors {
                problem(path, error);
            }
        } else if is_recomp {
            for error in validate_recomp_file(path, &text).errors {
                problem(path, error);
            }
        } else if path == "config.json" {
            match serde_json::from_str::<Value>(&text) {
                Ok(config) => {
                    let ok = match config.get("relayUrl") {
                        Some(Value::String(url)) => url.is_empty() || super::is_relay_url(url),
                        _ => false,
                    };
                    if !ok {
                        problem(path, "relayUrl must be \"\" or an https:// URL".to_string());
                    }
                }
                Err(err) => problem(path, format!("not valid JSON ({err})")),
            }
        } else if path == "all.json" {
            problem(
                path,
                "all.json is built by the Action; do not edit it".to_string(),
            );
        }
    }
    problems
}

/// The command, with its report written to `out`. `env`: reads an environment variable. `Ok(false)`: problems.
pub fn run_with(
    workspace: &Path,
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    out: &mut dyn Write,
) -> Result<bool> {
    let mut args: Vec<String> = args.to_vec();
    let mut root: PathBuf = super::template_dir(workspace);
    if let Some(at) = args.iter().position(|a| a == "--root") {
        let folder = args.get(at + 1).cloned().unwrap_or_else(|| ".".to_string());
        root = std::path::absolute(&folder).unwrap_or_else(|_| folder.into());
        args.drain(at..(at + 2).min(args.len()));
    }
    let paths: Vec<String> = args
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.replace('\\', "/"))
        .collect();
    let opts = CheckOptions {
        head_ref: env("CHECK_HEAD_REF").unwrap_or_default(),
        suggestion: env("CHECK_SUGGESTION").as_deref() == Some("1"),
        recomp_suggestion: env("CHECK_RECOMP_SUGGESTION").as_deref() == Some("1"),
    };
    let problems = check_files(&root, &paths, &opts);
    for p in &problems {
        writeln!(out, "::error file={}::{}", p.file, p.error)?;
    }
    writeln!(
        out,
        "{} changed file(s) checked; {} problem(s)",
        paths.len(),
        problems.len()
    )?;
    Ok(problems.is_empty())
}

/// The command, reading the real environment and writing to the standard output.
pub fn run(workspace: &Path, args: &[String]) -> Result<bool> {
    let stdout = std::io::stdout();
    run_with(
        workspace,
        args,
        &|name| std::env::var(name).ok(),
        &mut stdout.lock(),
    )
}
