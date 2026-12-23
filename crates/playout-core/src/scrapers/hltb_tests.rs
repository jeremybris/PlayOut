// Port of src/main/scrapers/hltb.test.ts.
//
// The stubbed `fetch` is http.rs's transport seam; the rate limiter never waits in test builds (hltb.rs), as the TS
// mocked it. The module's session and cache are one for the process, so the tests that look titles up run one by one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Value};

use super::hltb::{
    build_search_payload, bundle_base, extract_search_path, hltb_consoles_for, hltb_lookup,
    hltb_search_terms, hltb_times_of, normalize_title, pick_best_hltb_match, reset_hltb_state,
    search_variants, strip_edition, title_similarity, year_tag_hidden, HltbSearchResult, HltbTimes,
    PickBestHltbMatchOptions, ReleaseWorld,
};
use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse};

fn entry(
    game_id: i64,
    name: &str,
    game_type: Option<&str>,
    comp_main: Option<f64>,
    year: Option<i64>,
) -> HltbSearchResult {
    HltbSearchResult {
        game_id,
        game_name: name.to_string(),
        game_type: game_type.map(str::to_string),
        comp_main,
        release_world: year.map(|year| ReleaseWorld::Number(year as f64)),
        ..HltbSearchResult::default()
    }
}

// Values from the live game-page JSON for Portal 2 (docs/research/metadata-apis.md §6.3); the search endpoint
// returns the same keys with `release_world` as a year.
fn portal_2() -> HltbSearchResult {
    HltbSearchResult {
        game_alias: Some(String::new()),
        game_image: Some("Portal2cover.jpg".to_string()),
        comp_plus: Some(49570.0),
        comp_100: Some(82821.0),
        comp_all: Some(38322.0),
        profile_steam: Some(620.0),
        ..entry(7231, "Portal 2", Some("game"), Some(30885.0), Some(2011))
    }
}
fn portal() -> HltbSearchResult {
    HltbSearchResult {
        game_alias: Some(String::new()),
        comp_plus: Some(14400.0),
        comp_100: Some(36000.0),
        ..entry(7230, "Portal", Some("game"), Some(10800.0), Some(2007))
    }
}
fn portal_dlc() -> HltbSearchResult {
    entry(
        9000,
        "Portal 2: Sixense MotionPack",
        Some("dlc"),
        Some(7200.0),
        Some(2011),
    )
}
fn portal_mel() -> HltbSearchResult {
    entry(
        25000,
        "Portal Stories: Mel",
        Some("game"),
        Some(21600.0),
        Some(2015),
    )
}
fn witcher() -> HltbSearchResult {
    HltbSearchResult {
        game_alias: Some("The Witcher: Enhanced Edition".to_string()),
        ..entry(
            10270,
            "The Witcher",
            Some("game"),
            Some(129600.0),
            Some(2007),
        )
    }
}
fn megaman() -> HltbSearchResult {
    HltbSearchResult {
        game_alias: Some("Rockman X".to_string()),
        ..entry(5806, "Mega Man X", Some("game"), Some(10800.0), Some(1993))
    }
}
fn no_times() -> HltbSearchResult {
    entry(1, "Half-Life 3", Some("game"), None, Some(2030))
}

fn results() -> Vec<HltbSearchResult> {
    vec![
        portal_2(),
        portal(),
        portal_dlc(),
        portal_mel(),
        witcher(),
        megaman(),
        no_times(),
    ]
}

/// `pickBestHltbMatch(title, year, results, options)?.result.game_id`.
fn picked(
    title: &str,
    year: Option<i64>,
    results: &[HltbSearchResult],
    options: PickBestHltbMatchOptions,
) -> Option<i64> {
    pick_best_hltb_match(title, year, results, options).map(|best| best.result.game_id)
}

fn plain() -> PickBestHltbMatchOptions {
    PickBestHltbMatchOptions::default()
}

fn no_dlc() -> PickBestHltbMatchOptions {
    PickBestHltbMatchOptions {
        no_dlc: true,
        ..plain()
    }
}

fn on(consoles: &[String]) -> PickBestHltbMatchOptions {
    PickBestHltbMatchOptions {
        consoles: Some(consoles.to_vec()),
        ..plain()
    }
}

fn times(value: Value) -> HltbTimes {
    serde_json::from_value(value).expect("valid times")
}

