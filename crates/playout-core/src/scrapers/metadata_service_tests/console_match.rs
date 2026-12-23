// metadata-service.test.ts: describe('a ROM matched with its console (The Legend of Zelda: Link's Awakening on the
// Switch)') with its nested describe('recheckConsoleMatches') blocks.
use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadataStatus, MetadataCandidate, ScannedGame, ScraperId, SourceId,
};
use serde_json::{json, Value};

use super::support::*;
use super::{force, PORTAL};
use crate::scrapers::metadata_service::{
    rematch_held, HLTB_MATCH_RULES, NAME_MATCH_RULES, USER_MATCH_SOURCE,
};
use crate::scrapers::test_helpers::fake_game;

const OWN_TITLE: &str = "The Legend of Zelda: Link's Awakening";
const LIMITED_TITLE: &str = "The Legend of Zelda: Link's Awakening - Limited Edition";
const LIMITED_TEXT: &str =
    "This version contains: - The base game: The Legend of Zelda: Link's Awakening - A steelcase simulating a Game Boy.";

fn limited() -> MetadataCandidate {
    candidate(json!({
        "scraper": "igdb",
        "externalId": "134231",
        "title": LIMITED_TITLE,
        "releaseDate": "2019-09-20",
        "platformIds": [130]
    }))
}

fn own() -> MetadataCandidate {
    candidate(json!({
        "scraper": "igdb",
        "externalId": "113113",
        "title": OWN_TITLE,
        "releaseDate": "2019-09-20",
        "platformIds": [130]
    }))
}

/// IGDB as it answered: the edition's record first.
fn igdb() -> FakeScraper {
    FakeScraper::new(ScraperId::Igdb)
        .candidates(|game, _| {
            if game.title.to_lowercase().contains("zelda") {
                vec![limited(), own()]
            } else {
                vec![found(
                    ScraperId::Igdb,
                    &format!("own-{}", game.id),
                    &game.title,
                )]
            }
        })
        .result(|_, c| {
            let description = match c.external_id.as_str() {
                "134231" => LIMITED_TEXT,
                "113113" => "Koholint Island.",
                "USERPICK" => "Picked by hand.",
                _ => "A game.",
            };
            scraped(json!({
                "metadata": {
                    "sources": { "igdb": c.external_id },
                    "description": description,
                    "releaseDate": "2019-09-20",
                    "links": { "website": format!("https://www.igdb.com/games/{}", c.external_id) }
                }
            }))
        })
}

/// What IGDB says of the recorded ids (the re-check).
const RECORDS: &[(&str, &str)] = &[
    ("134231", LIMITED_TITLE),
    ("4179", "SSX"),
    ("777", "Halo 3 - Limited Edition"),
    // Records under another name than the ROM's (an alternative name, a compilation, a Japanese title): whatever
    // IGDB lists them as, they are not an edition of the ROM's title.
    (
        "888",
        "Dragon Quest XI S: Echoes of an Elusive Age - Definitive Edition",
    ),
    ("889", "Resident Evil 4: Wii Edition"),
    ("890", "ゼルダの伝説 夢をみる島"),
];

fn igdb_with_records() -> Arc<FakeScraper> {
    igdb().records(Ok(RECORDS)).arc()
}

fn rom(h: &Harness, platform_id: &str, file: &str, title: &str) -> String {
    let external_id = format!("{platform_id}/{file}");
    let mut scan: Vec<ScannedGame> = h
        .library
        .games()
        .iter()
        .filter(|g| g.source == SourceId::Rom)
        .map(|g| rom_scan(&g.external_id, &g.platform_id, &g.title))
        .collect();
    scan.push(rom_scan(&external_id, platform_id, title));
    h.scan(SourceId::Rom, &scan);
    let games = h.library.games();
    let game = games.iter().find(|g| g.external_id == external_id);
    game.expect("the ROM").id.clone()
}

fn zelda_rom(h: &Harness) -> String {
    rom(
        h,
        "switch",
        "Super XCI/Other/The Legend of Zelda Link's Awakening [01006BB00C6F0000] [v131072] (1G+1U).xci",
        "The Legend of Zelda Link's Awakening",
    )
}

/// The game as an older version matched it: `metadata` recorded, rule 4, done.
fn matched_before(h: &Harness, id: &str, metadata: Value) {
    h.overwrite(
        id,
        json!({
            "metadata": merged(json!({ "nameMatchRules": 4 }), metadata),
            "status": "done"
        }),
    );
}

fn quiet(h: &Harness) {
    h.no_hltb(&[]);
}

/// The marked game's failed forced run was long enough ago to be run again.
fn backdate_rematch(h: &Harness, id: &str) {
    let mut tried = h.game(id).metadata.rematch_tried.expect("a failed run");
    tried.at = "2020-01-01T00:00:00.000Z".to_string();
    h.overwrite(id, json!({ "metadata": { "rematchTried": tried } }));
}

fn match_rules(h: &Harness, id: &str) -> Option<i64> {
    h.game(id).metadata.name_match_rules
}

