//! The port of copies.test.ts.

use playout_shared::recomp_play::recomp_to_play;
use playout_shared::types::{Game, SourceId};
use serde_json::{json, Value};

use super::copies::{
    collapse_copies, copies_of, copy_key, CopyGroup, CopyOptions, STORE_PREFERENCE,
};

fn game(id: &str, patch: Value) -> Game {
    let title = patch["title"].as_str().unwrap_or(id).to_string();
    let lower = title.to_lowercase();
    let mut game = json!({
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
    if let (Some(game), Value::Object(patch)) = (game.as_object_mut(), patch) {
        game.extend(patch);
    }
    serde_json::from_value(game).expect("a game")
}

/// A game of this title.
fn titled(title: &str) -> Game {
    game("a", json!({ "title": title }))
}

/// A copy of `title` in `source`, id `${source}:${title}` unless given.
fn copy_with(source: &str, title: &str, patch: Value) -> Game {
    let mut all = json!({ "source": source, "platformId": source, "title": title });
    if let (Some(all), Value::Object(patch)) = (all.as_object_mut(), patch) {
        all.extend(patch);
    }
    game(&format!("{source}:{title}"), all)
}

fn copy(source: &str, title: &str) -> Game {
    copy_with(source, title, json!({}))
}

fn preferred(mut game: Game) -> Game {
    game.user.preferred_copy = Some(true);
    game
}

fn collapse(games: &[Game]) -> Vec<CopyGroup> {
    collapse_copies(games, CopyOptions::default())
}

fn key(game: &Game) -> Option<String> {
    copy_key(game, CopyOptions::default())
}

fn ids(games: &[Game]) -> Vec<&str> {
    games.iter().map(|g| g.id.as_str()).collect()
}

fn sorted_ids(games: &[Game]) -> Vec<&str> {
    let mut ids = ids(games);
    ids.sort();
    ids
}

fn group_ids(groups: &[CopyGroup]) -> Vec<Vec<&str>> {
    groups.iter().map(|g| ids(&g.copies)).collect()
}

// --- STORE_PREFERENCE --------------------------------------------------------------------------------------------

#[test]
fn ranks_steam_gog_epic_xbox() {
    assert_eq!(STORE_PREFERENCE, ["steam", "gog", "epic", "xbox"]);
}

// --- copy_key ----------------------------------------------------------------------------------------------------

#[test]
fn normalizes_trademarks_accents_articles_and_punctuation() {
    for (title, expected) in [
        ("The Witcher® 3: Wild Hunt", "witcher 3 wild hunt"),
        ("Witcher 3 - Wild Hunt", "witcher 3 wild hunt"),
        ("Pokémon™ Snap", "pokemon snap"),
        ("A Plague Tale: Innocence", "plague tale innocence"),
        ("An Untitled Story", "untitled story"),
        ("  ©Anthem  ", "anthem"),
        ("Theme Hospital", "theme hospital"),
    ] {
        assert_eq!(key(&titled(title)).as_deref(), Some(expected), "{title}");
    }
}

#[test]
fn uses_the_display_title() {
    let game = game(
        "a",
        json!({ "title": "x", "user": { "titleOverride": "Hades II" } }),
    );
    assert_eq!(key(&game).as_deref(), Some("hades ii"));
}

#[test]
fn is_the_title_for_roms_of_the_grouped_systems_and_null_for_empty_titles_and_the_other_systems() {
    let rom = |system: &str| copy_with("rom", "Super Metroid", json!({ "platformId": system }));
    assert_eq!(key(&rom("ps2")).as_deref(), Some("super metroid"));
    // A system that never groups (always its own card).
    assert_eq!(key(&rom("snes")), None);
    assert_eq!(key(&titled("")), None);
    assert_eq!(key(&titled("™ ®")), None);
}

// --- collapse_copies ---------------------------------------------------------------------------------------------

#[test]
fn groups_one_title_across_stores_preferred_store_shown_first() {
    let epic = copy("epic", "Hades");
    let gog = copy("gog", "HADES™");
    let steam = copy("steam", "Hades");
    let groups = collapse(&[epic.clone(), gog.clone(), steam.clone()]);
    assert_eq!(groups.len(), 1);
    assert_eq!(ids(&groups[0].copies), [&steam.id, &gog.id, &epic.id]);
    assert_eq!(groups[0].game.id, steam.id);
}

#[test]
fn ranks_other_sources_after_the_preferred_stores_by_id() {
    let groups = collapse(&[
        copy("ubisoft", "Anno"),
        copy("ea", "Anno"),
        copy("xbox", "Anno"),
    ]);
    assert_eq!(
        ids(&groups[0].copies),
        ["xbox:Anno", "ea:Anno", "ubisoft:Anno"]
    );
}

#[test]
fn never_groups_two_copies_from_one_source() {
    let a = copy_with("steam", "Doom", json!({ "id": "steam:1" }));
    let b = copy_with("steam", "Doom", json!({ "id": "steam:2" }));
    let c = copy("gog", "Doom");
    let groups = collapse(&[a, b, c]);
    assert_eq!(
        group_ids(&groups),
        [vec!["steam:1", "gog:Doom"], vec!["steam:2"]]
    );
}

#[test]
fn groups_ps3_ps2_gamecube_xbox_360_and_xbox_roms_with_the_pc_copies_never_two_dumps_of_one_system()
{
    let rom = |system: &str, id: &str| {
        copy_with(
            "rom",
            "Tetris",
            json!({ "id": format!("rom:{system}:{id}"), "platformId": system }),
        )
    };
    let groups = collapse(&[
        rom("ps2", "1"),
        rom("xbox", "2"),
        rom("ps2", "3"),
        copy("steam", "Tetris"),
    ]);
    // Steam ranks first; the second PS2 dump is a card of its own.
    assert_eq!(
        group_ids(&groups),
        [
            vec!["steam:Tetris", "rom:ps2:1", "rom:xbox:2"],
            vec!["rom:ps2:3"]
        ]
    );
}

#[test]
fn always_shows_roms_of_the_other_systems_gba_gbc_wii_on_their_own() {
    let rom = |system: &str| {
        copy_with(
            "rom",
            "Tetris",
            json!({ "id": format!("rom:{system}:t"), "platformId": system }),
        )
    };
    let gba = rom("gba");
    let groups = collapse(&[gba.clone(), rom("gbc"), rom("wii"), copy("steam", "Tetris")]);
    assert_eq!(
        group_ids(&groups),
        [
            vec!["rom:gba:t"],
            vec!["rom:gbc:t"],
            vec!["rom:wii:t"],
            vec!["steam:Tetris"]
        ]
    );
    assert_eq!(key(&gba), None);
}

#[test]
fn shows_a_copy_with_a_recompilation_first_then_steam_gog_epic_ps3_ps2_gamecube_xbox_360_xbox_other_stores(
) {
    let rom_with = |system: &str, metadata: Value| {
        copy_with(
            "rom",
            "Spider-Man 2",
            json!({ "id": format!("rom:{system}:sm2"), "platformId": system, "metadata": metadata }),
        )
    };
    let rom = |system: &str| rom_with(system, json!({}));
    let recomp = |installed: &[&str]| {
        json!({ "recomp": {
            "titleKey": "ps2:spider man 2",
            "count": 1,
            "installed": installed,
            "preferred": "x",
            "updatedAt": ""
        } })
    };
    let store = |source: &str| copy(source, "Spider-Man 2");
    let order = |games: &[Game]| -> Vec<String> {
        collapse(games)[0]
            .copies
            .iter()
            .map(|g| g.id.clone())
            .collect()
    };
    let steam = store("steam");
    assert_eq!(
        order(&[
            store("ea"),
            rom("xbox"),
            rom("xbox360"),
            rom("gc"),
            rom("ps2"),
            rom("ps3"),
            store("xbox"),
            store("epic"),
            store("gog"),
            steam.clone()
        ]),
        [
            "steam:Spider-Man 2",
            "gog:Spider-Man 2",
            "epic:Spider-Man 2",
            "rom:ps3:sm2",
            "rom:ps2:sm2",
            "rom:gc:sm2",
            "rom:xbox360:sm2",
            "rom:xbox:sm2",
            "xbox:Spider-Man 2",
            "ea:Spider-Man 2"
        ]
    );
    // The user's example: Xbox, PS2, Steam and a recompilation (of the PS2 game): the recompilation's copy is shown.
    let ps2_recomp = rom_with("ps2", recomp(&[]));
    let groups = collapse(&[rom("xbox"), ps2_recomp.clone(), steam.clone()]);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].game.id, ps2_recomp.id);
    // An installed one comes before the PC copies too.
    let ps3_installed = rom_with("ps3", recomp(&["x"]));
    assert_eq!(order(&[steam, ps3_installed.clone()])[0], ps3_installed.id);
    // The user's own choice of copy still wins.
    assert_eq!(
        order(&[ps2_recomp, preferred(rom("xbox"))])[0],
        "rom:xbox:sm2"
    );
}