fn portal_2_times() -> HltbTimes {
    times(json!({ "main": 8.6, "extra": 13.8, "completionist": 23, "combined": false }))
}

// --- title matching ---

#[test]
fn normalises_titles_and_strips_edition_suffixes() {
    assert_eq!(
        normalize_title("The Witcher® 3: Wild Hunt – Game of the Year Edition"),
        "the witcher 3 wild hunt game of the year edition"
    );
    assert_eq!(
        normalize_title("Pokémon Rouge & Bleu"),
        "pokemon rouge and bleu"
    );
    assert_eq!(
        strip_edition(&normalize_title(
            "The Witcher 3: Wild Hunt - Game of the Year Edition"
        )),
        "the witcher 3 wild hunt"
    );
    assert_eq!(
        strip_edition(&normalize_title("Fallout 3: Game of the Year Edition")),
        "fallout 3"
    );
    assert_eq!(strip_edition("resident evil 4 hd"), "resident evil 4");
    assert_eq!(strip_edition("deluxe edition"), "deluxe edition");
}

#[test]
fn scores_whole_titles_higher_than_prefixes() {
    assert_eq!(title_similarity("portal 2", "portal 2"), 1.0);
    assert!(title_similarity("portal", "portal 2") < 0.8);
    assert_eq!(
        title_similarity("the witcher 3 wild hunt", "the witcher 3 wild hunt"),
        1.0
    );
    assert!(title_similarity("mega man x", "megaman x") > 0.5);
    assert_eq!(title_similarity("", "x"), 0.0);
}

#[test]
fn picks_the_best_match_using_the_title_aliases_and_the_release_year() {
    let all = results();
    let pick = |title: &str, year: Option<i64>| picked(title, year, &all, plain());
    assert_eq!(pick("Portal 2", Some(2011)), Some(7231));
    assert_eq!(pick("Portal 2", None), Some(7231));
    assert_eq!(pick("Portal", Some(2007)), Some(7230));
    assert_eq!(pick("Portal", None), Some(7230));
    assert_eq!(
        pick("The Witcher: Enhanced Edition", Some(2008)),
        Some(10270)
    );
    assert_eq!(pick("Rockman X", Some(1993)), Some(5806));
    assert_eq!(pick("Portal Stories - Mel", Some(2015)), Some(25000));
}

#[test]
fn matches_a_port_released_years_after_hltbs_entry_but_not_an_entry_years_after_the_stores() {
    // Phoenix Wright: Ace Attorney Trilogy: HLTB's only entry is the 2014 compilation, Steam's port is from 2019.
    let trilogy = HltbSearchResult {
        comp_all: Some(241785.0),
        comp_lvl_combine: Some(1.0),
        ..entry(
            23310,
            "Phoenix Wright: Ace Attorney Trilogy",
            Some("compil"),
            Some(217587.0),
            Some(2014),
        )
    };
    assert_eq!(
        picked(
            "Phoenix Wright: Ace Attorney Trilogy",
            Some(2019),
            &[trilogy],
            plain()
        ),
        Some(23310)
    );
    // A remake on HLTB (2023) is not the 2008 game a store sells under the same name.
    let remake = entry(2, "Dead Space", None, Some(3600.0), Some(2023));
    let score = pick_best_hltb_match(
        "Dead Space",
        Some(2008),
        std::slice::from_ref(&remake),
        None,
    )
    .map_or(0.0, |best| best.score);
    assert!(score < 1.0);
    // The entry of the right year still wins over an older one of the same name.
    let original = entry(1, "Dead Space", None, Some(3600.0), Some(2008));
    assert_eq!(
        picked("Dead Space", Some(2023), &[original, remake], plain()),
        Some(2)
    );
}

#[test]
fn rejects_unrelated_titles_wrong_years_and_entries_without_times() {
    let all = results();
    assert_eq!(picked("Half-Life 2", Some(2004), &all, plain()), None);
    assert_eq!(picked("Half-Life 3", Some(2030), &all, plain()), None);
    assert_eq!(
        picked("Portal", Some(2011), &[portal_2(), portal_dlc()], plain()),
        None
    );
    assert_eq!(picked("", Some(2011), &all, plain()), None);
    assert_eq!(picked("Portal 2", Some(2011), &[], plain()), None);
}

