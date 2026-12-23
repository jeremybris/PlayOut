use super::assets::{
    follow_asset, is_installer_name, is_side_piece, not_for_windows, pick_windows_asset,
    score_windows_asset, wildcard_match, AssetHint, ReleaseAsset,
};

fn files(names: &[&str]) -> Vec<ReleaseAsset> {
    names
        .iter()
        .map(|name| ReleaseAsset {
            name: name.to_string(),
            size: 1000,
            browser_download_url: format!("https://github.com/o/r/releases/download/t/{name}"),
            digest: None,
        })
        .collect()
}

fn no_pattern() -> AssetHint {
    AssetHint::default()
}

fn pattern(pattern: &str) -> AssetHint {
    AssetHint {
        pattern: Some(pattern.to_string()),
        ..AssetHint::default()
    }
}

fn pick_with(assets: &[ReleaseAsset], hint: AssetHint) -> Option<String> {
    pick_windows_asset(assets, &hint).map(|p| p.asset.name)
}

fn pick(assets: &[ReleaseAsset]) -> Option<String> {
    pick_with(assets, no_pattern())
}

fn some(name: &str) -> Option<String> {
    Some(name.to_string())
}

// Real release file lists of Zelda64Recomp (from its GitHub releases).
fn zelda_122() -> Vec<ReleaseAsset> {
    files(&[
        "Zelda64Recompiled-v1.2.2-Linux-ARM64.zip",
        "Zelda64Recompiled-v1.2.2-Linux-Flatpak-X64.zip",
        "Zelda64Recompiled-v1.2.2-Linux-X64.zip",
        "Zelda64Recompiled-v1.2.2-macOS.zip",
        "Zelda64Recompiled-v1.2.2-Windows.zip",
    ])
}
fn zelda_111() -> Vec<ReleaseAsset> {
    files(&[
        "Zelda64Recompiled-v1.1.1-Linux-ARM64-AppImage.zip",
        "Zelda64Recompiled-v1.1.1-Linux-ARM64.zip",
        "Zelda64Recompiled-v1.1.1-Linux-x64-AppImage.zip",
        "Zelda64Recompiled-v1.1.1-Linux-x64.tar.gz",
        "Zelda64Recompiled-v1.1.1-Windows-x64.zip",
    ])
}
fn zelda_110() -> Vec<ReleaseAsset> {
    files(&[
        "Zelda64Recompiled-v1.1.0-Linux.AppImage",
        "Zelda64Recompiled-v1.1.0-Linux.tar.gz",
        "Zelda64Recompiled-v1.1.0_Windows.zip",
    ])
}

// Project Avalanche v0.4.2's real files and sizes; RecompLauncher's catalog names the server as its Windows file.
fn avalanche() -> Vec<ReleaseAsset> {
    [
        ("ProjectAvalanche-linux-x64.tar.gz", 118718066u64),
        ("ProjectAvalanche-server-linux-x64.tar.gz", 18795657),
        ("ProjectAvalanche-server-windows-x64.zip", 15896991),
        ("ProjectAvalanche-windows-x64.tar.gz", 96056948),
        ("ProjectAvalanche-windows-x64.zip", 96050034),
    ]
    .iter()
    .map(|(name, size)| ReleaseAsset {
        name: name.to_string(),
        size: *size,
        browser_download_url: format!(
            "https://github.com/MnkyArts/ProjectAvalanche/releases/download/v0.4.2/{name}"
        ),
        digest: None,
    })
    .collect()
}

// pickWindowsAsset

#[test]
fn picks_the_windows_zip_of_a_real_zelda64recomp_release_without_a_pattern() {
    assert_eq!(
        pick(&zelda_122()),
        some("Zelda64Recompiled-v1.2.2-Windows.zip")
    );
    assert_eq!(
        pick(&zelda_111()),
        some("Zelda64Recompiled-v1.1.1-Windows-x64.zip")
    );
    assert_eq!(
        pick(&zelda_110()),
        some("Zelda64Recompiled-v1.1.0_Windows.zip")
    );
}

