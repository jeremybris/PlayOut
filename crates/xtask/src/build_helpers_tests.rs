// Not in the original: the helper build scripts had no tests of their own (scripts/packaging.test.mjs checked
// what they left in resources/, which is packaging_tests.rs here). These test the parts that decide what ships.
use serde_json::json;

use super::*;

fn lists() -> AntiCheatLists {
    AntiCheatLists {
        drivers: vec!["vgk.sys".into(), "atvi-randgrid*".into()],
        modules: vec!["easyanticheat_x64.dll".into()],
        processes: vec!["vgc.exe".into()],
    }
}

#[test]
fn the_anti_cheat_module_round_trips_and_refuses_bad_names() {
    let text = anti_cheat_module(&lists()).unwrap();
    assert!(text.contains(
        "pub const DRIVERS: &[&str] = &[\n    \"vgk.sys\",\n    \"atvi-randgrid*\",\n];\n"
    ));
    assert!(text.contains("pub const MODULES: &[&str] = &[\n    \"easyanticheat_x64.dll\",\n];\n"));
    assert!(text.ends_with("pub const PROCESSES: &[&str] = &[\n    \"vgc.exe\",\n];\n"));
    assert_eq!(AntiCheatLists::from_module(&text).unwrap(), lists());
    for bad in ["Upper.sys", "quo\"te.sys", "star*inside.sys", ""] {
        let mut odd = lists();
        odd.drivers.push(bad.to_string());
        assert!(anti_cheat_module(&odd).is_err(), "{bad}");
    }
    assert!(AntiCheatLists::from_module("pub const DRIVERS: &[&str] = &[];").is_err());
    assert_eq!(
        AntiCheatLists::from_json(
            r#"{"about":"x","drivers":["a.sys"],"modules":[],"processes":["b.exe"]}"#
        )
        .unwrap(),
        AntiCheatLists {
            drivers: vec!["a.sys".into()],
            modules: vec![],
            processes: vec!["b.exe".into()]
        }
    );
    assert!(AntiCheatLists::from_json(r#"{"drivers":[1],"modules":[],"processes":[]}"#).is_err());
}

// The original's header was generated on every build; here the committed module must already say what the JSON
// says (src/main/overlay/ingame/anticheat-names.test.ts checks the same lists against PlayOut's own).
#[test]
fn the_committed_anti_cheat_module_has_the_lists_of_the_json() {
    let root = crate::workspace_root();
    let json = AntiCheatLists::from_json(&std::fs::read_to_string(anti_cheat_json(&root)).unwrap())
        .unwrap();
    assert!(!json.drivers.is_empty() && !json.modules.is_empty() && !json.processes.is_empty());
    // The JSON's names are all names the generator accepts.
    anti_cheat_module(&json).unwrap();
    let file = anti_cheat_module_file(&root);
    // The in-game crates are written by another part of the port: checked when they are there.
    if let Ok(text) = std::fs::read_to_string(&file) {
        assert_eq!(
            AntiCheatLists::from_module(&text).unwrap(),
            json,
            "{}",
            file.display()
        );
    }
}

#[test]
fn reads_versions() {
    assert_eq!(
        ingame_version("/// x\npub const PLAYOUT_INGAME_VERSION: &str = \"0.1.0\";\n").as_deref(),
        Some("0.1.0")
    );
    assert_eq!(ingame_version("pub const OTHER: &str = \"1\";"), None);
    assert_eq!(
        manifest_version("[package]\nname = \"x\"\nversion = \"1.3.0\"\n").as_deref(),
        Some("1.3.0")
    );
    assert_eq!(
        manifest_version("[package]\nname = \"x\"\nversion.workspace = true\n"),
        None
    );
    assert_eq!(manifest_version("[dependencies]\nversion = \"9\"\n"), None);
}

#[test]
fn sections_and_intros_keep_the_originals_shape() {
    let rule = "=".repeat(100);
    assert_eq!(
        section("Title", "\n text \n"),
        format!("{rule}\nTitle\n{rule}\n\ntext\n\n")
    );
    let own = ingame_licences("0.1.0", "PlayOut License\n", "");
    assert!(own.starts_with(
        "PlayOut in-game overlay (PlayOutIngame64.exe, PlayOutOverlay64.dll) 0.1.0\n"
    ));
    assert!(own.contains("they contain no third-party code"));
    assert!(own.ends_with(&format!(
        "{rule}\nPlayOut - LICENSE\n{rule}\n\nPlayOut License\n"
    )));
    let with = ingame_licences(
        "0.1.0",
        "PlayOut License",
        &section("windows 0.62.0 - license-mit", "MIT"),
    );
    assert!(with.contains("PlayOut License\n\n"));
    assert!(with.contains("windows 0.62.0 - license-mit"));
    assert!(with.contains("on the Rust crates whose licence texts follow"));
    assert!(xbox_licences_intro("rustc 1.90.0")
        .contains("This product includes software developed by in <in@fishtank.com>"));
    assert!(ps5pkg_licences_intro("1.0.0").contains("PlayOutPs5Pkg-1.0.0-source.zip"));
    assert_eq!(
        ps5pkg_version_text("1.0.0", "rustc 1.90.0", "2026-11-19T02:02:23.082Z"),
        format!(
            "PlayOutPs5Pkg 1.0.0\nSource {PS5PKG_SOURCE_URL}\nPS5PKGTool {PS5PKGTOOL_COMMIT}\nProsperoPkgTool {PROSPEROPKGTOOL_COMMIT}\nrustc 1.90.0\nbuilt 2026-11-19T02:02:23.082Z\n"
        )
    );
    assert!(mit("Copyright (c) Someone")
        .starts_with("MIT License\n\nCopyright (c) Someone\n\nPermission is hereby granted"));
}

#[test]
fn forbidden_files_and_resources_never_ship() {
    assert_eq!(forbidden("src/main.rs", b"fn main() {}"), None);
    assert!(forbidden("vendor/oo2core_9_win64.dll", b"").is_some());
    assert!(forbidden("Keys/passcode.BIN", b"").is_some());
    assert!(forbidden("Resources/right.sprx", b"").is_some());
    let why = forbidden(
        "PlayOutPs5Pkg.exe",
        b"..ProsperoPkgTool.Keys.passcode.bin..",
    )
    .unwrap();
    assert!(
        why.contains("embeds ProsperoPkgTool.Keys.passcode.bin"),
        "{why}"
    );
    // A program that only names the Oodle library it never finds is not a match.
    assert_eq!(forbidden("PlayOutPs5Pkg.exe", b"oo2core_9_win64.dll"), None);
}

fn metadata(dir: &std::path::Path) -> Value {
    let manifest = |name: &str| {
        dir.join(name)
            .join("Cargo.toml")
            .to_string_lossy()
            .into_owned()
    };
    let lib = json!([{ "kind": ["lib"] }]);
    json!({
        "packages": [
            { "id": "helper", "name": "playout-xbox-helper", "version": "1.3.0", "license": null, "authors": [],
              "manifest_path": manifest("helper"), "targets": [{ "kind": ["bin"] }] },
            { "id": "common", "name": "playout-common", "version": "0.1.0", "license": null, "authors": [],
              "manifest_path": manifest("common"), "targets": lib },
            { "id": "zstd", "name": "zstd", "version": "0.13.0", "license": "MIT", "authors": ["A", "B"],
              "manifest_path": manifest("zstd"), "targets": lib },
            { "id": "zstd-sys", "name": "zstd-sys", "version": "2.0.0", "license": "MIT/Apache-2.0", "authors": [],
              "manifest_path": manifest("zstd-sys"), "targets": [{ "kind": ["lib"] }, { "kind": ["custom-build"] }] },
            { "id": "cc", "name": "cc", "version": "1.0.0", "license": "MIT", "authors": [],
              "manifest_path": manifest("cc"), "targets": lib },
            { "id": "derive", "name": "some-derive", "version": "1.0.0", "license": "MIT", "authors": [],
              "manifest_path": manifest("derive"), "targets": [{ "kind": ["proc-macro"] }] },
            { "id": "syn", "name": "syn", "version": "2.0.0", "license": "MIT", "authors": [],
              "manifest_path": manifest("syn"), "targets": lib },
            { "id": "tempfile", "name": "tempfile", "version": "3.0.0", "license": "MIT", "authors": [],
              "manifest_path": manifest("tempfile"), "targets": lib },
            { "id": "apache", "name": "apache-only", "version": "1.0.0", "license": "Apache-2.0", "authors": [],
              "manifest_path": manifest("apache"), "targets": lib }
        ],
        "workspace_members": ["helper", "common"],
        "resolve": { "nodes": [
            { "id": "helper", "deps": [
                { "pkg": "common", "dep_kinds": [{ "kind": null }] },
                { "pkg": "zstd", "dep_kinds": [{ "kind": null }] },
                { "pkg": "derive", "dep_kinds": [{ "kind": null }] },
                { "pkg": "tempfile", "dep_kinds": [{ "kind": "dev" }] }
            ] },
            { "id": "common", "deps": [] },
            { "id": "zstd", "deps": [{ "pkg": "zstd-sys", "dep_kinds": [{ "kind": null }] }] },
            { "id": "zstd-sys", "deps": [{ "pkg": "cc", "dep_kinds": [{ "kind": "build" }] }] },
            { "id": "derive", "deps": [{ "pkg": "syn", "dep_kinds": [{ "kind": null }] }] },
            { "id": "syn", "deps": [] },
            { "id": "cc", "deps": [] },
            { "id": "tempfile", "deps": [] },
            { "id": "apache", "deps": [] }
        ] }
    })
}

#[test]
fn only_the_crates_linked_into_the_program_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let packages = linked_packages(&metadata(dir.path()), "playout-xbox-helper").unwrap();
    let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    // Not the workspace's own crates, not the dev and build dependencies, not the macro or what it is built on.
    assert_eq!(names, vec!["zstd", "zstd-sys"]);
    assert_eq!(packages[0].authors, vec!["A", "B"]);
    assert_eq!(packages[0].folder, dir.path().join("zstd"));
    assert!(linked_packages(&metadata(dir.path()), "missing").is_err());
}

#[test]
fn licence_sections_carry_each_crates_files_or_the_mit_text() {
    let dir = tempfile::tempdir().unwrap();
    let packages = linked_packages(&metadata(dir.path()), "playout-xbox-helper").unwrap();
    std::fs::create_dir_all(dir.path().join("zstd")).unwrap();
    std::fs::create_dir_all(dir.path().join("zstd-sys")).unwrap();
    std::fs::write(dir.path().join("zstd").join("LICENSE"), "zstd's licence\n").unwrap();
    std::fs::write(dir.path().join("zstd").join("NOTICE.md"), "a notice").unwrap();
    std::fs::write(dir.path().join("zstd").join("README.md"), "not a licence").unwrap();
    assert_eq!(
        licence_files(&dir.path().join("zstd")),
        vec!["LICENSE", "NOTICE.md"]
    );
    let text = licence_sections(&packages).unwrap();
    assert!(text.contains(&section("zstd 0.13.0 - LICENSE", "zstd's licence")));
    assert!(text.contains(&section("zstd 0.13.0 - NOTICE.md", "a notice")));
    assert!(!text.contains("not a licence"));
    // zstd-sys carries no file and names MIT: the MIT text, its holder "its authors".
    assert!(text.contains("zstd-sys 2.0.0 - MIT licence (package licence: MIT/Apache-2.0)"));
    assert!(text.contains("Copyright (c) its authors"));
    // A licence without a text to ship stops the build.
    let apache = LinkedPackage {
        name: "apache-only".into(),
        version: "1.0.0".into(),
        license: Some("Apache-2.0".into()),
        authors: vec![],
        folder: dir.path().join("apache"),
    };
    let err = licence_sections(&[apache.clone()]).unwrap_err();
    assert_eq!(
        err.to_string(),
        "apache-only 1.0.0: licence Apache-2.0 has no text to ship"
    );
    // The other short licences have their text too; the first one named in the preferred order is used.
    let bsd = LinkedPackage {
        name: "chd".into(),
        license: Some("BSD-3-Clause".into()),
        authors: vec!["X".into()],
        ..apache.clone()
    };
    let text = licence_sections(&[bsd]).unwrap();
    assert!(text.contains("chd 1.0.0 - BSD-3-Clause licence (package licence: BSD-3-Clause)"));
    assert!(text.contains("BSD-3-Clause License\n\nCopyright (c) X\n\nRedistribution and use in source and binary forms"));
    assert!(text.contains("3. Neither the name of the copyright holder"));
    let either = LinkedPackage {
        license: Some("ISC OR BSD-2-Clause".into()),
        ..apache.clone()
    };
    assert!(licence_sections(&[either])
        .unwrap()
        .contains("- BSD-2-Clause licence (package licence: ISC OR BSD-2-Clause)"));
    assert!(template("ISC", "Copyright (c) Y")
        .unwrap()
        .starts_with("ISC License\n\nCopyright (c) Y\n\nPermission to use, copy"));
    assert_eq!(template("Apache-2.0", "x"), None);
    let none = LinkedPackage {
        license: None,
        ..apache
    };
    assert_eq!(
        licence_sections(&[none]).unwrap_err().to_string(),
        "no licence found for apache-only 1.0.0"
    );
}

#[test]
fn the_upstream_licence_texts_the_ports_must_keep_are_in_the_assets() {
    let assets = crate::assets_dir(&crate::workspace_root());
    let xbox =
        std::fs::read_to_string(assets.join("xbox-helper").join("UPSTREAM-LICENSES.txt")).unwrap();
    for name in [
        "XISOSharp",
        "CCISharp",
        "ZArchiveSharp",
        "StfsSharp",
        "CHDSharp",
    ] {
        assert!(xbox.contains(name), "{name}");
    }
    assert!(!xbox.contains(".NET 10"));
    let ps5 = std::fs::read_to_string(assets.join("ps5pkg-helper").join("UPSTREAM-LICENSES.txt"))
        .unwrap();
    for title in [
        "PS5PKGTool by pearlxcore (GPL-3.0)",
        "PS5PKGTool third-party notices",
        "PS5PKGTool.Ufs2: based on UFS2Tool by SvenGDK (BSD-2-Clause)",
        "ProsperoPkgTool by pearlxcore (MIT)",
    ] {
        assert!(ps5.contains(title), "{title}");
    }
    let gpl = std::fs::read_to_string(assets.join("ps5pkg-helper").join("LICENSE")).unwrap();
    assert!(gpl.contains("GNU GENERAL PUBLIC LICENSE"));
}

#[test]
fn the_ps5_source_archive_is_source_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let krate = root.join("crates").join("playout-ps5pkg-helper");
    std::fs::create_dir_all(krate.join("src")).unwrap();
    std::fs::write(
        krate.join("Cargo.toml"),
        "[package]\nname = \"playout-ps5pkg-helper\"\n",
    )
    .unwrap();
    std::fs::write(krate.join("src").join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("Cargo.lock"), "# lock\n").unwrap();
    let archive = root.join("out").join("PlayOutPs5Pkg-1.0.0-source.zip");
    write_ps5pkg_source(root, "1.0.0", &archive).unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
    let mut names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index(i).unwrap().name().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "ps5pkg-helper/Cargo.toml",
            "ps5pkg-helper/SOURCE.txt",
            "ps5pkg-helper/src/main.rs",
            "ps5pkg-helper/workspace/Cargo.lock"
        ]
    );
    std::fs::write(krate.join("src").join("keys.bin"), [0u8; 4]).unwrap();
    let err = write_ps5pkg_source(root, "1.0.0", &archive).unwrap_err();
    assert!(
        err.to_string()
            .contains("must not be in the source archive"),
        "{err}"
    );
}

// Needs the whole workspace to load (`cargo metadata`), so it is run by hand:
// `cargo test -p xtask -- --ignored the_licences_of_the_real_helpers_can_be_collected`.
#[test]
#[ignore = "runs cargo metadata on the whole workspace"]
fn the_licences_of_the_real_helpers_can_be_collected() {
    let root = crate::workspace_root();
    let metadata = cargo_metadata(&root).unwrap();
    for package in [
        "playout-ingame-helper",
        "playout-ingame-hook",
        "playout-xbox-helper",
        "playout-ps5pkg-helper",
    ] {
        let packages = linked_packages(&metadata, package).unwrap();
        let text = licence_sections(&packages).unwrap_or_else(|e| panic!("{package}: {e}"));
        println!(
            "{package}: {} crates, {} bytes of licence text",
            packages.len(),
            text.len()
        );
        assert!(!packages.is_empty(), "{package}");
    }
}