/// A queued game's full run starts only after a while: its cover lane, which runs first, is slow.
///
/// PORT-NOTE: in JavaScript the test went on as soon as the re-check resolved, before the queued run had got anywhere.
/// Here the run's task may go first, so what the test does "before the run starts" needs the run held back.
fn not_started_yet() -> Extras {
    Extras {
        local_art: Some(FakeLocalArt::slow(40)),
        ..Default::default()
    }
}

async fn recheck(h: &Harness, scrapers: &[&Arc<FakeScraper>]) {
    h.create(scrapers, Extras::default())
        .recheck_console_matches()
        .await
        .expect("done");
}

async fn recheck_into(h: &Harness, scrapers: &[&Arc<FakeScraper>], cache: &Arc<FakeImageCache>) {
    let extras = Extras {
        image_cache: Some(Arc::clone(cache)),
        ..Default::default()
    };
    h.create(scrapers, extras)
        .recheck_console_matches()
        .await
        .expect("done");
}

#[tokio::test]
async fn is_matched_to_the_game_itself_not_to_the_limited_edition_record_igdb_lists_first() {
    let h = Harness::new().await;
    let id = zelda_rom(&h);
    quiet(&h);
    h.create(&[&igdb().arc()], Extras::default())
        .enqueue(&ids(&[&id]), None);
    h.until_drained().await;
    let game = h.game(&id);
    assert_eq!(h.source(&id, "igdb").as_deref(), Some("113113"));
    assert_eq!(
        game.metadata.description.as_deref(),
        Some("Koholint Island.")
    );
    assert_eq!(game.metadata.name_match_rules, Some(NAME_MATCH_RULES));
}

type Asked = Arc<Mutex<Vec<(String, Option<i64>, Option<Vec<String>>)>>>;

#[tokio::test]
async fn gives_howlongtobeat_the_console_of_a_rom_and_none_for_a_store_game() {
    let h = Harness::new().await;
    let id = zelda_rom(&h);
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.patch_settings(|s| s.scrapers.art_priority = Vec::new());
    let asked: Asked = Arc::default();
    let seen = Arc::clone(&asked);
    h.create(
        &[&igdb().arc()],
        Extras {
            hltb: Some(hltb(move |title, year, consoles| {
                seen.lock().push((title.to_string(), year, consoles));
                Some(json!({ "main": 14.5, "combined": false }))
            })),
            ..Default::default()
        },
    )
    .enqueue(&ids(&[&id, PORTAL]), None);
    h.until_drained().await;
    let asked = asked.lock().clone();
    assert_eq!(
        asked.iter().find(|a| a.0.contains("Zelda")),
        Some(&(
            "The Legend of Zelda Link's Awakening".to_string(),
            Some(2019),
            Some(ids(&["Nintendo Switch"]))
        ))
    );
    let portal = asked.iter().find(|a| a.0 == "Portal 2");
    assert_eq!(portal.expect("asked").2, None);
}

// describe('recheckConsoleMatches')

const LIMITED_LINK: &str =
    "https://www.igdb.com/games/the-legend-of-zelda-links-awakening-limited-edition";

/// The reported game as the host has it.
fn reported(h: &Harness, id: &str) {
    matched_before(
        h,
        id,
        json!({
            "sources": { "igdb": "134231" },
            "description": LIMITED_TEXT,
            "releaseDate": "2019-09-20",
            "links": { "website": LIMITED_LINK }
        }),
    );
}

#[track_caller]
fn expect_fixed(h: &Harness, id: &str) {
    let game = h.game(id);
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_match(
        &game.metadata,
        json!({
            "sources": { "igdb": "113113" },
            "description": "Koholint Island.",
            "links": { "website": "https://www.igdb.com/games/113113" },
            "nameMatchRules": NAME_MATCH_RULES
        }),
    );
    assert_eq!(game.metadata.rematch, None);
}

#[tokio::test]
async fn leaves_alone_a_rom_on_a_record_under_another_name_and_one_whose_title_has_nothing_to_compare(
) {
    let h = Harness::new().await;
    let dq = rom(
        &h,
        "switch",
        "Dragon Quest XI S (USA).xci",
        "Dragon Quest XI S",
    );
    let re4 = rom(&h, "wii", "Resident Evil 4 (USA).wbfs", "Resident Evil 4");
    let jp = rom(
        &h,
        "gb",
        "ポケットモンスター 赤 (Japan).gb",
        "ポケットモンスター 赤",
    );
    let games = [
        (&dq, "888", "Eleven."),
        (&re4, "889", "Leon."),
        (&jp, "890", "Red."),
    ];
    for (id, record, description) in games {
        matched_before(
            &h,
            id,
            json!({ "sources": { "igdb": record }, "description": description }),
        );
    }
    quiet(&h);
    let source = igdb_with_records();
    recheck(&h, &[&source]).await;
    assert_eq!(source.records_asked(), [ids(&["888", "889", "890"])]);
    assert_eq!(source.searches(), 0);
    for (id, _, description) in games {
        assert_match(
            &h.game(id).metadata,
            json!({ "description": description, "nameMatchRules": NAME_MATCH_RULES }),
        );
    }
}