#[test]
fn converts_hltb_seconds_to_hours_with_one_decimal() {
    assert_eq!(hltb_times_of(&portal_2()), Some(portal_2_times()));
    let none = HltbSearchResult {
        comp_plus: Some(0.0),
        comp_100: Some(0.0),
        ..entry(1, "x", None, Some(0.0), None)
    };
    assert_eq!(hltb_times_of(&none), None);
    let extra = HltbSearchResult {
        comp_plus: Some(3600.0),
        ..entry(1, "x", None, None, None)
    };
    assert_eq!(
        hltb_times_of(&extra),
        Some(times(json!({ "extra": 1, "combined": false })))
    );
}

#[test]
fn reads_hltbs_solo_time_for_a_game_whose_play_styles_are_combined_no_main_story_box_on_its_page() {
    // Phoenix Wright: Ace Attorney Trilogy (#23310) as HLTB's search answered it: Solo 67.2 h.
    let trilogy = HltbSearchResult {
        comp_plus: Some(247920.0),
        comp_100: Some(259994.0),
        comp_all: Some(241785.0),
        comp_lvl_combine: Some(1.0),
        ..entry(
            23310,
            "Phoenix Wright: Ace Attorney Trilogy",
            Some("compil"),
            Some(217587.0),
            None,
        )
    };
    let read = hltb_times_of(&trilogy).expect("times");
    assert_eq!(read.solo, Some(67.2));
    assert_eq!(read.combined, Some(true));
    assert_eq!(read.main, Some(60.4));
    // A separate-styles game has no Solo time, its Main Story stands.
    let separate = HltbSearchResult {
        comp_lvl_combine: Some(0.0),
        ..trilogy
    };
    assert_eq!(hltb_times_of(&separate).and_then(|times| times.solo), None);
    // No Main Story time at all: Solo fills in, whatever the styles.
    let solo_only = |id: i64, name: &str, all: f64, combine: f64| HltbSearchResult {
        comp_all: Some(all),
        comp_lvl_combine: Some(combine),
        ..entry(id, name, None, None, None)
    };
    assert_eq!(
        hltb_times_of(&solo_only(2, "y", 7200.0, 0.0)),
        Some(times(json!({ "solo": 2, "combined": false })))
    );
    // A combined game with only a Solo time is still a match.
    assert_eq!(
        hltb_times_of(&solo_only(3, "z", 3600.0, 1.0)),
        Some(times(json!({ "solo": 1, "combined": true })))
    );
}

#[test]
fn searches_with_the_words_hltbs_names_have_no_wrapping_dashes_plus_splits() {
    // The Steam title of HLTB's "Kingdom Hearts HD 1.5 + 2.5 ReMIX" (#42802): searched as given, HLTB found nothing.
    assert_eq!(
        hltb_search_terms("KINGDOM HEARTS -HD 1.5+2.5 ReMIX-"),
        ["KINGDOM", "HEARTS", "HD", "1.5", "2.5", "ReMIX"]
    );
    assert_eq!(hltb_search_terms("Half-Life 2"), ["Half-Life", "2"]);
}

#[test]
fn finds_the_game_of_a_store_game_plus_add_on_title_never_a_number_joined_by_plus() {
    let base = Some("KINGDOM HEARTS III".to_string());
    assert_eq!(bundle_base("KINGDOM HEARTS III + Re Mind (DLC)"), base);
    assert_eq!(bundle_base("KINGDOM HEARTS III + Re Mind"), base);
    assert_eq!(bundle_base("Kingdom Hearts HD 1.5 + 2.5 ReMIX"), None);
    assert_eq!(bundle_base("KINGDOM HEARTS -HD 1.5+2.5 ReMIX-"), None);
    assert_eq!(bundle_base("Portal 2"), None);
    // Searched in full first (HLTB lists some bundles as one entry), then the game's own name.
    assert_eq!(
        search_variants("KINGDOM HEARTS III + Re Mind (DLC)"),
        ["KINGDOM HEARTS III + Re Mind (DLC)", "KINGDOM HEARTS III"]
    );
}

fn like_portal_2(id: i64, name: &str, game_type: &str, year: i64) -> HltbSearchResult {
    HltbSearchResult {
        game_id: id,
        game_name: name.to_string(),
        game_type: Some(game_type.to_string()),
        release_world: Some(ReleaseWorld::Number(year as f64)),
        ..portal_2()
    }
}

