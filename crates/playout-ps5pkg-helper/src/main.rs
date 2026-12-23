// PlayOut's PS5 package helper: unpacks fake/debug PS5 packages (FPKG) into game folders with PS5PKGTool's own
// extraction (PS5PKGTool.Core.Services.SonyPackageExtraction, GPL-3.0), the same files PS5PKGTool's Extract writes.
// Copyright (C) 2026 PlayOut contributors. GPL-3.0-or-later (see LICENSE); PS5PKGTool by pearlxcore, GPL-3.0.
//
// Ported from upstream/ps5pkg-helper/Program.cs. The C# helper links PS5PKGTool.Core and its package engine
// (ProsperoPkgTool) as libraries; here the parts of both that the helper runs are ported too (the other modules).
//
// Output: one JSON object per line on stdout (see README.md). Anything else goes to stderr.

mod dotnet;
mod game_file_system;
mod json_line;
mod prospero;
mod sony_engine_package_access;
mod sony_package_extraction;
mod sony_pkg_models;
mod sony_pkg_reader;

use std::io::Write;
use std::time::Instant;

use dotnet::{directory_exists, file_exists, get_full_path, utf16_len, Error, ErrorKind, PResult};
use json_line::{to_json_string, JsonValue};
use sony_package_extraction::SonyPackageExtractProgress;
use sony_pkg_models::{SonyPkgKind, DEFAULT_PASSCODE};

/// The csproj's Version (here the crate's: one place to change it).
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `typeof(SonyPackageExtraction).Assembly.GetName().Version`: the version of the PS5PKGTool.Core this is a port of.
const ENGINE_VERSION: &str = "1.0.0.0";

/// `Environment.NewLine`, which ends every line the C# helper writes.
const NEW_LINE: &str = if cfg!(windows) { "\r\n" } else { "\n" };

fn main() {
    // PORT-NOTE: .NET hands the arguments over as UTF-16 strings and can carry a file name that is not valid Unicode
    // (an unpaired surrogate) through to the file system. Paths are `String`s in this port, so such a name is read
    // with U+FFFD in place of the broken part and is then reported as a package that does not exist.
    let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    // The C# `Main` catches every exception and reports it as an error line. A panic is this port's equivalent of an
    // exception nobody planned for, so it is reported the same way instead of ending the program without a line.
    let outcome = std::panic::catch_unwind(|| {
        let stdout = std::io::stdout();
        let stderr = std::io::stderr();
        let mut out = stdout.lock();
        let mut err = stderr.lock();
        run(&args, &mut out, &mut err)
    });
    let code = match outcome {
        Ok(code) => code,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "The helper stopped unexpectedly.".to_string());
            let _ = fail(&mut std::io::stdout().lock(), &message, "failed");
            1
        }
    };
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

/// The program: `args` without the program name, the JSON lines to `out`, everything else to `err`. Returns the exit
/// code (0 done, 1 failed with an error line, 2 wrong command line).
fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match dispatch(args, out, err) {
        Ok(code) => code,
        Err(error) => {
            let code = if matches!(error.kind, ErrorKind::FileNotFound | ErrorKind::DirectoryNotFound) {
                "missing"
            } else {
                "failed"
            };
            let _ = fail(out, &error.message, code);
            1
        }
    }
}