#[tokio::test]
async fn still_replaces_the_wrong_match_when_the_app_quits_before_the_flagged_games_run() {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    reported(&h, &zelda);
    quiet(&h);
    // Flagged and queued, and the app quits before the run starts: the game is as it was, but marked.
    let first = h.create(&[&igdb_with_records()], not_started_yet());
    first.recheck_console_matches().await.expect("done");
    first.dispose();
    assert_match(
        &h.game(&zelda).metadata,
        json!({ "rematch": "igdb", "description": LIMITED_TEXT, "nameMatchRules": 4 }),
    );
    assert_eq!(h.status(&zelda), GameMetadataStatus::Done);
    // Next start: nothing is asked of IGDB about it again, it is run forced.
    let next = igdb_with_records();
    recheck(&h, &[&next]).await;
    h.until_drained().await;
    assert!(next.records_asked().is_empty());
    expect_fixed(&h, &zelda);
}

#[tokio::test]
async fn forces_the_marked_games_run_whoever_enqueues_it_first_the_resume_pass_a_scan() {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    reported(&h, &zelda);
    // In flight when the app quit: left 'pending', with its mark.
    h.overwrite(
        &zelda,
        json!({ "metadata": { "rematch": "igdb" }, "status": "pending" }),
    );
    quiet(&h);
    h.create(&[&igdb_with_records()], Extras::default())
        .enqueue(&ids(&[&zelda]), None);
    h.until_drained().await;
    expect_fixed(&h, &zelda);
}

#[tokio::test]
async fn keeps_the_mark_when_the_source_that_was_wrong_does_not_answer_in_the_forced_run() {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    reported(&h, &zelda);
    h.apply(
        &zelda,
        json!({ "media": { "cover": "media://cover/zelda.png" } }),
    );
    quiet(&h);
    // IGDB answers the batch request, then fails the game's search (HTTP 429, an expired token).
    let failing = FakeScraper::new(ScraperId::Igdb)
        .search_error("IGDB: HTTP 429")
        .records(Ok(RECORDS))
        .arc();
    recheck(&h, &[&failing]).await;
    h.until_drained().await;
    assert!(failing.searches() > 0);
    assert_match(
        &h.game(&zelda).metadata,
        json!({
            "rematch": "igdb",
            "rematchTried": { "count": 1 },
            "sources": { "igdb": "134231" },
            "nameMatchRules": 4
        }),
    );
    h.dispose();
    h.clear_progress();
    // Not on every start while the source keeps failing: a start right after it scrapes nothing, whoever enqueues.
    let soon = igdb_with_records();
    let held = h.create(&[&soon], Extras::default());
    held.recheck_console_matches().await.expect("done");
    held.enqueue(&ids(&[&zelda]), None);
    assert!(soon.records_asked().is_empty());
    assert_eq!(soon.searches(), 0);
    assert_eq!(h.progress_len(), 0);
    assert!(rematch_held(&h.game(&zelda), None));
    h.dispose();
    // A start after the wait runs it again, and IGDB answers.
    backdate_rematch(&h, &zelda);
    recheck(&h, &[&igdb_with_records()]).await;
    h.until_drained().await;
    expect_fixed(&h, &zelda);
    assert_eq!(h.game(&zelda).metadata.rematch_tried, None);
    // And it ends there: a third start asks nothing and scrapes nothing.
    h.dispose();
    let third = igdb_with_records();
    recheck(&h, &[&third]).await;
    assert!(third.records_asked().is_empty());
    assert_eq!(third.searches(), 0);
}

#[test]
fn waits_longer_after_each_forced_run_that_did_not_get_through() {
    let at = parse_ms("2026-01-01T00:00:00.000Z");
    let game = |metadata: Value| -> Game {
        let mut game = fake_game(SourceId::Rom, "1", None);
        game.metadata = serde_json::from_value(metadata).expect("valid metadata");
        game
    };
    let tried = |count: i64| {
        game(json!({ "rematch": "igdb", "rematchTried": { "at": iso(at), "count": count } }))
    };
    let held = |game: &Game, now: i64| rematch_held(game, Some(now));
    const HOUR: i64 = 60 * 60 * 1000;
    assert!(held(&tried(1), at + HOUR - 1));
    assert!(!held(&tried(1), at + HOUR));
    assert!(held(&tried(3), at + 3 * HOUR));
    assert!(!held(&tried(3), at + 4 * HOUR));
    assert!(!held(&tried(50), at + 8 * 24 * HOUR));
    // No mark, no failed run, a clock set back: nothing is held.
    let unmarked = game(json!({ "rematchTried": { "at": iso(at), "count": 1 } }));
    assert!(!held(&unmarked, at));
    assert!(!held(&game(json!({ "rematch": "igdb" })), at));
    assert!(!held(&tried(1), at - 1));
}

