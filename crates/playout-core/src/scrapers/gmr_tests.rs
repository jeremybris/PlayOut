// Port of src/main/scrapers/gmr.test.ts.

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::DateTime;
use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::types::{Game, GameMetadataReviewScore, GameMetadataReviewScoreSource};
use serde_json::{json, Value};
use tokio::sync::watch;

use super::gmr::{
    build_gmr_index, create_gmr_source_with_build, gmr_eligible, gmr_final_score,
    gmr_platforms_for, gmr_rows, gmr_score_record, gmr_title_variants, match_gmr, parse_gmr_data,
    roman_numbers, CachedGmrSource, GmrBuild, GmrData, GmrIndex, GmrRow, GmrSource, GmrSourceDeps,
    GMR_DATA_URL, GMR_PLATFORMS, GMR_RETRY_AFTER_FAILURE_MS, GMR_REVALIDATE_MS,
};
use super::test_helpers::{gmr_data, GmrEntry as Entry};
use crate::logger::Logger;
use crate::recomp::http_cache::{Fetch, FetchRequest, FetchResponse, Headers};

/// One fixture entry (the one place that builds the helper's `GmrEntry`).
fn entry(
    name: &str,
    plat: &str,
    d: Option<i64>,
    y: i64,
    reviews: &[f64],
    meta: Option<f64>,
    alt: &[&str],
) -> Entry {
    Entry {
        name: name.to_string(),
        plat: plat.to_string(),
        d,
        y: Some(y),
        reviews: reviews.to_vec(),
        meta,
        alt: if alt.is_empty() {
            None
        } else {
            Some(alt.iter().map(|a| a.to_string()).collect())
        },
    }
}

fn fixture() -> Vec<Entry> {
    vec![
        entry(
            "Super Mario World",
            "SNES",
            Some(7629),
            1990,
            &[99.0, 99.0, 98.0, 98.0, 97.0, 83.0, 91.0, 96.0],
            None,
            &[],
        ),
        entry(
            "Sonic the Hedgehog",
            "Mega Drive",
            Some(7843),
            1991,
            &[
                96.0, 98.0, 95.0, 95.0, 94.0, 97.0, 92.0, 90.0, 95.0, 100.0, 97.0, 90.0,
            ],
            None,
            &[],
        ),
        entry(
            "Sonic the Hedgehog",
            "Mega Drive",
            Some(8705),
            1993,
            &[91.0],
            None,
            &[],
        ),
        entry(
            "The Legend of Zelda: A Link to the Past",
            "SNES",
            Some(7980),
            1991,
            &[95.0, 96.0, 97.0],
            None,
            &["ゼルダの伝説 神々のトライフォース", "Zelda III"],
        ),
        // Two magazines and Metacritic: Metacritic alone counts.
        entry(
            "Final Fantasy VI",
            "SNES",
            Some(8800),
            1994,
            &[90.0, 80.0],
            Some(92.0),
            &["Final Fantasy III"],
        ),
        // Three magazines and Metacritic: the magazines alone.
        entry(
            "Mega Man X",
            "SNES",
            Some(8400),
            1993,
            &[90.0, 85.0, 80.0],
            Some(50.0),
            &[],
        ),
        entry("Mega Man 10", "SNES", Some(8400), 1993, &[10.0], None, &[]),
        entry(
            "Pokémon Red Version",
            "GB",
            Some(9600),
            1996,
            &[95.0, 94.0, 96.0],
            None,
            &[],
        ),
        entry(
            "Street Fighter II: The World Warrior",
            "Arcade",
            Some(7700),
            1991,
            &[96.0, 97.0],
            None,
            &["Street Fighter II"],
        ),
        // Two different games sharing an alternative name (neither is its own name).
        entry(
            "Twin Game One",
            "SNES",
            Some(9000),
            1994,
            &[70.0],
            None,
            &["Twin Game"],
        ),
        entry(
            "Twin Game Two",
            "SNES",
            Some(9100),
            1994,
            &[60.0],
            None,
            &["Twin Game"],
        ),
        // Metacritic alone.
        entry("Only Meta", "SNES", Some(9200), 1995, &[], Some(77.0), &[]),
        // Same row twice (two uvlist ids of one release) and an undated pair.
        entry("Split Row", "SNES", Some(9300), 1995, &[80.0], None, &[]),
        entry("Split Row", "SNES", Some(9300), 1995, &[60.0], None, &[]),
        entry("No Date", "NES", None, 1987, &[50.0], None, &[]),
        entry("No Date", "NES", None, 1987, &[70.0], None, &[]),
        entry("No Date", "NES", Some(6000), 1986, &[90.0], None, &[]),
        entry(
            "Ultimate Fighter Deluxe Edition",
            "SNES",
            Some(9400),
            1995,
            &[66.0],
            None,
            &[],
        ),
        entry(
            "Windows Only",
            "Windows",
            Some(9400),
            1995,
            &[66.0],
            None,
            &[],
        ),
    ]
}