fn dispatch(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> PResult<i32> {
    let Some(command) = args.first() else {
        return usage(err);
    };
    if command == "--help" || command == "-h" {
        return usage(err);
    }
    if command == "--version" {
        write(out, &[("type", "version".into()), ("version", VERSION.into()), ("engine", ENGINE_VERSION.into())])?;
        return Ok(0);
    }
    match command.as_str() {
        "info" if args.len() == 2 => info(&args[1], out),
        "extract" if args.len() >= 3 => extract(&args[1], &args[2], &args[3..], out, err),
        _ => usage(err),
    }
}

fn usage(err: &mut dyn Write) -> PResult<i32> {
    for line in [
        "PlayOutPs5Pkg info <package.pkg>",
        "PlayOutPs5Pkg extract <package.pkg> <outDir> [--passcode <32 characters>]",
        "PlayOutPs5Pkg --version | --help",
    ] {
        err.write_all(line.as_bytes()).and_then(|()| err.write_all(NEW_LINE.as_bytes())).map_err(output_error)?;
    }
    err.flush().map_err(output_error)?;
    Ok(2)
}

/// What the package is: only kind "fpkg" (a finalized debug/fake base package) can be unpacked.
fn info(path: &str, out: &mut dyn Write) -> PResult<i32> {
    let full = get_full_path(path)?;
    if !file_exists(&full) {
        return Err(Error::file_not_found(format!("The package does not exist: {full}")));
    }
    if !sony_pkg_reader::is_sony_package(&full)? {
        write(out, &[("type", "done".into()), ("kind", "unknown".into()), ("unpackable", false.into())])?;
        return Ok(0);
    }
    let summary = sony_pkg_reader::read(&full, None)?;
    write(
        out,
        &[
            ("type", "done".into()),
            ("kind", kind_name(summary.kind).into()),
            ("unpackable", (summary.kind == SonyPkgKind::FinalizedDebug).into()),
            ("contentId", summary.content_id.as_str().into()),
            ("contentType", summary.content_type.into()),
            ("size", summary.file_size.into()),
        ],
    )?;
    Ok(0)
}

fn kind_name(kind: SonyPkgKind) -> &'static str {
    match kind {
        SonyPkgKind::FinalizedDebug => "fpkg",
        SonyPkgKind::FinalizedPatch => "patch",
        SonyPkgKind::FinalizedRetail => "retail",
        SonyPkgKind::MetadataContainer => "metadata",
    }
}

/// Unpacks a fake/debug base package into `out_dir` (which must not exist): the files are staged in a sibling folder,
/// which moves into place only when every file is written. Retail and patch packages are refused before anything is
/// written (retail ones are locked with Sony's keys; patches need their base).
fn extract(path: &str, out_dir: &str, options: &[String], out: &mut dyn Write, err: &mut dyn Write) -> PResult<i32> {
    let full = get_full_path(path)?;
    if !file_exists(&full) {
        return Err(Error::file_not_found(format!("The package does not exist: {full}")));
    }
    let mut passcode: &str = DEFAULT_PASSCODE;
    let mut i = 0;
    while i < options.len() {
        if options[i] == "--passcode" && i + 1 < options.len() {
            i += 1;
            passcode = &options[i];
        } else {
            return usage(err);
        }
        i += 1;
    }
    if utf16_len(passcode) != 32 || passcode.chars().any(|c| !('\u{20}'..='\u{7e}').contains(&c)) {
        fail(out, "The passcode must be 32 printable characters.", "passcode")?;
        return Ok(1);
    }

    if !sony_pkg_reader::is_sony_package(&full)? {
        fail(out, "This is not a PS5 package.", "notPs5")?;
        return Ok(1);
    }
    let kind = sony_pkg_reader::read(&full, Some(passcode))?.kind;
    if kind == SonyPkgKind::FinalizedRetail {
        fail(
            out,
            "This is a retail package: it is locked with Sony's keys, so it cannot be unpacked. Only fake (FPKG) packages can.",
            "retail",
        )?;
        return Ok(1);
    }
    if kind == SonyPkgKind::FinalizedPatch {
        fail(
            out,
            "This is an update (patch) package: it can only be unpacked together with its game, which is not supported yet.",
            "patch",
        )?;
        return Ok(1);
    }
    if kind != SonyPkgKind::FinalizedDebug {
        fail(out, "This package holds no game files to unpack.", "unsupported")?;
        return Ok(1);
    }

    let target = get_full_path(out_dir)?;
    if directory_exists(&target) || file_exists(&target) {
        fail(out, &format!("The destination already exists: {target}"), "exists")?;
        return Ok(1);
    }

    let clock = Instant::now();
    // Reading the package (decrypting and decompressing its image) comes first and reports nothing.
    write(
        out,
        &[
            ("type", "progress".into()),
            ("phase", "reading".into()),
            ("done", 0i32.into()),
            ("total", 0i32.into()),
            ("percent", 0i32.into()),
        ],
    )?;
    let extracted = {
        let mut last_report: i64 = -1000;
        let mut progress = |p: SonyPackageExtractProgress<'_>| -> PResult<()> {
            let elapsed_milliseconds = clock.elapsed().as_millis() as i64;
            if elapsed_milliseconds - last_report < 250 && p.completed_bytes < p.total_bytes {
                return Ok(());
            }
            last_report = elapsed_milliseconds;
            let percent: JsonValue = if p.total_bytes > 0 {
                (100.0 * p.completed_bytes as f64 / p.total_bytes as f64).floor().into()
            } else {
                0i32.into()
            };
            write(
                out,
                &[
                    ("type", "progress".into()),
                    ("done", p.completed_bytes.into()),
                    ("total", p.total_bytes.into()),
                    ("percent", percent),
                    ("path", p.current_path.into()),
                ],
            )
        };
        sony_package_extraction::extract(&full, &target, passcode, &mut progress)
    };
    let result = match extracted {
        Ok(result) => result,
        Err(error)
            if error.is_invalid_data()
                && !error.message.starts_with("This package uses a format")
                && (error.message.starts_with("Package contents could not be decoded")
                    || error.message.contains("require a passcode")) =>
        {
            // A fake package made with its own passcode (not the default 32 zeros) cannot be read without it.
            let message = if passcode == DEFAULT_PASSCODE {
                format!(
                    "This package could not be decrypted with the default passcode: it was probably made with its own passcode, or it is damaged. ({})",
                    error.message
                )
            } else {
                format!("This package could not be decrypted with that passcode, or it is damaged. ({})", error.message)
            };
            fail(out, &message, "passcode")?;
            return Ok(1);
        }
        Err(error) => return Err(error),
    };
    write(
        out,
        &[
            ("type", "done".into()),
            ("dest", result.destination.as_str().into()),
            ("files", result.file_count.into()),
            ("bytes", result.extracted_bytes.into()),
            ("seconds", round_to_tenths(elapsed_total_seconds(clock)).into()),
        ],
    )?;
    Ok(0)
}