#[tokio::test]
async fn keeps_the_mark_when_steamgriddb_fails_in_the_run_igdb_answered_in_the_other_games_art_is_not_kept_for_good(
) {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    reported(&h, &zelda);
    // The art is the 1993 game's; SteamGridDB has the 2019 game too.
    h.overwrite(
        &zelda,
        json!({
            "media": { "cover": "media://cover/1993.png" },
            "metadata": { "sources": { "steamgriddb": "5253316", "art:cover": "steamgriddb" } }
        }),
    );
    h.no_hltb(&[ScraperId::Steamgriddb]);
    let down = FakeScraper::new(ScraperId::Steamgriddb)
        .search_error("SteamGridDB: HTTP 429")
        .arc();
    recheck(&h, &[&igdb_with_records(), &down]).await;
    h.until_drained().await;
    // The text is the game's own already; the art waits for SteamGridDB.
    assert_match(
        &h.game(&zelda).metadata,
        json!({
            "rematch": "igdb",
            "rematchTried": { "count": 1 },
            "nameMatchRules": 4,
            "description": "Koholint Island.",
            "sources": { "igdb": "113113", "steamgriddb": "5253316" }
        }),
    );
    assert_eq!(h.cover(&zelda).as_deref(), Some("media://cover/1993.png"));
    h.dispose();
    h.clear_progress();
    backdate_rematch(&h, &zelda);
    let dated = |id: &str, year: &str| {
        candidate(json!({
            "scraper": "steamgriddb",
            "externalId": id,
            "title": OWN_TITLE,
            "releaseDate": year
        }))
    };
    let sgdb = sgdb_with(vec![dated("5253316", "1993"), dated("2019", "2019")]).arc();
    let cache = FakeImageCache::new();
    recheck_into(&h, &[&igdb_with_records(), &sgdb], &cache).await;
    h.until_drained().await;
    expect_fixed(&h, &zelda);
    assert_eq!(h.source(&zelda, "steamgriddb").as_deref(), Some("2019"));
    assert_eq!(cache.urls(), ["https://sgdb/2019/cover.png"]);
}

#[tokio::test]
async fn does_not_let_the_queued_forced_run_overwrite_a_match_the_user_picks_meanwhile() {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    reported(&h, &zelda);
    quiet(&h);
    let source = igdb_with_records();
    let svc = h.create(&[&source], not_started_yet());
    // Flagged and queued; the user identifies the game before the run starts.
    svc.recheck_console_matches().await.expect("done");
    assert_eq!(h.game(&zelda).metadata.rematch.as_deref(), Some("igdb"));
    let picked = MetadataCandidate {
        external_id: "USERPICK".to_string(),
        title: "My pick".to_string(),
        ..own()
    };
    svc.apply(&zelda, picked).await.expect("applied");
    h.until_drained().await;
    let game = h.game(&zelda);
    assert_match(
        &game.metadata,
        json!({
            "sources": { "igdb": "USERPICK", (USER_MATCH_SOURCE): "igdb" },
            "description": "Picked by hand."
        }),
    );
    assert_eq!(game.metadata.rematch, None);
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    // The background run asked nothing: only the user's fetch reached the source.
    assert_eq!(source.searches(), 0);
    assert_eq!(source.fetched_ids(), ["USERPICK"]);
    // A refresh the user asks for afterwards runs as usual.
    h.clear_progress();
    svc.enqueue(&ids(&[&zelda]), force());
    h.until_drained().await;
    assert!(source.searches() > 0);
}

#[tokio::test]
async fn ends_when_the_forced_run_finds_the_same_record_again_igdb_has_no_other() {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    reported(&h, &zelda);
    quiet(&h);
    let only_edition = FakeScraper::new(ScraperId::Igdb)
        .candidates(|_, _| vec![limited()])
        .result(|_, c| {
            scraped(json!({
                "metadata": {
                    "sources": { "igdb": c.external_id },
                    "description": LIMITED_TEXT
                }
            }))
        })
        .records(Ok(RECORDS))
        .arc();
    recheck(&h, &[&only_edition]).await;
    h.until_drained().await;
    assert_eq!(only_edition.fetches(), 1);
    let metadata = h.game(&zelda).metadata;
    assert_match(
        &metadata,
        json!({ "sources": { "igdb": "134231" }, "nameMatchRules": NAME_MATCH_RULES }),
    );
    assert_eq!(metadata.rematch, None);
}

#[tokio::test]
async fn replaces_the_edition_records_text_also_under_a_screenscraper_answer_that_has_none_of_it() {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    reported(&h, &zelda);
    quiet(&h);
    // First in a ROM's text chain, with genres only.
    let screenscraper = FakeScraper::new(ScraperId::Screenscraper)
        .gives(json!({
            "metadata": { "sources": { "screenscraper": "5" }, "genres": ["Adventure"] }
        }))
        .arc();
    recheck(&h, &[&screenscraper, &igdb_with_records()]).await;
    h.until_drained().await;
    expect_fixed(&h, &zelda);
    assert_match(
        &h.game(&zelda).metadata,
        json!({
            "genres": ["Adventure"],
            "sources": { "screenscraper": "5", "igdb": "113113" }
        }),
    );
}

