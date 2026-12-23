//! The port of similarGames.test.ts.

use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, RemoteLibrary};
use serde_json::{json, Value};

use super::similar_games::{
    developer_key, facts_of, platform_group_of, similar_games, similar_pool, similarity,
    title_words, SimilarGame,
};

fn game(id: &str, meta: Value, patch: Value) -> Game {
    let title = patch["title"].as_str().unwrap_or(id).to_string();
    let mut value = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": title,
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": meta,
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Some(fields), Value::Object(patch)) = (value.as_object_mut(), patch) {
        fields.extend(patch);
    }
    serde_json::from_value(value).expect("a game")
}

fn titled(id: &str, title: &str) -> Game {
    game(id, json!({}), json!({ "title": title }))
}

fn score(n: i64) -> Value {
    json!({ "source": "steam", "score": n })
}

fn factorio() -> Game {
    game(
        "Factorio",
        json!({
            "genres": ["Simulation", "Strategy"],
            "developers": ["Wube Software LTD."],
            "reviewScore": score(98),
            "hltb": { "main": 53.3 }
        }),
        json!({}),
    )
}

fn similar(target: &Game, pool: &[Game]) -> Vec<SimilarGame> {
    similar_games(target, pool, None)
}

fn ids(list: &[SimilarGame]) -> Vec<&str> {
    list.iter().map(|s| s.game.id.as_str()).collect()
}

fn found(game: &Game, percent: u32) -> SimilarGame {
    SimilarGame {
        game: game.clone(),
        percent,
    }
}

// --- similar_games -----------------------------------------------------------------------------------------------

#[test]
fn ranks_by_genres_and_tags_developer_title_review_score_and_how_long_to_beat_most_similar_first() {
    let twin = game(
        "Twin",
        json!({
            "genres": ["Strategy", "Simulation"],
            "developers": ["Wube Software"],
            "reviewScore": score(98),
            "hltb": { "main": 53.3 }
        }),
        json!({ "title": "Factorio 2" }),
    );
    let close = game(
        "Close",
        json!({
            "genres": ["Simulation", "Strategy"],
            "developers": ["Other"],
            "reviewScore": score(90),
            "hltb": { "main": 40 }
        }),
        json!({}),
    );
    let far = game(
        "Far",
        json!({
            "genres": ["Strategy", "Shooter", "Action"],
            "developers": ["Other"],
            "reviewScore": score(60),
            "hltb": { "main": 10 }
        }),
        json!({}),
    );
    let unrelated = game(
        "Unrelated",
        json!({
            "genres": ["Racing"],
            "developers": ["Someone"],
            "reviewScore": score(98),
            "hltb": { "main": 53.3 }
        }),
        json!({}),
    );
    let list = similar(&factorio(), &[far, unrelated, close, twin, factorio()]);
    assert_eq!(ids(&list), ["Twin", "Close", "Far"]);
    assert_eq!(list[0].percent, 100);
    // Genres alike (0.25), another developer (0 of 0.2), no title word shared (0 of 0.25), 8 points apart
    // (0.05 x 0.84), 40 of 53.3 hours (0.1 x 0.75), both PC games (0.1); no publisher known: out of 0.95.
    let close: f64 = (0.25 + 0.042 + 0.075 + 0.1) / 0.95 * 100.0;
    assert_eq!(list[1].percent, close.round() as u32);
    assert!(list[2].percent < list[1].percent);
}

#[test]
fn counts_only_what_both_games_know_and_the_same_developer_alone_makes_a_candidate() {
    let same_dev = game(
        "Space Age",
        json!({ "developers": ["Wube Software, Ltd."] }),
        json!({}),
    );
    // Genres (only Factorio has some: 0 of 0.25), the developer (0.2), the title (0 of 0.25), the platform (0.1):
    // 0.3 / 0.8.
    let list = similar(&factorio(), std::slice::from_ref(&same_dev));
    assert_eq!(list, [found(&same_dev, 38)]);
}