#[test]
fn follows_a_catalog_wildcard_pattern_with_separators_made_one() {
    let hint = || pattern("Zelda64Recompiled-*-Windows.zip");
    assert_eq!(
        pick_with(&zelda_122(), hint()),
        some("Zelda64Recompiled-v1.2.2-Windows.zip")
    );
    // "v1.1.0_Windows.zip": the underscore counts as the pattern's dash.
    assert_eq!(
        pick_with(&zelda_110(), hint()),
        some("Zelda64Recompiled-v1.1.0_Windows.zip")
    );
    // "-Windows-x64.zip" does not fit the pattern: the scorer still finds it.
    assert_eq!(
        pick_with(&zelda_111(), hint()),
        some("Zelda64Recompiled-v1.1.1-Windows-x64.zip")
    );
}

#[test]
fn reads_an_exact_name_written_for_another_release_as_the_same_name_with_other_numbers() {
    assert_eq!(
        pick_with(
            &zelda_122(),
            pattern("Zelda64Recompiled-v1.2.0-Windows.zip")
        ),
        some("Zelda64Recompiled-v1.2.2-Windows.zip")
    );
}

#[test]
fn follows_the_file_installed_before_into_a_newer_release() {
    assert_eq!(
        pick_with(
            &zelda_122(),
            AssetHint {
                pattern: None,
                previous_name: Some("Zelda64Recompiled-v1.2.1-Windows.zip".into()),
                previous_tag: Some("v1.2.1".into()),
                tag: None,
            }
        ),
        some("Zelda64Recompiled-v1.2.2-Windows.zip")
    );
}

#[test]
fn picks_unleashedrecomp_and_spaghetti_builds_by_their_os_word() {
    assert_eq!(
        pick(&files(&[
            "UnleashedRecomp-Flatpak.zip",
            "UnleashedRecomp-Linux.zip",
            "UnleashedRecomp-Windows.zip",
            "UnleashedRecomp-Windows.pdb",
        ])),
        some("UnleashedRecomp-Windows.zip")
    );
    assert_eq!(
        pick(&files(&[
            "spaghetti-linux-x64.zip",
            "spaghetti-macos.zip",
            "spaghetti-windows.zip",
            "Spaghettify-x86_64.AppImage",
        ])),
        some("spaghetti-windows.zip")
    );
}

#[test]
fn never_picks_linux_macos_arm_debug_source_checksum_or_console_files() {
    assert_eq!(
        pick(&files(&[
            "Game-1.0-Linux-X64.zip",
            "Game-1.0-x86_64.AppImage",
            "Game-1.0-macOS.zip",
            "Game-1.0-Windows.pdb",
            "Game-1.0-Windows-debug.zip",
            "Game-1.0-src.zip",
            "Game-1.0-Windows.zip.sha256",
            "Game-1.0-switch.zip",
            "Game-1.0-android-arm64.apk",
            "Game-1.0-windows-arm64.zip",
            "llvm-mingw-20261006-ucrt-x86_64.zip",
        ])),
        None
    );
}

#[test]
fn prefers_a_portable_archive_over_a_setup_program_and_marks_installers() {
    assert_eq!(
        pick(&files(&["Game-1.0-win64-Setup.exe", "Game-1.0-win64.zip"])),
        some("Game-1.0-win64.zip")
    );
    let setup_only = pick_windows_asset(
        &files(&["Game-1.0-Setup.exe", "Game-1.0-Linux.AppImage"]),
        &no_pattern(),
    )
    .expect("the setup program is picked");
    assert_eq!(setup_only.asset.name, "Game-1.0-Setup.exe");
    assert!(setup_only.installer);
    assert_eq!(
        pick_windows_asset(&files(&["Game.msi"]), &no_pattern()).map(|p| p.installer),
        Some(true)
    );
    assert_eq!(
        pick_windows_asset(&files(&["Game-windows.7z"]), &no_pattern()).map(|p| p.installer),
        Some(false)
    );
}

#[test]
fn prefers_x64_over_32_bit_and_the_game_over_its_server_or_tools() {
    assert_eq!(
        pick(&files(&["Game-win32.zip", "Game-win64.zip"])),
        some("Game-win64.zip")
    );
    assert_eq!(
        pick(&files(&["Game-server-windows.zip", "Game-windows.zip"])),
        some("Game-windows.zip")
    );
    assert_eq!(
        pick(&files(&["Game-windows-tools.zip"])),
        some("Game-windows-tools.zip")
    );
}