fn data() -> GmrData {
    gmr_data(&fixture())
}

fn index() -> GmrIndex {
    build_gmr_index(&data()).expect("the fixture is valid data")
}

fn rom_with(title: &str, platform_id: &str, year: Option<i64>, over: Value) -> Game {
    let mut value = json!({
        "id": format!("rom:{platform_id}:{title}"),
        "title": title,
        "sortTitle": title.to_lowercase(),
        "source": "rom",
        "externalId": format!("{platform_id}/{title}.sfc"),
        "platformId": platform_id,
        "metadataStatus": "done",
        "installed": true,
        "launch": { "kind": "uri", "uri": "playout://rom" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": match year {
            Some(year) => json!({ "releaseDate": format!("{year}-06-01") }),
            None => json!({}),
        },
        "media": {},
        "user": {}
    });
    if let (Some(base), Value::Object(over)) = (value.as_object_mut(), over) {
        for (key, entry) in over {
            base.insert(key, entry);
        }
    }
    serde_json::from_value(value).expect("a valid game")
}

fn rom(title: &str) -> Game {
    rom_with(title, "snes", None, json!({}))
}

fn rom_on(title: &str, platform_id: &str) -> Game {
    rom_with(title, platform_id, None, json!({}))
}

fn rom_of(title: &str, platform_id: &str, year: i64) -> Game {
    rom_with(title, platform_id, Some(year), json!({}))
}

fn row_named<'a>(rows: &'a [GmrRow], d: &GmrData, name: &str) -> Option<&'a GmrRow> {
    rows.iter().find(|r| {
        usize::try_from(r.name)
            .ok()
            .and_then(|n| d.names.get(n))
            .is_some_and(|n| n == name)
    })
}

// --- Final Score ---

#[test]
fn is_the_sites_average_plus_median_over_2() {
    assert_eq!(gmr_final_score(&[90.0, 80.0, 70.0]), Some(80.0));
    assert_eq!(gmr_final_score(&[100.0, 90.0, 60.0, 50.0]), Some(75.0));
    assert_eq!(gmr_final_score(&[99.0, 83.0]), Some(91.0));
    // Numeric order (not text order: 100 sorts after 9).
    let mixed = gmr_final_score(&[100.0, 9.0, 50.0]).expect("a score");
    assert!((mixed - (53.0 + 50.0) / 2.0).abs() < 0.005);
    assert_eq!(gmr_final_score(&[]), None);
}

#[test]
fn counts_metacritic_alone_under_three_magazine_reviews_the_magazines_alone_otherwise_replace() {
    let d = data();
    let rows = gmr_rows(&d).expect("valid data");
    let ff6 = row_named(&rows, &d, "Final Fantasy VI").expect("a row");
    assert_eq!((ff6.score, ff6.count), (92.0, 1));
    let mmx = row_named(&rows, &d, "Mega Man X").expect("a row");
    assert_eq!((mmx.score, mmx.count), (85.0, 3));
    let meta = row_named(&rows, &d, "Only Meta").expect("a row");
    assert_eq!((meta.score, meta.count), (77.0, 1));
    let smw = row_named(&rows, &d, "Super Mario World").expect("a row");
    assert_eq!(smw.count, 8);
    assert_eq!(smw.year, Some(1990));
    assert_eq!(smw.platform, "SNES");
}