#[tokio::test]
async fn scrapes_again_the_rom_recorded_on_an_editions_record_and_only_that_one() {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    let ssx = rom(&h, "ps3", "SSX (USA) (En,Fr,Es).iso", "SSX");
    // A ROM that names the edition is rightly on the edition's record.
    let halo = rom(
        &h,
        "xbox360",
        "Halo 3 - Limited Edition (USA).iso",
        "Halo 3 - Limited Edition",
    );
    // The user's own choice is never looked at.
    let picked = rom(
        &h,
        "switch",
        "Link's Awakening (hack).xci",
        "Link's Awakening",
    );
    matched_before(
        &h,
        &zelda,
        json!({
            "sources": { "igdb": "134231" },
            "description": LIMITED_TEXT,
            "releaseDate": "2019-09-20"
        }),
    );
    matched_before(
        &h,
        &ssx,
        json!({ "sources": { "igdb": "4179" }, "description": "The reboot." }),
    );
    matched_before(
        &h,
        &halo,
        json!({ "sources": { "igdb": "777" }, "description": "With a helmet." }),
    );
    matched_before(
        &h,
        &picked,
        json!({
            "sources": { "igdb": "134231", (USER_MATCH_SOURCE): "igdb" },
            "description": LIMITED_TEXT
        }),
    );
    h.update_user(&zelda, json!({ "notes": "mine" }));
    quiet(&h);
    let source = igdb_with_records();
    recheck(&h, &[&source]).await;
    h.until_drained().await;
    // One request for all of them, and one game scraped.
    assert_eq!(source.records_asked(), [ids(&["134231", "4179", "777"])]);
    assert_eq!(source.fetched_ids(), ["113113"]);
    let fixed = h.game(&zelda);
    assert_match(
        &fixed.metadata,
        json!({
            "sources": { "igdb": "113113" },
            "description": "Koholint Island.",
            "links": { "website": "https://www.igdb.com/games/113113" },
            "nameMatchRules": NAME_MATCH_RULES
        }),
    );
    assert_eq!(fixed.user.notes.as_deref(), Some("mine"));
    for (id, description, rules) in [
        (&ssx, "The reboot.", NAME_MATCH_RULES),
        (&halo, "With a helmet.", NAME_MATCH_RULES),
        (&picked, LIMITED_TEXT, 4),
    ] {
        assert_match(
            &h.game(id).metadata,
            json!({ "description": description, "nameMatchRules": rules }),
        );
    }
    // Checked once: the next start asks nothing.
    h.dispose();
    let next = igdb_with_records();
    recheck(&h, &[&next]).await;
    assert!(next.records_asked().is_empty());
    assert_eq!(next.searches(), 0);
}

#[tokio::test]
async fn asks_again_next_start_when_igdb_did_not_answer_or_is_not_set_up_and_does_nothing_with_auto_scrape_off(
) {
    let h = Harness::new().await;
    let zelda = zelda_rom(&h);
    matched_before(
        &h,
        &zelda,
        json!({ "sources": { "igdb": "134231" }, "description": LIMITED_TEXT }),
    );
    quiet(&h);
    let down = igdb().records(Err("IGDB: HTTP 503")).arc();
    recheck(&h, &[&down]).await;
    assert_eq!(down.records_asked().len(), 1);
    assert_eq!(match_rules(&h, &zelda), Some(4));
    h.dispose();
    let off = igdb().records(Ok(RECORDS)).configured(|| false).arc();
    recheck(&h, &[&off]).await;
    assert!(off.records_asked().is_empty());
    assert_eq!(match_rules(&h, &zelda), Some(4));
    h.dispose();
    h.patch_settings(|s| s.scrapers.auto_scrape = false);
    let manual = igdb_with_records();
    recheck(&h, &[&manual]).await;
    assert!(manual.records_asked().is_empty());
    assert_eq!(
        h.game(&zelda).metadata.description.as_deref(),
        Some(LIMITED_TEXT)
    );
}

/// `SSX(id, releaseDate)`: SteamGridDB's game of that title.
fn ssx_game(id: &str, release_date: Option<&str>) -> MetadataCandidate {
    MetadataCandidate {
        release_date: release_date.map(str::to_string),
        ..found(ScraperId::Steamgriddb, id, "SSX")
    }
}

/// SteamGridDB answering these games; each game's cover has its id in the address.
fn sgdb_with(candidates: Vec<MetadataCandidate>) -> FakeScraper {
    FakeScraper::new(ScraperId::Steamgriddb)
        .candidates(move |_, _| candidates.clone())
        .result(|_, c| {
            scraped(json!({
                "metadata": { "sources": { "steamgriddb": c.external_id } },
                "media": { "cover": format!("https://sgdb/{}/cover.png", c.external_id) }
            }))
        })
}

/// The games of 2000 and 2012, as SteamGridDB lists them.
fn both_ssx() -> Vec<MetadataCandidate> {
    vec![
        ssx_game("38268", Some("2000-10-26")),
        ssx_game("5404410", Some("2012-02-28")),
    ]
}

const RIGHT_COVER: &str = "https://sgdb/5404410/cover.png";
const SSX_FILE: &str = "SSX (USA) (En,Fr,Es).iso";

/// `{ steamgriddb: id, ...art }`, released on `release_date`.
fn on_sgdb_art(id: &str, release_date: &str) -> Value {
    json!({
        "sources": {
            "steamgriddb": id,
            "art:cover": "steamgriddb",
            "art:hero": "steamgriddb"
        },
        "releaseDate": release_date
    })
}