#[test]
fn always_shows_a_favourite_on_its_own_it_never_hides_behind_another_copy_nor_another_behind_it() {
    let gog = copy_with("gog", "Portal", json!({ "favorite": true }));
    let groups = collapse(&[copy("epic", "Portal"), gog.clone(), copy("steam", "Portal")]);
    assert_eq!(
        group_ids(&groups),
        [vec!["steam:Portal", "epic:Portal"], vec!["gog:Portal"]]
    );
    assert_eq!(key(&gog), None);
}

#[test]
fn groups_a_console_original_with_a_much_later_pc_port_the_year_check_is_between_pc_copies() {
    let x360 = copy_with(
        "rom",
        "Bayonetta",
        json!({
            "id": "rom:xbox360:b",
            "platformId": "xbox360",
            "metadata": { "releaseDate": "2009-10-29" }
        }),
    );
    let steam = copy_with(
        "steam",
        "Bayonetta",
        json!({ "metadata": { "releaseDate": "2017-04-11" } }),
    );
    let groups = collapse(&[x360, steam]);
    assert_eq!(
        group_ids(&groups),
        [vec!["steam:Bayonetta", "rom:xbox360:b"]]
    );
}

#[test]
fn with_show_duplicates_on_groups_only_pc_store_copies_steam_gog_epic_xbox_every_rom_on_its_own() {
    let ps2 = copy_with(
        "rom",
        "Spider-Man 2",
        json!({
            "id": "rom:ps2:sm2",
            "platformId": "ps2",
            "metadata": { "recomp": {
                "titleKey": "k", "count": 1, "installed": ["x"], "preferred": "x", "updatedAt": ""
            } }
        }),
    );
    let xbox = copy_with(
        "rom",
        "Spider-Man 2",
        json!({ "id": "rom:xbox:sm2", "platformId": "xbox" }),
    );
    let games = [
        ps2,
        xbox,
        copy("xbox", "Spider-Man 2"),
        copy("epic", "Spider-Man 2"),
    ];
    let groups = collapse_copies(
        &games,
        CopyOptions {
            show_duplicates: Some(true),
        },
    );
    assert_eq!(
        group_ids(&groups),
        [
            vec!["rom:ps2:sm2"],
            vec!["rom:xbox:sm2"],
            vec!["epic:Spider-Man 2", "xbox:Spider-Man 2"]
        ]
    );
    // Off (default): the store copies share the recompilation's card; the Xbox game is another console's version.
    let shown: Vec<String> = collapse(&games).into_iter().map(|g| g.game.id).collect();
    assert_eq!(shown, ["rom:ps2:sm2", "rom:xbox:sm2"]);
}

