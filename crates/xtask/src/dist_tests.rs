// Not in the original: electron-builder did the packaging there, and scripts/packaging.test.mjs checked its
// configuration (packaging_tests.rs has the part of it that still applies). These test the Rust packaging.
use std::path::Path;

use super::*;

/// A workspace with a LICENSE and the resources a package needs, Windows helpers included.
fn fake_root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str, text: &str| {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    write("LICENSE", "PlayOut License");
    for path in [
        "resources/icon.png",
        "resources/systems/systems.json",
        "resources/systems/find-rules.json",
        "resources/systems/mame-assets.json",
        "resources/systems/linux/systems.json",
        "resources/systems/linux/find-rules.json",
        "resources/vr/vr-mods.json",
        "resources/ingame/PlayOutIngame64.exe",
        "resources/ingame/PlayOutOverlay64.dll",
        "resources/ingame/LICENSES.txt",
        "resources/xbox/PlayOutXbox.exe",
        "resources/xbox/LICENSES.txt",
        "resources/ps5pkg/PlayOutPs5Pkg.exe",
        "resources/ps5pkg/LICENSE",
        "resources/ps5pkg/LICENSES-THIRD-PARTY.txt",
    ] {
        write(path, path);
    }
    write("target/release/playout.exe", "the program");
    write("target/release/playout", "the program");
    dir
}

fn program(root: &Path, platform: Platform) -> std::path::PathBuf {
    root.join("target")
        .join("release")
        .join(platform.built_name())
}

#[test]
fn the_windows_package_is_the_program_the_licence_and_all_of_resources() {
    let dir = fake_root();
    let root = dir.path();
    let dest = root.join("dist").join("win-unpacked");
    let files = gather(
        root,
        &program(root, Platform::Windows),
        &dest,
        Platform::Windows,
    )
    .unwrap();
    assert_eq!(files.len(), 2 + 15);
    assert!(files.contains(&"PlayOut.exe".to_string()));
    assert!(files.contains(&"LICENSE".to_string()));
    assert!(files.contains(&"resources/xbox/PlayOutXbox.exe".to_string()));
    assert_eq!(
        std::fs::read_to_string(dest.join("PlayOut.exe")).unwrap(),
        "the program"
    );
    assert_eq!(verify(&dest, Platform::Windows), Vec::<String>::new());
}

#[test]
fn a_package_is_built_without_the_builders_folders() {
    let flags = private_paths_flags(
        Path::new("/home/me/playout"),
        Some(Path::new("/home/me")),
        Some("-Cdebuginfo=0"),
    );
    assert_eq!(
        flags.split('\x1f').collect::<Vec<_>>(),
        [
            "-Cdebuginfo=0",
            "--remap-path-prefix=/home/me=~",
            "--remap-path-prefix=/home/me/playout=playout"
        ]
    );
}

// Windows does not come with the Visual C++ runtime, so the program must not need it.
#[test]
fn a_windows_program_brings_its_runtime() {
    let flags = build_flags(Path::new("/ws"), None, None, Platform::Windows);
    assert!(flags.ends_with("\x1f-Ctarget-feature=+crt-static"));
    let linux = build_flags(Path::new("/ws"), None, None, Platform::Linux);
    assert!(!linux.contains("crt-static"));
    assert!(needs_visual_cpp("VCRUNTIME140_1.dll"));
    assert!(needs_visual_cpp("MSVCP140.dll"));
    assert!(!needs_visual_cpp("KERNEL32.dll"));
    assert!(imported_libraries(b"no program").is_empty());
    assert!(imported_libraries(b"").is_empty());
}

#[cfg(windows)]
#[test]
fn reads_the_libraries_a_program_is_linked_to() {
    // This test program itself.
    let program = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let libraries = imported_libraries(&program);
    assert!(
        libraries
            .iter()
            .any(|name| name.eq_ignore_ascii_case("kernel32.dll")),
        "{libraries:?}"
    );
}

// scripts/after-pack.cjs: the Linux packages leave out the helpers that are Windows programs.
#[test]
fn the_linux_package_leaves_out_the_windows_helpers() {
    let dir = fake_root();
    let root = dir.path();
    let dest = root.join("dist").join("linux-unpacked");
    let files = gather(
        root,
        &program(root, Platform::Linux),
        &dest,
        Platform::Linux,
    )
    .unwrap();
    assert!(files.contains(&"playout".to_string()));
    for name in WINDOWS_ONLY {
        assert!(!dest.join("resources").join(name).exists(), "{name}");
        assert!(
            !files
                .iter()
                .any(|f| f.starts_with(&format!("resources/{name}/"))),
            "{name}"
        );
    }
    assert!(files.contains(&"resources/systems/linux/systems.json".to_string()));
    assert_eq!(verify(&dest, Platform::Linux), Vec::<String>::new());
    // A Windows helper that got in is reported.
    std::fs::create_dir_all(dest.join("resources").join("xbox")).unwrap();
    assert_eq!(verify(&dest, Platform::Linux).len(), 1);
}

