//! The port of scanBars.test.ts. The counts are written as the system's language does, as the original's were.

use playout_shared::types::{
    ArtProgress, ArtProgressStage, EmulatorSetupProgress, EmulatorSetupProgressStage, HltbProgress,
    HltbProgressSource, PlayersProgress, PlayersProgressStage, Ps3UpdateProgress,
    Ps3UpdateProgressPhase, RatingsProgress, RatingsProgressStage, ScreenshotsProgress,
};

use super::format::intl::system_locale;
use super::scan_bars::{
    art_scan_bar, emulator_setup_bar, hltb_scan_bar, host_sync_bar, players_scan_bar,
    ps3_update_bar, ratings_scan_bar, screenshots_scan_bar, size_scan_bar, whole_number, ScanBar,
    SizeScan,
};

/// An expected label, its English counts written as this system does.
fn here(label: &str) -> String {
    label
        .split(' ')
        .map(|word| match word.replace(',', "").parse::<i64>() {
            Ok(value) if word.contains(',') => whole_number(value, system_locale()),
            _ => word.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn label(bar: Option<ScanBar>) -> String {
    bar.expect("a bar").label
}

fn ratings(done: i64, total: i64, stage: RatingsProgressStage) -> RatingsProgress {
    RatingsProgress {
        done,
        total,
        stage,
        paused: None,
        current: None,
    }
}

#[test]
fn shows_nothing_while_a_pass_is_idle() {
    assert_eq!(size_scan_bar(&SizeScan::default()), None);
    assert_eq!(
        ratings_scan_bar(&ratings(0, 0, RatingsProgressStage::Steam)),
        None
    );
}

#[test]
fn says_what_the_review_scores_pass_is_doing_steam_an_igdb_search_or_paused() {
    let steam = ratings_scan_bar(&ratings(1200, 5470, RatingsProgressStage::Steam)).expect("a bar");
    assert_eq!(
        steam.label,
        here("Reading review scores from Steam · 1,200 of 5,470")
    );
    assert_eq!((steam.done, steam.paused), (1200, false));
    assert_eq!(
        label(ratings_scan_bar(&ratings(3, 40, RatingsProgressStage::Gmr))),
        "Reading magazine Final Scores (Game Mag Ratings) · 3 of 40"
    );
    let igdb = RatingsProgress {
        current: Some("Fuzion Frenzy".to_string()),
        ..ratings(5100, 5470, RatingsProgressStage::Igdb)
    };
    assert_eq!(
        label(ratings_scan_bar(&igdb)),
        here("Reading review scores from IGDB · 5,100 of 5,470 · Fuzion Frenzy")
    );
    let paused = ratings_scan_bar(&RatingsProgress {
        paused: Some(true),
        ..ratings(5170, 5470, RatingsProgressStage::Igdb)
    })
    .expect("a bar");
    assert_eq!(
        paused.label,
        "Review scores paused: Steam or IGDB is not answering. 300 left, trying again in 15 min"
    );
    assert!(paused.paused);
}

#[test]
fn says_which_game_the_howlongtobeat_pass_is_matching_and_hides_when_idle() {
    assert_eq!(hltb_scan_bar(&HltbProgress::default()), None);
    // The H.L.T.B. sort's lookups show in the Library's header instead.
    let sort = HltbProgress {
        done: 1,
        total: 5,
        source: Some(HltbProgressSource::Sort),
        ..Default::default()
    };
    assert_eq!(hltb_scan_bar(&sort), None);
    let bar = hltb_scan_bar(&HltbProgress {
        done: 41,
        total: 141,
        current: Some("KINGDOM HEARTS -HD 1.5+2.5 ReMIX-".to_string()),
        source: None,
    })
    .expect("a bar");
    assert_eq!(
        bar.label,
        "Matching HowLongToBeat times · 41 of 141 · KINGDOM HEARTS -HD 1.5+2.5 ReMIX-"
    );
    assert_eq!((bar.done, bar.total), (41, 141));
}

#[test]
fn keeps_the_install_size_wording() {
    let scan = SizeScan {
        done: 3,
        total: 10,
        paused: false,
        current: Some("Elden Ring".to_string()),
    };
    assert_eq!(
        label(size_scan_bar(&scan)),
        "Checking install sizes · 3 of 10 · measuring Elden Ring"
    );
}

#[test]
fn says_whether_covers_or_the_remaining_game_art_are_downloading_and_hides_when_idle() {
    let art = |stage, done, total| art_scan_bar(&ArtProgress { stage, done, total });
    assert_eq!(art(ArtProgressStage::Cover, 0, 0), None);
    assert_eq!(
        art(ArtProgressStage::Cover, 1200, 3104),
        Some(ScanBar {
            key: "art",
            name: "Game art downloads".to_string(),
            label: here("Downloading cover art · 1,200 of 3,104"),
            done: 1200,
            total: 3104,
            paused: false,
        })
    );
    assert_eq!(
        label(art(ArtProgressStage::Art, 12, 3104)),
        here("Downloading game art · 12 of 3,104")
    );
}

#[test]
fn says_which_emulators_are_being_set_up_with_the_mb_downloaded_and_hides_when_idle() {
    let at = |done, stage| EmulatorSetupProgress {
        done,
        total: 14,
        stage: Some(stage),
        ..Default::default()
    };
    let names = |names: &[&str]| Some(names.iter().map(|name| name.to_string()).collect());
    assert_eq!(emulator_setup_bar(&EmulatorSetupProgress::default()), None);
    assert_eq!(
        emulator_setup_bar(&EmulatorSetupProgress {
            current: names(&["RPCS3", "Dolphin"]),
            bytes_done: Some(120_400_000),
            bytes_total: Some(450_000_000),
            ..at(3, EmulatorSetupProgressStage::Emulators)
        }),
        Some(ScanBar {
            key: "emulator-setup",
            name: "Emulator setup".to_string(),
            label: "Setting up emulators · RPCS3, Dolphin · 3 of 14 · 120 of 450 MB".to_string(),
            done: 3,
            total: 14,
            paused: false,
        })
    );
    assert_eq!(
        label(emulator_setup_bar(&at(
            0,
            EmulatorSetupProgressStage::Emulators
        ))),
        "Setting up emulators · 0 of 14"
    );
    assert_eq!(
        label(emulator_setup_bar(&EmulatorSetupProgress {
            current: names(&["RPCS3"]),
            files_done: Some(1200),
            files_total: Some(1603),
            ..at(2, EmulatorSetupProgressStage::Emulators)
        })),
        here("Setting up emulators · RPCS3 · 2 of 14 · 1,200 of 1,603 files")
    );
    assert_eq!(
        label(emulator_setup_bar(&at(
            0,
            EmulatorSetupProgressStage::Runtimes
        ))),
        "Installing Visual C++ / DirectX runtimes"
    );
    assert_eq!(
        label(emulator_setup_bar(&at(
            14,
            EmulatorSetupProgressStage::Bios
        ))),
        "Linking BIOS files · 14 of 14"
    );
}

#[test]
fn says_which_ps3_games_update_is_being_checked_downloaded_or_installed() {
    let p = |phase| Ps3UpdateProgress {
        game_id: "rom:a".to_string(),
        title: "The Last of Us".to_string(),
        manual: true,
        phase,
        version: None,
        bytes: None,
        total: None,
        message: None,
    };
    let version = || Some("01.11".to_string());
    assert_eq!(ps3_update_bar(None), None);
    assert_eq!(
        ps3_update_bar(Some(&p(Ps3UpdateProgressPhase::Checking))),
        Some(ScanBar {
            key: "ps3-update",
            name: "PS3 update".to_string(),
            label: "Checking The Last of Us for PS3 updates".to_string(),
            done: 0,
            total: 1,
            paused: false,
        })
    );
    assert_eq!(
        ps3_update_bar(Some(&Ps3UpdateProgress {
            version: version(),
            bytes: Some(142_000_000),
            total: Some(284_414_928),
            ..p(Ps3UpdateProgressPhase::Downloading)
        })),
        Some(ScanBar {
            key: "ps3-update",
            name: "PS3 update".to_string(),
            label: "Downloading The Last of Us's update 01.11 · 142 of 284 MB".to_string(),
            done: 142_000_000,
            total: 284_414_928,
            paused: false,
        })
    );
    // Bytes past the size are shown as the size.
    assert_eq!(
        label(ps3_update_bar(Some(&Ps3UpdateProgress {
            bytes: Some(3_000_000),
            total: Some(2_000_000),
            ..p(Ps3UpdateProgressPhase::Downloading)
        }))),
        "Downloading The Last of Us's update · 2 of 2 MB"
    );
    assert_eq!(
        label(ps3_update_bar(Some(&Ps3UpdateProgress {
            version: version(),
            ..p(Ps3UpdateProgressPhase::Installing)
        }))),
        "Installing The Last of Us's update 01.11 with RPCS3"
    );
    assert_eq!(
        label(ps3_update_bar(Some(&p(Ps3UpdateProgressPhase::Installing)))),
        "Installing The Last of Us's update with RPCS3"
    );
}

/// Added with the port: the bars the original did not test.
#[test]
fn says_what_the_other_passes_are_doing() {
    let scan = |done, total, current: &str| ScreenshotsProgress {
        done,
        total,
        current: Some(current.to_string()),
    };
    assert_eq!(
        label(screenshots_scan_bar(&scan(4, 90, "Halo"))),
        "Downloading Steam screenshots · 4 of 90 games · Halo"
    );
    // No game named: an empty text is none.
    assert_eq!(
        label(host_sync_bar(&scan(4, 90, ""))),
        "Copying art and details from your hosts · 4 of 90"
    );
    let players = |stage, done, total| players_scan_bar(&PlayersProgress { stage, done, total });
    assert_eq!(
        label(players(
            PlayersProgressStage::Download,
            55_400_000,
            110_000_000
        )),
        "Downloading LaunchBox player counts · 55 of 110 MB"
    );
    assert_eq!(
        label(players(PlayersProgressStage::Reading, 1, 3)),
        "Reading LaunchBox player counts · 33%"
    );
    assert_eq!(players(PlayersProgressStage::Reading, 0, 0), None);
    let sizes = SizeScan {
        done: 4,
        total: 90,
        paused: true,
        current: None,
    };
    assert_eq!(
        label(size_scan_bar(&sizes)),
        "Install sizes paused: the stores are not answering. 90 left, trying again soon"
    );
}

/// Added with the port: the browser's `toLocaleString()` did this (the texts are Node's).
#[test]
fn writes_numbers_as_each_language_does() {
    for (locale, thousand, million) in [
        ("en-US", "1,234", "1,234,567"),
        ("de-DE", "1.234", "1.234.567"),
        ("de-CH", "1'234", "1'234'567"),
        ("fr-FR", "1\u{202f}234", "1\u{202f}234\u{202f}567"),
        ("es-ES", "1234", "1.234.567"),
        ("es-MX", "1,234", "1,234,567"),
        ("es-419", "1,234", "1,234,567"),
        ("pt-BR", "1.234", "1.234.567"),
        ("pl", "1234", "1\u{a0}234\u{a0}567"),
        ("hi-IN", "1,234", "12,34,567"),
        ("fa-IR", "۱٬۲۳۴", "۱٬۲۳۴٬۵۶۷"),
        ("uz-Latn-UZ", "1\u{a0}234", "1\u{a0}234\u{a0}567"),
        ("uz-Arab", "۱٬۲۳۴", "۱٬۲۳۴٬۵۶۷"),
        ("ku-Arab-IQ", "1.234", "1.234.567"),
        ("ff-Adlm-GN", "𞥑⹁𞥒𞥓𞥔", "𞥑⹁𞥒𞥓𞥔⹁𞥕𞥖𞥗"),
        ("zh-Hans-CN", "1,234", "1,234,567"),
        ("not a locale", "1,234", "1,234,567"),
    ] {
        assert_eq!(whole_number(1234, locale), thousand, "{locale}");
        assert_eq!(whole_number(1_234_567, locale), million, "{locale}");
        assert_eq!(whole_number(340, "en-US"), "340");
    }
    assert_eq!(whole_number(12_345, "es-ES"), "12.345");
}