#[test]
fn keeps_releases_more_than_a_year_apart_separate() {
    let dated = |source: &str, title: &str, date: &str| {
        copy_with(
            source,
            title,
            json!({ "metadata": { "releaseDate": date } }),
        )
    };
    let groups = collapse(&[
        dated("gog", "DOOM", "1993-12-10"),
        dated("steam", "Doom", "2016-05-13"),
        dated("epic", "DOOM", "2017"),
        copy("xbox", "Doom"),
    ]);
    assert_eq!(
        group_ids(&groups),
        [
            vec!["gog:DOOM", "xbox:Doom"],
            vec!["steam:Doom", "epic:DOOM"]
        ]
    );
}

#[test]
fn shows_the_user_preferred_copy_the_first_one_when_several() {
    let groups = collapse(&[
        copy("steam", "Celeste"),
        preferred(copy("xbox", "Celeste")),
        preferred(copy("epic", "Celeste")),
        copy("gog", "Celeste"),
    ]);
    assert_eq!(
        ids(&groups[0].copies),
        [
            "xbox:Celeste",
            "steam:Celeste",
            "gog:Celeste",
            "epic:Celeste"
        ]
    );
    assert_eq!(groups[0].game.id, "xbox:Celeste");
}

#[test]
fn breaks_preference_ties_by_installed_then_id() {
    let groups = collapse(&[
        copy_with("ea", "Inside", json!({ "installed": false })),
        copy_with("ubisoft", "Inside", json!({ "installed": true })),
        copy_with("battlenet", "Inside", json!({ "installed": false })),
    ]);
    assert_eq!(
        ids(&groups[0].copies),
        ["ubisoft:Inside", "battlenet:Inside", "ea:Inside"]
    );
}

