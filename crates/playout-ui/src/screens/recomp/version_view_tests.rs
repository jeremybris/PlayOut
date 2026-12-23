//! The port of versionView.test.ts.

use playout_shared::recomp::{
    InstalledRecomp, InstalledRecompVerified, RecompCloudState, RecompImportLauncher,
    RecompImportedFrom, RecompRelease, RecompReleaseAsset, RecompRowRelease,
};

use super::version_view::*;
use crate::testing::ui_test;

fn rel(tag: &str) -> RecompRelease {
    RecompRelease {
        tag: tag.to_string(),
        name: tag.to_string(),
        published_at: Some("2026-10-01T12:00:00".to_string()),
        prerelease: false,
        notes: String::new(),
        url: String::new(),
        asset: Some(RecompReleaseAsset {
            name: format!("{tag}.zip"),
            size: 1,
            sha256: None,
        }),
        newest: None,
        pins: None,
    }
}

/// Newest first, as the core and the mock give them, with the core's newest and pin marks.
fn releases() -> Vec<RecompRelease> {
    vec![
        RecompRelease {
            prerelease: true,
            ..rel("v5-beta")
        },
        RecompRelease {
            newest: Some(true),
            ..rel("v4")
        },
        RecompRelease {
            asset: None,
            ..rel("v3a")
        },
        RecompRelease {
            pins: Some(true),
            ..rel("v3")
        },
        RecompRelease {
            pins: Some(true),
            ..rel("v2")
        },
    ]
}

/// The original's partial records; the fields it left out are never read.
fn installed(tag: &str) -> InstalledRecomp {
    InstalledRecomp {
        id: "x".to_string(),
        dir: String::new(),
        tag: tag.to_string(),
        published_at: None,
        asset: String::new(),
        download_bytes: 0,
        disk_bytes: None,
        sha256: String::new(),
        verified: InstalledRecompVerified::Github,
        exe: None,
        exe_chosen: None,
        auto_exe: None,
        exe_identified: None,
        image_ask_after: None,
        installed_at: String::new(),
        updated_at: String::new(),
        release_files: Vec::new(),
        auto_update: false,
        game_files: Default::default(),
        save_paths: Vec::new(),
        save_source: None,
        save_suggestions: None,
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: RecompCloudState {
            enabled: false,
            synced_hash: None,
            local_hash: None,
            synced_at: None,
            pending: false,
            error: None,
            conflict: None,
            fresh_start: None,
        },
        prev_tag: None,
        pinned_tag: None,
        imported: None,
    }
}

fn pinned(tag: &str) -> InstalledRecomp {
    InstalledRecomp {
        pinned_tag: Some(tag.to_string()),
        ..installed(tag)
    }
}

fn checked(prerelease: bool, latest: Option<&str>) -> RecompRowRelease {
    RecompRowRelease {
        prerelease,
        latest: latest.map(str::to_string),
    }
}

/// `versionChip(row({ update, release }, installed))`.
fn chip(
    installed: &InstalledRecomp,
    update: Option<&str>,
    release: Option<RecompRowRelease>,
) -> Option<VersionChip> {
    version_chip(VersionChipRow {
        installed,
        update,
        release: release.as_ref(),
    })
}

// versionView

#[test]
fn compares_tags_loosely() {
    assert!(same_recomp_tag("v1.2", "1.2"));
    assert!(same_recomp_tag("V1.2", "v1.2"));
    assert!(!same_recomp_tag("v1.2", "v1.3"));
}

#[test]
fn chips_the_version_in_use() {
    let last_check = || Some(checked(false, Some("v4")));
    assert_eq!(
        chip(&installed("v4"), None, last_check()),
        Some(VersionChip::Latest)
    );
    assert_eq!(
        chip(&pinned("v3"), None, last_check()),
        Some(VersionChip::OlderVersion)
    );
    assert_eq!(
        chip(&installed("v3"), Some("v4"), last_check()),
        Some(VersionChip::OlderVersion)
    );
    assert_eq!(
        chip(&installed("v5-beta"), None, Some(checked(true, Some("v4")))),
        Some(VersionChip::PreRelease)
    );
    // Not checked yet: no chip.
    assert_eq!(chip(&installed("v4"), None, None), None);
}

#[test]
fn reads_the_chip_from_a_release_list_the_recompilation_page() {
    let releases = releases();
    assert_eq!(
        newest_installable(&releases).map(|r| r.tag.as_str()),
        Some("v4")
    );
    assert_eq!(release_info(&releases, "v4"), checked(false, Some("v4")));
    assert_eq!(release_info(&releases, "5-beta"), checked(true, Some("v4")));
    assert_eq!(
        chip(&installed("v3"), None, Some(release_info(&releases, "v3"))),
        None
    );
    assert_eq!(
        chip(&installed("v4"), None, Some(release_info(&releases, "v4"))),
        Some(VersionChip::Latest)
    );
    let without_download = RecompRelease {
        asset: None,
        ..rel("v1")
    };
    assert_eq!(
        release_info(&[without_download], "v1"),
        checked(false, None)
    );
}

