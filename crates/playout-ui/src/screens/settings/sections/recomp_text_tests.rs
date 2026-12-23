use chrono::{DateTime, Utc};
use playout_shared::recomp::{
    RecompCatalogStatus, RecompCloudState, RecompProgress, RecompProgressPhase, RecompRow,
    RecompSaveSource,
};
use regex::Regex;
use serde_json::{json, Value};

use super::recomp_text::*;
use crate::components::select_field::SelectOption;
use crate::lib::format::intl::date_parse;
use crate::testing::ui_test;

/// `new Date('2026-11-14T12:00:00')`: noon here.
fn now() -> Option<DateTime<Utc>> {
    date_parse("2026-11-14T12:00:00")
}

/// `{ ...base, ...patch }`.
fn patched(mut base: Value, patch: Value) -> Value {
    for (key, value) in patch.as_object().into_iter().flatten() {
        base[key.as_str()] = value.clone();
    }
    base
}

fn catalog(patch: Value) -> RecompCatalogStatus {
    let base = json!({
        "fetchedAt": { "decomp-buddy": "2026-11-14T08:00:00", "recomplauncher": "2026-11-12T08:00:00" },
        "entries": 187,
        "titles": 164,
        "matchedGames": 2,
        "offline": [],
        "refreshing": false
    });
    serde_json::from_value(patched(base, patch)).expect("a catalog status")
}

fn cloud_json(patch: Value) -> Value {
    let base = json!({
        "enabled": true,
        "syncedHash": "a",
        "localHash": "a",
        "syncedAt": "2026-11-13T10:00:00",
        "pending": false,
        "error": null,
        "conflict": null
    });
    patched(base, patch)
}

fn cloud(patch: Value) -> RecompCloudState {
    serde_json::from_value(cloud_json(patch)).expect("a cloud state")
}

/// The original's row had only the fields the texts read; `installed` patches the installed recompilation.
fn row(installed: Value) -> RecompRow {
    let base = json!({
        "id": "github:a/b",
        "dir": "C:\\Recompilations\\Doom64EX+",
        "tag": "v4.0.0.3",
        "asset": "Doom64EX.zip",
        "downloadBytes": 0,
        "diskBytes": 96 * 1024 * 1024,
        "sha256": "",
        "verified": "scanned",
        "exe": null,
        "installedAt": "2026-11-01T00:00:00.000Z",
        "updatedAt": "2026-11-01T00:00:00.000Z",
        "releaseFiles": [],
        "autoUpdate": true,
        "gameFiles": {},
        "savePaths": [],
        "saveSource": null,
        "cloud": cloud_json(json!({})),
        "prevTag": null
    });
    serde_json::from_value(json!({
        "entry": {
            "id": "github:a/b",
            "name": "Doom64EX+",
            "game": "Doom 64",
            "systemId": "n64",
            "console": "Nintendo 64",
            "host": "github",
            "repo": "a/b",
            "repoUrl": "https://github.com/a/b",
            "author": "a",
            "blurb": "",
            "description": "",
            "features": [],
            "tags": [],
            "latestTag": null,
            "released": null,
            "downloadBytes": null,
            "stars": null,
            "downloads": null,
            "license": null,
            "completeness": null,
            "recommended": false,
            "assetPattern": null,
            "exe": null,
            "installer": false,
            "scannedSha256": null,
            "needs": [],
            "setupNotes": [],
            "savePaths": [],
            "iconUrl": null,
            "coverUrl": null,
            "heroUrl": null,
            "archived": false,
            "sources": ["decomp-buddy"]
        },
        "installed": patched(base, installed),
        "gameIds": [],
        "update": null,
        "release": null,
        "alternatives": [
            { "id": "github:c/d", "name": "Doom64EX", "installed": false },
            { "id": "github:e/f", "name": "Other", "installed": true }
        ],
        "resolvedSavePaths": [],
        "savesDir": "",
        "saveSuggestions": []
    }))
    .expect("a row")
}

fn assert_matches(text: &str, pattern: &str) {
    assert!(
        Regex::new(pattern).expect("static regex").is_match(text),
        "{text:?} does not match /{pattern}/"
    );
}

#[test]
fn describes_the_catalog() {
    ui_test(async {
        assert_eq!(
            catalog_lead(&catalog(json!({}))),
            "187 recompilations in the catalogs, for 2 games in your library."
        );
        assert!(catalog_lead(&catalog(json!({ "matchedGames": 0 }))).contains("for no games"));
        assert_matches(
            &catalog_lead(&catalog(
                json!({ "entries": 0, "offline": ["decomp-buddy"] }),
            )),
            "could not be reached",
        );
        assert_matches(
            &catalog_lead(&catalog(json!({ "entries": 0 }))),
            "not been loaded",
        );
    });
}

#[test]
fn says_when_the_catalogs_were_fetched_and_which_are_offline() {
    ui_test(async {
        assert_eq!(catalog_fetched(&catalog(json!({})), now()), "Updated today");
        assert_eq!(
            catalog_fetched(&catalog(json!({ "offline": ["recomplauncher"] })), now()),
            "Updated today · RecompLauncher could not be reached (using the saved copy)"
        );
        assert_eq!(
            catalog_fetched(
                &catalog(json!({ "fetchedAt": { "decomp-buddy": null, "recomplauncher": null } })),
                now()
            ),
            "Never updated"
        );
    });
}