#[test]
fn leaves_out_copies_of_the_game_itself_and_keeps_at_most_ten() {
    let mut pool = vec![game(
        "epic:factorio",
        json!({ "genres": ["Simulation", "Strategy"] }),
        json!({ "title": "Factorio" }),
    )];
    pool.extend((0..15).map(|i| {
        game(
            &format!("g{i}"),
            json!({ "genres": ["Strategy"], "hltb": { "main": 10 + i } }),
            json!({}),
        )
    }));
    let list = similar(&factorio(), &pool);
    assert_eq!(list.len(), 10);
    assert!(!ids(&list).contains(&"epic:factorio"));
    // The longest (closest to 53 hours) first.
    assert_eq!(list[0].game.id, "g14");
}

#[test]
fn finds_none_in_a_library_without_a_game_that_shares_anything() {
    let racer = game("Racer", json!({ "genres": ["Racing"] }), json!({}));
    assert_eq!(similar(&factorio(), &[racer]), []);
    assert_eq!(
        similar(&game("Bare", json!({}), json!({})), &[factorio()]),
        []
    );
    assert_eq!(similar(&factorio(), &[]), []);
}

#[test]
fn shows_100_percent_only_for_games_alike_in_everything_compared() {
    let near = game(
        "Near",
        json!({
            "genres": ["Simulation", "Strategy"],
            "developers": ["Wube Software"],
            "reviewScore": score(97),
            "hltb": { "main": 53.3 }
        }),
        json!({ "title": "Factorio 2" }),
    );
    assert_eq!(similar(&factorio(), &[near])[0].percent, 99);
}

#[test]
fn counts_genres_and_tags_as_the_tags_in_common_out_of_all_the_tags_of_both_3_of_5_is_3_5_of_their_25_percent(
) {
    let a = game(
        "alpha",
        json!({ "genres": ["RTS", "Base Building", "Strategy", "3D"] }),
        json!({ "title": "Alpha" }),
    );
    let beta = |patch: Value| {
        game(
            "beta",
            json!({ "genres": ["RTS", "Base Building", "Strategy", "Shooter"] }),
            patch,
        )
    };
    let b = beta(json!({ "title": "Beta" }));
    // RTS, Base Building and Strategy in common, 3D and Shooter not: 0.25 x 3/5 = 0.15; with the title (0 of 0.25)
    // and the platform (both PC, 0.1): 0.25 of the 0.6 compared.
    assert_eq!(similar(&a, std::slice::from_ref(&b)), [found(&b, 42)]);
    // On different platforms the Genres & Tags share stays 3/5: 0.15 of 0.6.
    let on_ps2 = beta(json!({ "title": "Beta", "source": "rom", "platformId": "ps2" }));
    assert_eq!(
        similar(&a, std::slice::from_ref(&on_ps2)),
        [found(&on_ps2, 25)]
    );
}

#[test]
fn compares_genres_the_library_filter_does_not_list_by_name() {
    let fighter = |id: &str, developer: &str| {
        game(
            id,
            json!({ "genres": ["Fighting"], "developers": [developer] }),
            json!({ "source": "rom" }),
        )
    };
    let list = similar(&fighter("sf2", "Capcom"), &[fighter("tekken", "Namco")]);
    assert_eq!(ids(&list), ["tekken"]);
    // Genres alike (0.25), another developer (0 of 0.2), no title word shared (0 of 0.25), both in the steam ROM
    // folder (PC, 0.1): 0.35 / 0.8.
    assert_eq!(list[0].percent, 44);
}

#[test]
fn tells_copies_of_a_non_latin_title_by_their_letters() {
    let action = |id: &str, title: &str| {
        game(
            id,
            json!({ "genres": ["Action"] }),
            json!({ "title": title }),
        )
    };
    let list = similar(&action("a", "大神"), &[action("b", "ゼルダの伝説")]);
    assert_eq!(ids(&list), ["b"]);
}