#[test]
fn gather_empties_the_folder_first_and_refuses_a_missing_program() {
    let dir = fake_root();
    let root = dir.path();
    let dest = root.join("dist").join("win-unpacked");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("stale.txt"), "old").unwrap();
    gather(
        root,
        &program(root, Platform::Windows),
        &dest,
        Platform::Windows,
    )
    .unwrap();
    assert!(!dest.join("stale.txt").exists());
    let err = gather(
        root,
        &root.join("target/release/missing.exe"),
        &dest,
        Platform::Windows,
    )
    .unwrap_err();
    assert!(err.to_string().contains("build it first"), "{err}");
}

#[test]
fn verify_names_what_is_missing() {
    let dir = fake_root();
    let root = dir.path();
    let dest = root.join("dist").join("win-unpacked");
    gather(
        root,
        &program(root, Platform::Windows),
        &dest,
        Platform::Windows,
    )
    .unwrap();
    std::fs::remove_file(dest.join("resources/systems/systems.json")).unwrap();
    std::fs::remove_file(dest.join("resources/ingame/PlayOutOverlay64.dll")).unwrap();
    assert_eq!(
        verify(&dest, Platform::Windows),
        vec![
            "resources/systems/systems.json is missing",
            "resources/ingame/PlayOutOverlay64.dll is missing"
        ]
    );
}

#[test]
fn the_real_workspace_has_every_resource_a_windows_package_needs() {
    let root = crate::workspace_root();
    let files = resource_files(&root, Platform::Windows).unwrap();
    for path in [
        "icon.png",
        "systems/systems.json",
        "systems/find-rules.json",
        "systems/mame-assets.json",
        "systems/linux/systems.json",
        "vr/vr-mods.json",
        "ingame/PlayOutIngame64.exe",
        "xbox/PlayOutXbox.exe",
        "ps5pkg/PlayOutPs5Pkg.exe",
    ] {
        assert!(files.iter().any(|f| f == path), "resources/{path}");
    }
    let linux = resource_files(&root, Platform::Linux).unwrap();
    assert!(linux.len() < files.len());
    assert!(!linux
        .iter()
        .any(|f| WINDOWS_ONLY.iter().any(|w| f.starts_with(&format!("{w}/")))));
}

#[test]
fn names_follow_electron_builder_yml() {
    assert_eq!(
        Platform::of_target("x86_64-pc-windows-msvc").unwrap(),
        Platform::Windows
    );
    assert_eq!(
        Platform::of_target("x86_64-unknown-linux-gnu").unwrap(),
        Platform::Linux
    );
    assert!(Platform::of_target("aarch64-linux-android").is_err());
    assert!(Platform::of_target("aarch64-apple-darwin").is_err());
    assert_eq!(Platform::Windows.unpacked_name(), "win-unpacked");
    assert_eq!(Platform::Linux.unpacked_name(), "linux-unpacked");
    assert_eq!(
        archive_name(Platform::Windows, "0.9.137", "x64"),
        "PlayOut-0.9.137-portable.zip"
    );
    assert_eq!(
        archive_name(Platform::Linux, "0.9.137", "x64"),
        "PlayOut-0.9.137-linux-x64.tar.gz"
    );
    assert_eq!(installer_name("0.9.137"), "PlayOut-0.9.137-setup.exe");
    assert_eq!(
        version_of_installer("PlayOut-0.9.137-setup.exe"),
        Some("0.9.137")
    );
    assert_eq!(version_of_installer("PlayOut--setup.exe"), None);
    assert_eq!(version_of_installer("setup.exe"), None);
    assert_eq!(arch_name(Some("aarch64-unknown-linux-gnu")), "arm64");
    assert_eq!(arch_name(Some("x86_64-pc-windows-msvc")), "x64");
}

#[test]
fn archives_hold_every_file_under_one_top_folder() {
    let dir = fake_root();
    let root = dir.path();
    let dest = root.join("dist").join("win-unpacked");
    let files = gather(
        root,
        &program(root, Platform::Windows),
        &dest,
        Platform::Windows,
    )
    .unwrap();
    let zip_file = root.join("dist").join("PlayOut-1.0.0-portable.zip");
    write_archive(&dest, &zip_file, Platform::Windows, "PlayOut-1.0.0").unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&zip_file).unwrap()).unwrap();
    let mut names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index(i).unwrap().name().to_string())
        .collect();
    names.sort();
    let mut expected: Vec<String> = files.iter().map(|f| format!("PlayOut-1.0.0/{f}")).collect();
    // The zip says it is portable; the folder an installer is made from does not.
    expected.push("PlayOut-1.0.0/resources/portable.txt".to_string());
    assert!(!dest.join(PORTABLE_MARKER).exists());
    expected.sort();
    assert_eq!(names, expected);
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut zip.by_name("PlayOut-1.0.0/PlayOut.exe").unwrap(),
        &mut text,
    )
    .unwrap();
    assert_eq!(text, "the program");

    let linux = root.join("dist").join("linux-unpacked");
    let files = gather(
        root,
        &program(root, Platform::Linux),
        &linux,
        Platform::Linux,
    )
    .unwrap();
    let tar_file = root.join("dist").join("PlayOut-1.0.0-linux-x64.tar.gz");
    write_archive(&linux, &tar_file, Platform::Linux, "PlayOut-1.0.0").unwrap();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        std::fs::File::open(&tar_file).unwrap(),
    ));
    let mut seen = Vec::new();
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().replace('\\', "/");
        let mode = entry.header().mode().unwrap();
        assert_eq!(
            mode,
            if path == "PlayOut-1.0.0/playout" {
                0o755
            } else {
                0o644
            },
            "{path}"
        );
        seen.push(path);
    }
    seen.sort();
    let mut expected: Vec<String> = files.iter().map(|f| format!("PlayOut-1.0.0/{f}")).collect();
    expected.sort();
    assert_eq!(seen, expected);
}

