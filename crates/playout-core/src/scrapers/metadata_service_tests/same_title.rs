// metadata-service.test.ts: describe('same title, another year (SSX of 2000 for its 2012 reboot)').
use std::collections::HashMap;
use std::sync::Arc;

use playout_shared::types::{MediaKind, MetadataCandidate, ScraperId, SourceId};
use serde_json::json;

use super::support::*;

const COVER_2000: &str = "https://sgdb/38268/cover.png";
const COVER_2012: &str = "https://sgdb/5240/cover.png";

fn ssx_2000() -> MetadataCandidate {
    candidate(json!({
        "scraper": "steamgriddb",
        "externalId": "38268",
        "title": "SSX",
        "releaseDate": "2000-10-26"
    }))
}

fn ssx_2012() -> MetadataCandidate {
    candidate(json!({
        "scraper": "steamgriddb",
        "externalId": "5240",
        "title": "SSX",
        "releaseDate": "2012-02-28"
    }))
}

fn undated() -> MetadataCandidate {
    found(ScraperId::Steamgriddb, "38268", "SSX")
}

/// SteamGridDB answering these games; each game's cover has its id in the address.
fn sgdb_with(candidates: Vec<MetadataCandidate>) -> Arc<FakeScraper> {
    FakeScraper::new(ScraperId::Steamgriddb)
        .candidates(move |_, _| candidates.clone())
        .result(|_, c| {
            scraped(json!({
                "metadata": { "sources": { "steamgriddb": c.external_id } },
                "media": { "cover": format!("https://sgdb/{}/cover.png", c.external_id) }
            }))
        })
        .arc()
}

/// The older game first, as SteamGridDB's autocomplete answers.
fn sgdb_for() -> Arc<FakeScraper> {
    sgdb_with(vec![ssx_2000(), ssx_2012()])
}

fn igdb_of(external_id: &'static str, release_date: &'static str) -> Arc<FakeScraper> {
    FakeScraper::new(ScraperId::Igdb)
        .candidates(move |_, _| {
            vec![candidate(json!({
                "scraper": "igdb",
                "externalId": external_id,
                "title": "SSX",
                "releaseDate": release_date
            }))]
        })
        .gives(json!({ "metadata": { "releaseDate": release_date, "description": "text" } }))
        .arc()
}

fn igdb_2012() -> Arc<FakeScraper> {
    igdb_of("4179", "2012-02-28")
}

fn ssx_rom(h: &Harness, platform_id: &str) -> String {
    let file = format!("{platform_id}/SSX (USA) (En,Fr,De,Es,It).xiso.iso");
    h.scan(SourceId::Rom, &[rom_scan(&file, platform_id, "SSX")])
        .remove(0)
}

fn sgdb_only(h: &Harness) {
    h.sgdb_on(&[ScraperId::Steamgriddb]);
}

/// One run of `id` with these scrapers; the cache that took its art.
async fn run(h: &Harness, scrapers: &[&Arc<FakeScraper>], games: &[&str]) -> Arc<FakeImageCache> {
    let cache = FakeImageCache::new();
    h.create(
        scrapers,
        Extras {
            image_cache: Some(cache.clone()),
            ..Default::default()
        },
    )
    .enqueue(&ids(games), None);
    h.until_drained().await;
    cache
}

#[tokio::test]
async fn takes_the_steamgriddb_game_of_the_year_the_text_sources_gave_even_after_the_cover_lane_took_the_older_one(
) {
    let h = Harness::new().await;
    // A system whose years say nothing (a computer): the cover lane has only the source's order to go by.
    let id = ssx_rom(&h, "dos");
    sgdb_only(&h);
    h.patch_settings(|s| {
        s.scrapers.igdb.client_id = "c".to_string();
        s.scrapers.igdb.client_secret = "s".to_string();
    });
    let cache = run(&h, &[&igdb_2012(), &sgdb_for()], &[&id]).await;
    assert_eq!(h.source(&id, "steamgriddb").as_deref(), Some("5240"));
    assert_eq!(
        h.game(&id).metadata.release_date.as_deref(),
        Some("2012-02-28")
    );
    // The cover lane's first pick (no year yet) was replaced by the 2012 game's cover.
    assert_eq!(cache.covers(), [COVER_2000, COVER_2012]);
}