#[test]
fn never_takes_a_dlc_entry_for_a_game_plus_add_on_title() {
    let results = [
        like_portal_2(74017, "Kingdom Hearts III Re:Mind", "dlc", 2020),
        like_portal_2(13157, "Kingdom Hearts III", "game", 2019),
    ];
    assert_eq!(
        picked(
            "KINGDOM HEARTS III + Re Mind",
            Some(2020),
            &results,
            plain()
        ),
        Some(74017)
    );
    // Without DLC entries, the game itself is the closest name.
    assert_eq!(
        picked(
            "KINGDOM HEARTS III + Re Mind",
            Some(2020),
            &results,
            no_dlc()
        ),
        Some(13157)
    );
    assert_eq!(
        picked("KINGDOM HEARTS III", Some(2020), &results, no_dlc()),
        Some(13157)
    );
}

#[test]
fn builds_search_terms_and_progressively_broader_variants() {
    assert_eq!(
        hltb_search_terms("The Witcher® 3: Wild Hunt – Game of the Year Edition"),
        ["The", "Witcher", "3", "Wild", "Hunt", "Game", "of", "the", "Year", "Edition"]
    );
    assert_eq!(
        hltb_search_terms("Spider-Man: Miles Morales"),
        ["Spider-Man", "Miles", "Morales"]
    );
    assert_eq!(
        search_variants("The Witcher 3: Wild Hunt - Game of the Year Edition"),
        [
            "The Witcher 3: Wild Hunt - Game of the Year Edition",
            "The Witcher 3: Wild Hunt",
            "The Witcher 3"
        ]
    );
    assert_eq!(search_variants("Portal 2"), ["Portal 2"]);
    // A short series label first: HLTB lists the game by its name alone (howlongtobeat.com/game/3722).
    assert_eq!(
        search_variants("007: From Russia with Love"),
        ["007: From Russia with Love", "From Russia with Love"]
    );
    assert_eq!(
        search_variants("007 - From Russia with Love"),
        ["007 - From Russia with Love", "From Russia with Love"]
    );
    assert_eq!(search_variants("Halo: Reach"), ["Halo: Reach", "Reach"]);
    // ...and the match is still judged against the whole title: a game named only "Reach" is not Halo: Reach.
    assert_eq!(
        picked(
            "Halo: Reach",
            Some(2010),
            &[entry(1, "Reach", Some("game"), Some(3600.0), Some(2010))],
            plain()
        ),
        None
    );
    let russia = HltbSearchResult {
        game_alias: Some("Desde Rusia con Amor, 007: Russia Yori Ai Okomete".to_string()),
        comp_plus: Some(29049.0),
        comp_100: Some(37361.0),
        ..entry(
            3722,
            "From Russia with Love",
            Some("game"),
            Some(22897.0),
            Some(2005),
        )
    };
    assert_eq!(
        picked("007: From Russia with Love", Some(2005), &[russia], plain()),
        Some(3722)
    );
    assert_eq!(
        search_variants("DOOM Eternal (Deluxe Edition)"),
        ["DOOM Eternal (Deluxe Edition)", "DOOM Eternal"]
    );
}

// --- same name, another year or console ---

// HLTB names a later game of an older one's name with its year.
fn on_platforms(id: i64, name: &str, year: i64, platforms: &str, main: f64) -> HltbSearchResult {
    HltbSearchResult {
        profile_platform: Some(platforms.to_string()),
        ..entry(id, name, Some("game"), Some(main), Some(year))
    }
}
fn ssx_2000() -> HltbSearchResult {
    on_platforms(8981, "SSX", 2000, "PlayStation 2", 18000.0)
}
fn ssx_2012() -> HltbSearchResult {
    on_platforms(8982, "SSX (2012)", 2012, "PlayStation 3, Xbox 360", 28800.0)
}
fn ssx_3() -> HltbSearchResult {
    on_platforms(
        8983,
        "SSX 3",
        2003,
        "PlayStation 2, Xbox, Nintendo GameCube",
        36000.0,
    )
}
fn ssx() -> [HltbSearchResult; 3] {
    [ssx_2000(), ssx_2012(), ssx_3()]
}
fn zelda() -> [HltbSearchResult; 3] {
    [
        on_platforms(
            10035,
            "The Legend of Zelda: Link's Awakening",
            1993,
            "Game Boy",
            50400.0,
        ),
        on_platforms(
            10036,
            "The Legend of Zelda: Link's Awakening DX",
            1998,
            "Game Boy Color",
            54000.0,
        ),
        on_platforms(
            68235,
            "The Legend of Zelda: Link's Awakening (2019)",
            2019,
            "Nintendo Switch",
            52200.0,
        ),
    ]
}
const ROM: &str = "The Legend of Zelda Link's Awakening";