#[test]
fn groups_games_of_one_platform_name_date_into_one_row_undated_ones_together() {
    let d = data();
    let rows = gmr_rows(&d).expect("valid data");
    let named = |name: &str| -> Vec<&GmrRow> {
        rows.iter()
            .filter(|r| {
                usize::try_from(r.name)
                    .ok()
                    .and_then(|n| d.names.get(n))
                    .is_some_and(|n| n == name)
            })
            .collect()
    };
    let split = named("Split Row");
    assert_eq!(split.len(), 1);
    assert_eq!((split[0].score, split[0].count), (70.0, 2));
    let mut counts: Vec<i64> = named("No Date").iter().map(|r| r.count).collect();
    counts.sort();
    assert_eq!(counts, vec![1, 2]);
}

#[test]
fn refuses_data_that_is_not_the_expected_format() {
    let mut bad = data();
    bad.reviews.off.pop();
    assert!(build_gmr_index(&bad).is_err());
    // `{} as GmrData`: refused when read, and as a value.
    assert!(parse_gmr_data("{}").is_err());
    assert!(build_gmr_index(&GmrData::default()).is_err());
}

/// Not in the original suite: there the parsed JSON was used as it is, so this came for free.
#[test]
fn leaves_out_odd_entries_of_the_file_never_the_whole_file() {
    let file = json!({
        "platforms": [["SNES", "x"], null, [7]],
        "names": ["Good Game", null, "Other Game"],
        "altnames": [null, "Fine Game"],
        "games": {
            "id": [1000, 1001, 1002, 1003],
            "n": [0, 1, 2, 2],
            "p": [0.0, 0, 1, null],
            "d": [7629.0, null, 7000, 7000],
            "y": [1990.0, null, "1990", 1990]
        },
        "reviews": {
            "off": [0, 3, 4, 5, 6],
            "m": [0, null, 0, 0, 0, 0],
            "s": [80, null, 90, 70, 60, 50]
        },
        "alt": { "0": [0, 1], "1": null },
        "aggregators": null,
        "minReviews": null
    });
    let data = parse_gmr_data(&file.to_string()).expect("a usable file");
    let rows = gmr_rows(&data).expect("valid data");
    // The rows of the two games without a platform are left out.
    assert_eq!(
        rows.iter().map(|r| r.uvl_id).collect::<Vec<_>>(),
        vec![1000, 1001]
    );
    assert_eq!(
        (rows[0].score, rows[0].count, rows[0].year),
        (85.0, 2, Some(1990))
    );
    assert_eq!(rows[1].year, None);
    let index = build_gmr_index(&data).expect("valid data");
    assert_eq!(index.rows, 2);
    assert_eq!(
        match_gmr(&rom("Fine Game"), &index).map(|r| r.uvl_id),
        Some(1000)
    );
}

// --- matching ---

#[test]
fn finds_a_game_by_its_name_on_its_platform_alias_system_ids_included() {
    let index = index();
    assert!(match_gmr(&rom("Super Mario World"), &index).is_some());
    assert_eq!(
        match_gmr(&rom_on("Super Mario World", "sfc"), &index).map(|r| r.count),
        Some(8)
    );
    assert_eq!(
        match_gmr(&rom_on("Super Mario World", "megadrive"), &index),
        None
    );
}

#[test]
fn moves_a_no_intro_titles_article_to_the_front() {
    let index = index();
    assert!(
        gmr_title_variants("Legend of Zelda, The - A Link to the Past")
            .contains(&"The Legend of Zelda - A Link to the Past".to_string())
    );
    assert_eq!(
        match_gmr(&rom("Legend of Zelda, The - A Link to the Past"), &index).map(|r| r.count),
        Some(3)
    );
}

