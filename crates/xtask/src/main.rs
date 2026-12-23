//! `cargo xtask <command> [arguments]`: PlayOut's repository tooling (see the library's documentation and
//! PACKAGING.md). Exit codes: 0 done, 1 a check failed or the command could not finish, 2 wrong usage.

use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;

/// The commands, with the original script each one is and one line of help.
const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "build-systems [--check]",
        "scripts/build-systems.mjs",
        "regenerate resources/systems/{systems,find-rules,mame-assets}.json from the ES-DE extracts",
    ),
    (
        "build-systems-linux [--check]",
        "scripts/build-systems-linux.mjs",
        "regenerate resources/systems/linux/{systems,find-rules}.json",
    ),
    (
        "build-systems-android [--check]",
        "scripts/build-systems-android.mjs",
        "regenerate resources/systems/android/{systems,find-rules}.json",
    ),
    (
        "build-vr-mods [--check] [releases.json]",
        "scripts/build-vr-mods.mjs",
        "regenerate resources/vr/vr-mods.json from the Flat2VR release list",
    ),
    (
        "build-screenshot-manifest <out.json> [folder id]",
        "scripts/build-screenshot-manifest.mjs",
        "list a public Google Drive folder of game screenshots",
    ),
    ("i18n-check [--all] [codes...]", "scripts/i18n-check.mjs", "check the translations against English"),
    (
        "metadata-repo build-all [folder]",
        "metadata-repo/scripts/build-all.mjs",
        "rebuild all.json of a PlayOut-metadata checkout",
    ),
    (
        "metadata-repo check [--root <folder>] <paths...>",
        "metadata-repo/scripts/check.mjs",
        "check the files a pull request to PlayOut-metadata changes",
    ),
    (
        "dist [--target <triple>] [--out <folder>] [--no-build] [--no-stamp] [--archive] [--installer-project]",
        "electron-builder",
        "build the release program and gather it with resources/ into dist/ (PACKAGING.md)",
    ),
    (
        "installer [--out <folder>] [--no-build] [--archive]",
        "electron-builder",
        "build the package and the Windows installer around it, with its latest.yml (needs Node.js)",
    ),
    ("latest-yml <installer.exe> [--version <v>]", "electron-builder", "write the update file beside an installer"),
    ("make-icon [--verify]", "scripts/make-icon.mjs", "draw the application icon files from the logo"),
    (
        "build-ingame-helper",
        "scripts/build-ingame-helper.mjs",
        "build the in-game overlay helper and DLL into resources/ingame",
    ),
    ("build-xbox-helper", "scripts/build-xbox-helper.mjs", "build the Xbox image helper into resources/xbox"),
    (
        "build-ps5pkg-helper",
        "scripts/build-ps5pkg-helper.mjs",
        "build the PS5 package helper into resources/ps5pkg",
    ),
    (
        "ingame-harness [--exclusive] [--verbose]",
        "scripts/ingame-harness.mjs",
        "end-to-end check of the in-game overlay against the test game (Windows)",
    ),
    (
        "screenshot [screens...] [--no-build]",
        "scripts/screenshot.mjs",
        "capture the UI screens with the mock API into docs/screenshots",
    ),
    ("bench-art [300|3000]", "scripts/bench-art.mjs", "run the art pipeline benchmark"),
    (
        "ci",
        "npm test, .github/workflows",
        "the checks a commit must pass: every --check generator, i18n-check, the icon files",
    ),
];

fn help() -> String {
    let mut out = String::from(
        "PlayOut's repository tooling.\n\nUsage: cargo xtask <command> [arguments]\n\nCommands:\n",
    );
    for (usage, original, what) in COMMANDS {
        out.push_str(&format!("  {usage}\n      {what} ({original})\n"));
    }
    out.push_str(
        "\nThe workspace is the one this crate sits in; PLAYOUT_ROOT=<folder> names another.\n",
    );
    out
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn exit(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// `cargo xtask ci`: every check that needs no network and no build of the app.
fn ci(root: &Path) -> Result<bool> {
    let check = ["--check".to_string()];
    let mut ok = true;
    let mut step = |name: &str, result: Result<bool>| match result {
        Ok(true) => println!("ci: {name} ok"),
        Ok(false) => {
            println!("ci: {name} FAILED");
            ok = false;
        }
        Err(err) => {
            println!("ci: {name} FAILED: {err:#}");
            ok = false;
        }
    };
    step(
        "build-systems --check",
        xtask::build_systems::run(root, &check),
    );
    step(
        "build-systems-linux --check",
        xtask::build_systems_linux::run(root, &check),
    );
    step(
        "build-systems-android --check",
        xtask::build_systems_android::run(root, &check),
    );
    step("i18n-check", xtask::i18n_check::run(root, &[]));
    step(
        "make-icon --verify",
        xtask::make_icon::run(root, &["--verify".to_string()]),
    );
    Ok(ok)
}

fn dispatch(command: &str, args: &[String]) -> Result<ExitCode> {
    let root = xtask::workspace_root();
    let root = root.as_path();
    Ok(match command {
        "build-systems" => exit(xtask::build_systems::run(root, args)?),
        "build-systems-linux" => exit(xtask::build_systems_linux::run(root, args)?),
        "build-systems-android" => exit(xtask::build_systems_android::run(root, args)?),
        "build-vr-mods" => exit(runtime()?.block_on(xtask::build_vr_mods::run(root, args))?),
        "build-screenshot-manifest" => {
            match runtime()?.block_on(xtask::build_screenshot_manifest::run(args)) {
                // No output file was named: the usage was printed.
                None => ExitCode::from(2),
                Some(result) => {
                    result?;
                    ExitCode::SUCCESS
                }
            }
        }
        "i18n-check" => exit(xtask::i18n_check::run(root, args)?),
        "metadata-repo" => match args.first().map(String::as_str) {
            Some("build-all") => exit(xtask::metadata_repo::build_all::run(root, &args[1..])?),
            Some("check") => exit(xtask::metadata_repo::check::run(root, &args[1..])?),
            _ => {
                eprintln!("usage: cargo xtask metadata-repo build-all [folder] | check [--root <folder>] <paths...>");
                ExitCode::from(2)
            }
        },
        "dist" => exit(xtask::dist::run(root, args)?),
        "installer" => exit(xtask::installer::run(root, args)?),
        "latest-yml" => exit(xtask::dist::run_latest_yml(args)?),
        "make-icon" => exit(xtask::make_icon::run(root, args)?),
        "build-ingame-helper" => exit(xtask::build_helpers::run_ingame(root, args)?),
        "build-xbox-helper" => exit(xtask::build_helpers::run_xbox(root, args)?),
        "build-ps5pkg-helper" => exit(xtask::build_helpers::run_ps5pkg(root, args)?),
        "ingame-harness" => exit(runtime()?.block_on(xtask::ingame_harness::run(root, args))?),
        "screenshot" => exit(xtask::screenshot::run(root, args)?),
        "bench-art" => {
            let code = xtask::bench_art::run(root, args)?;
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        "ci" => exit(ci(root)?),
        "help" | "--help" | "-h" => {
            print!("{}", help());
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown command {other}\n\n{}", help());
            ExitCode::from(2)
        }
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        print!("{}", help());
        return ExitCode::from(2);
    };
    match dispatch(command, &args[1..]) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::from(1)
        }
    }
}