#[test]
fn reads_the_year_in_an_entrys_name_as_its_year_not_as_part_of_the_name() {
    assert_eq!(picked("SSX", Some(2012), &ssx(), plain()), Some(8982));
    assert_eq!(picked("SSX", Some(2000), &ssx(), plain()), Some(8981));
    // The name's year is the entry's when HLTB gives no other.
    let undated = HltbSearchResult {
        release_world: Some(ReleaseWorld::Number(0.0)),
        ..ssx_2012()
    };
    assert_eq!(
        picked("SSX", Some(2012), &[ssx_2000(), undated], plain()),
        Some(8982)
    );
    // Alone it is a match too (it was none: "SSX (2012)" is far from "SSX" as it stands).
    assert_eq!(
        picked("SSX", Some(2012), &[ssx_2012(), ssx_3()], plain()),
        Some(8982)
    );
    assert_eq!(picked(ROM, Some(2019), &zelda(), plain()), Some(68235));
    assert_eq!(picked(ROM, Some(1993), &zelda(), plain()), Some(10035));
}

#[test]
fn without_a_year_keeps_the_entry_named_without_one_unless_the_console_says_otherwise() {
    assert_eq!(picked("SSX", None, &ssx(), plain()), Some(8981));
    let ps3 = hltb_consoles_for("ps3", Some("Sony PlayStation 3"));
    let ps2 = hltb_consoles_for("ps2", Some("Sony PlayStation 2"));
    let x360 = hltb_consoles_for("xbox360", Some("Microsoft Xbox 360"));
    assert_eq!(picked("SSX", None, &ssx(), on(&ps3)), Some(8982));
    assert_eq!(picked("SSX", None, &ssx(), on(&ps2)), Some(8981));
    assert_eq!(picked("SSX", None, &ssx(), on(&x360)), Some(8982));
    let nsw = hltb_consoles_for("switch", Some("Nintendo Switch"));
    let gb = hltb_consoles_for("gb", Some("Nintendo Game Boy"));
    assert_eq!(picked(ROM, None, &zelda(), on(&nsw)), Some(68235));
    assert_eq!(picked(ROM, None, &zelda(), on(&gb)), Some(10035));
}

#[test]
fn never_needs_the_console_an_entry_hltb_lists_elsewhere_or_nowhere_still_matches() {
    let ps3 = hltb_consoles_for("ps3", Some("Sony PlayStation 3"));
    assert_eq!(
        picked("SSX", Some(2000), &[ssx_2000()], on(&ps3)),
        Some(8981)
    );
    let unlisted = HltbSearchResult {
        profile_platform: None,
        ..ssx_2012()
    };
    assert_eq!(picked("SSX", Some(2012), &[unlisted], on(&ps3)), Some(8982));
    // The year outweighs the console (a PlayStation 2 classic sold on the PlayStation 3).
    assert_eq!(picked("SSX", Some(2000), &ssx(), on(&ps3)), Some(8981));
}

#[test]
fn knows_hltbs_own_names_of_consoles() {
    assert!(
        hltb_consoles_for("psx", Some("Sony PlayStation 1")).contains(&"PlayStation".to_string())
    );
    assert!(
        hltb_consoles_for("snes", Some("Nintendo SNES (Super Nintendo)"))
            .contains(&"Super Nintendo".to_string())
    );
    assert!(hltb_consoles_for("pc", None).is_empty());
    // "PlayStation" (the first one) is not the PlayStation 3.
    let ps1 = HltbSearchResult {
        profile_platform: Some("PlayStation".to_string()),
        ..ssx_2000()
    };
    let ps3 = hltb_consoles_for("ps3", Some("Sony PlayStation 3"));
    assert_eq!(
        pick_best_hltb_match("SSX", None, &[ps1], on(&ps3)).map(|best| best.score),
        Some(1.0)
    );
}