#[test]
fn finds_a_game_by_an_alternative_name_on_a_second_platform_and_on_arcade_systems() {
    let index = index();
    assert_eq!(
        match_gmr(&rom("Final Fantasy III"), &index).map(|r| r.score),
        Some(92.0)
    );
    assert_eq!(
        match_gmr(&rom_on("Pokemon - Red Version", "gbc"), &index).map(|r| r.platform),
        Some("GB".to_string())
    );
    assert_eq!(
        match_gmr(
            &rom_on("Street Fighter II - The World Warrior", "mame"),
            &index
        )
        .map(|r| r.platform),
        Some("Arcade".to_string())
    );
    assert_eq!(
        match_gmr(&rom_on("Street Fighter II", "fbneo"), &index).map(|r| r.platform),
        Some("Arcade".to_string())
    );
}

#[test]
fn reads_roman_numerals_as_numbers_but_never_x_as_10() {
    let index = index();
    assert_eq!(roman_numbers("final fantasy vi"), "final fantasy 6");
    assert_eq!(roman_numbers("mega man x"), "mega man x");
    assert_eq!(
        match_gmr(&rom("Final Fantasy 6"), &index).map(|r| r.score),
        Some(92.0)
    );
    assert_eq!(
        match_gmr(&rom("Mega Man X"), &index).map(|r| r.score),
        Some(85.0)
    );
    assert_eq!(
        match_gmr(&rom("Mega Man 10"), &index).map(|r| r.score),
        Some(10.0)
    );
}

#[test]
fn drops_edition_words_only_when_nothing_matches_exactly() {
    let index = index();
    assert_eq!(
        match_gmr(&rom("Ultimate Fighter"), &index).map(|r| r.score),
        Some(66.0)
    );
    assert_eq!(
        match_gmr(&rom("Ultimate Fighter Deluxe Edition"), &index).map(|r| r.score),
        Some(66.0)
    );
}

#[test]
fn takes_nothing_when_two_different_games_share_the_title() {
    assert_eq!(match_gmr(&rom("Twin Game"), &index()), None);
}

#[test]
fn takes_the_row_of_the_games_year_else_the_most_reviewed_none_from_years_away() {
    let index = index();
    assert_eq!(
        match_gmr(&rom_of("Sonic the Hedgehog", "megadrive", 1991), &index).map(|r| r.count),
        Some(12)
    );
    assert_eq!(
        match_gmr(&rom_of("Sonic the Hedgehog", "genesis", 1993), &index).map(|r| r.count),
        Some(1)
    );
    assert_eq!(
        match_gmr(&rom_on("Sonic the Hedgehog", "genesis"), &index).map(|r| r.count),
        Some(12)
    );
    assert_eq!(
        match_gmr(&rom_of("Super Mario World", "snes", 2001), &index),
        None
    );
    assert!(match_gmr(&rom_of("Super Mario World", "snes", 1992), &index).is_some());
}

#[test]
fn passes_to_the_games_next_platform_when_one_has_the_title_only_from_years_away_never_to_a_looser_tier(
) {
    let eras = build_gmr_index(&gmr_data(&[
        // Another game of the title, a decade earlier, on the game's first platform; its own row is under GB.
        entry("Pocket Quest", "GBC", Some(7300), 1989, &[40.0], None, &[]),
        entry(
            "Pocket Quest",
            "GB",
            Some(10600),
            1999,
            &[88.0, 90.0, 92.0],
            None,
            &[],
        ),
        // Exact title only from years away; the edition-free (looser) title is of the game's year.
        entry("Far Game", "SNES", Some(7300), 1989, &[40.0], None, &[]),
        entry(
            "Far Game Deluxe",
            "SNES",
            Some(9400),
            1995,
            &[90.0],
            None,
            &[],
        ),
    ]))
    .expect("valid data");
    let pocket = match_gmr(&rom_of("Pocket Quest", "gbc", 1999), &eras).expect("a row");
    assert_eq!((pocket.platform.as_str(), pocket.count), ("GB", 3));
    assert_eq!(match_gmr(&rom_of("Pocket Quest", "gbc", 2010), &eras), None);
    assert_eq!(match_gmr(&rom_of("Far Game", "snes", 1995), &eras), None);
}