#[test]
fn counts_the_publisher_and_a_shared_publisher_alone_makes_a_candidate() {
    let ea = |id: &str, genre: &str| {
        game(
            id,
            json!({
                "genres": [genre],
                "publishers": ["Electronic Arts Inc."],
                "developers": [id]
            }),
            json!({}),
        )
    };
    let list = similar(
        &ea("fifa", "Sports"),
        &[ea("mass", "RPG"), ea("madden", "Sports")],
    );
    assert_eq!(ids(&list), ["madden", "mass"]);
    // Mass Effect: other genres (0 of 0.25), developer (0 of 0.2), publisher (0.05), title (0 of 0.25), platform
    // (0.1): 0.15 / 0.85.
    assert_eq!(list[1].percent, 18);
}

#[test]
fn counts_a_series_by_its_title_words_sequels_and_editions_alike() {
    let by = |id: &str, genre: &str, developer: &str, title: &str| {
        game(
            id,
            json!({ "genres": [genre], "developers": [developer] }),
            json!({ "title": title }),
        )
    };
    let ds = by("ds", "RPG", "FromSoftware", "Dark Souls");
    let ds3 = by("ds3", "Action", "Other", "DARK SOULS III: Deluxe Edition");
    let other = by("other", "Action", "Other", "Sekiro");
    // Nothing else shared: the title alone makes Dark Souls III a candidate, Sekiro is not one.
    let list = similar(&ds, &[other, ds3]);
    assert_eq!(ids(&list), ["ds3"]);
    // Title (0.25) and platform (0.1) out of genres 0.25, developer 0.2, title 0.25 and platform 0.1: 0.35 / 0.8.
    assert_eq!(list[0].percent, 44);
}

#[test]
fn takes_a_title_as_a_series_only_when_the_whole_shorter_title_is_shared_and_no_100_percent_from_a_title_alone(
) {
    let portal = titled("portal", "Portal");
    let knights = titled("knights", "Portal Knights");
    let sequel = titled("sequel", "Portal 2");
    // Portal 2: the same words and platform, but compared on those only (0.35 of the weight): 99% at most. Portal
    // Knights, only the same first word: title 0.25 + ((1 + 1/2) / 2) / 2 = 0.625, platform 1: (0.156 + 0.1) / 0.35.
    assert_eq!(
        similar(&portal, &[knights.clone(), sequel.clone()]),
        [found(&sequel, 99), found(&knights, 73)]
    );
    // Everyday words make no series.
    let takes = titled("takes", "It Takes Two");
    assert_eq!(similar(&takes, &[titled("lurks", "It Lurks Below")]), []);
    assert_eq!(similar(&takes, &[titled("two", "Two Point Hospital")]), []);
}

#[test]
fn matches_sequels_by_their_title_ssx_2012_and_ssx_3_and_sequels_with_their_own_subtitles() {
    let t = |id: &str, title: &str| {
        game(
            id,
            json!({ "genres": ["Sports"] }),
            json!({ "title": title }),
        )
    };
    // The year and the number are left out: the same title words (100%). SSX Tricky, the same first word: genres
    // (0.25), title 0.25 x (0.25 + ((1 + 1/2) / 2) / 2) and platform (0.1), out of 0.6.
    let list = similar(
        &t("ssx", "SSX (2012)"),
        &[t("tricky", "SSX Tricky"), t("ssx3", "SSX 3")],
    );
    assert_eq!(ids(&list), ["ssx3", "tricky"]);
    assert_eq!((list[0].percent, list[1].percent), (100, 84));
    // A shared series name of two words or more counts more than a first word alone.
    let gta3 = titled("gta3", "Grand Theft Auto III");
    let vice = titled("vice", "Grand Theft Auto: Vice City");
    let grandia = titled("grandia", "Grandia");
    let grand_old = titled("grandold", "Grand Ages: Rome");
    assert_eq!(
        ids(&similar(&gta3, &[grand_old, grandia, vice])),
        ["vice", "grandold"]
    );
    // Sequels with different subtitles, and series with two-letter names, are one series.
    let ds2 = titled("ds2", "Dark Souls II: Scholar of the First Sin");
    let ds3 = titled("ds3", "DARK SOULS III: Ashes of Ariandel");
    assert_eq!(ids(&similar(&ds2, &[ds3])), ["ds3"]);
    let mcc = titled("mcc", "Halo: The Master Chief Collection");
    assert_eq!(similar(&mcc, &[titled("inf", "Halo Infinite")]).len(), 1);
    assert_eq!(
        similar(&titled("ys1", "Ys I"), &[titled("ys8", "Ys VIII")]).len(),
        1
    );
    // Different series: no match by title.
    let sekiro = titled("sekiro", "Sekiro: Shadows Die Twice");
    assert_eq!(similar(&ds2, &[sekiro]), []);
}

