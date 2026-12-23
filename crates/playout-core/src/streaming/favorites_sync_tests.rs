use std::collections::HashSet;

use chrono::DateTime;
use playout_shared::types::Game;
use serde_json::{json, Value};

use super::favorites_sync::{
    combined_favorite, combined_states, copies_to_change, favorite_at_ms, favorite_groups,
    parse_favorite_entries, pick_favorite, proposals, FavoriteChange, FavoriteEntry, FavoriteGroup,
    FavoritePick, FavoriteState, MAX_FAVORITE_ENTRIES,
};
use super::remote_library::{
    build_remote_library, host_offer, local_matches, sanitize_host_game, HostGame, HostOfferInput,
    HostOfferOptions,
};

fn game(id: &str, source: &str, title: &str, partial: Value) -> Game {
    let mut base = json!({
        "id": id,
        "source": source,
        "title": title,
        "externalId": id.split_once(':').map_or("", |(_, rest)| rest),
        "platformId": if source == "rom" { "snes" } else { source },
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Value::Object(partial)) = (base.as_object_mut(), partial) {
        base.extend(partial);
    }
    serde_json::from_value(base).expect("a game")
}

/// What crosses the wire, checked as the client checks it.
fn offer_of(games: &[Game]) -> Vec<HostGame> {
    host_offer(games, HostOfferOptions::default())
        .iter()
        .map(|g| serde_json::to_value(g).expect("JSON"))
        .filter_map(|g| sanitize_host_game(&g))
        .collect()
}

fn ms(iso: &str) -> i64 {
    DateTime::parse_from_rfc3339(iso)
        .expect("a date")
        .timestamp_millis()
}

/// `new Date(at).toISOString()`.
fn iso(at: i64) -> String {
    DateTime::from_timestamp_millis(at)
        .expect("a date")
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn now() -> i64 {
    ms("2026-11-17T12:00:00.000Z")
}

fn t1() -> i64 {
    ms("2026-11-10T10:00:00.000Z")
}

fn t2() -> i64 {
    ms("2026-11-12T10:00:00.000Z")
}

fn entry(id: &str, favorite: bool, at: i64) -> FavoriteEntry {
    FavoriteEntry {
        id: id.into(),
        favorite,
        at,
    }
}

fn state(favorite: bool, at: i64) -> FavoriteState {
    FavoriteState { favorite, at }
}

fn change(id: &str, favorite: bool) -> FavoriteChange {
    FavoriteChange {
        id: id.into(),
        favorite,
    }
}

#[test]
fn reads_the_time_and_treats_none_a_broken_one_or_an_ancient_one_as_never_changed() {
    let at = |favorite_at: Option<&str>| favorite_at_ms(&(true, favorite_at.map(str::to_string)));
    assert_eq!(at(Some(&iso(t1()))), t1());
    assert_eq!(at(None), 0);
    assert_eq!(at(Some("yesterday")), 0);
    assert_eq!(at(Some("1970-01-01T00:00:00.000Z")), 0);
}

#[test]
fn keeps_the_valid_entries_the_first_of_each_id_on_this_pc_clock() {
    let skew = 60_000; // their clock is a minute ahead
    let raw = json!([
        { "id": "steam:1", "favorite": true, "at": t1() + skew },
        { "id": "steam:1", "favorite": false, "at": t2() },
        { "id": "steam:2", "favorite": false, "at": 0 },
        { "id": "", "favorite": true, "at": t1() },
        { "id": "steam:3", "favorite": "yes", "at": t1() },
        { "id": "steam:4", "favorite": true, "at": -5 },
        { "id": "bad\u{0}id", "favorite": true, "at": t1() },
        { "id": "x".repeat(513), "favorite": true, "at": t1() },
        "nope"
    ]);
    assert_eq!(
        parse_favorite_entries(&raw, now(), skew as f64),
        Some(vec![
            entry("steam:1", true, t1()),
            entry("steam:2", false, 0)
        ])
    );
}

#[test]
fn ignores_a_clock_difference_under_a_second_the_request_timing() {
    let raw = json!([{ "id": "a", "favorite": true, "at": t1() }]);
    assert_eq!(
        parse_favorite_entries(&raw, now(), 400.0),
        Some(vec![entry("a", true, t1())])
    );
}

#[test]
fn drops_an_entry_dated_more_than_a_day_ahead_and_refuses_what_is_not_a_list_or_too_long() {
    let ahead = json!([{ "id": "a", "favorite": true, "at": now() + 2 * 86_400_000 }]);
    assert_eq!(parse_favorite_entries(&ahead, now(), None), Some(vec![]));
    assert_eq!(
        parse_favorite_entries(&json!({ "id": "a" }), now(), None),
        None
    );
    assert_eq!(parse_favorite_entries(&Value::Null, now(), None), None);
    let many: Vec<Value> = (0..=MAX_FAVORITE_ENTRIES)
        .map(|i| json!({ "id": format!("g{i}"), "favorite": true, "at": t1() }))
        .collect();
    assert_eq!(parse_favorite_entries(&json!(many), now(), None), None);
}

fn pick(mine: (bool, i64), theirs: (bool, i64), theirs_is_host: bool) -> FavoritePick {
    pick_favorite(
        &state(mine.0, mine.1),
        &state(theirs.0, theirs.1),
        theirs_is_host,
    )
}

#[test]
fn the_newer_change_wins_and_agreeing_copies_need_nothing() {
    assert_eq!(
        pick((false, t1()), (true, t2()), false),
        FavoritePick::Theirs
    );
    assert_eq!(pick((false, t2()), (true, t1()), true), FavoritePick::Mine);
    assert_eq!(pick((true, t1()), (true, t2()), true), FavoritePick::Same);
}

#[test]
fn a_change_beats_a_favourite_never_changed_even_an_unfavourite() {
    assert_eq!(pick((true, 0), (false, t1()), false), FavoritePick::Theirs);
    assert_eq!(pick((false, t1()), (true, 0), true), FavoritePick::Mine);
}

#[test]
fn between_two_never_changed_the_favourite_wins_an_exact_tie_goes_to_the_host() {
    assert_eq!(pick((false, 0), (true, 0), false), FavoritePick::Theirs);
    assert_eq!(pick((true, 0), (false, 0), true), FavoritePick::Mine);
    assert_eq!(
        pick((false, t1()), (true, t1()), true),
        FavoritePick::Theirs
    );
    assert_eq!(pick((false, t1()), (true, t1()), false), FavoritePick::Mine);
}

#[test]
fn any_copy_is_a_favourite_dated_by_the_newest_favourite_copy_else_the_newest_copy() {
    // A copy turned off later does not date the favourite another copy still is.
    assert_eq!(
        combined_favorite(&[(false, Some(iso(t2()))), (true, Some(iso(t1())))]),
        state(true, t1())
    );
    assert_eq!(
        combined_states(&[state(true, t1()), state(true, t2()), state(false, t2() + 1)]),
        state(true, t2())
    );
    assert_eq!(combined_favorite::<Game>(&[]), state(false, 0));
    assert_eq!(
        combined_states(&[state(false, 0), state(false, t1())]),
        state(false, t1())
    );
}

#[test]
fn an_unfavourite_of_a_second_copy_does_not_bring_back_a_favourite_the_other_pc_removed_later() {
    // Client: Steam copy S a favourite from before the sync (no time); GOG copy G favourited at T1, unfavourited at T2.
    let local = [
        game("steam:9", "steam", "Game", json!({ "favorite": true })),
        game(
            "gog:9",
            "gog",
            "Game",
            json!({ "favorite": false, "favoriteAt": iso(t2()) }),
        ),
    ];
    // The host unfavourited its copy at T1.5, before the client's T2.
    let host_at = (t1() + t2()) / 2;
    let mine = combined_favorite(&local);
    assert_eq!(mine, state(true, 0));
    assert_eq!(
        pick_favorite(&mine, &state(false, host_at), true),
        FavoritePick::Theirs
    );
    assert_eq!(copies_to_change(&local, false), [change("steam:9", false)]);
}

#[test]
fn groups_the_copies_both_pcs_have_by_the_same_identity_the_remote_library_uses() {
    let released = |date: &str| json!({ "metadata": { "releaseDate": date } });
    let host_games = offer_of(&[
        game("steam:620", "steam", "Portal 2", json!({})),
        // The same game in two stores on the host, and once on this PC (years agree).
        game("steam:1", "steam", "Hollow Knight", released("2017-02-24")),
        game("gog:1", "gog", "Hollow Knight", released("2017-02-24")),
        // A ROM: same system and file.
        game(
            "rom:snes:abc",
            "rom",
            "Mega Man X",
            json!({ "externalId": "snes/MMX.sfc" }),
        ),
        // Only the title agrees, years 1993 and 2016: different games, never linked.
        game("steam:2", "steam", "Doom", released("2016")),
        // A cross-store pair with one year missing: the Library shows it as this PC's card (alsoOnHost), so linked.
        game("gog:5", "gog", "Celeste 64", released("2024")),
        // Only on the host.
        game("steam:3", "steam", "Celeste", json!({})),
    ]);
    let local = [
        game("steam:620", "steam", "Portal 2", json!({})),
        game("epic:hk", "epic", "Hollow Knight", released("2017-01-01")),
        game(
            "rom:snes:zzz",
            "rom",
            "MMX",
            json!({ "externalId": "snes/MMX.chd" }),
        ),
        game("gog:doom", "gog", "DOOM", released("1993")),
        game("steam:c64", "steam", "Celeste 64", json!({})),
    ];
    let groups = favorite_groups(&host_games, &local_matches(&local, &host_games));
    // The same matches the Library folds: every linked host game has no card of its own there, and no other.
    let lib = build_remote_library(
        &local,
        &[HostOfferInput {
            host_id: "h".into(),
            host_name: "H".into(),
            games: host_games
                .iter()
                .map(|g| serde_json::to_value(g).expect("JSON"))
                .collect(),
            ..Default::default()
        }],
        None,
    );
    let cards: HashSet<&str> = lib.games.iter().map(|g| g.id.as_str()).collect();
    let mut folded: Vec<&str> = host_games
        .iter()
        .map(|h| h.id.as_str())
        .filter(|id| !cards.contains(format!("remote:h:{id}").as_str()))
        .collect();
    folded.sort_unstable();
    let mut linked: Vec<&str> = groups
        .iter()
        .flat_map(|g| g.host.iter().map(|h| h.id.as_str()))
        .collect();
    linked.sort_unstable();
    assert_eq!(folded, linked);

    let mut shape: Vec<(Vec<&str>, Vec<&str>)> = groups
        .iter()
        .map(|g| {
            let mut host: Vec<&str> = g.host.iter().map(|h| h.id.as_str()).collect();
            let mut local: Vec<&str> = g.local.iter().map(|l| l.id.as_str()).collect();
            host.sort_unstable();
            local.sort_unstable();
            (host, local)
        })
        .collect();
    shape.sort();
    assert_eq!(
        shape,
        [
            (vec!["gog:1", "steam:1"], vec!["epic:hk"]),
            (vec!["gog:5"], vec!["steam:c64"]),
            (vec!["rom:snes:abc"], vec!["rom:snes:zzz"]),
            (vec!["steam:620"], vec!["steam:620"]),
        ]
    );
}

/// The host's copy of a game, as its offer carries it.
fn hk(id: &str, favorite: bool) -> HostGame {
    let source = id.split(':').next().unwrap_or_default();
    offer_of(&[game(id, source, "HK", json!({ "favorite": favorite }))])
        .pop()
        .expect("offered")
}

fn mine(favorite: bool) -> Game {
    game(
        "epic:hk",
        "epic",
        "HK",
        json!({ "favorite": favorite, "favoriteAt": iso(t2()) }),
    )
}

fn group(local: Game, host: Vec<HostGame>) -> FavoriteGroup {
    FavoriteGroup {
        local: vec![local],
        host,
    }
}

#[test]
fn turning_on_goes_to_one_host_copy_turning_off_to_every_host_copy_that_is_a_favourite() {
    assert_eq!(
        proposals(&group(
            mine(true),
            vec![hk("steam:1", false), hk("gog:1", false)]
        )),
        [entry("steam:1", true, t2())]
    );
    assert_eq!(
        proposals(&group(
            mine(false),
            vec![hk("steam:1", true), hk("gog:1", true)]
        )),
        [entry("steam:1", false, t2()), entry("gog:1", false, t2())]
    );
}

#[test]
fn nothing_for_a_copy_that_is_not_a_favourite_and_never_changed_it_cannot_win() {
    let never = game("epic:hk", "epic", "HK", json!({}));
    assert_eq!(proposals(&group(never, vec![hk("steam:1", true)])), []);
}

#[test]
fn nothing_when_both_agree() {
    assert_eq!(
        proposals(&group(
            mine(true),
            vec![hk("steam:1", false), hk("gog:1", true)]
        )),
        []
    );
}

/// The copies `a` (not installed), `b` (installed) and `c` (the preferred one).
fn copies() -> [Game; 3] {
    [
        game("steam:1", "steam", "A", json!({ "installed": false })),
        game("gog:1", "gog", "A", json!({})),
        game(
            "epic:1",
            "epic",
            "A",
            json!({ "user": { "preferredCopy": true } }),
        ),
    ]
}

fn favorite(game: Game) -> Game {
    Game {
        favorite: true,
        ..game
    }
}

#[test]
fn a_favourite_goes_on_one_copy_the_preferred_one_else_an_installed_one_else_the_first() {
    let [a, b, c] = copies();
    assert_eq!(
        copies_to_change(&[a.clone(), b.clone(), c], true),
        [change("epic:1", true)]
    );
    assert_eq!(
        copies_to_change(&[a.clone(), b.clone()], true),
        [change("gog:1", true)]
    );
    assert_eq!(
        copies_to_change(std::slice::from_ref(&a), true),
        [change("steam:1", true)]
    );
    assert_eq!(copies_to_change(&[a, favorite(b)], true), []);
}

#[test]
fn an_unfavourite_clears_every_copy_that_is_one() {
    let [a, b, c] = copies();
    assert_eq!(
        copies_to_change(&[favorite(a), b, favorite(c)], false),
        [change("steam:1", false), change("epic:1", false)]
    );
}