#[test]
fn tells_which_recorded_lookups_the_year_in_a_name_could_have_got_wrong() {
    assert!(year_tag_hidden("SSX", 2012, None));
    assert!(year_tag_hidden("SSX", 2012, true));
    // A long title was close enough to its entry with a year: matched then as now.
    assert!(!year_tag_hidden(ROM, 2019, None));
    assert!(!year_tag_hidden(ROM, 2019, true));
    assert!(!year_tag_hidden("", 2012, None));
}

// --- wire format ---

#[test]
fn sends_the_payload_the_site_front_end_sends() {
    let payload = build_search_payload(&["portal".to_string(), "2".to_string()]);
    assert_eq!(
        payload,
        json!({
            "searchType": "games",
            "searchTerms": ["portal", "2"],
            "searchPage": 1,
            "size": 20,
            "searchOptions": {
                "games": {
                    "userId": 0,
                    "platform": "",
                    "sortCategory": "popular",
                    "rangeCategory": "main",
                    "rangeTime": { "min": null, "max": null },
                    "gameplay": { "perspective": "", "flow": "", "genre": "" },
                    "year": "",
                    "modifier": ""
                },
                "users": { "sortCategory": "postcount" },
                "lists": { "sortCategory": "follows" },
                "filter": "",
                "sort": 0,
                "randomizer": 0
            },
            "useCache": true
        })
    );
}

#[test]
fn finds_the_search_route_in_the_site_chunk() {
    // Verbatim from howlongtobeat.com's chunk 1ip4u_c7v73bt.js (2026-10-29).
    let chunk = r#"useCache:!(c?.user_id>0)},r=await fetch("/api/search/site",{method:"POST",headers:{"Content-Type":"application/json","x-auth-token":t},body:JSON.stringify(a)})"#;
    assert_eq!(
        extract_search_path(chunk).as_deref(),
        Some("/api/search/site")
    );
    assert_eq!(
        extract_search_path(
            r#"fetch("/api/user",{method:"POST",headers:{"Content-Type":"application/json"}})"#
        ),
        None
    );
}

// --- hltbLookup ---

#[derive(Debug, Clone)]
struct Call {
    url: String,
    method: String,
    request: FetchRequest,
    body: Value,
}

impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.request.header(name)
    }

    fn terms(&self) -> Vec<String> {
        serde_json::from_value(self.body["searchTerms"].clone()).expect("search terms")
    }
}

type Calls = Arc<Mutex<Vec<Call>>>;

fn stub_fetch(handler: impl Fn(&Call) -> FetchResponse + Send + Sync + 'static) -> Calls {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let call = Call {
            url: request.url.clone(),
            method: request.method.clone(),
            body: request.body.as_ref().map_or(Value::Null, |body| {
                serde_json::from_slice(body).expect("a JSON body")
            }),
            request,
        };
        recorded.lock().push(call.clone());
        let response = handler(&call);
        async move { Ok(response) }.boxed()
    })));
    calls
}

fn text(status: u16, body: &str) -> FetchResponse {
    FetchResponse {
        status,
        body: body.as_bytes().to_vec(),
        ..FetchResponse::default()
    }
}

