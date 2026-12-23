//! The port of steamTags.test.ts.

use std::collections::HashSet;

use playout_shared::types::{Game, GameMetadata};
use serde_json::{json, Value};

use super::platforms::locale_compare;
use super::steam_tags::{
    detail_chips, detail_tags, genre_filter_for, genre_filter_ids_of, has_tag_filter,
    library_tag_filters, steam_tags_of, tag_filter_for, tag_filter_key, tag_filter_label,
    TagFilter, TAG_FILTERS,
};

fn meta(value: Value) -> GameMetadata {
    serde_json::from_value(value).expect("metadata")
}

fn game(source: &str, metadata: Value) -> Game {
    serde_json::from_value(json!({
        "id": format!("{source}:1"),
        "source": source,
        "externalId": "1",
        "platformId": source,
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": metadata,
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a game")
}

fn has(game: &Game, ids: &[&str]) -> bool {
    let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    has_tag_filter(game, &ids)
}

fn labels_of(filters: &[TagFilter]) -> Vec<String> {
    filters.iter().map(TagFilter::label).collect()
}

fn ids_of(game: &Game) -> Vec<String> {
    genre_filter_ids_of(game).into_iter().collect()
}

// --- detail_tags -------------------------------------------------------------------------------------------------

#[test]
fn shows_the_strongest_tags_without_the_genre_already_on_the_page() {
    let meta = meta(json!({
        "genres": ["Action"],
        "steamTags": { "tags": ["action", "Roguelike", "Indie", "Hack and Slash", "Mythology", "RPG"] }
    }));
    assert_eq!(
        detail_tags(&meta, None, None),
        ["Roguelike", "Indie", "Hack and Slash", "Mythology"]
    );
    assert_eq!(detail_tags(&meta, Some(2), None), ["Roguelike", "Indie"]);
}

#[test]
fn shows_nothing_before_the_tags_are_read_or_after_a_miss() {
    let unread = meta(json!({ "genres": ["Action"] }));
    assert_eq!(detail_tags(&unread, None, None), Vec::<String>::new());
    let missed = meta(json!({ "steamTags": { "tags": [], "missedAt": "x" } }));
    assert_eq!(steam_tags_of(&missed), Vec::<String>::new());
}

// --- detail_chips ------------------------------------------------------------------------------------------------

fn chips(game: &Game, tag_count: Option<usize>) -> Vec<String> {
    detail_chips(game, tag_count)
        .iter()
        .map(|c| format!("{}:{}", c.kind.as_str(), c.label))
        .collect()
}

#[test]
fn shows_every_genre_of_a_game_without_steam_tags_a_rom_found_by_filters_genre_puzzle() {
    // The user's record: "Professor Layton and the Last Specter" (nds).
    let genres = json!(["Point-and-click", "Puzzle", "Visual Novel"]);
    let layton = game(
        "rom",
        json!({
            "genres": genres,
            "launchboxGenres": {
                "genres": ["Adventure", "Puzzle"],
                "launchboxId": 10664,
                "updatedAt": "x"
            }
        }),
    );
    assert_eq!(chips(&layton, None), ["genre:Adventure", "genre:Puzzle"]);
    // Every chip shown is a way the game is found, and Puzzle is one of them.
    assert!(has(&layton, &["puzzle"]));
    // Before LaunchBox has answered: the scraped genres.
    assert_eq!(
        chips(&game("rom", json!({ "genres": genres })), None),
        [
            "genre:Point-and-click",
            "genre:Puzzle",
            "genre:Visual Novel"
        ]
    );
}

#[test]
fn keeps_one_line_and_puts_what_filters_genre_finds_the_game_by_first() {
    let hades = game(
        "steam",
        json!({
            "genres": ["Action", "Indie", "RPG"],
            "steamTags": {
                "tags": ["action", "Roguelike", "Indie", "Hack and Slash", "Mythology", "RPG"]
            }
        }),
    );
    // Its second Filters > Genre genre (RPG) and its strongest tags; "Indie" the genre is no choice.
    assert_eq!(
        chips(&hades, None),
        [
            "genre:Action",
            "genre:RPG",
            "tag:Roguelike",
            "tag:Indie",
            "tag:Hack and Slash"
        ]
    );
    // Narrower canvases: fewer chips, a tag always among them.
    assert_eq!(
        chips(&hades, Some(2)),
        ["genre:Action", "genre:RPG", "tag:Roguelike"]
    );
    assert_eq!(chips(&hades, Some(0)), ["genre:Action"]);
    // A Steam game found by Filters > Genre > Puzzle through its genre alone says so.
    let walking = game(
        "steam",
        json!({
            "genres": ["Adventure", "Indie", "Puzzle"],
            "steamTags": {
                "tags": ["Atmospheric", "Story Rich", "Walking Simulator", "Exploration", "Mystery"]
            }
        }),
    );
    assert_eq!(
        chips(&walking, None),
        [
            "genre:Adventure",
            "genre:Puzzle",
            "tag:Atmospheric",
            "tag:Story Rich",
            "tag:Walking Simulator"
        ]
    );
    // Many genres and many tags: genres do not take every place.
    let many = game(
        "steam",
        json!({
            "genres": ["Action", "Adventure", "RPG", "Simulation", "Strategy", "Indie"],
            "steamTags": { "tags": ["Open World", "Survival", "Crafting", "Sandbox", "Building"] }
        }),
    );
    assert_eq!(
        chips(&many, None),
        [
            "genre:Action",
            "genre:Adventure",
            "genre:RPG",
            "tag:Open World",
            "tag:Survival"
        ]
    );
    // Few tags: the other genres take the room, in the game's own order, nothing twice.
    let few = game(
        "steam",
        json!({
            "genres": ["Adventure", "Puzzle", "Strategy", "Simulation", "Casual", "Racing"],
            "steamTags": { "tags": ["Puzzle", "Cozy"] }
        }),
    );
    assert_eq!(
        chips(&few, None),
        [
            "genre:Adventure",
            "genre:Puzzle",
            "genre:Strategy",
            "genre:Simulation",
            "tag:Cozy"
        ]
    );
}

#[test]
fn drops_genres_that_are_no_filters_genre_choice_before_ones_that_are_when_not_all_fit() {
    // LaunchBox lists genres alphabetically: Puzzle and Shooter must not be the ones lost.
    let rom = game(
        "rom",
        json!({
            "launchboxGenres": {
                "genres": [
                    "Action",
                    "Adventure",
                    "Beat 'em Up",
                    "Fighting",
                    "Platform",
                    "Puzzle",
                    "Shooter"
                ],
                "launchboxId": 1,
                "updatedAt": "x"
            }
        }),
    );
    let shown: Vec<String> = detail_chips(&rom, None)
        .into_iter()
        .map(|c| c.label)
        .collect();
    assert_eq!(shown.len(), 5);
    for wanted in ["Action", "Adventure", "Puzzle", "Shooter"] {
        assert!(shown.iter().any(|label| label == wanted), "{wanted}");
    }
    // In the game's own order.
    let mut sorted = shown.clone();
    sorted.sort_by(|a, b| locale_compare(a, b));
    assert_eq!(shown, sorted);
    // Room kept for tags that then only repeat genres goes to a genre that is a choice first ("Simulation", not
    // "Indie").
    let repeats = game(
        "steam",
        json!({
            "genres": ["Action", "Adventure", "Indie", "RPG", "Strategy", "Simulation"],
            "steamTags": { "tags": ["Action", "Adventure"] }
        }),
    );
    assert_eq!(
        chips(&repeats, None),
        [
            "genre:Action",
            "genre:Adventure",
            "genre:RPG",
            "genre:Strategy",
            "genre:Simulation"
        ]
    );
    // With room to spare, the genres that are no choice show too.
    let small = game("rom", json!({ "genres": ["Indie", "Puzzle", "Strategy"] }));
    assert_eq!(
        chips(&small, None),
        ["genre:Indie", "genre:Puzzle", "genre:Strategy"]
    );
}

#[test]
fn does_not_show_one_filters_genre_choice_under_two_names() {
    let game = game(
        "gog",
        json!({
            "genres": ["Role-playing (RPG)", "RPG", " ", "role-playing (rpg)", "Adventure"],
            "steamTags": { "tags": ["RPG", "Story Rich"] }
        }),
    );
    assert_eq!(
        chips(&game, None),
        [
            "genre:Role-playing (RPG)",
            "genre:Adventure",
            "tag:Story Rich"
        ]
    );
}

#[test]
fn shows_tags_alone_for_a_game_without_a_genre_and_nothing_for_one_with_neither() {
    let tagged = game(
        "steam",
        json!({ "steamTags": { "tags": ["Roguelike", "Indie"] } }),
    );
    assert_eq!(chips(&tagged, None), ["tag:Roguelike", "tag:Indie"]);
    assert_eq!(chips(&game("rom", json!({})), None), Vec::<String>::new());
}

// --- Filters > Tags ----------------------------------------------------------------------------------------------

#[test]
fn offers_only_the_chosen_tags_in_steams_spelling_once_each() {
    let labels = labels_of(&TAG_FILTERS);
    let each: HashSet<&String> = labels.iter().collect();
    assert_eq!(each.len(), labels.len());
    assert!(labels.iter().any(|l| l == "Choose Your Own Adventure"));
    assert!(!labels.iter().any(|l| l == "Indie"));
    let science = TAG_FILTERS
        .iter()
        .find(|t| t.label() == "Science Fiction")
        .expect("a choice");
    assert_eq!(science.steam_tags, ["Sci-fi"]);
}

#[test]
fn matches_a_game_with_any_picked_tag_case_insensitively() {
    let tagged = game(
        "steam",
        json!({ "steamTags": { "tags": ["Roguelike", "sci-fi"] } }),
    );
    assert!(has(&tagged, &["science fiction"]));
    assert!(has(&tagged, &["horror", "roguelike"]));
    assert!(!has(&tagged, &["horror"]));
    assert!(!has(&game("steam", json!({})), &["roguelike"]));
}

#[test]
fn lists_the_choices_some_game_has() {
    let games = [
        game(
            "steam",
            json!({ "steamTags": { "tags": ["Horror", "Indie"] } }),
        ),
        game("steam", json!({ "steamTags": { "tags": ["Sci-fi"] } })),
        game("steam", json!({})),
    ];
    assert_eq!(
        labels_of(&library_tag_filters(&games)),
        ["Horror", "Science Fiction"]
    );
    assert_eq!(tag_filter_label("science fiction"), "Science Fiction");
}

// tag_filter_label builds its keys (lib.tags.<name in camelCase>), which the locales check cannot see: every choice
// needs its English label, and English reads as the name the choice is matched by.
#[test]
fn has_an_english_label_for_every_choice_the_same_as_its_name() {
    // Four choices show a longer name than the tag they cover (the owner's names); the rest read as their name.
    let renamed = |name: &'static str| match name {
        "FPS" => "1st-Person Shooter",
        "JRPG" => "Japan Role Playing Game",
        "RPG" => "Role Playing Game (RPG)",
        "RTS" => "Real Time Strategy (RTS)",
        _ => name,
    };
    for filter in TAG_FILTERS.iter() {
        assert_eq!(filter.label(), renamed(filter.name));
    }
    assert_eq!(tag_filter_key("Point & Click"), "pointClick");
    assert_eq!(tag_filter_key("2D"), "2d");
}

// --- tag_filter_for ----------------------------------------------------------------------------------------------

#[test]
fn finds_the_filters_tags_choice_of_a_game_pages_tag_or_none() {
    assert_eq!(
        tag_filter_for("sci-fi").map(|f| f.id.as_str()),
        Some("science fiction")
    );
    assert_eq!(
        tag_filter_for("Psychological Horror").map(TagFilter::label),
        Some("Psychological Horror".to_string())
    );
    assert_eq!(tag_filter_for("Survival Horror"), None);
}

#[test]
fn counts_a_games_genres_as_the_choice_of_the_same_name_or_one_of_its_other_spellings() {
    let rpg = game("gog", json!({ "genres": ["Role-playing (RPG)", "Indie"] }));
    assert!(has(&rpg, &["rpg"]));
    assert_eq!(ids_of(&rpg), ["rpg"]);
    for (genre, label) in [
        ("Free To Play", "Free to Play"),
        ("Sport", "Sports"),
        ("Simulator", "Simulation"),
        ("Flight Simulator", "Flight"),
        ("Platform", "Platformer"),
        ("Vehicle Simulation", "Driving"),
        ("Real Time Strategy (RTS)", "Real Time Strategy (RTS)"),
        ("Massively Multiplayer", "Massively Multiplayer"),
    ] {
        assert_eq!(
            genre_filter_for(genre).map(TagFilter::label).as_deref(),
            Some(label),
            "{genre}"
        );
    }
    for gone in [
        "Indie",
        "Early Access",
        "Arcade",
        "Fighting",
        "Beat 'em Up",
        "Violent",
        "Nudity",
        "Education",
    ] {
        assert_eq!(genre_filter_for(gone), None, "{gone}");
    }
    // A ROM game goes by its LaunchBox genres.
    let rom = game(
        "rom",
        json!({ "genres": ["Action"], "launchboxGenres": { "genres": ["Sports"] } }),
    );
    assert_eq!(ids_of(&rom), ["sports"]);
    assert_eq!(
        labels_of(&library_tag_filters(&[rpg])),
        ["Role Playing Game (RPG)"]
    );
}