#[test]
fn merges_the_group_facts_into_the_shown_copy() {
    let steam = copy_with(
        "steam",
        "Portal",
        json!({
            "lastPlayed": "2026-03-01T00:00:00.000Z",
            "addedAt": "2025-06-01T00:00:00.000Z",
            "playtimeMinutes": 30,
            "storePlaytimeMinutes": 100
        }),
    );
    let gog = copy_with(
        "gog",
        "Portal",
        json!({
            "lastPlayed": "2026-10-01T00:00:00.000Z",
            "addedAt": "2024-01-01T00:00:00.000Z",
            "playtimeMinutes": 15,
            "completed": true
        }),
    );
    let epic = copy_with(
        "epic",
        "Portal",
        json!({ "addedAt": "", "playtimeMinutes": 5, "storePlaytimeMinutes": 20 }),
    );
    let games = [epic, gog, steam];
    let groups = collapse(&games);
    let merged = &groups[0].game;
    assert_eq!(merged.id, games[2].id);
    assert_eq!(
        merged.last_played.as_deref(),
        Some("2026-10-01T00:00:00.000Z")
    );
    assert_eq!(merged.added_at, "2024-01-01T00:00:00.000Z");
    assert_eq!(merged.playtime_minutes, 50);
    assert_eq!(merged.store_playtime_minutes, Some(120));
    assert!(!merged.favorite);
    assert_eq!(merged.completed, Some(true));
    assert!(!games[2].favorite);
    assert_eq!(games[2].playtime_minutes, 30);
}

#[test]
fn leaves_merged_facts_empty_when_no_copy_has_them() {
    let groups = collapse(&[copy("steam", "Limbo"), copy("gog", "Limbo")]);
    let merged = &groups[0].game;
    assert_eq!(merged.last_played, None);
    assert_eq!(merged.store_playtime_minutes, None);
    assert!(!merged.favorite);
    assert_eq!(merged.completed, None);
}

#[test]
fn returns_the_same_object_for_a_single_copy() {
    let solo = copy_with("gog", "Outer Wilds", json!({ "favorite": true }));
    let groups = collapse(std::slice::from_ref(&solo));
    assert_eq!(groups[0].game, solo);
    assert_eq!(groups[0].copies, [solo]);
}

#[test]
fn keeps_the_order_of_each_groups_first_member() {
    let groups = collapse(&[
        copy("epic", "Zeta"),
        copy("steam", "Alpha"),
        copy("rom", "Mario"),
        copy("gog", "Zeta"),
        copy("gog", "Beta"),
        copy("xbox", "Alpha"),
    ]);
    let counts: Vec<usize> = groups.iter().map(|g| g.copies.len()).collect();
    assert_eq!(counts, [2, 2, 1, 1]);
    let titles: Vec<&str> = groups.iter().map(|g| g.game.title.as_str()).collect();
    assert_eq!(titles, ["Zeta", "Alpha", "Mario", "Beta"]);
}

#[test]
fn returns_nothing_for_an_empty_library() {
    assert!(collapse(&[]).is_empty());
}

// --- copies_of ---------------------------------------------------------------------------------------------------

fn copies_of_games() -> [Game; 3] {
    [
        copy("gog", "Hollow Knight"),
        copy("epic", "Control"),
        copy("steam", "Hollow Knight"),
    ]
}

#[test]
fn returns_every_copy_of_the_group_holding_the_game() {
    let games = copies_of_games();
    for id in ["gog:Hollow Knight", "steam:Hollow Knight"] {
        assert_eq!(
            ids(&copies_of(&games, id, CopyOptions::default())),
            ["steam:Hollow Knight", "gog:Hollow Knight"]
        );
    }
}

#[test]
fn returns_the_game_alone_when_ungrouped_nothing_when_unknown() {
    let games = copies_of_games();
    assert_eq!(
        copies_of(&games, "epic:Control", CopyOptions::default()),
        [games[1].clone()]
    );
    assert!(copies_of(&games, "nope", CopyOptions::default()).is_empty());
}

// --- copy_key keeps marks that are part of a script --------------------------------------------------------------

#[test]
fn does_not_merge_different_devanagari_or_kana_titles() {
    assert_ne!(key(&titled("हिंदी")), key(&titled("हैदा")));
    assert!(!key(&titled("ガンダム")).expect("a key").contains(' '));
}