#[tokio::test]
async fn takes_the_game_of_the_console_the_rom_is_on_from_the_start_no_older_games_cover_first_no_year_needed(
) {
    let h = Harness::new().await;
    let platforms = ["xbox360", "ps3", "ps2"];
    h.scan(
        SourceId::Rom,
        &platforms.map(|p| rom_scan(&format!("{p}/SSX (USA).iso"), p, "SSX")),
    );
    let [xbox360, ps3, ps2] = platforms.map(|p| {
        let games = h.library.games();
        let game = games.iter().find(|g| g.platform_id == p);
        game.expect("the ROM").id.clone()
    });
    sgdb_only(&h);
    // No text source at all: nothing ever gives these games a year.
    let cache = run(&h, &[&sgdb_for()], &[&xbox360, &ps3, &ps2]).await;
    // One cover each, from the game of its console's years.
    let covers: Vec<(String, String)> = cache
        .imports
        .lock()
        .iter()
        .filter(|i| i.kind == MediaKind::Cover)
        .map(|i| (i.game_id.clone(), i.url.clone()))
        .collect();
    assert_eq!(covers.len(), 3);
    assert_eq!(
        covers.into_iter().collect::<HashMap<_, _>>(),
        HashMap::from([
            (xbox360, COVER_2012.to_string()),
            (ps3, COVER_2012.to_string()),
            (ps2, COVER_2000.to_string())
        ])
    );
}

// it.each: 'takes the 2012 game for a ps3 ROM when SteamGridDB's first same-named game has no date (%s)'

async fn takes_the_2012_game_for_a_ps3_rom(with_text: bool) {
    let h = Harness::new().await;
    let id = ssx_rom(&h, "ps3");
    sgdb_only(&h);
    let sgdb = sgdb_with(vec![undated(), ssx_2012()]);
    let igdb = igdb_2012();
    let scrapers = if with_text {
        vec![&igdb, &sgdb]
    } else {
        vec![&sgdb]
    };
    let cache = run(&h, &scrapers, &[&id]).await;
    assert_eq!(cache.urls(), [COVER_2012]);
    assert!(sgdb.fetched_ids().iter().all(|id| id == "5240"));
}

#[tokio::test]
async fn takes_the_2012_game_for_a_ps3_rom_when_steamgriddbs_first_same_named_game_has_no_date_with_a_text_source(
) {
    takes_the_2012_game_for_a_ps3_rom(true).await;
}

#[tokio::test]
async fn takes_the_2012_game_for_a_ps3_rom_when_steamgriddbs_first_same_named_game_has_no_date_without_one(
) {
    takes_the_2012_game_for_a_ps3_rom(false).await;
}

#[tokio::test]
async fn replaces_an_undated_match_the_year_speaks_against() {
    let h = Harness::new().await;
    sgdb_only(&h);
    // A system without console years: the cover lane takes the undated first; the text year then says 2012.
    let id = ssx_rom(&h, "dos");
    let sgdb = sgdb_with(vec![undated(), ssx_2012()]);
    let cache = run(&h, &[&igdb_2012(), &sgdb], &[&id]).await;
    assert_eq!(h.source(&id, "steamgriddb").as_deref(), Some("5240"));
    assert_eq!(cache.covers(), [COVER_2000, COVER_2012]);
    assert_eq!(sgdb.searches(), 2);
}

#[tokio::test]
async fn does_not_search_again_for_an_undated_match_that_had_no_same_titled_rival() {
    let h = Harness::new().await;
    sgdb_only(&h);
    let id = ssx_rom(&h, "dos");
    let tricky = MetadataCandidate {
        external_id: "7".to_string(),
        title: "SSX Tricky".to_string(),
        ..ssx_2012()
    };
    let sgdb = sgdb_with(vec![undated(), tricky]);
    let cache = run(&h, &[&igdb_2012(), &sgdb], &[&id]).await;
    assert_eq!(sgdb.searches(), 1);
    assert_eq!(cache.urls(), [COVER_2000]);
}

#[tokio::test]
async fn for_a_ps2_rom_with_the_newer_game_listed_first_and_no_text_source_the_sources_first_both_are_in_the_consoles_years(
) {
    let h = Harness::new().await;
    sgdb_only(&h);
    let id = ssx_rom(&h, "ps2");
    let cache = run(&h, &[&sgdb_with(vec![ssx_2012(), ssx_2000()])], &[&id]).await;
    // The limit of the console's years: the PlayStation 2 had new games until 2013.
    assert_eq!(cache.urls(), [COVER_2012]);
}

#[tokio::test]
async fn for_a_ps2_rom_with_the_newer_game_listed_first_the_game_of_2000_once_a_text_source_gives_the_year(
) {
    let h = Harness::new().await;
    let igdb_2000 = igdb_of("4175", "2000-10-26");
    sgdb_only(&h);
    let id = ssx_rom(&h, "ps2");
    let sgdb = sgdb_with(vec![ssx_2012(), ssx_2000()]);
    let cache = run(&h, &[&igdb_2000, &sgdb], &[&id]).await;
    assert_eq!(h.source(&id, "steamgriddb").as_deref(), Some("38268"));
    assert_eq!(cache.covers().last().map(String::as_str), Some(COVER_2000));
}

#[tokio::test]
async fn leaves_a_store_game_of_that_name_to_the_sources_order_no_console_to_go_by() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Epic,
        &[epic_with(json!({ "externalId": "ssx", "title": "SSX" }))],
    );
    sgdb_only(&h);
    let cache = run(&h, &[&sgdb_for()], &["epic:ssx"]).await;
    assert_eq!(cache.urls(), [COVER_2000]);
}
