//! PlayOut Xbox helper: Xbox / Xbox 360 disc image conversions for PlayOut (XISO, Redump ISO, CSO, CCI,
//! ZArchive, CHD). A port of the C# helper that was built on the MIT-licensed XISOSharp, CCISharp,
//! ZArchiveSharp and CHDSharp libraries by purelogiccode; the formats are implemented here, CHD through the
//! `chd` crate.
//!
//! Every command writes JSON lines on stdout (see `output`) and exits 0 only after its output has been
//! verified; outputs are written under a ".playout-partial" name and renamed into place last, so an
//! interrupted run never leaves a file that looks finished.
//!
//! No .xbe media-enable patching (extract-xiso's default, which XISO Studio keeps): emulators do not need
//! it, and leaving every file byte-identical to the disc is what lets each conversion be verified with
//! SHA-256 per file. The `$SystemUpdate` folder is kept for the same reason.

// The executable keeps the original's name, PlayOutXbox.exe.
#![allow(non_snake_case)]

mod chd_io;
mod commands;
mod error;
mod image_tree;
mod output;
mod xiso;

use error::{CancelToken, HelperError};

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();

    let cancel = CancelToken::new();
    {
        let cancel = cancel.clone();
        // Ctrl+C asks the running command to stop; it ends with the "cancelled" line and exit code 3.
        let _ = ctrlc::set_handler(move || cancel.cancel());
    }

    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let overwrite = args.iter().any(|a| a == "--overwrite");

    if args.iter().any(|a| a == "--version") {
        output::done(|w| w.string("version", commands::VERSION));
        return 0;
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("{}", commands::USAGE);
        return 0;
    }

    let Some(first) = positional.first() else {
        output::error("no command (--help lists the commands)", false);
        return 2;
    };

    let command = first.to_lowercase();
    let operands: Vec<&str> = positional.iter().skip(1).map(|s| s.as_str()).collect();
    let need = |count: usize| -> bool {
        if operands.len() == count {
            return true;
        }
        output::error(&format!("'{command}' takes {count} path(s) (--help lists the commands)"), false);
        false
    };

    let result = match command.as_str() {
        "trim" if !need(2) => return 2,
        "trim" => commands::trim(operands[0], operands[1], overwrite, &cancel),
        "extract" if !need(2) => return 2,
        "extract" => commands::extract(operands[0], operands[1], overwrite, &cancel),
        "pack" if !need(2) => return 2,
        "pack" => commands::pack(operands[0], operands[1], overwrite, &cancel),
        "zar" if !need(2) => return 2,
        "zar" => commands::zar(operands[0], operands[1], overwrite, &cancel),
        "chd" if !need(2) => return 2,
        "chd" => commands::chd(operands[0], operands[1], overwrite, &cancel),
        "toiso" if !need(2) => return 2,
        "toiso" => commands::to_iso(operands[0], operands[1], overwrite, &cancel),
        "info" if !need(1) => return 2,
        "info" => commands::info(operands[0]),
        "read" if !need(3) => return 2,
        "read" => commands::read(operands[0], operands[1], operands[2], &cancel),
        _ => return commands::unknown(&command),
    };

    match result {
        Ok(code) => code,
        Err(HelperError::Cancelled) => {
            output::error("cancelled", false);
            3
        }
        Err(error) => {
            if !matches!(error, HelperError::User(_)) {
                eprintln!("{error}"); // stderr carries the details for logs
            }
            output::error(&error.describe(), error.is_refusal());
            1
        }
    }
}