// --- collapse_copies: ROMs of one title on several consoles ------------------------------------------------------

fn dated_rom(system: &str, year: Option<&str>, igdb: Option<&str>, title: &str) -> Game {
    let mut rom = game(
        &format!("rom:{system}:{title}"),
        json!({ "source": "rom", "platformId": system, "title": title }),
    );
    assert_eq!(rom.source, SourceId::Rom);
    rom.metadata.release_date = year.map(|year| format!("{year}-02-28"));
    rom.metadata.sources = igdb.map(|igdb| {
        [("igdb".to_string(), igdb.to_string())]
            .into_iter()
            .collect()
    });
    rom
}

fn ssx(system: &str, year: Option<&str>, igdb: Option<&str>) -> Game {
    dated_rom(system, year, igdb, "SSX")
}

// The library's own three records: the 2012 game on two consoles, the game of 2000 on the PlayStation 2.
fn ps3() -> Game {
    ssx("ps3", Some("2012"), Some("4179"))
}
fn x360() -> Game {
    ssx("xbox360", Some("2012"), Some("4179"))
}
fn ps2() -> Game {
    ssx("ps2", Some("2000"), Some("4175"))
}

#[test]
fn keeps_the_2000_game_on_a_card_of_its_own_whatever_the_order() {
    for order in [
        [ps3(), ps2(), x360()],
        [ps2(), ps3(), x360()],
        [x360(), ps2(), ps3()],
    ] {
        let groups = collapse(&order);
        let found: Vec<Vec<&str>> = groups.iter().map(|g| sorted_ids(&g.copies)).collect();
        assert!(found.contains(&vec!["rom:ps2:SSX"]), "{found:?}");
        assert!(
            found.contains(&vec!["rom:ps3:SSX", "rom:xbox360:SSX"]),
            "{found:?}"
        );
        assert_eq!(groups.len(), 2);
        let reboot = groups
            .iter()
            .find(|g| g.copies.len() == 2)
            .expect("the 2012 game");
        assert_eq!(reboot.game.id, "rom:ps3:SSX");
        assert_eq!(
            reboot.game.metadata.release_date.as_deref(),
            Some("2012-02-28")
        );
    }
}

#[test]
fn still_groups_the_same_game_across_consoles_one_igdb_game_or_years_close_or_a_year_unknown() {
    for pair in [
        // Dated per console by the source, but one IGDB game.
        [
            ssx("ps2", Some("2006"), Some("55")),
            ssx("xbox360", Some("2010"), Some("55")),
        ],
        // A port a year or two later, matched by different sources.
        [
            ssx("ps2", Some("2005"), None),
            ssx("ps3", Some("2007"), Some("9")),
        ],
        // Two IGDB records (one an edition's, say) of the same years: still one game.
        [
            ssx("ps3", Some("2012"), Some("1")),
            ssx("xbox360", Some("2013"), Some("2")),
        ],
        // Not scraped yet: by title, as before.
        [
            ssx("ps2", None, None),
            ssx("ps3", Some("2012"), Some("4179")),
        ],
        [ssx("gc", None, None), ssx("xbox", None, None)],
    ] {
        assert_eq!(collapse(&pair).len(), 1, "{:?}", ids(&pair));
    }
}

#[test]
fn does_not_split_ports_by_their_years_alone_without_two_igdb_games_they_are_one_card() {
    // ScreenScraper and TheGamesDB date a game per console; IGDB is optional. (Only these systems group at all.)
    let re4 = |system: &str, year: &str, igdb: Option<&str>| {
        dated_rom(system, Some(year), igdb, "Resident Evil 4")
    };
    assert_eq!(
        collapse(&[
            re4("gc", "2005", None),
            re4("ps2", "2005", None),
            re4("ps3", "2011", None),
            re4("xbox360", "2016", None)
        ])
        .len(),
        1
    );
    assert_eq!(
        collapse(&[
            dated_rom("ps2", Some("2006"), None, "Okami"),
            dated_rom("ps3", Some("2012"), None, "Okami")
        ])
        .len(),
        1
    );
    // One of them matched by IGDB, the other not: nothing says they are two games.
    for order in [
        [re4("gc", "2005", Some("1")), re4("ps3", "2011", None)],
        [re4("ps3", "2011", None), re4("gc", "2005", Some("1"))],
    ] {
        assert_eq!(collapse(&order).len(), 1);
    }
    // Two IGDB games years apart are two cards; the unmatched copy joins the first of them.
    let groups = collapse(&[ps2(), ssx("gc", Some("2001"), None), ps3()]);
    let found: Vec<Vec<&str>> = groups.iter().map(|g| sorted_ids(&g.copies)).collect();
    assert_eq!(
        found,
        [vec!["rom:gc:SSX", "rom:ps2:SSX"], vec!["rom:ps3:SSX"]]
    );
}

