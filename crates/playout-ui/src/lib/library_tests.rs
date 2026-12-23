use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, Platform, PlatformKind, Settings};
use serde_json::{json, Value};

use super::library::*;

/// A game with `patch` over the defaults, field by field (the TS `{ ...defaults, ...patch }`).
fn game(id: &str, patch: Value) -> Game {
    let title = patch["title"].as_str().unwrap_or(id).to_string();
    let lower = title.to_lowercase();
    let mut fields = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": title,
        "sortTitle": lower.strip_prefix("the ").unwrap_or(&lower),
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{id}") },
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

fn platforms() -> Vec<Platform> {
    let platform = |id: &str, name: &str, kind: PlatformKind, icon: &str, order: i64| Platform {
        id: id.to_string(),
        name: name.to_string(),
        short_name: None,
        kind,
        icon: icon.to_string(),
        sort_order: order,
        manufacturer: None,
        release_year: None,
    };
    vec![
        platform(
            "snes",
            "Super Nintendo",
            PlatformKind::System,
            "nintendo",
            120,
        ),
        platform("steam", "Steam", PlatformKind::Store, "steam", 10),
        platform("epic", "Epic Games", PlatformKind::Store, "epicgames", 20),
    ]
}

fn settings(show_uninstalled: bool, show_hidden: bool) -> Settings {
    let mut settings = default_settings();
    settings.library.show_uninstalled = show_uninstalled;
    settings.library.show_hidden = show_hidden;
    settings
}

fn ids(games: &[Game]) -> Vec<&str> {
    games.iter().map(|g| g.id.as_str()).collect()
}

const NOTHING: [&str; 0] = [];

// displayTitle

#[test]
fn prefers_a_non_blank_user_override() {
    let title =
        |user: Value| display_title(&game("a", json!({ "title": "Scanned", "user": user })));
    assert_eq!(title(json!({ "titleOverride": "Mine" })), "Mine");
    assert_eq!(title(json!({ "titleOverride": "   " })), "Scanned");
    assert_eq!(title(json!({})), "Scanned");
}

// hiddenGames

#[test]
fn lists_hidden_games_whatever_show_hidden_says_and_follows_show_uninstalled() {
    let games = [
        game("shown", json!({})),
        game("hidden", json!({ "hidden": true })),
        game(
            "hidden-uninstalled",
            json!({ "hidden": true, "installed": false }),
        ),
    ];
    assert_eq!(
        ids(&hidden_games(&games, Some(&default_settings()))),
        ["hidden", "hidden-uninstalled"]
    );
    assert_eq!(
        ids(&hidden_games(&games, Some(&settings(false, false)))),
        ["hidden"]
    );
}

// visibleGames

fn mixed() -> [Game; 4] {
    [
        game("installed", json!({})),
        game("uninstalled", json!({ "installed": false })),
        game("hidden", json!({ "hidden": true })),
        game(
            "hidden-uninstalled",
            json!({ "hidden": true, "installed": false }),
        ),
    ]
}

#[test]
fn shows_installed_and_uninstalled_non_hidden_games_by_default_greyed_owned_games() {
    let games = mixed();
    assert_eq!(
        ids(&visible_games(&games, Some(&default_settings()))),
        ["installed", "uninstalled"]
    );
    assert_eq!(
        ids(&visible_games(&games, None::<&Settings>)),
        ["installed", "uninstalled"]
    );
}

#[test]
fn honours_show_uninstalled_and_show_hidden() {
    let games = mixed();
    assert_eq!(
        ids(&visible_games(&games, Some(&settings(false, false)))),
        ["installed"]
    );
    assert_eq!(
        ids(&visible_games(&games, Some(&settings(true, true)))),
        ["installed", "uninstalled", "hidden", "hidden-uninstalled"]
    );
    assert_eq!(
        ids(&visible_games(&games, Some(&settings(false, true)))),
        ["installed", "hidden"]
    );
}

// recentGames

fn played() -> [Game; 4] {
    [
        game(
            "never-old",
            json!({ "addedAt": "2026-01-01T00:00:00.000Z" }),
        ),
        game(
            "played-early",
            json!({ "lastPlayed": "2026-03-01T00:00:00.000Z" }),
        ),
        game(
            "never-new",
            json!({ "addedAt": "2026-02-01T00:00:00.000Z" }),
        ),
        game(
            "played-late",
            json!({ "lastPlayed": "2026-04-01T00:00:00.000Z" }),
        ),
    ]
}

#[test]
fn orders_by_last_played_desc_then_added_at_desc() {
    assert_eq!(
        ids(&recent_games(&played(), 10)),
        ["played-late", "played-early", "never-new", "never-old"]
    );
}

/// The original also checks that the input stays as it was, which a shared borrow cannot change.
#[test]
fn limits_to_count() {
    let games = played();
    assert_eq!(
        ids(&recent_games(&games, 2)),
        ["played-late", "played-early"]
    );
    assert_eq!(ids(&recent_games(&games, 0)), NOTHING);
}

// gamesByPlatform

#[test]
fn groups_in_platform_sort_order_alphabetical_by_sort_title_only_platforms_with_games() {
    let titled = |id: &str, platform: &str, title: &str, sort_title: &str| {
        game(
            id,
            json!({ "platformId": platform, "title": title, "sortTitle": sort_title }),
        )
    };
    let games = [
        titled("z", "snes", "Zelda", "zelda"),
        titled("t", "steam", "The Witcher", "witcher"),
        titled("a", "steam", "Alan Wake", "alan wake"),
        titled("c", "snes", "Chrono Trigger", "chrono trigger"),
    ];
    let groups = games_by_platform(&games, &platforms());
    let platform_ids: Vec<&str> = groups.iter().map(|g| g.platform.id.as_str()).collect();
    assert_eq!(platform_ids, ["steam", "snes"]);
    assert_eq!(ids(&groups[0].games), ["a", "t"]);
    assert_eq!(ids(&groups[1].games), ["c", "z"]);
}

#[test]
fn makes_a_synthetic_platform_for_unknown_ids_and_appends_it() {
    let games = [
        game("x", json!({ "platformId": "mystery" })),
        game("s", json!({ "platformId": "steam" })),
    ];
    let groups = games_by_platform(&games, &platforms());
    let platform_ids: Vec<&str> = groups.iter().map(|g| g.platform.id.as_str()).collect();
    assert_eq!(platform_ids, ["steam", "mystery"]);
    assert_eq!(groups[1].platform.name, "Mystery");
}

#[test]
fn returns_no_groups_for_an_empty_library() {
    assert_eq!(games_by_platform(&[], &platforms()), []);
}

// searchGames

fn searched() -> [Game; 4] {
    [
        game("hades", json!({ "title": "Hades" })),
        game("hd2", json!({ "title": "Helldivers 2" })),
        game(
            "pokemon",
            json!({ "title": "Pokémon Rouge", "sortTitle": "pokémon rouge" }),
        ),
        game(
            "override",
            json!({ "title": "Scanned name", "user": { "titleOverride": "Override Name" } }),
        ),
    ]
}

#[test]
fn returns_nothing_for_an_empty_query() {
    let games = searched();
    assert_eq!(ids(&search_games(&games, "")), NOTHING);
    assert_eq!(ids(&search_games(&games, "   ")), NOTHING);
}

#[test]
fn matches_case_and_accent_insensitively_and_ranks_prefix_matches_first() {
    let games = searched();
    assert_eq!(ids(&search_games(&games, "pokemon")), ["pokemon"]);
    assert_eq!(ids(&search_games(&games, "H")), ["hades", "hd2"]);
    assert_eq!(ids(&search_games(&games, "divers")), ["hd2"]);
}

#[test]
fn requires_every_word_and_searches_the_override_title() {
    let games = searched();
    assert_eq!(ids(&search_games(&games, "hell 2")), ["hd2"]);
    assert_eq!(ids(&search_games(&games, "hell 3")), NOTHING);
    assert_eq!(ids(&search_games(&games, "override")), ["override"]);
    assert_eq!(ids(&search_games(&games, "scanned")), ["override"]);
}

// favoriteGames

#[test]
fn keeps_favourites_alphabetical() {
    let games = [
        game("b", json!({ "title": "Beta", "favorite": true })),
        game("n", json!({ "title": "Nope" })),
        game("a", json!({ "title": "Alpha", "favorite": true })),
    ];
    assert_eq!(ids(&favorite_games(&games)), ["a", "b"]);
}