/// `clock.Elapsed.TotalSeconds`: the elapsed time in whole 100 ns ticks, as seconds.
fn elapsed_total_seconds(clock: Instant) -> f64 {
    let ticks = (clock.elapsed().as_nanos() / 100) as i64;
    ticks as f64 / 10_000_000.0
}

/// `Math.Round(value, 1)`: to one decimal, a half going to the even digit.
fn round_to_tenths(value: f64) -> f64 {
    if value.abs() < 1e16 {
        (value * 10.0).round_ties_even() / 10.0
    } else {
        value
    }
}

fn fail(out: &mut dyn Write, message: &str, code: &str) -> PResult<()> {
    write(out, &[("type", "error".into()), ("code", code.into()), ("message", message.into())])
}

/// One line on stdout, flushed at once (PlayOut reads the lines as they come).
fn write(out: &mut dyn Write, members: &[(&str, JsonValue)]) -> PResult<()> {
    let mut line = to_json_string(members)?;
    line.push_str(NEW_LINE);
    out.write_all(line.as_bytes()).and_then(|()| out.flush()).map_err(output_error)
}

fn output_error(error: std::io::Error) -> Error {
    Error::io(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the program and returns (exit code, stdout lines, stderr lines).
    fn run_helper(args: &[&str]) -> (i32, Vec<String>, Vec<String>) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&args, &mut out, &mut err);
        let lines = |bytes: Vec<u8>| -> Vec<String> {
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.is_empty() || text.ends_with(NEW_LINE), "every line ends with the platform's line end");
            text.split_terminator(NEW_LINE).map(str::to_string).collect()
        };
        (code, lines(out), lines(err))
    }

    const USAGE: [&str; 3] = [
        "PlayOutPs5Pkg info <package.pkg>",
        "PlayOutPs5Pkg extract <package.pkg> <outDir> [--passcode <32 characters>]",
        "PlayOutPs5Pkg --version | --help",
    ];

    fn json_escaped(path: &str) -> String {
        path.replace('\\', "\\\\")
    }

    #[test]
    fn a_wrong_command_line_prints_the_usage_and_exits_with_2() {
        let command_lines: [&[&str]; 9] = [
            &[],
            &["--help"],
            &["-h"],
            &["info"],
            &["info", "a.pkg", "b"],
            &["extract"],
            &["extract", "a.pkg"],
            &["unpack", "a.pkg", "out"],
            &["INFO", "a.pkg"],
        ];
        for args in command_lines {
            let (code, out, err) = run_helper(args);
            assert_eq!(code, 2, "{args:?}");
            assert!(out.is_empty(), "{args:?}");
            assert_eq!(err, USAGE, "{args:?}");
        }
    }

    #[test]
    fn version_is_one_line() {
        let (code, out, err) = run_helper(&["--version"]);
        assert_eq!(code, 0);
        assert_eq!(out, vec![r#"{"type":"version","version":"1.0.0","engine":"1.0.0.0"}"#]);
        assert!(err.is_empty());
        // Anything after it is ignored, as in the original.
        assert_eq!(run_helper(&["--version", "x"]).0, 0);
    }

    #[test]
    fn a_missing_package_is_reported_as_missing() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("nope.pkg");
        let missing = missing.to_str().unwrap();
        let expected = format!(
            r#"{{"type":"error","code":"missing","message":"The package does not exist: {}"}}"#,
            json_escaped(missing)
        );
        for args in [vec!["info", missing], vec!["extract", missing, "out"], vec!["extract", missing, "out", "--bad"]] {
            let (code, out, err) = run_helper(&args);
            assert_eq!(code, 1);
            assert_eq!(out, vec![expected.clone()]);
            assert!(err.is_empty());
        }
        // A folder is not a package file either.
        let (code, out, _) = run_helper(&["info", directory.path().to_str().unwrap()]);
        assert_eq!(code, 1);
        assert!(out[0].starts_with(r#"{"type":"error","code":"missing","message":"The package does not exist: "#));
    }

    #[test]
    fn a_file_that_is_not_a_package_is_unknown_and_cannot_be_unpacked() {
        let directory = tempfile::tempdir().unwrap();
        for (name, content) in
            [("empty.pkg", &b""[..]), ("short.pkg", &b"\x7fCN"[..]), ("other.pkg", &b"\x7fELF and so on"[..])]
        {
            let path = directory.path().join(name);
            std::fs::write(&path, content).unwrap();
            let path = path.to_str().unwrap();
            let (code, out, _) = run_helper(&["info", path]);
            assert_eq!(code, 0);
            assert_eq!(out, vec![r#"{"type":"done","kind":"unknown","unpackable":false}"#]);

            let destination = directory.path().join("out");
            let (code, out, _) = run_helper(&["extract", path, destination.to_str().unwrap()]);
            assert_eq!(code, 1);
            assert_eq!(out, vec![r#"{"type":"error","code":"notPs5","message":"This is not a PS5 package."}"#]);
            assert!(!destination.exists());
        }
    }

    #[test]
    fn extract_options_are_checked_before_the_package_is_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("other.pkg");
        std::fs::write(&path, b"not a package").unwrap();
        let path = path.to_str().unwrap();

        // An option that is not --passcode, or --passcode without its value: the usage.
        for options in [&["--force"][..], &["--passcode"][..], &["--passcode", "x", "extra"][..]] {
            let mut args = vec!["extract", path, "out"];
            args.extend_from_slice(options);
            let (code, out, err) = run_helper(&args);
            assert_eq!(code, 2, "{options:?}");
            assert!(out.is_empty());
            assert_eq!(err, USAGE);
        }

        let passcode_error =
            r#"{"type":"error","code":"passcode","message":"The passcode must be 32 printable characters."}"#;
        let thirty_one = "1".repeat(31);
        let with_a_tab = format!("{}\t", "1".repeat(31));
        let with_an_accent = format!("{}é", "1".repeat(31));
        // 16 characters outside the BMP are 32 UTF-16 units, as .NET counts them, but they are not printable ASCII.
        let astral = "\u{1F600}".repeat(16);
        for passcode in ["abc", "", thirty_one.as_str(), with_a_tab.as_str(), with_an_accent.as_str(), astral.as_str()]
        {
            let (code, out, _) = run_helper(&["extract", path, "out", "--passcode", passcode]);
            assert_eq!(code, 1, "{passcode:?}");
            assert_eq!(out, vec![passcode_error]);
        }

        // A well-formed passcode gets as far as looking at the file. The last --passcode wins.
        let good = " ~".repeat(16);
        let (code, out, _) = run_helper(&["extract", path, "out", "--passcode", "bad", "--passcode", &good]);
        assert_eq!(code, 1);
        assert_eq!(out, vec![r#"{"type":"error","code":"notPs5","message":"This is not a PS5 package."}"#]);
    }

    #[test]
    fn rounding_to_tenths_is_bankers_rounding_of_the_scaled_value() {
        assert_eq!(round_to_tenths(1.14), 1.1);
        assert_eq!(round_to_tenths(1.16), 1.2);
        assert_eq!(round_to_tenths(0.25), 0.2);
        assert_eq!(round_to_tenths(0.75), 0.8);
        assert_eq!(round_to_tenths(12.0), 12.0);
        assert_eq!(round_to_tenths(0.04), 0.0);
        assert_eq!(round_to_tenths(1e17), 1e17);
    }

    #[test]
    fn kinds_have_the_names_playout_reads() {
        assert_eq!(kind_name(SonyPkgKind::FinalizedDebug), "fpkg");
        assert_eq!(kind_name(SonyPkgKind::FinalizedPatch), "patch");
        assert_eq!(kind_name(SonyPkgKind::FinalizedRetail), "retail");
        assert_eq!(kind_name(SonyPkgKind::MetadataContainer), "metadata");
    }

    // ------------------------------------------------------------------------------------------------------------
    // With a real package. `PLAYOUT_PS5PKG_FIXTURE` names the PS5PKGTool test package "lpp120-mixed.pkg" (a small
    // fake package made with the default passcode); the tests pass without doing anything when it is not set, since
    // the package holds Sony-format files and is not kept in the repository.
    // ------------------------------------------------------------------------------------------------------------

    fn fixture() -> Option<String> {
        let path = std::env::var("PLAYOUT_PS5PKG_FIXTURE").ok()?;
        std::path::Path::new(&path).is_file().then_some(path)
    }

    fn sha256_hex(path: &std::path::Path) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(std::fs::read(path).unwrap());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn fixture_info_matches_the_original_helper() {
        let Some(package) = fixture() else { return };
        let (code, out, err) = run_helper(&["info", &package]);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            vec![
                r#"{"type":"done","kind":"fpkg","unpackable":true,"contentId":"UP0000-PPSA12345_00-TESTPACKAGE00000","contentType":32,"size":1975830}"#
            ]
        );
        assert!(err.is_empty());
    }

    #[test]
    fn fixture_extracts_the_same_files_as_the_original_helper() {
        let Some(package) = fixture() else { return };
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("game");
        let destination_text = destination.to_str().unwrap();
        let (code, out, err) = run_helper(&["extract", &package, destination_text]);
        assert_eq!(code, 0, "{out:?}");
        assert!(err.is_empty());

        assert_eq!(out[0], r#"{"type":"progress","phase":"reading","done":0,"total":0,"percent":0}"#);
        assert_eq!(
            out[1], r#"{"type":"progress","done":1048576,"total":8404094,"percent":12,"path":"payload.bin"}"#,
            "the first block is always reported"
        );
        assert_eq!(
            out[out.len() - 2],
            r#"{"type":"progress","done":8404094,"total":8404094,"percent":100,"path":"sce_sys/playgo-hash-table.dat"}"#,
            "the last block is always reported"
        );
        let done = out.last().unwrap();
        let expected_start = format!(
            r#"{{"type":"done","dest":"{}","files":9,"bytes":8404094,"seconds":"#,
            json_escaped(destination_text)
        );
        assert!(done.starts_with(&expected_start), "{done}");

        let expected: [(&str, &str); 9] = [
            ("payload.bin", "084b53568666b6b3ba37c3721a94e899909660b5ea03b8d4ce0a4752f9401a65"),
            ("sce_sys/about/right.sprx", "acb7d999f31ffc73bbfff703c7866455a89f35f8a7f4feebc152edf40f707d50"),
            ("sce_sys/imagedigs.dat", "eb82ddf3de3e19f06026b14dab7bb452726860b8857de71110af872e36df5ca4"),
            ("sce_sys/keystone", "eac33dff8211aa288d5fa2b74477b06a92b561e4b4fb330b1c5be202f5abb19f"),
            ("sce_sys/param.json", "ad06871bf5f406fe509a3f30341c124a7bde61837cd9d1a54fe3158cea7f4bef"),
            ("sce_sys/pfs-version.dat", "356ecf6632a1b3bb5580f24c2b74c4bd1831de4f37169d069cdc09921eb9c668"),
            ("sce_sys/playgo-chunk.dat", "f1c1c02bd5a6fe7be5981adf99c863ed07bb289a5f20e384582feeb77dbd3df7"),
            ("sce_sys/playgo-ficm.dat", "744cee74661eefcac6bcd642bef90746cab69567fb88834cc46a30cf6862da75"),
            ("sce_sys/playgo-hash-table.dat", "164b5cfafa654e9f9ee37328825e493bd134f287bbf07dc2d54c88e66f8b9591"),
        ];
        for (relative, hash) in expected {
            assert_eq!(sha256_hex(&destination.join(relative)), hash, "{relative}");
        }
        let mut count = 0;
        let mut pending = vec![destination.clone()];
        while let Some(folder) = pending.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                } else {
                    count += 1;
                }
            }
        }
        assert_eq!(count, 9, "nothing else is written");
        // The staging folder is gone.
        let siblings: Vec<_> = std::fs::read_dir(directory.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(siblings.len(), 1, "{siblings:?}");

        // A second run into the same place is refused and leaves it alone.
        let (code, out, _) = run_helper(&["extract", &package, destination_text]);
        assert_eq!(code, 1);
        assert_eq!(
            out,
            vec![format!(
                r#"{{"type":"error","code":"exists","message":"The destination already exists: {}"}}"#,
                json_escaped(destination_text)
            )]
        );
    }

    #[test]
    fn fixture_with_the_wrong_passcode_is_a_passcode_error() {
        let Some(package) = fixture() else { return };
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("game");
        let (code, out, _) = run_helper(&[
            "extract",
            &package,
            destination.to_str().unwrap(),
            "--passcode",
            "11111111111111111111111111111111",
        ]);
        assert_eq!(code, 1);
        assert_eq!(
            out,
            vec![
                r#"{"type":"progress","phase":"reading","done":0,"total":0,"percent":0}"#.to_string(),
                r#"{"type":"error","code":"passcode","message":"This package could not be decrypted with that passcode, or it is damaged. (Package contents could not be decoded: The outer PFS inode table did not yield a valid uroot directory: the passcode is wrong, the outer-PFS layout is unsupported, or the package is corrupt.)"}"#.to_string(),
            ]
        );
        assert!(!destination.exists());
        let leftovers = std::fs::read_dir(directory.path()).unwrap().count();
        assert_eq!(leftovers, 0, "the staging folder is removed");
    }

    #[test]
    fn fixture_reads_the_same_through_the_file_backed_reader() {
        let Some(package) = fixture() else { return };
        use crate::dotnet::ReadStream;
        use crate::prospero::{inner_image_reader, inner_pfs_reader, package_content};

        assert!(!package_content::requires_file_backed(&package, None).unwrap());
        let decoded = package_content::read(&package, None).unwrap();
        assert_eq!(decoded.mount.len(), 13_238_272);
        assert_eq!(decoded.blocks.dialect, "native-span-v1");
        assert!(decoded.outer_pfs_icv_valid);
        let entries = inner_pfs_reader::enumerate(&decoded.mount, false).unwrap();
        assert_eq!(entries.len(), 11);
        assert_eq!(entries.iter().filter(|entry| !entry.is_directory).count(), 7);

        let file_backed = package_content::read_file_backed(&package, None, false).unwrap();
        assert_eq!(file_backed.mount_length, 13_238_272);
        assert_eq!(inner_image_reader::mount_size(&file_backed.blocks.blocks), 13_238_272);
        assert_eq!(file_backed.blocks.dialect, "native-span-v1");
        assert!(file_backed.outer_pfs_icv_valid);
        assert_eq!(file_backed.entries.len(), entries.len());
        for (lazy, eager) in file_backed.entries.iter().zip(&entries) {
            assert_eq!(lazy.path, eager.path);
            assert_eq!(lazy.is_directory, eager.is_directory);
            assert_eq!(lazy.logical_offset, eager.logical_offset);
            assert_eq!(lazy.size, eager.size);
        }
        let mut mount = file_backed.open_mount().unwrap();
        assert_eq!(mount.length(), 13_238_272);
        let mut lazy = vec![0u8; decoded.mount.len()];
        mount.set_position(0).unwrap();
        mount.read_exactly(&mut lazy).unwrap();
        assert!(lazy == decoded.mount, "the lazily served mount equals the one rebuilt in memory");
    }
}