#[test]
fn makes_no_empty_keys_japanese_alternative_names_and_never_matches_an_empty_title() {
    let index = index();
    // /\|[ers]:$/
    assert!(!index
        .by_key
        .keys()
        .any(|k| k.ends_with("|e:") || k.ends_with("|r:") || k.ends_with("|s:")));
    assert_eq!(match_gmr(&rom(""), &index), None);
}

#[test]
fn uses_the_title_override() {
    let game = rom_with(
        "SMW (USA)",
        "snes",
        None,
        json!({ "user": { "titleOverride": "Super Mario World" } }),
    );
    assert_eq!(match_gmr(&game, &index()).map(|r| r.count), Some(8));
}

#[test]
fn records_a_rounded_score_with_its_count_and_uvlist_game() {
    let row = match_gmr(&rom("Super Mario World"), &index()).expect("a row");
    assert_eq!(
        gmr_score_record(&row, "2026-01-01T00:00:00.000Z", "title:x"),
        GameMetadataReviewScore {
            source: Some(GameMetadataReviewScoreSource::Gmr),
            // Math.round(row.score)
            score: Some((row.score + 0.5).floor()),
            count: Some(8),
            gmr_uvl_id: Some(1000),
            via: Some("title:x".to_string()),
            gmr_at: Some("2026-01-01T00:00:00.000Z".to_string()),
            updated_at: Some("2026-01-01T00:00:00.000Z".to_string()),
            ..GameMetadataReviewScore::default()
        }
    );
}

// --- eligibility ---

#[test]
fn takes_rom_games_of_mapped_platforms_only_never_hacks_recompilation_cards_or_store_games() {
    let tagged = |title: &str, tags: &str| -> Game {
        rom_with(title, "snes", None, json!({ "extra": { "tags": tags } }))
    };
    assert!(gmr_eligible(&rom("Super Mario World")));
    assert!(!gmr_eligible(&rom_on("Doom", "windows")));
    assert!(!gmr_eligible(&rom_on("Celeste Classic", "pico8")));
    assert!(!gmr_eligible(&rom_with(
        "Zelda",
        "n64",
        None,
        json!({ "extra": { "recompOnly": "zelda64" } })
    )));
    assert!(!gmr_eligible(&tagged("Kaizo Mario", "Hack")));
    assert!(!gmr_eligible(&tagged("Super Mario World", "USA, h1C")));
    assert!(!gmr_eligible(&tagged("Super Mario World", "USA, Unl")));
    assert!(gmr_eligible(&tagged("Super Mario World", "HK, Rev 1")));
    assert!(!gmr_eligible(&rom_with(
        "Portal",
        "steam",
        None,
        json!({ "source": "steam" })
    )));
    assert_eq!(gmr_platforms_for(&rom_on("x", "gbc")), ["GBC", "GB"]);
}

