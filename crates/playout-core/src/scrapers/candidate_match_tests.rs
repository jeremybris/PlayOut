use playout_shared::types::MetadataCandidate;
use serde_json::{json, Value};

use super::candidate_match::{
    candidate_score, pick_candidate, search_variants_for, title_match, without_brand, ConsoleHint,
    ConsoleYears, TitleMatch, MIN_CANDIDATE_SIMILARITY,
};

/// A candidate from its JSON (the TS tests' object literals); `scraper` defaults to SteamGridDB.
fn from_json(mut value: Value) -> MetadataCandidate {
    if value.get("scraper").is_none() {
        value["scraper"] = json!("steamgriddb");
    }
    serde_json::from_value(value).expect("a valid candidate")
}

fn c(title: &str) -> MetadataCandidate {
    from_json(json!({ "externalId": title, "title": title }))
}

fn c_with(title: &str, extra: Value) -> MetadataCandidate {
    let mut value = json!({ "externalId": title, "title": title });
    if let (Some(target), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, v) in extra {
            target.insert(key.clone(), v.clone());
        }
    }
    from_json(value)
}

fn titles(list: &[&str]) -> Vec<MetadataCandidate> {
    list.iter().map(|t| c(t)).collect()
}

// SteamGridDB's real answers (autocomplete) for ROM names of the user's library.
fn nickelodeon() -> Vec<MetadataCandidate> {
    titles(&[
        "Nickelodeon GUTS",
        "Nickelodeon Kart Racers 2: Grand Prix",
        "Nickelodeon All-Star Brawl",
        "Nickelodeon Party Blast",
    ])
}

fn rugrats() -> Vec<MetadataCandidate> {
    titles(&[
        "Rugrats: Search for Reptar",
        "Rugrats: Scavenger Hunt",
        "Rugrats: Totally Angelica",
        "Rugrats Go Wild",
    ])
}

fn reversed(list: &[MetadataCandidate]) -> Vec<MetadataCandidate> {
    list.iter().rev().cloned().collect()
}

fn title_of(picked: Option<MetadataCandidate>) -> Option<String> {
    picked.map(|c| c.title)
}