#[tokio::test]
async fn scrapes_again_the_rom_whose_steamgriddb_art_is_a_same_titled_games_of_another_year() {
    let h = Harness::new().await;
    let ps3 = rom(&h, "ps3", SSX_FILE, "SSX");
    let ps2 = rom(&h, "ps2", "Part 1/Bin Files/SSX (USA).chd", "SSX");
    let other = rom(&h, "ps3", "Journey (USA).iso", "Journey");
    // Both on the 2000 game's art: right for the PlayStation 2 game only.
    matched_before(&h, &ps3, on_sgdb_art("38268", "2012-02-28"));
    matched_before(&h, &ps2, on_sgdb_art("38268", "2000-10-26"));
    matched_before(&h, &other, on_sgdb_art("9", "2012-03-13"));
    h.no_hltb(&[ScraperId::Steamgriddb]);
    let sgdb = sgdb_with(both_ssx()).years(&[("38268", Ok(2000))]).arc();
    let cache = FakeImageCache::new();
    recheck_into(&h, &[&sgdb], &cache).await;
    h.until_drained().await;
    // One request by the recorded id each; a search only for the game whose year is off.
    assert_eq!(sorted(sgdb.years_asked()), ["38268", "38268", "9"]);
    assert_eq!(sgdb.searches(), 2);
    assert_eq!(sgdb.fetches(), 1);
    assert_eq!(h.source(&ps3, "steamgriddb").as_deref(), Some("5404410"));
    assert_eq!(h.game(&ps3).metadata.rematch, None);
    assert_eq!(cache.urls(), [RIGHT_COVER]);
    assert_eq!(h.source(&ps2, "steamgriddb").as_deref(), Some("38268"));
    assert_eq!(match_rules(&h, &ps2), Some(NAME_MATCH_RULES));
    assert_eq!(match_rules(&h, &other), Some(NAME_MATCH_RULES));
}

// describe('recheckConsoleMatches: SteamGridDB art of another year, no other game of that title in the library')

/// The game on the 2000 game's art, all four kinds.
fn on_old_art(h: &Harness, id: &str) {
    matched_before(
        h,
        id,
        json!({
            "sources": {
                "steamgriddb": "38268",
                "art:cover": "steamgriddb",
                "art:hero": "steamgriddb",
                "art:logo": "steamgriddb",
                "art:icon": "steamgriddb"
            },
            "releaseDate": "2012-02-28"
        }),
    );
    h.apply(
        id,
        json!({
            "media": {
                "cover": "old-cover",
                "hero": "old-hero",
                "logo": "old-logo",
                "icon": "old-icon"
            }
        }),
    );
}

fn settle(h: &Harness) {
    h.no_hltb(&[ScraperId::Steamgriddb]);
}

#[tokio::test]
async fn re_matches_a_lone_ps3_ssx_on_the_2000_games_art() {
    let h = Harness::new().await;
    let ps3 = rom(&h, "ps3", SSX_FILE, "SSX");
    matched_before(&h, &ps3, on_sgdb_art("38268", "2012-02-28"));
    settle(&h);
    let sgdb = sgdb_with(both_ssx()).years(&[("38268", Ok(2000))]).arc();
    let cache = FakeImageCache::new();
    recheck_into(&h, &[&sgdb], &cache).await;
    h.until_drained().await;
    assert_eq!(sgdb.years_asked(), ["38268"]);
    assert_eq!(h.source(&ps3, "steamgriddb").as_deref(), Some("5404410"));
    assert_eq!(match_rules(&h, &ps3), Some(NAME_MATCH_RULES));
    assert_eq!(cache.urls(), [RIGHT_COVER]);
}

#[tokio::test]
async fn drops_the_art_kinds_of_the_other_game_that_the_right_game_does_not_have() {
    let h = Harness::new().await;
    let ps3 = rom(&h, "ps3", SSX_FILE, "SSX");
    on_old_art(&h, &ps3);
    settle(&h);
    // The right game has a cover only.
    let sgdb = sgdb_with(both_ssx()).years(&[("38268", Ok(2000))]).arc();
    recheck(&h, &[&sgdb]).await;
    h.until_drained().await;
    let game = h.game(&ps3);
    let cover = game.media.cover.expect("a cover");
    assert!(cover.starts_with("media://cache/"), "{cover}");
    assert_eq!(game.media.hero, None);
    assert_eq!(game.media.logo, None);
    assert_eq!(game.media.icon, None);
    assert_eq!(h.source(&ps3, "steamgriddb").as_deref(), Some("5404410"));
    assert_eq!(h.source(&ps3, "art:logo"), None);
    assert_eq!(h.source(&ps3, "art:icon"), None);
    assert_eq!(game.metadata.rematch, None);
    assert_eq!(game.metadata.name_match_rules, Some(NAME_MATCH_RULES));
}