#[test]
fn maps_only_system_ids_playout_has_to_platforms_game_mag_ratings_has() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("systems")
        .join("systems.json");
    let systems: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("systems.json is there"))
            .expect("systems.json is JSON");
    let list = match &systems {
        Value::Array(list) => list.clone(),
        other => other["systems"].as_array().cloned().unwrap_or_default(),
    };
    let ids: HashSet<String> = list
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_string))
        .collect();
    // The site's platforms (data/uvl.json, 2026-12).
    let gmr: HashSet<&str> = "32X|3DO|3DS|Amiga|Amiga AGA|Amiga CD32|Amstrad CPC|Amstrad PCW|Android|Apple II|Apple IIGS|Aquarius|Arcade|Arcadia 2001|Archimedes|Astrocade|Atari 2600|Atari 400/800|Atari 5200|Atari 7800|Atari Falcon|Atari ST|Atom|BBC|C128|C16/Plus4|C64|Camputers Lynx|CD-I|Coleco Adam|ColecoVision|Colour Genie|Commodore PET|Dragon32|Dreamcast|Electron|Enterprise|EXL 100|Famicom Disk System|FM Towns|G7400|Game Gear|GameCube|GB|GBA|GBC|Intellivision|Interact|Internet Only|iOS|Jaguar|Laser 200|Linux|Lynx|Mac OS Classic|Mac OS X|Master System|Mega Drive|Mega-CD|Memotech MTX|Mobile|MPF II|MS-DOS|MSX|MSX2|N-Gage|N64|Nascom|Neo Geo Pocket Color|Neo-Geo|NES|Nintendo DS|Odyssey2|Oric|PC Engine|PC Engine CD|PC-FX|PS|PS Vita|PS2|PS3|PS4|PS5|PSP|QL|SAM|Saturn|SG-1000|Sharp MZ|SNES|Sord M5|Supergrafx|Switch|Switch 2|Tandy Coco|Tatung Einstein|Thomson|TI99|Tiger Game.COM|TRS-80|Vectrex|VG5000|VIC-20|Virtual Boy|Wii|Wii U|Win3.1|Windows|WonderSwan|WonderSwan Color|WP|X360|Xbox|Xbox One|Xbox Series X|ZX 81|ZX Spectrum"
        .split('|')
        .collect();
    assert_eq!(gmr.len(), 117);
    for (id, platforms) in GMR_PLATFORMS.iter() {
        assert!(ids.contains(*id), "{id}");
        for p in platforms.iter() {
            assert!(gmr.contains(p), "{id} -> {p}");
        }
    }
}

// --- createGmrSource ---

type Answer = Arc<
    dyn Fn(indexmap::IndexMap<String, String>) -> BoxFuture<'static, anyhow::Result<FetchResponse>>
        + Send
        + Sync,
>;

struct SourceSetup {
    source: Arc<CachedGmrSource>,
    fetches: Arc<AtomicUsize>,
    builds: Arc<AtomicUsize>,
    clock: Arc<AtomicI64>,
    // The cache folder, removed when the test is through.
    _dir: tempfile::TempDir,
}

fn body() -> String {
    serde_json::to_string(&gmr_data(&fixture())).expect("serializable data")
}

fn ok_response(etag: Option<&str>) -> FetchResponse {
    let mut response = FetchResponse::from_bytes(200, body().into_bytes());
    if let Some(etag) = etag {
        response.headers = Headers::from_pairs([("etag", etag)]);
    }
    response
}

fn setup(answer: Answer) -> SourceSetup {
    let dir = tempfile::Builder::new()
        .prefix("gmr-")
        .tempdir()
        .expect("a temp dir");
    let clock = Arc::new(AtomicI64::new(
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .expect("a valid date")
            .timestamp_millis(),
    ));
    let fetches = Arc::new(AtomicUsize::new(0));
    let fetch: Fetch = {
        let fetches = fetches.clone();
        Arc::new(move |request: FetchRequest| {
            assert_eq!(request.url, GMR_DATA_URL);
            fetches.fetch_add(1, Ordering::SeqCst);
            answer(request.headers)
        })
    };
    let builds = Arc::new(AtomicUsize::new(0));
    let build: GmrBuild = {
        let builds = builds.clone();
        Arc::new(move |data: &GmrData| {
            builds.fetch_add(1, Ordering::SeqCst);
            build_gmr_index(data)
        })
    };
    let deps = GmrSourceDeps {
        dir: dir.path().to_path_buf(),
        log: Logger::silent(),
        now: Some({
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        }),
        fetch: Some(fetch),
    };
    let source = Arc::new(create_gmr_source_with_build(deps, build));
    SourceSetup {
        source,
        fetches,
        builds,
        clock,
        _dir: dir,
    }
}

/// An answer that fails (`throw new TypeError('fetch failed')`) while `fail` is set, else the data.
fn failing_while(fail: &Arc<std::sync::atomic::AtomicBool>) -> Answer {
    let fail = fail.clone();
    Arc::new(move |_headers| {
        let failed = fail.load(Ordering::SeqCst);
        async move {
            if failed {
                return Err(anyhow::anyhow!("fetch failed"));
            }
            Ok(ok_response(None))
        }
        .boxed()
    })
}