#[test]
fn ranks_games_that_share_every_genre_above_a_game_that_only_starts_with_the_same_everyday_word() {
    let on = |id: &str, title: &str, genres: Value, review: i64, hours: i64| {
        game(
            id,
            json!({
                "genres": genres,
                "reviewScore": score(review),
                "hltb": { "main": hours }
            }),
            json!({ "title": title }),
        )
    };
    let horror = json!(["Action", "Horror", "Shooter"]);
    let dead_space = on("ds", "Dead Space", horror.clone(), 89, 12);
    let dead_cells = on(
        "cells",
        "Dead Cells",
        json!(["Action", "Indie", "Platformer"]),
        96,
        18,
    );
    let callisto = on("callisto", "The Callisto Protocol", horror, 70, 12);
    assert_eq!(
        ids(&similar(&dead_space, &[dead_cells, callisto])),
        ["callisto", "cells"]
    );
    // A word inside another title is no series: only the share of their words in common, and no candidate by it.
    let control = titled("control", "Control");
    assert_eq!(similar(&control, &[titled("mind", "Mind Control")]), []);
}

#[test]
fn reads_the_words_that_name_a_game_from_its_title() {
    let words = |title: &str| title_words(title).into_iter().collect::<Vec<String>>();
    assert_eq!(
        words("DARK SOULS™ III: The Fire Fades Edition"),
        ["dark", "souls", "fire", "fades"]
    );
    assert_eq!(words("Final Fantasy VII Remake"), ["final", "fantasy"]);
    assert_eq!(words("Pokémon Crystal"), ["pokemon", "crystal"]);
    assert_eq!(words("2048"), Vec::<String>::new());
    // Kana and Indic letters keep their marks (one word each, not fragments).
    assert_eq!(words("ドラゴンクエスト"), ["ドラゴンクエスト"]);
    assert_eq!(words("तेरा नाम"), ["तेरा", "नाम"]);
}

#[test]
fn groups_platforms_alike_machines_match_the_rest_are_left_out() {
    let on = |source: &str, platform_id: &str| {
        platform_group_of(&game(
            "x",
            json!({}),
            json!({ "source": source, "platformId": platform_id }),
        ))
    };
    // Every store's game is PC, and so are the Windows ROM folders.
    assert_eq!(on("steam", "steam"), Some("pc"));
    assert_eq!(on("gog", "gog"), Some("pc"));
    assert_eq!(on("xbox", "xbox-pc"), Some("pc"));
    assert_eq!(on("manual", "pc"), Some("pc"));
    assert_eq!(on("rom", "windows"), Some("pc"));
    // A recompilation of a Windows game (platform 'pc') is a PC game, not a DOS one.
    assert_eq!(on("rom", "pc"), Some("pc"));
    let same = |x: &str, y: &str| on("rom", x).is_some() && on("rom", x) == on("rom", y);
    for (x, y) in [
        ("ps2", "gc"),
        ("xbox", "psp"),
        ("gba", "n3ds"),
        ("ps3", "switch"),
        ("switch2", "ps5"),
        ("psx", "dreamcast"),
        ("snes", "genesis"),
        ("megadrivejp", "nes"),
        ("neogeocd", "amigacd32"),
        ("pcengine", "dos"),
    ] {
        assert!(same(x, y), "{x} and {y}");
    }
    assert!(!same("ps2", "ps3"));
    // The original Xbox (a ROM) is not the Xbox app's PC games; DOS is not PC.
    assert_ne!(on("rom", "xbox"), Some("pc"));
    assert_ne!(on("rom", "dos"), Some("pc"));
    // Systems no group lists: no platform, left out of the comparison.
    assert_eq!(on("rom", "atari2600"), None);
    assert_eq!(on("rom", "psvita"), None);
}