#[tokio::test]
async fn keeps_the_mark_while_the_right_games_images_do_not_download_and_tries_again_later() {
    let h = Harness::new().await;
    let ps3 = rom(&h, "ps3", SSX_FILE, "SSX");
    on_old_art(&h, &ps3);
    settle(&h);
    let sgdb = sgdb_with(both_ssx()).years(&[("38268", Ok(2000))]).arc();
    recheck_into(&h, &[&sgdb], &FakeImageCache::failing(|_| true)).await;
    h.until_drained().await;
    // Missing art, not the other game's; and not settled.
    assert_eq!(h.cover(&ps3), None);
    assert_match(
        &h.game(&ps3).metadata,
        json!({
            "rematch": "steamgriddb",
            "rematchTried": { "count": 1 },
            "nameMatchRules": 4
        }),
    );
    h.dispose();
    h.clear_progress();
    backdate_rematch(&h, &ps3);
    let cache = FakeImageCache::new();
    let next = sgdb_with(both_ssx()).years(&[]).arc();
    recheck_into(&h, &[&next], &cache).await;
    h.until_drained().await;
    let urls: HashSet<String> = cache.urls().into_iter().collect();
    assert_eq!(urls, HashSet::from([RIGHT_COVER.to_string()]));
    let cover = h.cover(&ps3).expect("a cover");
    assert!(cover.contains("media://cache/"), "{cover}");
    assert_eq!(h.source(&ps3, "steamgriddb").as_deref(), Some("5404410"));
    assert_eq!(h.game(&ps3).metadata.rematch, None);
    assert_eq!(match_rules(&h, &ps3), Some(NAME_MATCH_RULES));
}

#[tokio::test]
async fn takes_steamgriddbs_undated_game_of_that_title_for_one_dated_years_away_in_a_new_scrape_and_in_the_re_check(
) {
    let h = Harness::new().await;
    // SteamGridDB has no date for many newer games: the 2000 game dated, the 2012 one not.
    let candidates = vec![
        ssx_game("38268", Some("2000-10-26")),
        ssx_game("5404410", None),
    ];
    let ps3 = rom(&h, "ps3", SSX_FILE, "SSX");
    let old = rom(&h, "ps3", "Part 2/SSX (Europe).iso", "SSX");
    matched_before(&h, &old, on_sgdb_art("38268", "2012-02-28"));
    settle(&h);
    let cache = FakeImageCache::new();
    let sgdb = sgdb_with(candidates).years(&[("38268", Ok(2000))]).arc();
    let svc = h.create(
        &[&sgdb],
        Extras {
            image_cache: Some(cache.clone()),
            ..Default::default()
        },
    );
    // No text source: the console's years speak against the dated one.
    svc.enqueue(&ids(&[&ps3]), None);
    h.until_drained().await;
    assert_eq!(cache.urls(), [RIGHT_COVER]);
    h.clear_progress();
    svc.recheck_console_matches().await.expect("done");
    h.until_drained().await;
    assert_eq!(h.source(&old, "steamgriddb").as_deref(), Some("5404410"));
    let urls = cache.urls();
    assert!(urls.len() > 1);
    assert!(urls.iter().all(|url| url == RIGHT_COVER), "{urls:?}");
}

#[tokio::test]
async fn stops_asking_steamgriddb_about_the_library_once_it_does_not_answer_and_asks_the_rest_next_start(
) {
    let h = Harness::new().await;
    let records: Vec<String> = (0..12).map(|i| (100 + i).to_string()).collect();
    let games: Vec<String> = records
        .iter()
        .enumerate()
        .map(|(i, record)| {
            let id = rom(
                &h,
                "ps3",
                &format!("Game {i} (USA).iso"),
                &format!("Game {i}"),
            );
            matched_before(&h, &id, on_sgdb_art(record, "2012-02-28"));
            id
        })
        .collect();
    settle(&h);
    let refused: Vec<(&str, Result<i32, &str>)> = records
        .iter()
        .map(|record| (record.as_str(), Err("SteamGridDB: HTTP 401")))
        .collect();
    let sgdb = sgdb_with(Vec::new()).years(&refused).arc();
    recheck(&h, &[&sgdb]).await;
    assert_eq!(sgdb.years_asked().len(), 3);
    assert!(games.iter().all(|id| match_rules(&h, id) == Some(4)));
    h.dispose();
    // The key works again: every game is asked about and settled.
    let next = sgdb_with(Vec::new()).years(&[]).arc();
    recheck(&h, &[&next]).await;
    assert_eq!(next.years_asked().len(), 12);
    assert!(games
        .iter()
        .all(|id| match_rules(&h, id) == Some(NAME_MATCH_RULES)));
}

#[tokio::test]
async fn does_not_scrape_a_port_again_whose_year_is_far_from_the_only_steamgriddb_game_of_its_title(
) {
    let h = Harness::new().await;
    // A re-release dated 2012 by its console's source; SteamGridDB has the one game, of 2000.
    let port = rom(&h, "ps3", SSX_FILE, "SSX");
    matched_before(
        &h,
        &port,
        merged(
            on_sgdb_art("38268", "2012-02-28"),
            json!({ "description": "kept" }),
        ),
    );
    settle(&h);
    let sgdb = sgdb_with(vec![
        ssx_game("38268", Some("2000-10-26")),
        ssx_game("77", Some("1995-01-01")),
    ])
    .years(&[("38268", Ok(2000))])
    .arc();
    recheck(&h, &[&sgdb]).await;
    assert_eq!(sgdb.searches(), 1);
    assert_eq!(sgdb.fetches(), 0);
    assert_eq!(h.progress_len(), 0);
    assert_match(
        &h.game(&port).metadata,
        json!({
            "description": "kept",
            "nameMatchRules": NAME_MATCH_RULES,
            "sources": { "steamgriddb": "38268" }
        }),
    );
}