#[tokio::test]
async fn downloads_once_keeps_the_index_for_a_day_then_revalidates_without_parsing_again() {
    let s = setup(Arc::new(|headers| {
        async move {
            if headers.get("If-None-Match").map(String::as_str) == Some("\"v1\"") {
                Ok(FetchResponse::from_bytes(304, Vec::<u8>::new()))
            } else {
                Ok(ok_response(Some("\"v1\"")))
            }
        }
        .boxed()
    }));
    let first = s.source.get().await.expect("an index");
    assert!(first.rows > 0);
    assert_eq!(s.fetches.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(
        &s.source.get().await.expect("an index"),
        &first
    ));
    assert_eq!(s.fetches.load(Ordering::SeqCst), 1);
    s.clock.fetch_add(GMR_REVALIDATE_MS + 1, Ordering::SeqCst);
    assert!(Arc::ptr_eq(
        &s.source.get().await.expect("an index"),
        &first
    ));
    assert_eq!(s.fetches.load(Ordering::SeqCst), 2);
    assert_eq!(s.builds.load(Ordering::SeqCst), 1);
    // Let go (the window parked): read again from the cached file, no request within the day.
    s.source.trim();
    let again = s.source.get().await.expect("an index");
    assert_eq!(again.rows, first.rows);
    assert_eq!(s.fetches.load(Ordering::SeqCst), 2);
    assert_eq!(s.builds.load(Ordering::SeqCst), 2);
    s.source.dispose();
}

#[tokio::test]
async fn answers_null_after_a_failure_and_does_not_ask_again_for_half_an_hour() {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let s = setup(failing_while(&fail));
    assert!(s.source.get().await.is_none());
    assert!(s.source.get().await.is_none());
    assert_eq!(s.fetches.load(Ordering::SeqCst), 1);
    fail.store(false, Ordering::SeqCst);
    s.clock
        .fetch_add(GMR_RETRY_AFTER_FAILURE_MS + 1, Ordering::SeqCst);
    assert!(s.source.get().await.is_some());
    assert_eq!(s.fetches.load(Ordering::SeqCst), 2);
    s.source.dispose();
}

#[tokio::test]
async fn serves_a_stale_cached_copy_while_the_host_cannot_be_reached() {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = setup(failing_while(&fail));
    assert!(s.source.get().await.is_some());
    s.source.trim();
    fail.store(true, Ordering::SeqCst);
    s.clock.fetch_add(GMR_REVALIDATE_MS * 3, Ordering::SeqCst);
    assert!(s.source.get().await.is_some_and(|index| index.rows > 0));
    s.source.dispose();
}

#[tokio::test]
async fn never_keeps_an_index_whose_download_a_trim_window_parked_app_paused_let_go_of() {
    let (release, gate) = watch::channel(false);
    let s = setup(Arc::new(move |_headers| {
        let mut gate = gate.clone();
        async move {
            let _ = gate.wait_for(|open| *open).await;
            Ok(ok_response(None))
        }
        .boxed()
    }));
    // `const pending = source.get()`: the load is under way (its request made) before the trim.
    let pending = tokio::spawn({
        let source = s.source.clone();
        async move { source.get().await }
    });
    for _ in 0..2000 {
        if s.fetches.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(s.fetches.load(Ordering::SeqCst), 1);
    s.source.trim();
    release.send(true).expect("the gate is still awaited");
    // The pass that asked gets it...
    assert!(pending
        .await
        .expect("the pass ran")
        .is_some_and(|index| index.rows > 0));
    assert_eq!(s.builds.load(Ordering::SeqCst), 1);
    // ...but it was not kept: the next pass builds it again (from the cached file).
    assert!(s.source.get().await.is_some_and(|index| index.rows > 0));
    assert_eq!(s.builds.load(Ordering::SeqCst), 2);
    s.source.dispose();
}

#[tokio::test]
async fn counts_a_broken_file_as_a_failure() {
    let s = setup(Arc::new(|_headers| {
        async { Ok(FetchResponse::from_bytes(200, r#"{"names": []}"#)) }.boxed()
    }));
    assert!(s.source.get().await.is_none());
    s.source.dispose();
}