#[test]
fn takes_the_game_over_a_catalog_pattern_naming_the_games_server_editor_tools_or_sdk() {
    let game = "ProjectAvalanche-windows-x64.zip";
    assert_eq!(pick(&avalanche()), some(game));
    assert_eq!(
        pick_with(
            &avalanche(),
            pattern("ProjectAvalanche-server-windows-x64.zip")
        ),
        some(game)
    );
    // An install of the server (from that catalog) is not followed into the next release.
    assert_eq!(
        pick_with(
            &avalanche(),
            AssetHint {
                pattern: None,
                previous_name: Some("ProjectAvalanche-server-windows-x64.zip".into()),
                previous_tag: Some("v0.4.1".into()),
                tag: None,
            }
        ),
        some(game)
    );
    assert_eq!(
        pick_with(
            &files(&[
                "KarMapEditor-1.3-windows-x64.zip",
                "KirbyAirRideRecompiled-1.3.1-windows-x64.zip",
            ]),
            pattern("KarMapEditor-*-windows-x64.zip")
        ),
        some("KirbyAirRideRecompiled-1.3.1-windows-x64.zip")
    );
    assert_eq!(
        pick_with(
            &files(&["Aerofoil-1.1.7-win64-tools.zip", "Aerofoil-1.1.7-win64.zip"]),
            pattern("Aerofoil-*-win64-tools.zip")
        ),
        some("Aerofoil-1.1.7-win64.zip")
    );
    // No pattern: the games before an SDK whose name scores higher (ReXGlue-EXIT's real files).
    assert_eq!(
        pick(&files(&[
            "EXIT1-Recomp.zip",
            "EXIT2-Recomp.zip",
            "rexglue-sdk-0.9.1-win-amd64.zip",
        ])),
        some("EXIT1-Recomp.zip")
    );
    // A release with only the side piece: the pattern's file still.
    assert_eq!(
        pick_with(
            &files(&["Game-1.0-server-windows.zip"]),
            pattern("Game-*-server-windows.zip")
        ),
        some("Game-1.0-server-windows.zip")
    );
}

#[test]
fn of_equally_good_files_takes_the_largest() {
    let sized = |name: &str, size: u64| ReleaseAsset {
        name: name.to_string(),
        size,
        browser_download_url: format!("https://example.com/{name}"),
        digest: None,
    };
    assert_eq!(
        pick(&[
            sized("Game-a-windows.zip", 10),
            sized("Game-b-windows.zip", 900)
        ]),
        some("Game-b-windows.zip")
    );
}

#[test]
fn keeps_a_game_whose_own_name_has_a_console_word_in_it() {
    assert_eq!(
        pick(&files(&[
            "XboxRecomp-v1.0-windows.zip",
            "XboxRecomp-v1.0-linux.zip"
        ])),
        some("XboxRecomp-v1.0-windows.zip")
    );
}

#[test]
fn returns_null_for_an_empty_release_or_one_with_only_sources() {
    assert!(pick_windows_asset::<ReleaseAsset>(&[], &no_pattern()).is_none());
    assert_eq!(pick(&files(&["source.tar.gz", "Game.rar"])), None);
}

#[test]
fn with_ties_picks_the_one_most_like_the_previous_file() {
    assert_eq!(
        pick_with(
            &files(&["Game-1.1-windows-us.zip", "Game-1.1-windows-jp.zip"]),
            AssetHint {
                pattern: None,
                previous_name: Some("Game-1.0-windows-jp-old.zip".into()),
                ..AssetHint::default()
            }
        ),
        some("Game-1.1-windows-jp.zip")
    );
}

// followAsset

#[test]
fn swaps_the_version_of_the_old_tag() {
    assert_eq!(
        follow_asset(
            "Game-v0.3.0-win64.zip",
            Some("v0.3.0"),
            &files(&["Game-v0.6.2-win64.zip", "Game-v0.6.2-linux.zip"])
        )
        .map(|a| a.name),
        some("Game-v0.6.2-win64.zip")
    );
}

