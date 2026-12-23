use playout_shared::types::{
    Game, GameInstallSize, GameInstallSizeHow, GameMetadataStorage, GameMetadataStorageHow,
};
use serde_json::{json, Value};

use super::install_size::*;
use crate::testing::ui_test;

const KB: f64 = 1024.0;
const MB: f64 = KB * 1024.0;
const GB: f64 = MB * 1024.0;
const TB: f64 = GB * 1024.0;
const MEASURED_AT: &str = "2026-11-01T00:00:00.000Z";

/// A game for install_size_text: not installed, nothing known, no user size unless overridden.
fn game(patch: Value) -> Game {
    let mut fields = json!({
        "id": "game",
        "source": "steam",
        "externalId": "game",
        "platformId": "steam",
        "title": "game",
        "sortTitle": "game",
        "installed": false,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    for (key, value) in patch.as_object().into_iter().flatten() {
        fields[key.as_str()] = value.clone();
    }
    serde_json::from_value(fields).expect("a game")
}

fn not_installed() -> Game {
    game(json!({}))
}

fn installed() -> Game {
    game(json!({ "installed": true }))
}

fn measured(gigabytes: f64) -> GameInstallSize {
    GameInstallSize {
        bytes: (gigabytes * GB) as i64,
        how: GameInstallSizeHow::Folder,
        path: Some("C:\\Games\\X".to_string()),
        measured_at: MEASURED_AT.to_string(),
        unmeasurable: None,
    }
}

fn unmeasurable() -> GameInstallSize {
    GameInstallSize {
        path: Some("C:\\Program Files".to_string()),
        unmeasurable: Some(true),
        ..measured(0.0)
    }
}

trait With: Sized {
    fn size(self, size: GameInstallSize) -> Self;
    fn storage(self, gigabytes: f64, how: Option<GameMetadataStorageHow>) -> Self;
    fn entered(self, gigabytes: f64) -> Self;
}

impl With for Game {
    fn size(mut self, size: GameInstallSize) -> Self {
        self.install_size = Some(size);
        self
    }
    fn storage(mut self, gigabytes: f64, how: Option<GameMetadataStorageHow>) -> Self {
        self.metadata.storage = Some(GameMetadataStorage {
            bytes: Some((gigabytes * GB) as i64),
            how,
            checked_at: MEASURED_AT.to_string(),
            ..Default::default()
        });
        self
    }
    fn entered(mut self, gigabytes: f64) -> Self {
        self.user.install_size = Some((gigabytes * GB) as i64);
        self
    }
}

fn storage_without_bytes() -> Game {
    game(json!({ "metadata": { "storage": { "checkedAt": MEASURED_AT } } }))
}

fn text(value: &str, estimate: bool) -> Option<InstallSizeText> {
    Some(InstallSizeText {
        label: "Install size".to_string(),
        value: value.to_string(),
        estimate,
    })
}

use GameMetadataStorageHow::{Gog, Requirement, Steam, SteamMatch};

// installSizeText

#[test]
fn shows_the_measured_size_of_an_installed_game() {
    ui_test(async {
        let store = GameInstallSize {
            how: GameInstallSizeHow::Store,
            ..measured(42.0)
        };
        assert_eq!(
            install_size_text(&installed().size(store)),
            text("42 GB", false)
        );
        assert_eq!(
            install_size_text(&installed().size(measured(1.5))),
            text("1.5 GB", false)
        );
        let file = GameInstallSize {
            bytes: (300.0 * MB) as i64,
            how: GameInstallSizeHow::File,
            path: Some("C:\\Roms\\x.sfc".to_string()),
            ..measured(0.0)
        };
        assert_eq!(
            install_size_text(&installed().size(file)),
            text("300 MB", false)
        );
    });
}

#[test]
fn shows_a_dash_while_an_installed_game_is_not_measured_yet() {
    ui_test(async {
        assert_eq!(install_size_text(&installed()), text("—", false));
    });
}

#[test]
fn ignores_the_store_size_once_the_game_is_installed_and_measurable() {
    ui_test(async {
        assert_eq!(
            install_size_text(&installed().storage(8.0, Some(Requirement))),
            text("—", false)
        );
        assert_eq!(
            install_size_text(&installed().size(measured(20.0)).storage(8.0, Some(Steam))),
            text("20 GB", false)
        );
    });
}

#[test]
fn falls_back_to_the_store_size_for_an_installed_game_whose_folder_cannot_be_measured() {
    ui_test(async {
        let game = || installed().size(unmeasurable());
        assert_eq!(
            install_size_text(&game().storage(12.0, Some(Gog))),
            text("About 12 GB", true)
        );
        assert_eq!(
            install_size_text(&game().storage(12.0, Some(Steam))),
            text("12 GB", false)
        );
        // ...and leaves the stat out rather than showing 0 bytes when no store size is known either.
        assert_eq!(install_size_text(&game()), None);
    });
}

#[test]
fn shows_what_steam_installs_for_this_very_game_as_exact() {
    ui_test(async {
        assert_eq!(
            install_size_text(&not_installed().storage(9.5, Some(Steam))),
            text("9.5 GB", false)
        );
    });
}

#[test]
fn marks_every_other_store_size_as_an_estimate() {
    ui_test(async {
        for how in [Some(SteamMatch), Some(Gog), Some(Requirement), None] {
            assert_eq!(
                install_size_text(&not_installed().storage(8.0, how)),
                text("About 8.0 GB", true)
            );
        }
        assert_eq!(
            install_size_text(&not_installed().storage(70.0, Some(Requirement))),
            text("About 70 GB", true)
        );
        let mut matched = not_installed().storage(5.0, Some(SteamMatch));
        matched
            .metadata
            .storage
            .as_mut()
            .expect("the storage")
            .steam_app_id = Some(620);
        assert_eq!(install_size_text(&matched), text("About 5.0 GB", true));
    });
}

#[test]
fn lets_the_size_the_user_entered_win_over_everything_else() {
    ui_test(async {
        let entered = text("45 GB", false);
        assert_eq!(install_size_text(&not_installed().entered(45.0)), entered);
        assert_eq!(
            install_size_text(&not_installed().entered(45.0).storage(8.0, Some(Steam))),
            entered
        );
        assert_eq!(
            install_size_text(&installed().entered(45.0).size(measured(20.0))),
            entered
        );
        assert_eq!(
            install_size_text(&installed().entered(45.0).size(unmeasurable())),
            entered
        );
    });
}

#[test]
fn ignores_a_cleared_user_size_0_or_absent() {
    ui_test(async {
        assert_eq!(
            install_size_text(&not_installed().entered(0.0).storage(8.0, Some(Steam))),
            text("8.0 GB", false)
        );
    });
}

#[test]
fn is_none_when_nothing_is_known_for_a_game_that_is_not_installed() {
    ui_test(async {
        assert_eq!(install_size_text(&not_installed()), None);
        assert_eq!(install_size_text(&storage_without_bytes()), None);
        assert_eq!(
            install_size_text(&not_installed().storage(0.0, Some(Steam))),
            None
        );
    });
}

// parseSizeInput

#[track_caller]
fn assert_not_a_size(junk: &str) {
    assert!(
        parse_size_input(junk).is_some_and(f64::is_nan),
        "{junk:?} is {:?}",
        parse_size_input(junk)
    );
}

#[test]
fn reads_a_number_with_a_unit() {
    assert_eq!(parse_size_input("45 GB"), Some(45.0 * GB));
    assert_eq!(parse_size_input("800mb"), Some(800.0 * MB));
    assert_eq!(parse_size_input("1.5 TB"), Some((1.5 * TB).round()));
    assert_eq!(parse_size_input("700 KB"), Some(700.0 * KB));
    assert_eq!(parse_size_input("  12 Gb  "), Some(12.0 * GB));
}

#[test]
fn takes_a_plain_number_as_gigabytes() {
    assert_eq!(parse_size_input("45"), Some(45.0 * GB));
    assert_eq!(parse_size_input("2.5"), Some(2.5 * GB));
}

#[test]
fn accepts_one_letter_units_and_a_decimal_comma() {
    assert_eq!(parse_size_input("500m"), Some(500.0 * MB));
    assert_eq!(parse_size_input("3 g"), Some(3.0 * GB));
    assert_eq!(parse_size_input("1 t"), Some(TB));
    assert_eq!(parse_size_input("64k"), Some(64.0 * KB));
    assert_eq!(parse_size_input("1,5 GB"), Some(1.5 * GB));
}

/// And a comma before 1-2 or 4+ digits as decimal.
#[test]
fn reads_a_comma_between_thousands_as_grouping() {
    assert_eq!(parse_size_input("1,200 MB"), Some(1200.0 * MB));
    assert_eq!(parse_size_input("1,200"), Some(1200.0 * GB));
    assert_eq!(parse_size_input("12,345,678 KB"), Some(12_345_678.0 * KB));
    assert_eq!(parse_size_input("1,200.5 MB"), Some((1200.5 * MB).round()));
    assert_eq!(parse_size_input("1,5 GB"), Some(1.5 * GB));
    assert_eq!(parse_size_input("2,25 gb"), Some(2.25 * GB));
    assert_eq!(parse_size_input("1,2345 GB"), Some((1.2345 * GB).round()));
}

#[test]
fn reads_45g_45_gb_and_45_alike() {
    for text in ["45g", "45 gb", "45", "45GB", "45 G"] {
        assert_eq!(parse_size_input(text), Some(45.0 * GB), "{text}");
    }
}

#[test]
fn does_not_read_a_bare_b_as_a_unit() {
    for junk in ["b", "B", "500 B", "500b", "45 bb", "45 gbb"] {
        assert_not_a_size(junk);
    }
}

#[test]
fn is_nan_for_misplaced_commas() {
    for junk in [
        ",5 GB",
        "1, 5 GB",
        "1,,5",
        "1,5,6 GB",
        "5, GB",
        "1,200,5 MB",
    ] {
        assert_not_a_size(junk);
    }
}

#[test]
fn is_none_for_an_empty_field() {
    assert_eq!(parse_size_input(""), None);
    assert_eq!(parse_size_input("   "), None);
}

#[test]
fn is_nan_for_text_that_is_not_a_size() {
    for junk in [
        "abc",
        "GB",
        "45 GB please",
        "-5 GB",
        "0",
        "0 MB",
        "1.2.3 GB",
        "45 PB",
    ] {
        assert_not_a_size(junk);
    }
}

// installSizeBytes

fn bytes(gigabytes: f64) -> Option<i64> {
    Some((gigabytes * GB) as i64)
}

#[test]
fn bytes_let_the_size_the_user_entered_win() {
    assert_eq!(
        install_size_bytes(&not_installed().entered(45.0)),
        bytes(45.0)
    );
    let all = installed()
        .entered(45.0)
        .size(measured(20.0))
        .storage(8.0, None);
    assert_eq!(install_size_bytes(&all), bytes(45.0));
}

#[test]
fn bytes_use_the_measured_size_of_an_installed_game_over_the_store_size() {
    let game = installed().size(measured(20.0)).storage(8.0, None);
    assert_eq!(install_size_bytes(&game), bytes(20.0));
}

#[test]
fn bytes_fall_back_to_the_store_size_when_unmeasurable_not_installed_or_not_measured_yet() {
    let folder = installed().size(unmeasurable()).storage(12.0, Some(Gog));
    assert_eq!(install_size_bytes(&folder), bytes(12.0));
    assert_eq!(
        install_size_bytes(&not_installed().storage(9.0, Some(Steam))),
        bytes(9.0)
    );
    assert_eq!(
        install_size_bytes(&installed().storage(7.0, None)),
        bytes(7.0)
    );
    // A stale measurement of an uninstalled game does not count.
    let stale = not_installed().size(measured(30.0)).storage(5.0, None);
    assert_eq!(install_size_bytes(&stale), bytes(5.0));
}

#[test]
fn bytes_are_none_when_nothing_is_known() {
    for game in [
        not_installed(),
        installed().size(unmeasurable()),
        storage_without_bytes(),
        not_installed().storage(0.0, None),
        not_installed().entered(0.0),
        not_installed().size(measured(30.0)),
    ] {
        assert_eq!(install_size_bytes(&game), None);
    }
}

// sizeBucketOf

#[test]
fn has_the_seven_filters_size_bands_in_order_plus_all_sizes() {
    assert_eq!(ALL_SIZES, "all");
    let labels: Vec<&str> = SIZE_BUCKETS.iter().map(|b| b.label).collect();
    assert_eq!(
        labels,
        ["0-1 GB", "1-5 GB", "5-15 GB", "15-30 GB", "30-60 GB", "60-99 GB", "100+ GB"]
    );
    assert!(!SIZE_BUCKETS.iter().any(|b| b.id == ALL_SIZES));
    // Contiguous, no gaps or overlaps.
    for pair in SIZE_BUCKETS.windows(2) {
        assert_eq!(pair[1].min, pair[0].max);
    }
}

#[test]
fn puts_each_size_in_its_band_min_inclusive_and_max_exclusive() {
    let label = |bytes: f64| -> &'static str {
        let id = size_bucket_of(Some(bytes as i64)).expect("a band");
        let band = SIZE_BUCKETS.iter().find(|b| b.id == id);
        band.expect("a known band").label
    };
    assert_eq!(label(1.0), "0-1 GB");
    assert_eq!(label(500.0 * MB), "0-1 GB");
    assert_eq!(label(GB - 1.0), "0-1 GB");
    assert_eq!(label(GB), "1-5 GB");
    assert_eq!(label(4.99 * GB), "1-5 GB");
    assert_eq!(label(5.0 * GB), "5-15 GB");
    assert_eq!(label(15.0 * GB), "15-30 GB");
    assert_eq!(label(30.0 * GB), "30-60 GB");
    assert_eq!(label(60.0 * GB), "60-99 GB");
    assert_eq!(label(99.9 * GB), "60-99 GB");
    assert_eq!(label(100.0 * GB - 1.0), "60-99 GB");
    assert_eq!(label(100.0 * GB), "100+ GB");
    assert_eq!(label(5.0 * TB), "100+ GB");
}

/// The original also asks about NaN, which an `i64` cannot be.
#[test]
fn is_none_for_an_unknown_or_empty_size() {
    assert_eq!(size_bucket_of(None), None);
    assert_eq!(size_bucket_of(Some(0)), None);
    assert_eq!(size_bucket_of(Some(-1)), None);
}

// installSizeBytes with a folder measured at 0 bytes

#[test]
fn a_folder_measured_at_0_bytes_falls_back_to_the_store_size_else_unknown() {
    let stub = || installed().size(measured(0.0));
    assert_eq!(install_size_bytes(&stub()), None);
    let mut with_storage = stub();
    with_storage.metadata.storage = Some(GameMetadataStorage {
        bytes: Some(5),
        checked_at: "2026-01-01".to_string(),
        ..Default::default()
    });
    assert_eq!(install_size_bytes(&with_storage), Some(5));
}

// games played from their recompilation

fn disc_image() -> GameInstallSize {
    GameInstallSize {
        bytes: (64.0 * MB) as i64,
        how: GameInstallSizeHow::File,
        path: Some("D:/roms/n64/Zelda.z64".to_string()),
        ..measured(0.0)
    }
}

fn from_recompilation() -> Game {
    game(json!({
        "source": "rom",
        "romRemoved": {
            "at": MEASURED_AT,
            "recompId": "zelda64",
            "romPath": "D:/roms/n64/Zelda.z64",
            "installSize": disc_image()
        }
    }))
}

#[test]
fn shows_the_recompilation_folders_size_else_the_disc_images_last_size() {
    ui_test(async {
        assert_eq!(
            install_size_text(&from_recompilation()),
            install_size_text(&installed().size(disc_image()))
        );
        let folder = GameInstallSize {
            path: Some("D:/Recomp/zelda64".to_string()),
            ..measured(3.0)
        };
        let game = from_recompilation().size(folder.clone());
        let shown = install_size_text(&game);
        assert_eq!(shown.as_ref().map(|text| text.estimate), Some(false));
        assert_eq!(shown, install_size_text(&installed().size(folder)));
        assert_eq!(install_size_bytes(&game), bytes(3.0));
        assert_eq!(
            install_size_bytes(&from_recompilation()),
            Some((64.0 * MB) as i64)
        );
    });
}

#[test]
fn still_shows_nothing_for_an_ordinary_game_that_is_not_installed() {
    ui_test(async {
        assert_eq!(install_size_text(&game(json!({ "source": "rom" }))), None);
    });
}