#[test]
fn takes_the_newest_from_main_not_from_the_list_order() {
    ui_test(async {
        // A backport published after v2.0 sits first; the core still marks v2.0 the newest (and pins the backport).
        let backport = [
            RecompRelease {
                pins: Some(true),
                ..rel("v1.9.1")
            },
            RecompRelease {
                newest: Some(true),
                ..rel("v2.0")
            },
        ];
        assert_eq!(
            newest_installable(&backport).map(|r| r.tag.as_str()),
            Some("v2.0")
        );
        assert_eq!(
            chip(
                &installed("v2.0"),
                None,
                Some(release_info(&backport, "v2.0"))
            ),
            Some(VersionChip::Latest)
        );
        assert!(would_pin(&backport[0]));
        assert!(!would_pin(&backport[1]));
        assert!(switch_confirm("X", &backport[0])
            .message
            .contains("PlayOut stays on v1.9.1"));
        // Unmarked (no newest known): no chip guessed.
        assert_eq!(release_info(&[rel("v1")], "v1").latest, None);
    });
}

#[test]
fn keeps_focus_in_the_list_when_show_all_is_pressed() {
    ui_test(async {
        let items = version_items(
            &[
                RecompRelease {
                    notes: "n".to_string(),
                    ..rel("v3")
                },
                RecompRelease {
                    asset: None,
                    notes: "n".to_string(),
                    ..rel("v2")
                },
                RecompRelease {
                    asset: None,
                    ..rel("v1")
                },
            ],
            Some(&installed("v3")),
        );
        assert_eq!(show_all_focus(&items, 0), ["version:v3:notes", "versions"]);
        assert_eq!(show_all_focus(&items, 1), ["version:v2:notes", "versions"]);
        assert_eq!(show_all_focus(&items, 2), ["versions"]);
        assert_eq!(show_all_focus(&items, 3), ["versions"]);
        assert_eq!(
            show_all_focus(&version_items(&[rel("v9")], Some(&installed("v1"))), 0),
            ["version:v9:use", "versions"]
        );
    });
}

#[test]
fn words_the_version_row() {
    ui_test(async {
        assert_eq!(version_text(&installed("v4")), "v4");
        let published = InstalledRecomp {
            published_at: Some("2026-10-01T12:00:00".to_string()),
            ..installed("v4")
        };
        let text = version_text(&published);
        assert!(
            text.strip_prefix("v4 · ")
                .is_some_and(|date| !date.is_empty()),
            "{text}"
        );
        assert!(version_desc(&pinned("v3")).starts_with("Pinned to v3: automatic updates"));
        assert!(version_desc(&installed("v3")).contains("saves and settings are kept"));
    });
}

#[test]
fn lists_the_releases_newest_first_the_one_in_use_marked_no_download_ones_explained() {
    ui_test(async {
        let releases = releases();
        let items = version_items(&releases, Some(&installed("3")));
        let tags: Vec<&str> = items.iter().map(|i| i.release.tag.as_str()).collect();
        assert_eq!(tags, ["v5-beta", "v4", "v3a", "v3", "v2"]);
        let in_use: Vec<&str> = items
            .iter()
            .filter(|i| i.in_use)
            .map(|i| i.release.tag.as_str())
            .collect();
        assert_eq!(in_use, ["v3"]);
        let unavailable = |tag: &str| {
            items
                .iter()
                .find(|i| i.release.tag == tag)
                .expect("the release is listed")
                .unavailable
                .clone()
        };
        assert!(unavailable("v3a").is_some_and(|why| why.contains("No Windows download")));
        assert_eq!(unavailable("v4"), None);
        // Not installed (the page's Releases): none in use, and each one installs.
        assert!(!version_items(&releases, None).iter().any(|i| i.in_use));
        assert_eq!(version_action_label(true), "Use this version");
        assert_eq!(version_action_label(false), "Install this one");
    });
}

#[test]
fn says_when_a_choice_is_kept_pinned() {
    ui_test(async {
        let releases = releases();
        let at = |tag: &str| {
            releases
                .iter()
                .find(|r| r.tag == tag)
                .expect("the release is listed")
        };
        assert!(would_pin(at("v3")));
        assert!(!would_pin(at("v4")));
        // A pre-release newer than the newest full release follows updates.
        assert!(!would_pin(at("v5-beta")));
        assert_eq!(
            switch_confirm("Doom64EX+", at("v4")),
            SwitchConfirm {
                title: "Switch Doom64EX+ to v4?".to_string(),
                message: "Your saves and settings are kept.".to_string(),
            }
        );
        assert!(switch_confirm("Doom64EX+", at("v2"))
            .message
            .starts_with("Your saves and settings are kept. PlayOut stays on v2"));
    });
}

// an import whose version PlayOut could not check

fn imported(version_known: bool) -> Option<RecompImportedFrom> {
    Some(RecompImportedFrom {
        from: RecompImportLauncher::Recomplauncher,
        at: "2026-11-27T00:00:00Z".to_string(),
        from_dir: "C:/L/a".to_string(),
        version_known,
    })
}

#[test]
fn shows_what_is_known_of_the_version_never_an_empty_tag_or_the_import_day() {
    ui_test(async {
        let import = |tag: &str, version_known: bool| InstalledRecomp {
            updated_at: "2026-11-27T00:00:00Z".to_string(),
            imported: imported(version_known),
            ..installed(tag)
        };
        assert_eq!(version_text(&import("", false)), "Version unknown");
        assert_eq!(version_text(&import("V3", false)), "V3 (not checked)");
        assert_eq!(installed_tag_text(&import("", false)), "Version unknown");
        assert_eq!(installed_tag_text(&import("v1", true)), "v1");
    });
}

#[test]
fn its_chip_says_the_version_is_unknown_not_that_it_is_older() {
    let import = InstalledRecomp {
        imported: imported(false),
        ..installed("")
    };
    let chip = chip(&import, Some("v2"), None);
    assert_eq!(chip, Some(VersionChip::VersionUnknown));
    assert_eq!(chip.map(VersionChip::as_str), Some("Version unknown"));
}