#[test]
fn compares_developers_without_punctuation_and_company_suffixes() {
    assert_eq!(
        developer_key("Wube Software LTD."),
        developer_key("Wube Software")
    );
    assert_eq!(developer_key("Valve Corporation"), "valve");
    assert_eq!(developer_key("FromSoftware, Inc."), "fromsoftware");
}

/// Added with the port: the parts similarGames is made of, used on their own.
#[test]
fn answers_how_alike_two_games_are_and_keeps_to_a_limit() {
    let (a, b) = (titled("portal", "Portal"), titled("sequel", "Portal 2"));
    let alike = similarity(&facts_of(&a), &facts_of(&b)).expect("one series");
    assert!((alike.score - 1.0).abs() < 1e-9);
    assert!((alike.compared - 0.35).abs() < 1e-9);
    let other = facts_of(&titled("sekiro", "Sekiro"));
    assert_eq!(similarity(&facts_of(&a), &other), None);
    let pool = [b, titled("knights", "Portal Knights")];
    assert_eq!(ids(&similar_games(&a, &pool, Some(1))), ["sequel"]);
}

// --- similar_pool ------------------------------------------------------------------------------------------------

#[test]
fn takes_a_paired_hosts_games_too_so_each_of_two_games_finds_the_other_ssx_2012_here_ssx_3_on_the_host(
) {
    let meta = |review: i64, hltb: i64| {
        json!({
            "genres": ["Racing", "Sport"],
            "developers": ["EA Canada"],
            "publishers": ["EA Sports"],
            "reviewScore": { "source": "igdb", "score": review },
            "hltb": { "main": hltb }
        })
    };
    let ssx2012 = game(
        "rom:xbox360:ssx",
        meta(80, 8),
        json!({ "title": "SSX", "source": "rom", "platformId": "xbox360" }),
    );
    let on_host = |id: &str, platform_id: &str, review: i64| {
        game(
            id,
            meta(review, 10),
            json!({
                "title": "SSX 3",
                "source": "rom",
                "platformId": platform_id,
                "installed": false,
                "remote": {
                    "hostId": "h1",
                    "hostName": "Living Room PC",
                    "hostGameId": "rom:ps2/ssx3",
                    "streamable": false,
                    "downloadable": true
                }
            }),
        )
    };
    let ssx3 = on_host("remote:h1:rom:ps2/ssx3", "ps2", 92);
    let library = |games: Vec<Game>| RemoteLibrary {
        games,
        updated_at: "2026-11-24T00:00:00.000Z".to_string(),
        ..Default::default()
    };
    let here = std::slice::from_ref(&ssx2012);
    let remote = library(vec![ssx3.clone()]);
    let settings = default_settings();
    let pool = similar_pool(here, Some(&settings), Some(&remote));
    let there = similar(&ssx2012, &pool);
    let back = similar(&ssx3, &pool);
    assert_eq!(ids(&there), [ssx3.id.as_str()]);
    assert_eq!(ids(&back), [ssx2012.id.as_str()]);
    // The same score both ways.
    assert_eq!(there[0].percent, back[0].percent);
    // The host's copies of one game on other systems are one row (the best-scoring one).
    let ssx3_xbox = on_host("remote:h1:rom:xbox/ssx3", "xbox", 60);
    let both = library(vec![ssx3_xbox, ssx3.clone()]);
    let pool = similar_pool(here, Some(&settings), Some(&both));
    assert_eq!(ids(&similar(&ssx2012, &pool)), [ssx3.id.as_str()]);
    // Hidden by Settings > Streaming: the host's games are not in the pool.
    let mut off = default_settings();
    off.streaming.show_host_games = false;
    let pool = similar_pool(here, Some(&off), Some(&remote));
    let shown: Vec<&str> = pool.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(shown, [ssx2012.id.as_str()]);
}