fn json_answer(status: u16, body: Value) -> FetchResponse {
    FetchResponse {
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        ..text(status, &body.to_string())
    }
}

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `beforeEach` (the module's state is reset) and, when dropped, `afterEach` (the stub is removed).
struct Turn {
    _serial: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

async fn turn() -> Turn {
    let serial = SERIAL.lock().await;
    reset_hltb_state();
    Turn { _serial: serial }
}

#[tokio::test(start_paused = true)]
async fn mints_a_session_searches_with_the_token_and_honeypot_and_caches_the_answer() {
    let _turn = turn().await;
    let calls = stub_fetch(|call| {
        if call.url.contains("/api/search/site/init") {
            return json_answer(
                200,
                json!({ "token": "tok-1", "hpKey": "hp_k", "hpVal": "hp_v" }),
            );
        }
        if call.url == "https://howlongtobeat.com/api/search/site" {
            assert_eq!(call.header("x-auth-token"), Some("tok-1"));
            assert_eq!(call.header("x-hp-key"), Some("hp_k"));
            assert_eq!(call.header("x-hp-val"), Some("hp_v"));
            assert!(call
                .header("user-agent")
                .is_some_and(|agent| agent.starts_with("Mozilla/5.0")));
            assert_eq!(call.header("origin"), Some("https://howlongtobeat.com"));
            assert_eq!(call.header("referer"), Some("https://howlongtobeat.com/"));
            assert_eq!(call.body["hp_k"], json!("hp_v"));
            assert_eq!(call.body["searchTerms"], json!(["Portal", "2"]));
            return json_answer(
                200,
                json!({
                    "category": "games",
                    "count": 4,
                    "pageCurrent": 1,
                    "data": [portal(), portal_2(), portal_dlc(), portal_mel()]
                }),
            );
        }
        text(404, "nope")
    });
    assert_eq!(
        hltb_lookup("Portal 2", Some(2011), None).await,
        Some(portal_2_times())
    );
    assert_eq!(calls.lock().len(), 2);
    assert_eq!(
        hltb_lookup("Portal 2", Some(2011), None).await,
        Some(portal_2_times())
    );
    assert_eq!(calls.lock().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn searches_the_game_of_game_plus_add_on_only_when_the_part_after_plus_is_an_add_on() {
    let _turn = turn().await;
    let searched: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = searched.clone();
    stub_fetch(move |call| {
        if call.url.contains("/init") {
            return json_answer(200, json!({ "token": "tok" }));
        }
        let terms = call.terms().join(" ");
        seen.lock().push(terms.clone());
        let data = match terms.as_str() {
            "KINGDOM HEARTS III Re Mind" => vec![like_portal_2(
                74017,
                "Kingdom Hearts III Re:Mind",
                "dlc",
                2020,
            )],
            "KINGDOM HEARTS III" => vec![
                like_portal_2(13157, "Kingdom Hearts III", "game", 2019),
                like_portal_2(74017, "Kingdom Hearts III Re:Mind", "dlc", 2020),
            ],
            "Bayonetta Vanquish" => vec![like_portal_2(
                72802,
                "Bayonetta & Vanquish 10th Anniversary Bundle",
                "compil",
                2020,
            )],
            "Bayonetta" => vec![like_portal_2(966, "Bayonetta", "game", 2009)],
            _ => Vec::new(),
        };
        json_answer(200, json!({ "data": data }))
    });
    // HLTB lists the add-on as a DLC entry: the game itself is looked up and matched.
    assert_eq!(
        hltb_lookup("KINGDOM HEARTS III + Re Mind", Some(2020), None)
            .await
            .and_then(|times| times.main),
        Some(8.6)
    );
    assert_eq!(
        *searched.lock(),
        ["KINGDOM HEARTS III Re Mind", "KINGDOM HEARTS III"]
    );
    // Two games: never only the first one's times.
    assert_eq!(
        hltb_lookup("Bayonetta + Vanquish", Some(2020), None).await,
        None
    );
    assert!(!searched.lock().iter().any(|terms| terms == "Bayonetta"));
}

#[tokio::test(start_paused = true)]
async fn renews_a_rejected_session_once_and_reuses_it_afterwards() {
    let _turn = turn().await;
    let minted = Arc::new(AtomicUsize::new(0));
    let mints = minted.clone();
    let calls = stub_fetch(move |call| {
        if call.url.contains("/init") {
            let n = mints.fetch_add(1, Ordering::SeqCst) + 1;
            return json_answer(200, json!({ "token": format!("tok-{n}") }));
        }
        if call.header("x-auth-token") == Some("tok-1") {
            return json_answer(403, json!({ "error": "expired" }));
        }
        json_answer(200, json!({ "data": [portal(), portal_2()] }))
    });
    assert_eq!(
        hltb_lookup("Portal", Some(2007), None).await,
        Some(times(
            json!({ "main": 3, "extra": 4, "completionist": 10, "combined": false })
        ))
    );
    assert_eq!(minted.load(Ordering::SeqCst), 2);
    assert_eq!(
        hltb_lookup("Portal 2", None, None).await,
        Some(portal_2_times())
    );
    assert_eq!(minted.load(Ordering::SeqCst), 2);
    let posts = calls.lock().iter().filter(|c| c.method == "POST").count();
    assert_eq!(posts, 3);
}

#[tokio::test(start_paused = true)]
async fn broadens_the_search_when_the_exact_title_finds_nothing() {
    let _turn = turn().await;
    let searches: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = searches.clone();
    stub_fetch(move |call| {
        if call.url.contains("/init") {
            return json_answer(200, json!({ "token": "t" }));
        }
        let terms = call.terms();
        let data = if terms.len() > 3 {
            Vec::new()
        } else {
            vec![witcher()]
        };
        seen.lock().push(terms);
        json_answer(200, json!({ "data": data }))
    });
    assert_eq!(
        hltb_lookup(
            "The Witcher: Enhanced Edition Director's Cut",
            Some(2008),
            None
        )
        .await,
        Some(times(json!({ "main": 36, "combined": false })))
    );
    assert_eq!(
        json!(*searches.lock()),
        json!([
            ["The", "Witcher", "Enhanced", "Edition", "Director's", "Cut"],
            ["The", "Witcher", "Director's", "Cut"],
            ["The", "Witcher"]
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn never_throws_failures_bad_json_and_empty_titles_yield_null() {
    let _turn = turn().await;
    stub_fetch(|_| text(503, "<html>blocked</html>"));
    assert_eq!(hltb_lookup("Portal 2", Some(2011), None).await, None);
    stub_fetch(|call| {
        if call.url.contains("/init") {
            json_answer(200, json!({}))
        } else {
            json_answer(200, json!({ "data": [] }))
        }
    });
    assert_eq!(hltb_lookup("Portal 2", Some(2011), None).await, None);
    assert_eq!(hltb_lookup("   ", None, None).await, None);
    stub_fetch(|call| {
        if call.url.contains("/init") {
            json_answer(200, json!({ "token": "t" }))
        } else {
            json_answer(200, json!({ "data": [no_times()] }))
        }
    });
    assert_eq!(hltb_lookup("Half-Life 3", Some(2030), None).await, None);
}

#[tokio::test(start_paused = true)]
async fn pauses_lookups_after_repeated_failures() {
    let _turn = turn().await;
    let calls = stub_fetch(|_| text(500, "down"));
    for i in 0..3 {
        assert_eq!(hltb_lookup(&format!("Game {i}"), None, None).await, None);
    }
    let before = calls.lock().len();
    assert_eq!(hltb_lookup("Another Game", None, None).await, None);
    assert_eq!(calls.lock().len(), before);
}

#[tokio::test(start_paused = true)]
async fn re_discovers_the_search_route_from_the_site_scripts_after_a_404() {
    let _turn = turn().await;
    let calls = stub_fetch(|call| {
        let path = call
            .url
            .strip_prefix("https://howlongtobeat.com")
            .unwrap_or("");
        match path {
            "/api/search/site" => text(404, "gone"),
            "/" => text(
                200,
                r#"<script src="/_next/static/chunks/a.js" defer=""></script><script src="/_next/static/chunks/b.js" defer=""></script>"#,
            ),
            "/_next/static/chunks/a.js" => text(200, "console.log(1)"),
            "/_next/static/chunks/b.js" => text(
                200,
                r#"r=await fetch("/api/find/games",{method:"POST",headers:{"Content-Type":"application/json","x-auth-token":t},body:JSON.stringify(a)})"#,
            ),
            "/api/find/games" => {
                assert_eq!(call.header("x-auth-token"), Some("new"));
                json_answer(200, json!({ "data": [portal_2()] }))
            }
            _ if path == "/api/search/site/init" || path.starts_with("/api/search/site/init?") => {
                json_answer(200, json!({ "token": "old" }))
            }
            _ if path.starts_with("/api/find/games/init") => {
                json_answer(200, json!({ "token": "new" }))
            }
            _ => text(500, &format!("unexpected {}", call.url)),
        }
    });
    assert_eq!(
        hltb_lookup("Portal 2", Some(2011), None).await,
        Some(portal_2_times())
    );
    let stamp = Regex::new(r"\?t=\d+$").expect("a regex");
    let urls: Vec<String> = calls
        .lock()
        .iter()
        .map(|c| stamp.replace(&c.url, "").into_owned())
        .collect();
    assert_eq!(
        urls,
        [
            "https://howlongtobeat.com/api/search/site/init",
            "https://howlongtobeat.com/api/search/site",
            "https://howlongtobeat.com/",
            "https://howlongtobeat.com/_next/static/chunks/a.js",
            "https://howlongtobeat.com/_next/static/chunks/b.js",
            "https://howlongtobeat.com/api/find/games/init",
            "https://howlongtobeat.com/api/find/games"
        ]
    );
}