fn id_of(picked: Option<MetadataCandidate>) -> Option<String> {
    picked.map(|c| c.external_id)
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn era(from: i64, to: Option<i64>) -> Option<ConsoleHint> {
    Some(ConsoleHint {
        platform_id: None,
        era: Some(ConsoleYears { from, to }),
    })
}

fn platform(platform_id: i64) -> Option<ConsoleHint> {
    Some(ConsoleHint {
        platform_id: Some(platform_id),
        era: None,
    })
}

// describe('pickCandidate')

#[test]
fn never_takes_a_first_hit_that_is_another_game() {
    assert_eq!(
        pick_candidate(
            &nickelodeon(),
            "Nickelodeon Rugrats - Search for Reptar",
            None,
            None
        ),
        None
    );
}

#[test]
fn takes_the_result_that_is_the_game_wherever_it_is_in_the_list() {
    assert_eq!(
        title_of(pick_candidate(
            &rugrats(),
            "Nickelodeon Rugrats - Search for Reptar",
            None,
            None
        )),
        some("Rugrats: Search for Reptar")
    );
    assert_eq!(
        title_of(pick_candidate(
            &reversed(&rugrats()),
            "Nickelodeon Rugrats - Totally Angelica",
            None,
            None
        )),
        some("Rugrats: Totally Angelica")
    );
}

#[test]
fn keeps_sequels_apart() {
    assert_eq!(
        title_of(pick_candidate(
            &[
                c("Donkey Kong Country 3: Dixie Kong's Double Trouble!"),
                c("Donkey Kong Country")
            ],
            "Donkey Kong Country 3",
            None,
            None
        )),
        some("Donkey Kong Country 3: Dixie Kong's Double Trouble!")
    );
    assert_eq!(
        title_of(pick_candidate(
            &[c("BRAINDEAD"), c("Brain Dead 13")],
            "BrainDead 13",
            None,
            None
        )),
        some("Brain Dead 13")
    );
    assert_eq!(
        pick_candidate(&[c("Final Fantasy VIII")], "Final Fantasy VII", None, None),
        None
    );
    // A source may leave the number out when the whole subtitle names the game.
    assert_eq!(
        title_of(pick_candidate(
            &[
                c("Disney's The Lion King"),
                c("Disney's The Lion King: Simba's Mighty Adventure")
            ],
            "Disney's The Lion King II - Simba's Mighty Adventure",
            None,
            None
        )),
        some("Disney's The Lion King: Simba's Mighty Adventure")
    );
    // A source may leave the number out when the subtitle names the game.
    assert_eq!(
        title_of(pick_candidate(
            &[
                c("Disney's The Lion King"),
                c("Disney's The Lion King: Simba's Mighty Adventure")
            ],
            "Disney's The Lion King II - Simba's Mighty Adventure",
            None,
            None
        )),
        some("Disney's The Lion King: Simba's Mighty Adventure")
    );
    assert_eq!(
        title_of(pick_candidate(
            &[c("Final Fantasy VII")],
            "Final Fantasy 7",
            None,
            None
        )),
        some("Final Fantasy VII")
    );
}

#[test]
fn follows_the_sources_order_between_results_about_as_close() {
    assert_eq!(
        title_of(pick_candidate(
            &[c("Pokémon Emerald Version"), c("Pokémon Emerald Enhanced")],
            "Pokemon Emerald",
            None,
            None
        )),
        some("Pokémon Emerald Version")
    );
}

#[test]
fn uses_a_result_found_by_the_games_own_id_as_it_is() {
    assert_eq!(
        title_of(pick_candidate(
            &[c_with("Something Else", json!({ "byId": true }))],
            "Portal 2",
            None,
            None
        )),
        some("Something Else")
    );
}

#[test]
fn matches_a_result_with_a_licensor_the_game_title_leaves_out() {
    assert_eq!(
        title_of(pick_candidate(
            &[c("Disney's Aladdin")],
            "Aladdin",
            None,
            None
        )),
        some("Disney's Aladdin")
    );
    assert_eq!(
        title_of(pick_candidate(
            &[c("Sid Meier's Pirates!")],
            "Pirates!",
            None,
            None
        )),
        some("Sid Meier's Pirates!")
    );
}

#[test]
fn matches_a_result_whose_franchise_in_front_carries_the_number() {
    assert_eq!(
        title_of(pick_candidate(
            &[c("The Elder Scrolls V: Skyrim")],
            "Skyrim",
            None,
            None
        )),
        some("The Elder Scrolls V: Skyrim")
    );
    assert_eq!(
        title_of(pick_candidate(
            &[c("The Elder Scrolls III: Morrowind")],
            "Morrowind",
            None,
            None
        )),
        some("The Elder Scrolls III: Morrowind")
    );
}

#[test]
fn prefers_the_result_that_is_the_title_word_for_word_in_a_near_tie() {
    assert_eq!(
        title_of(pick_candidate(
            &[c("Rayman: Raving Rabbids"), c("Rayman")],
            "Rayman",
            None,
            None
        )),
        some("Rayman")
    );
}

#[test]
fn counts_a_match_on_one_of_the_sources_other_names() {
    assert_eq!(
        title_of(pick_candidate(
            &[c_with(
                "Biohazard",
                json!({ "altTitles": ["Resident Evil"] })
            )],
            "Resident Evil",
            None,
            None
        )),
        some("Biohazard")
    );
}

#[test]
fn keeps_the_sources_first_result_for_a_title_with_nothing_to_compare_non_latin() {
    assert_eq!(
        title_of(pick_candidate(
            &[c("ファイナルファンタジー"), c("Other")],
            "ファイナルファンタジー",
            None,
            None
        )),
        some("ファイナルファンタジー")
    );
    assert_eq!(
        title_of(pick_candidate(&[c("Ведьмак")], "Ведьмак", None, None)),
        some("Ведьмак")
    );
}

#[test]
fn finds_nothing_in_an_empty_answer() {
    assert_eq!(pick_candidate(&[], "Portal 2", None, None), None);
}

// describe('candidateScore')

#[test]
fn scores_the_game_well_above_the_threshold_and_other_games_well_below() {
    let wanted = "Disney-Pixar Toy Story 2 - Buzz Lightyear to the Rescue!";
    assert!(candidate_score(wanted, "Toy Story 2: Buzz Lightyear to the Rescue!") > 0.9);
    assert!(
        candidate_score(wanted, "Disney•Pixar Brave: The Video Game") < MIN_CANDIDATE_SIMILARITY
    );
    assert!(
        candidate_score(
            "Nickelodeon Rugrats - Search for Reptar",
            "Nickelodeon GUTS"
        ) < MIN_CANDIDATE_SIMILARITY
    );
}

// describe('searchVariantsFor')

#[test]
fn tries_the_rom_set_name_then_without_its_brand_then_the_part_before_the_subtitle() {
    assert_eq!(
        search_variants_for("Nickelodeon Rugrats - Search for Reptar"),
        vec![
            "Nickelodeon Rugrats - Search for Reptar",
            "Rugrats: Search for Reptar",
            "Rugrats"
        ]
    );
    assert_eq!(search_variants_for("Portal 2"), vec!["Portal 2"]);
}

#[test]
fn knows_the_licensors_rom_sets_put_in_front() {
    assert_eq!(
        without_brand("Disney-Pixar A Bug's Life"),
        some("A Bug's Life")
    );
    assert_eq!(
        without_brand("Tom Clancy's Splinter Cell"),
        some("Splinter Cell")
    );
    assert_eq!(without_brand("Portal 2"), None);
}

#[test]
fn never_takes_a_remaster_or_remake_for_its_original_nor_the_other_way_round() {
    let c = |title: &str, i: i64| -> MetadataCandidate {
        from_json(json!({ "externalId": i.to_string(), "title": title }))
    };
    assert_eq!(
        pick_candidate(
            &[c("Shrek 2", 0), c("Shrek 2: Beg for Mercy!", 1)],
            "DreamWorks Shrek 2 Remastered",
            None,
            None
        ),
        None
    );
    assert_eq!(
        pick_candidate(&[c("Dark Souls", 0)], "Dark Souls: Remastered", None, None),
        None
    );
    assert_eq!(
        pick_candidate(
            &[c("Resident Evil 2 Remake", 0)],
            "Resident Evil 2",
            None,
            None
        ),
        None
    );
    assert_eq!(
        title_of(pick_candidate(
            &[c("Dark Souls: Remastered", 0)],
            "DARK SOULS™: REMASTERED",
            None,
            None
        )),
        some("Dark Souls: Remastered")
    );
    // An edition is still the same game.
    assert_eq!(
        id_of(pick_candidate(
            &[c("The Elder Scrolls V: Skyrim", 0)],
            "The Elder Scrolls V: Skyrim Special Edition",
            None,
            None
        )),
        some("0")
    );
}

// describe('pickCandidate: same title, another year')

fn ssx_dated(external_id: &str, release_date: Option<&str>) -> MetadataCandidate {
    let mut value = json!({ "externalId": external_id, "title": "SSX" });
    if let Some(date) = release_date {
        value["releaseDate"] = json!(date);
    }
    from_json(value)
}

#[test]
fn takes_the_one_released_closest_to_the_games_year() {
    let list = [
        ssx_dated("2000", Some("2000-10-26")),
        ssx_dated("2012", Some("2012-02-28")),
    ];
    assert_eq!(
        id_of(pick_candidate(&list, "SSX", Some(2012), None)),
        some("2012")
    );
    assert_eq!(
        id_of(pick_candidate(&list, "SSX", Some(2001), None)),
        some("2000")
    );
}

#[test]
fn keeps_the_first_without_a_year_and_never_prefers_a_worse_title_for_its_year() {
    let list = [
        ssx_dated("2000", Some("2000-10-26")),
        ssx_dated("2012", Some("2012-02-28")),
    ];
    assert_eq!(
        id_of(pick_candidate(&list, "SSX", None, None)),
        some("2000")
    );
    let tricky = from_json(json!({
        "externalId": "t",
        "title": "SSX Tricky",
        "releaseDate": "2012-01-01"
    }));
    assert_eq!(
        id_of(pick_candidate(
            &[ssx_dated("2000", Some("2000-10-26")), tricky],
            "SSX",
            Some(2012),
            None
        )),
        some("2000")
    );
}

#[test]
fn leaves_the_sources_first_unless_another_is_within_two_years_and_it_is_not() {
    let c = ssx_dated;
    assert_eq!(
        id_of(pick_candidate(
            &[c("none", None), c("2012", Some("2012-02-28"))],
            "SSX",
            Some(2012),
            None
        )),
        some("2012")
    );
    // A date known to be years off loses to an unknown one of the same title (SteamGridDB dates only some games).
    assert_eq!(
        id_of(pick_candidate(
            &[c("2000", Some("2000-10-26")), c("none", None)],
            "SSX",
            Some(2012),
            None
        )),
        some("none")
    );
    assert_eq!(
        id_of(pick_candidate(
            &[c("none", None), c("2000", Some("2000-10-26"))],
            "SSX",
            Some(2012),
            None
        )),
        some("none")
    );
    // Not to a result that is only close to the title, and not when a dated one fits.
    let tricky = from_json(json!({ "externalId": "t", "title": "SSX 3" }));
    assert_eq!(
        id_of(pick_candidate(
            &[c("2000", Some("2000-10-26")), tricky],
            "SSX",
            Some(2012),
            None
        )),
        some("2000")
    );
    assert_eq!(
        id_of(pick_candidate(
            &[
                c("2000", Some("2000-10-26")),
                c("none", None),
                c("2012", Some("2012-02-28"))
            ],
            "SSX",
            Some(2012),
            None
        )),
        some("2012")
    );
    // A 1999 port of a 1989 game with a 2008 reboot of the same name: neither is near, the source's first stays.
    assert_eq!(
        id_of(pick_candidate(
            &[c("1989", Some("1989-10-03")), c("2008", Some("2008-12-02"))],
            "SSX",
            Some(1999),
            None
        )),
        some("1989")
    );
    // The first is near enough: it stays, even with an exact-year one further down.
    assert_eq!(
        id_of(pick_candidate(
            &[c("2011", Some("2011-11-01")), c("2012", Some("2012-02-28"))],
            "SSX",
            Some(2012),
            None
        )),
        some("2011")
    );
}

// describe("pickCandidate: a game's own record before an edition of it")

// IGDB's records for the Switch game (search filtered to the Switch), the edition first as IGDB listed it.
fn limited() -> MetadataCandidate {
    from_json(json!({
        "scraper": "igdb",
        "externalId": "134231",
        "title": "The Legend of Zelda: Link's Awakening - Limited Edition",
        "releaseDate": "2019-09-20",
        "platformIds": [130]
    }))
}

fn own() -> MetadataCandidate {
    from_json(json!({
        "scraper": "igdb",
        "externalId": "113113",
        "title": "The Legend of Zelda: Link's Awakening",
        "releaseDate": "2019-09-20",
        "platformIds": [130]
    }))
}

fn dreamer() -> MetadataCandidate {
    from_json(json!({
        "scraper": "igdb",
        "externalId": "134232",
        "title": "The Legend of Zelda: Link's Awakening - Dreamer Edition",
        "releaseDate": "2019-09-20",
        "platformIds": [130]
    }))
}

const ROM: &str = "The Legend of Zelda Link's Awakening";

#[test]
fn takes_the_game_itself_whatever_the_order_with_and_without_the_year() {
    for list in [
        vec![limited(), own(), dreamer()],
        vec![own(), limited(), dreamer()],
        vec![dreamer(), limited(), own()],
    ] {
        for year in [None, Some(2019)] {
            assert_eq!(
                id_of(pick_candidate(&list, ROM, year, None)),
                some("113113")
            );
        }
    }
}

#[test]
fn still_takes_the_edition_when_the_source_has_no_record_of_the_game_itself() {
    assert_eq!(
        id_of(pick_candidate(
            &[limited(), dreamer()],
            ROM,
            Some(2019),
            None
        )),
        some("134231")
    );
}

#[test]
fn takes_the_edition_for_a_game_that_names_it() {
    let named = format!("{ROM} Limited Edition");
    assert_eq!(
        id_of(pick_candidate(
            &[own(), limited()],
            &named,
            Some(2019),
            None
        )),
        some("134231")
    );
    assert_eq!(
        title_match(ROM, &limited().title),
        TitleMatch {
            exact: true,
            own: false
        }
    );
    assert_eq!(
        title_match(ROM, &own().title),
        TitleMatch {
            exact: true,
            own: true
        }
    );
    assert_eq!(
        title_match(&named, &limited().title),
        TitleMatch {
            exact: true,
            own: true
        }
    );
}

#[test]
fn takes_the_edition_when_the_games_year_speaks_for_it_and_against_the_games_own_record() {
    let game = |title: &str, date: Option<&str>, platform_ids: Option<&[i64]>| {
        let mut value = json!({ "externalId": title, "title": title });
        if let Some(date) = date {
            value["releaseDate"] = json!(date);
        }
        if let Some(ids) = platform_ids {
            value["platformIds"] = json!(ids);
        }
        from_json(value)
    };
    // A ROM or store name without the edition words, whose text year is the edition's.
    let metro = [
        game("Metro 2033", Some("2010-03-16"), None),
        game("Metro 2033 Redux", Some("2014-08-26"), None),
    ];
    assert_eq!(
        title_of(pick_candidate(&metro, "Metro 2033", Some(2014), None)),
        some("Metro 2033 Redux")
    );
    assert_eq!(
        title_of(pick_candidate(&metro, "Metro 2033", Some(2010), None)),
        some("Metro 2033")
    );
    assert_eq!(
        title_of(pick_candidate(&metro, "Metro 2033", None, None)),
        some("Metro 2033")
    );
    let vesperia = vec![
        game("Tales of Vesperia", Some("2008-08-07"), None),
        game(
            "Tales of Vesperia: Definitive Edition",
            Some("2019-01-11"),
            None,
        ),
    ];
    for list in [vesperia.clone(), reversed(&vesperia)] {
        assert_eq!(
            title_of(pick_candidate(
                &list,
                "Tales of Vesperia",
                Some(2019),
                era(2017, None)
            )),
            some("Tales of Vesperia: Definitive Edition")
        );
        assert_eq!(
            title_of(pick_candidate(&list, "Tales of Vesperia", Some(2008), None)),
            some("Tales of Vesperia")
        );
    }
    let okami = [
        game("Okami", Some("2006-04-20"), None),
        game("Okami HD", Some("2017-12-12"), None),
    ];
    assert_eq!(
        title_of(pick_candidate(&okami, "Okami", Some(2018), None)),
        some("Okami HD")
    );
    // No year yet: the console's years speak (a Switch folder), and a PlayStation 2 folder's for the game of 2006.
    assert_eq!(
        title_of(pick_candidate(&okami, "Okami", None, era(2017, None))),
        some("Okami HD")
    );
    assert_eq!(
        title_of(pick_candidate(&okami, "Okami", None, era(2000, Some(2013)))),
        some("Okami")
    );
    // A year near neither keeps the game's own record, as does an own record without a date.
    assert_eq!(
        title_of(pick_candidate(&okami, "Okami", Some(1999), None)),
        some("Okami")
    );
    let undated = [game("Okami", None, None), okami[1].clone()];
    assert_eq!(
        title_of(pick_candidate(&undated, "Okami", None, era(2017, None))),
        some("Okami")
    );
    // The source lists only the edition on the game's console.
    let listed = [
        game("Okami", Some("2006-04-20"), Some(&[8])),
        game("Okami HD", Some("2006-04-20"), Some(&[130])),
    ];
    assert_eq!(
        title_of(pick_candidate(&listed, "Okami", None, platform(130))),
        some("Okami HD")
    );
    assert_eq!(
        title_of(pick_candidate(&listed, "Okami", None, platform(8))),
        some("Okami")
    );
    // The reported game: same date, same console, so the game's own record.
    assert_eq!(
        id_of(pick_candidate(
            &[limited(), own()],
            ROM,
            Some(2019),
            Some(ConsoleHint {
                platform_id: Some(130),
                era: Some(ConsoleYears {
                    from: 2017,
                    to: None
                })
            })
        )),
        some("113113")
    );
}

#[test]
fn does_not_take_two_titles_with_nothing_to_compare_for_the_same_title() {
    let neither = TitleMatch {
        exact: false,
        own: false,
    };
    assert_eq!(
        title_match("ポケットモンスター 赤", "ゼルダの伝説"),
        neither
    );
    assert_eq!(
        title_match("ポケットモンスター 赤", "ポケットモンスター 赤"),
        neither
    );
    assert_eq!(title_match("Okami", "大神"), neither);
}

#[test]
fn counts_an_other_name_of_the_record_as_its_own_title() {
    let mut regional = own();
    regional.title = "Zelda no Densetsu: Yume o Miru Shima".to_string();
    regional.alt_titles = Some(vec!["The Legend of Zelda: Link's Awakening".to_string()]);
    assert_eq!(
        id_of(pick_candidate(&[limited(), regional], ROM, None, None)),
        some("113113")
    );
}

// describe('pickCandidate: the console the game was found on')

fn ssx(
    external_id: &str,
    release_date: Option<&str>,
    platform_ids: Option<&[i64]>,
) -> MetadataCandidate {
    let mut value = json!({ "externalId": external_id, "title": "SSX" });
    if let Some(date) = release_date {
        value["releaseDate"] = json!(date);
    }
    if let Some(ids) = platform_ids {
        value["platformIds"] = json!(ids);
    }
    from_json(value)
}

// SteamGridDB's order: the older game first.
fn sgdb() -> Vec<MetadataCandidate> {
    vec![
        ssx("38268", Some("2000-10-26"), None),
        ssx("5404410", Some("2012-02-28"), None),
    ]
}

fn ps2() -> Option<ConsoleHint> {
    era(2000, Some(2013))
}

fn ps3() -> Option<ConsoleHint> {
    era(2006, Some(2017))
}

fn switch() -> Option<ConsoleHint> {
    era(2017, None)
}

fn gb() -> Option<ConsoleHint> {
    era(1989, Some(2001))
}

#[test]
fn takes_the_game_from_the_consoles_years_while_the_games_year_is_not_known() {
    assert_eq!(
        id_of(pick_candidate(&sgdb(), "SSX", None, ps3())),
        some("5404410")
    );
    assert_eq!(
        id_of(pick_candidate(&sgdb(), "SSX", None, ps2())),
        some("38268")
    );
    assert_eq!(
        id_of(pick_candidate(&sgdb(), "SSX", None, None)),
        some("38268")
    );
    let zelda = |id: &str, title: &str, date: &str| -> MetadataCandidate {
        from_json(json!({ "externalId": id, "title": title, "releaseDate": date }))
    };
    let list = vec![
        zelda(
            "1993",
            "The Legend of Zelda: Link's Awakening",
            "1993-06-06",
        ),
        zelda(
            "dx",
            "The Legend of Zelda: Link's Awakening DX",
            "1998-12-12",
        ),
        zelda(
            "2019",
            "The Legend of Zelda: Link's Awakening",
            "2019-09-20",
        ),
    ];
    let rom = "The Legend of Zelda Link's Awakening";
    assert_eq!(
        id_of(pick_candidate(&list, rom, None, switch())),
        some("2019")
    );
    assert_eq!(id_of(pick_candidate(&list, rom, None, gb())), some("1993"));
    assert_eq!(
        id_of(pick_candidate(&reversed(&list), rom, None, gb())),
        some("1993")
    );
}

#[test]
fn goes_by_the_games_own_year_when_it_is_known_not_by_the_consoles() {
    // A PlayStation 2 classic re-released on the PlayStation 3: the text source said 2000.
    assert_eq!(
        id_of(pick_candidate(&sgdb(), "SSX", Some(2000), ps3())),
        some("38268")
    );
}

#[test]
fn cannot_tell_two_same_titled_games_that_both_fall_in_the_consoles_years_apart_the_sources_first_until_the_year_is_known(
) {
    // The PlayStation 2 had new games until 2013, so the 2012 "SSX" counts as one of its; the newer game first.
    let newer_first = reversed(&sgdb());
    assert_eq!(
        id_of(pick_candidate(&newer_first, "SSX", None, ps2())),
        some("5404410")
    );
    assert_eq!(
        id_of(pick_candidate(&newer_first, "SSX", Some(2000), ps2())),
        some("38268")
    );
    assert_eq!(
        id_of(pick_candidate(&newer_first, "SSX", None, ps3())),
        some("5404410")
    );
}

#[test]
fn keeps_the_sources_first_when_none_is_from_the_consoles_years_a_first_with_no_date_gives_way_to_one_that_is(
) {
    let sgdb = sgdb();
    // A late port: the only same-titled games are older than the console.
    let old = [
        ssx("a", Some("1991-01-01"), None),
        ssx("b", Some("1995-01-01"), None),
    ];
    assert_eq!(
        id_of(pick_candidate(&old, "SSX", None, switch())),
        some("a")
    );
    assert_eq!(
        id_of(pick_candidate(
            &[ssx("none", None, None), sgdb[1].clone()],
            "SSX",
            None,
            ps3()
        )),
        some("5404410")
    );
    assert_eq!(
        id_of(pick_candidate(
            &[ssx("none", None, None), sgdb[0].clone()],
            "SSX",
            None,
            ps3()
        )),
        some("none")
    );
    assert_eq!(
        id_of(pick_candidate(
            &[ssx("none", None, None), sgdb[1].clone()],
            "SSX",
            None,
            None
        )),
        some("none")
    );
    // A first result dated outside the console's years loses to a same-titled one without a date, in either order;
    // within the console's years it stays.
    assert_eq!(
        id_of(pick_candidate(
            &[sgdb[0].clone(), ssx("none", None, None)],
            "SSX",
            None,
            ps3()
        )),
        some("none")
    );
    assert_eq!(
        id_of(pick_candidate(
            &[sgdb[1].clone(), ssx("none", None, None)],
            "SSX",
            None,
            ps2()
        )),
        some("5404410")
    );
    assert_eq!(
        id_of(pick_candidate(
            &[sgdb[0].clone(), ssx("none", None, None)],
            "SSX",
            None,
            ps2()
        )),
        some("38268")
    );
    // One result only is never rejected for its year.
    assert_eq!(
        id_of(pick_candidate(&[sgdb[0].clone()], "SSX", None, ps3())),
        some("38268")
    );
}

#[test]
fn takes_a_result_the_source_lists_on_the_console_before_one_it_does_not() {
    // An unfiltered search (a source whose console filter did not hold): the PlayStation 2 game first.
    let list = [
        ssx("4175", Some("2000-10-26"), Some(&[8])),
        ssx("4179", Some("2012-02-28"), Some(&[9, 12])),
    ];
    assert_eq!(
        id_of(pick_candidate(&list, "SSX", None, platform(9))),
        some("4179")
    );
    assert_eq!(
        id_of(pick_candidate(&list, "SSX", None, platform(8))),
        some("4175")
    );
    // No result on the console (the source's lists have gaps): as without it.
    assert_eq!(
        id_of(pick_candidate(&list, "SSX", None, platform(130))),
        some("4175")
    );
    // Never a worse title for its console.
    let mut tricky = ssx("t", Some("2001-11-05"), Some(&[9]));
    tricky.title = "SSX Tricky".to_string();
    assert_eq!(
        id_of(pick_candidate(
            &[list[0].clone(), tricky],
            "SSX",
            None,
            platform(9)
        )),
        some("4175")
    );
}