#[test]
fn puts_install_phases_in_words() {
    ui_test(async {
        let base = |phase: RecompProgressPhase| RecompProgress {
            id: "x".to_string(),
            phase,
            progress: None,
            bytes: None,
            total: None,
            message: None,
            warning: None,
        };
        assert_eq!(
            progress_text(&base(RecompProgressPhase::Queued)),
            "Waiting…"
        );
        assert_eq!(
            progress_text(&RecompProgress {
                progress: Some(0.426),
                total: Some(28 * 1024 * 1024),
                ..base(RecompProgressPhase::Downloading)
            }),
            "Downloading… 42% of 28 MB"
        );
        assert_eq!(
            progress_text(&RecompProgress {
                message: Some("No space".to_string()),
                ..base(RecompProgressPhase::Failed)
            }),
            "Failed: No space"
        );
        assert_eq!(progress_text(&base(RecompProgressPhase::Done)), "Done");
    });
}

#[test]
fn details_a_row() {
    ui_test(async {
        assert_eq!(
            row_detail(&row(json!({})), Some("Doom 64")),
            "Doom 64 · v4.0.0.3 · 96 MB on disk"
        );
        let unverified = row(json!({ "diskBytes": null, "verified": "unverified" }));
        assert_eq!(row_detail(&unverified, None), "v4.0.0.3 · not verified");
    });
}

#[test]
fn explains_where_the_saves_come_from() {
    ui_test(async {
        assert_matches(
            &save_source_text(Some(RecompSaveSource::Catalog), 0),
            "next time you play",
        );
        assert_eq!(
            save_source_text(Some(RecompSaveSource::User), 1),
            "Chosen by you."
        );
        assert_eq!(
            save_source_text(Some(RecompSaveSource::Detected), 2),
            "Found by PlayOut."
        );
        assert_matches(&save_source_text(None, 0), "Find automatically");
    });
}

/// It would come straight back.
#[test]
fn keeps_remove_off_the_one_folder_the_catalog_or_the_developer_names() {
    ui_test(async {
        use RecompSaveSource::{Catalog, Detected, Developer, Install, User};
        assert!(!can_remove_save(Some(Catalog), 1));
        assert!(!can_remove_save(Some(Developer), 1));
        assert!(can_remove_save(Some(Catalog), 2));
        assert!(can_remove_save(Some(User), 1));
        assert!(can_remove_save(Some(Detected), 1));
        assert!(can_remove_save(Some(Install), 1));
        assert_matches(
            &kept_save_text(Some(Catalog), 1).expect("a text"),
            "the catalog names it.*save copy off",
        );
        assert_matches(
            &kept_save_text(Some(Developer), 1).expect("a text"),
            "settings file names it",
        );
        assert_eq!(kept_save_text(Some(Catalog), 2), None);
        assert_eq!(kept_save_text(Some(User), 1), None);
        assert_eq!(kept_save_text(Some(Catalog), 0), None);
    });
}

#[test]
fn states_the_save_copy_in_the_emulation_folder() {
    ui_test(async {
        let text = |patch: Value| cloud_status_text(&cloud(patch), now());
        assert_matches(&text(json!({ "enabled": false })), "not copied");
        assert_eq!(text(json!({})), "Copied yesterday.");
        assert_eq!(
            text(json!({ "syncedAt": null })),
            "Copied before and after you play."
        );
        assert_matches(
            &text(json!({ "pending": true })),
            "Waiting to copy.*Emulation",
        );
        assert_eq!(
            text(json!({ "pending": true, "error": "Drive is offline" })),
            "Waiting to copy: Drive is offline"
        );
        let conflict = text(json!({
            "conflict": {
                "localAt": "2026-11-13", "cloudAt": "2026-11-14", "cloudDevice": "LIVING-ROOM"
            }
        }));
        assert_matches(
            &conflict,
            "Emulation folder's copy, from LIVING-ROOM.*Pick the ones to keep",
        );
        assert!(!conflict.to_lowercase().contains("cloud"), "{conflict}");
    });
}

#[test]
fn labels_update_all_and_the_version_options() {
    ui_test(async {
        assert_eq!(update_all_label(0), "Update all");
        assert_eq!(update_all_label(3), "Update all (3)");
        assert_eq!(
            version_options(&row(json!({}))),
            [
                SelectOption::new("github:a/b".to_string(), "Doom64EX+"),
                SelectOption::new("github:c/d".to_string(), "Doom64EX (installs it)"),
                SelectOption::new("github:e/f".to_string(), "Other"),
            ]
        );
    });
}

/// Added with the port: the two texts `Intl` wrote (the values are Node's).
#[test]
fn writes_lists_and_numbers_as_the_language_shown_does() {
    ui_test(async {
        assert_eq!(
            catalog_fetched(
                &catalog(json!({ "offline": ["decomp-buddy", "recomplauncher"] })),
                now()
            ),
            "Updated today · decomp-buddy and RecompLauncher could not be reached (using the saved copy)"
        );
        assert!(browse_text(1234, 0).contains("(1,234)"));
        crate::i18n::set_language("es");
        assert!(catalog_fetched(
            &catalog(json!({ "offline": ["decomp-buddy", "recomplauncher"] })),
            now()
        )
        .contains("decomp-buddy y RecompLauncher"));
        assert!(browse_text(1234, 0).contains("(1234)"));
        assert!(browse_text(12345, 0).contains("(12.345)"));
    });
}