// The shape crates/playout-core/src/host/updater.rs reads (its own test `reads_latest_yml` has the same text).
#[test]
fn latest_yml_is_what_the_updater_reads() {
    assert_eq!(
        latest_yml("0.9.137", "PlayOut-0.9.137-setup.exe", "abc+/==", 123456, "2026-12-01T10:00:00.000Z"),
        "version: 0.9.137\nfiles:\n  - url: PlayOut-0.9.137-setup.exe\n    sha512: abc+/==\n    size: 123456\npath: PlayOut-0.9.137-setup.exe\nsha512: abc+/==\nreleaseDate: '2026-12-01T10:00:00.000Z'\n"
    );
}

#[test]
fn latest_yml_command_hashes_the_installer() {
    let dir = tempfile::tempdir().unwrap();
    let installer = dir.path().join("PlayOut-1.2.3-setup.exe");
    std::fs::write(&installer, b"abc").unwrap();
    assert!(run_latest_yml(&[installer.to_string_lossy().into_owned()]).unwrap());
    let text = std::fs::read_to_string(dir.path().join("latest.yml")).unwrap();
    // SHA-512 of "abc", base64.
    let sha =
        "3a81oZNherrMQXNJriBBMRLm+k6JqX6iCp7u5ktV05ohkpkqJ0/BqDa6PCOj/uu9RU1EI2Q86A4qmslPpUyknw==";
    assert!(text.starts_with(&format!(
        "version: 1.2.3\nfiles:\n  - url: PlayOut-1.2.3-setup.exe\n    sha512: {sha}\n    size: 3\npath: PlayOut-1.2.3-setup.exe\nsha512: {sha}\nreleaseDate: '"
    )), "{text}");
    assert!(run_latest_yml(&[]).is_err());
    let spaced = dir.path().join("PlayOut 1.2.3 setup.exe");
    std::fs::write(&spaced, b"abc").unwrap();
    assert!(run_latest_yml(&[spaced.to_string_lossy().into_owned()]).is_err());
}

#[test]
fn options_are_parsed_and_unknown_ones_refused() {
    let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let default = Options::parse(&[]).unwrap();
    assert!(default.build && default.stamp && !default.archive && !default.installer_project);
    let all = Options::parse(&args(&[
        "--target",
        "x86_64-unknown-linux-gnu",
        "--out",
        "pkg",
        "--no-build",
        "--no-stamp",
        "--archive",
        "--installer-project",
    ]))
    .unwrap();
    assert_eq!(all.target.as_deref(), Some("x86_64-unknown-linux-gnu"));
    assert_eq!(all.out.as_deref(), Some(Path::new("pkg")));
    assert!(!all.build && !all.stamp && all.archive && all.installer_project);
    assert!(Options::parse(&args(&["--portable"])).is_err());
    assert!(Options::parse(&args(&["--target"])).is_err());
}

#[test]
fn the_installer_project_keeps_the_electron_build_installer_settings() {
    let (package, yml) = installer_project(
        "0.9.137",
        "C:/ws/crates/xtask/assets/build/installer.nsh",
        "C:/ws/icon.ico",
    );
    let package: serde_json::Value = serde_json::from_str(&package).unwrap();
    assert_eq!(package["version"], "0.9.137");
    assert_eq!(package["productName"], "PlayOut");
    for line in [
        "appId: com.playout.app",
        "  executableName: PlayOut",
        "  artifactName: ${productName}-${version}-setup.${ext}",
        "  oneClick: false",
        "  allowToChangeInstallationDirectory: true",
        "  createDesktopShortcut: always",
        "  include: 'C:/ws/crates/xtask/assets/build/installer.nsh'",
        "  icon: 'C:/ws/icon.ico'",
        "  repo: PlayOut",
        "  releaseType: draft",
    ] {
        assert!(yml.lines().any(|l| l == line), "{line}\n{yml}");
    }
    // The installer script PlayOut ships is the Electron build's, byte for byte apart from line ends.
    let root = crate::workspace_root();
    let kept =
        std::fs::read_to_string(crate::assets_dir(&root).join("build").join("installer.nsh"))
            .unwrap();
    for name in [
        "Emulators",
        "Emulation",
        "Recompilations",
        "VR Mods",
        "Upgrades",
    ] {
        assert!(kept.contains(&format!("$R1 != \"{name}\"")), "{name}");
    }
    assert!(kept.contains("!macro customRemoveFiles"));
}