#[test]
fn leaves_a_console_game_and_its_pc_port_of_years_later_on_one_card() {
    let steam = copy_with(
        "steam",
        "Bayonetta",
        json!({ "metadata": { "releaseDate": "2017-04-11" } }),
    );
    let rom = dated_rom("xbox360", Some("2009"), Some("1"), "Bayonetta");
    let groups = collapse(&[rom, steam]);
    assert_eq!(groups.len(), 1);
    assert_eq!(
        ids(&groups[0].copies),
        ["steam:Bayonetta", "rom:xbox360:Bayonetta"]
    );
}

/// GoldenEye 007: Reloaded: the PS3 disc, and the installed recompilation, which is of the Xbox 360 version.
fn goldeneye() -> (Game, Game) {
    let rom = |system: &str, title: &str, patch: Value| {
        let mut all = json!({ "id": format!("rom:{system}:ge"), "platformId": system });
        if let (Some(all), Value::Object(patch)) = (all.as_object_mut(), patch) {
            all.extend(patch);
        }
        copy_with("rom", title, all)
    };
    let ps3 = rom(
        "ps3",
        "GoldenEye 007 Reloaded",
        json!({ "romPath": "C:\\roms\\ps3\\GoldenEye 007 Reloaded [BLUS30755].chd" }),
    );
    let recomp = rom(
        "xbox360",
        "GoldenEye 007: Reloaded",
        json!({
            "installed": false,
            "extra": { "recompOnly": "xbox360:goldeneye007reloaded" },
            "metadata": { "recomp": {
                "titleKey": "xbox360:goldeneye007reloaded", "count": 1, "installed": ["ger"],
                "preferred": "ger", "updatedAt": ""
            } }
        }),
    );
    (ps3, recomp)
}

#[test]
fn a_console_game_never_shares_a_card_with_an_installed_recompilation_of_another_consoles_version()
{
    let (ps3, recomp) = goldeneye();
    for games in [[ps3.clone(), recomp.clone()], [recomp.clone(), ps3.clone()]] {
        // In the order of the library.
        let groups = collapse(&games);
        assert_eq!(
            group_ids(&groups),
            [vec![games[0].id.as_str()], vec![games[1].id.as_str()]]
        );
        assert_eq!(
            copies_of(&games, &ps3.id, CopyOptions::default()),
            [ps3.clone()]
        );
    }
    // The PS3 card is the PS3 game: nothing of it leads to the recompilation (Play, Open folder).
    assert_eq!(recomp_to_play(&collapse(&[recomp, ps3])[1].game), None);
}

#[test]
fn a_pc_copy_shares_the_installed_recompilations_card_whatever_the_order() {
    let (ps3, recomp) = goldeneye();
    let steam = copy("steam", "GoldenEye 007: Reloaded");
    let all = [&ps3, &recomp, &steam];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let games: Vec<Game> = order.iter().map(|i| all[*i].clone()).collect();
        let groups = collapse(&games);
        let mut groups = group_ids(&groups);
        groups.sort();
        assert_eq!(
            groups,
            [
                vec!["rom:ps3:ge"],
                vec!["rom:xbox360:ge", steam.id.as_str()]
            ],
            "{order:?}"
        );
    }
}

#[test]
fn a_console_game_never_shares_a_card_with_a_store_copy_that_plays_a_recompilation_of_the_pc_version(
) {
    let pc_recomp = json!({ "metadata": { "recomp": {
        "titleKey": "pc:doom3", "count": 1, "installed": ["d3"], "preferred": "d3", "updatedAt": ""
    } } });
    let steam = copy_with("steam", "DOOM 3", pc_recomp);
    let gog = copy("gog", "Doom 3");
    let xbox = copy_with(
        "rom",
        "Doom 3",
        json!({ "id": "rom:xbox:d3", "platformId": "xbox" }),
    );
    let groups = collapse(&[xbox.clone(), steam.clone(), gog.clone()]);
    assert_eq!(
        group_ids(&groups),
        [
            vec![xbox.id.as_str()],
            vec![steam.id.as_str(), gog.id.as_str()]
        ]
    );
}