#[test]
fn treats_commit_ids_as_version_numbers() {
    assert_eq!(
        follow_asset(
            "Game_0.8.7-50-09b5b644_windows.zip",
            Some("nightly"),
            &files(&[
                "Game_0.8.9-12-a1b2c3d4e_windows.zip",
                "Game_0.8.9-12-a1b2c3d4e_linux.zip"
            ])
        )
        .map(|a| a.name),
        some("Game_0.8.9-12-a1b2c3d4e_windows.zip")
    );
}

#[test]
fn follows_codename_releases_by_their_first_and_last_parts() {
    assert_eq!(
        follow_asset(
            "SoH-Ackbar-Delta-Win64.zip",
            Some("9.0.0"),
            &files(&["SoH-Blair-Alfa-Win64.zip", "SoH-Blair-Alfa-Linux.zip"])
        )
        .map(|a| a.name),
        some("SoH-Blair-Alfa-Win64.zip")
    );
}

#[test]
fn gives_up_when_several_files_fit() {
    assert!(follow_asset(
        "Game-1.0.zip",
        Some("1.0"),
        &files(&["Game-2.0.zip", "Game-3.0.zip"])
    )
    .is_none());
}

// helpers

#[test]
fn matches_wildcards_case_insensitively() {
    assert!(wildcard_match(
        "zelda64recompiled-*-windows.zip",
        "Zelda64Recompiled-v1.2.2-Windows.zip"
    ));
    assert!(wildcard_match("Game-?.zip", "Game-1.zip"));
    assert!(!wildcard_match("Game-?.zip", "Game-12.zip"));
    assert!(wildcard_match("Game(1).zip", "Game(1).zip"));
}

#[test]
fn tells_side_pieces_of_a_game_server_editors_tools_sdk_from_the_game() {
    for n in [
        "ProjectAvalanche-server-windows-x64.zip",
        "BF1943-Reborn-Server-0.4.7.4-windows.zip",
        "fm-editor-1.0-windows.zip",
        "KarMapEditor-1.3-windows-x64.zip",
        "openrac-mod-sdk-1.1.zip",
        "rexglue-sdk-1.0-win-amd64.zip",
        "Aerofoil-1.1.7-win64-tools.zip",
        "Game-save-editor-win64.zip",
    ] {
        assert!(is_side_piece(n), "{n}");
    }
    for n in [
        "ProjectAvalanche-windows-x64.zip",
        "Observer-Recomp-windows.zip",
        "KirbyAirRideRecompiled-1.3.1-windows-x64.zip",
        "Zelda64Recompiled-v1.2.2-Windows.zip",
    ] {
        assert!(!is_side_piece(n), "{n}");
    }
}

#[test]
fn recognises_installers() {
    assert!(is_installer_name("Game-Setup-1.0.exe"));
    assert!(is_installer_name("GameInstaller.exe"));
    assert!(is_installer_name("Game.msi"));
    assert!(!is_installer_name("Game.exe"));
    assert!(!is_installer_name("Game-windows.zip"));
}

#[test]
fn scores_only_usable_windows_files() {
    assert!(score_windows_asset("Game.exe").is_some_and(|s| s > 0));
    assert_eq!(score_windows_asset("Game-macOS.zip"), None);
    assert_eq!(score_windows_asset("Game.tar.gz"), None);
}

// notForWindows

#[test]
fn rules_out_phone_linux_macos_and_arm_builds_names_and_patterns_alike() {
    assert!(not_for_windows("DriftDroid-v1.4.0.apk"));
    assert!(not_for_windows("WolfensteinRPG-x86_64.AppImage"));
    assert!(not_for_windows("Game-1.0.dmg"));
    assert!(not_for_windows("infamous2-recomp_*_aarch64.app.zip"));
    assert!(!not_for_windows("Game-v1.0-Windows.zip"));
    assert!(!not_for_windows("Game-v1.0-universal.zip"));
    assert!(!not_for_windows("Game-*-win64.zip"));
    assert!(!not_for_windows("Game.rar"));
}