#[tokio::test]
async fn asks_again_next_start_about_a_game_steamgriddb_did_not_answer_for_and_settles_the_others_at_once(
) {
    let h = Harness::new().await;
    let ps3 = rom(&h, "ps3", SSX_FILE, "SSX");
    let other = rom(&h, "ps3", "Journey (USA).iso", "Journey");
    matched_before(&h, &ps3, on_sgdb_art("38268", "2012-02-28"));
    matched_before(&h, &other, on_sgdb_art("9", "2012-03-13"));
    settle(&h);
    let sgdb = sgdb_with(Vec::new())
        .years(&[("38268", Err("SteamGridDB: HTTP 503")), ("9", Ok(2012))])
        .arc();
    recheck(&h, &[&sgdb]).await;
    assert_eq!(match_rules(&h, &ps3), Some(4));
    assert_eq!(match_rules(&h, &other), Some(NAME_MATCH_RULES));
    h.dispose();
    let next = sgdb_with(Vec::new()).years(&[("38268", Ok(2012))]).arc();
    recheck(&h, &[&next]).await;
    assert_eq!(next.years_asked(), ["38268"]);
    assert_eq!(match_rules(&h, &ps3), Some(NAME_MATCH_RULES));
}

// Back in describe('a ROM matched with its console ...')

#[tokio::test]
async fn looks_up_again_the_hltb_times_of_a_rom_whose_short_title_hltb_lists_with_its_year_and_no_other_games(
) {
    let h = Harness::new().await;
    let ssx = rom(&h, "ps3", SSX_FILE, "SSX");
    // Short titles too, but nothing recorded says another game has their name: their times stay.
    let okami = rom(&h, "ps2", "Okami (USA).iso", "Okami");
    let mario = rom(
        &h,
        "snes",
        "Super Mario World (USA).sfc",
        "Super Mario World",
    );
    // Two library games of one title, years apart: the later one may have the older one's times.
    let prince = rom(&h, "ps3", "Prince of Persia (USA).iso", "Prince of Persia");
    let prince_old = rom(&h, "dos", "Prince of Persia.zip", "Prince of Persia");
    let zelda = zelda_rom(&h);
    h.scan(
        SourceId::Epic,
        &[epic_with(json!({ "externalId": "prey", "title": "Prey" }))],
    );
    let times = |rules: i64| {
        json!({
            "main": 5,
            "combined": false,
            "rules": rules,
            "updatedAt": "2026-01-01T00:00:00.000Z"
        })
    };
    // IGDB numbers the address of a game that shares its name with an older one.
    matched_before(
        &h,
        &ssx,
        json!({
            "releaseDate": "2012-02-28",
            "hltb": times(4),
            "links": { "website": "https://www.igdb.com/games/ssx--1" }
        }),
    );
    matched_before(
        &h,
        &okami,
        json!({
            "releaseDate": "2006-04-20",
            "hltb": times(4),
            "links": { "website": "https://www.igdb.com/games/okami" }
        }),
    );
    for (id, release_date, rules) in [
        (&mario, "1990-11-21", 4),
        (&prince, "2008-12-02", 4),
        (&prince_old, "1989-10-03", 5),
        (&zelda, "2019-09-20", 4),
    ] {
        matched_before(
            &h,
            id,
            json!({ "releaseDate": release_date, "hltb": times(rules) }),
        );
    }
    h.overwrite(
        "epic:prey",
        json!({
            "metadata": { "releaseDate": "2017-05-05", "hltb": times(4) },
            "status": "done"
        }),
    );
    let asked: Asked = Arc::default();
    let lookup = |found: Option<Value>| {
        let asked = Arc::clone(&asked);
        Extras {
            hltb_outcome: Some(hltb_outcome(move |title, year, consoles| {
                asked.lock().push((title.to_string(), year, consoles));
                (found.clone(), false)
            })),
            ..Default::default()
        }
    };
    let svc = h.create(&[], lookup(Some(json!({ "main": 8, "combined": false }))));
    svc.backfill_hltb().await.expect("done");
    let ps3 = Some(ids(&["Sony PlayStation 3"]));
    assert_eq!(
        sorted(asked.lock().clone()),
        [
            ("Prince of Persia".to_string(), Some(2008), ps3.clone()),
            ("SSX".to_string(), Some(2012), ps3)
        ]
    );
    let hltb_of = |id: &str| h.game(id).metadata.hltb;
    assert_match(
        &hltb_of(&ssx),
        json!({ "main": 8, "rules": HLTB_MATCH_RULES }),
    );
    assert_match(&hltb_of(&okami), json!({ "main": 5, "rules": 4 }));
    assert_match(&hltb_of(&mario), json!({ "main": 5, "rules": 4 }));
    assert_eq!(hltb_of(&zelda).and_then(|times| times.main), Some(5.0));
    h.dispose();
    let next = h.create(&[], lookup(None));
    next.backfill_hltb().await.expect("done");
    assert_eq!(asked.lock().len(), 2);
}
