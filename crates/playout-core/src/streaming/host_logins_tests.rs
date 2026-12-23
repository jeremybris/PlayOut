// Port of src/main/streaming/host-logins.test.ts: the logins a host shares with its paired computers, and what a
// client takes from them.

use playout_shared::defaults::default_settings;
use playout_shared::types::ScrapersSettings;
use serde_json::{json, Value};

use super::host_logins::{
    logins_to_fill, logins_to_share, LoginsToFillOptions, SharedService, SHARED_LOGINS,
};

/// Default (empty) scrapers with some services' fields set.
///
/// PORT-NOTE: the TS set an `enabled` field on igdb too, to show that only the shared fields are sent; the typed
/// credentials have no such field, so the tests set igdb's own unshared one (`changedAt`) instead.
fn scrapers(set: Value) -> ScrapersSettings {
    let mut s = serde_json::to_value(default_settings().scrapers).unwrap();
    for (service, fields) in set.as_object().unwrap() {
        for (field, value) in fields.as_object().unwrap() {
            s[service][field] = value.clone();
        }
    }
    serde_json::from_value(s).unwrap()
}

fn empty() -> ScrapersSettings {
    scrapers(json!({}))
}

fn share(host: &ScrapersSettings) -> Value {
    serde_json::to_value(logins_to_share(host)).unwrap()
}

/// The patch (as JSON) and the services filled.
fn fill(mine: &ScrapersSettings, theirs: &Value) -> (Value, Vec<SharedService>) {
    let result = logins_to_fill(mine, theirs, LoginsToFillOptions::default());
    (serde_json::to_value(result.patch).unwrap(), result.filled)
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn share_shares_nothing_when_no_login_is_set() {
    assert_eq!(share(&empty()), json!({}));
}

#[test]
fn share_shares_only_the_services_with_a_field_set_each_with_all_its_fields() {
    let shared = share(&scrapers(json!({
        "steamgriddb": { "apiKey": "fake-key-1" },
        "screenscraper": { "user": "fake-user" },
        "retroachievements": { "username": "fake-ra", "apiKey": "fake-key-2" }
    })));
    let mut services = keys(&shared);
    services.sort_unstable();
    assert_eq!(
        services,
        ["retroachievements", "screenscraper", "steamgriddb"]
    );
    assert_eq!(shared["steamgriddb"], json!({ "apiKey": "fake-key-1" }));
    assert_eq!(
        shared["screenscraper"],
        json!({ "devId": "", "devPassword": "", "user": "fake-user", "password": "" })
    );
    assert_eq!(
        shared["retroachievements"],
        json!({ "username": "fake-ra", "apiKey": "fake-key-2" })
    );
}

#[test]
fn share_sends_only_the_shared_fields_trimmed_blank_only_values_count_as_unset() {
    let shared = share(&scrapers(json!({
        "igdb": {
            "clientId": "  fake-id  ",
            "clientSecret": "fake-secret",
            "changedAt": "2026-11-17T12:00:00.000Z"
        },
        "thegamesdb": { "apiKey": "   " }
    })));
    assert_eq!(
        shared,
        json!({ "igdb": { "clientId": "fake-id", "clientSecret": "fake-secret" } })
    );
}

#[test]
fn fill_fills_only_the_services_this_pc_has_no_login_for() {
    let (patch, filled) = fill(
        &scrapers(json!({ "steamgriddb": { "apiKey": "my-fake-key" } })),
        &json!({
            "steamgriddb": { "apiKey": "fake-key-1" },
            "thegamesdb": { "apiKey": "fake-key-2" }
        }),
    );
    assert_eq!(filled, [SharedService::Thegamesdb]);
    assert_eq!(patch, json!({ "thegamesdb": { "apiKey": "fake-key-2" } }));
}

#[test]
fn fill_never_overwrites_a_partly_set_service() {
    let (patch, filled) = fill(
        &scrapers(json!({
            "screenscraper": { "user": "my-user" },
            "igdb": { "clientSecret": "mine" }
        })),
        &json!({
            "screenscraper": {
                "devId": "d", "devPassword": "p", "user": "their-user", "password": "pw"
            },
            "igdb": { "clientId": "fake-id", "clientSecret": "fake-secret" }
        }),
    );
    assert_eq!(filled, []);
    assert_eq!(patch, json!({}));
}

#[test]
fn fill_fills_missing_fields_of_a_taken_service_with_empty_strings_the_whole_service_as_a_unit() {
    let (patch, _) = fill(
        &empty(),
        &json!({ "screenscraper": { "user": "fake-user" } }),
    );
    assert_eq!(
        patch,
        json!({
            "screenscraper": {
                "devId": "", "devPassword": "", "user": "fake-user", "password": ""
            }
        })
    );
}

#[test]
fn fill_copies_steam_as_a_unit_both_the_api_key_and_the_steam_id64() {
    let theirs = json!({ "steam": { "apiKey": "fake-key-1", "steamId64": "76561190000000000" } });
    let (patch, filled) = fill(&empty(), &theirs);
    assert_eq!(filled, [SharedService::Steam]);
    assert_eq!(patch, theirs);
    // A PC with only its own SteamID64 keeps its Steam login whole: the host's key is not mixed in.
    let mine = scrapers(json!({ "steam": { "steamId64": "76561190000000001" } }));
    assert_eq!(fill(&mine, &theirs), (json!({}), vec![]));
}

#[test]
fn fill_trims_what_it_takes() {
    let (patch, _) = fill(
        &empty(),
        &json!({
            "retroachievements": { "username": "  fake-ra ", "apiKey": "\tfake-key-1\n" }
        }),
    );
    assert_eq!(
        patch,
        json!({ "retroachievements": { "username": "fake-ra", "apiKey": "fake-key-1" } })
    );
}

#[test]
fn fill_rejects_an_answer_that_is_not_an_object() {
    for bad in [
        Value::Null,
        json!("fake-key-1"),
        json!(42),
        json!(true),
        json!([]),
        json!([{ "steamgriddb": {} }]),
    ] {
        assert_eq!(fill(&empty(), &bad), (json!({}), vec![]));
    }
    let none = logins_to_fill(&empty(), None::<&Value>, LoginsToFillOptions::default());
    assert!(none.patch.is_empty() && none.filled.is_empty());
}

#[test]
fn fill_rejects_a_service_that_is_not_an_object_or_has_a_field_of_the_wrong_type() {
    let (patch, filled) = fill(
        &empty(),
        &json!({
            "steamgriddb": "fake-key-1",
            "thegamesdb": ["fake-key-2"],
            "igdb": { "clientId": 123, "clientSecret": "fake-secret" },
            "steam": { "apiKey": "fake-key-3", "steamId64": 76561190000000000_i64 },
            "retroachievements": { "username": "fake-ra", "apiKey": { "nested": "x" } },
            "screenscraper": { "user": "fake-user" }
        }),
    );
    assert_eq!(filled, [SharedService::Screenscraper]);
    assert_eq!(keys(&patch), ["screenscraper"]);
}

#[test]
fn fill_rejects_over_long_values_more_than_500_characters_and_takes_500() {
    let (_, filled) = fill(
        &empty(),
        &json!({
            "steamgriddb": { "apiKey": "k".repeat(501) },
            "thegamesdb": { "apiKey": "k".repeat(500) }
        }),
    );
    assert_eq!(filled, [SharedService::Thegamesdb]);
}

#[test]
fn fill_skips_a_service_the_settings_schema_would_refuse_steams_steam_id64_the_ra_username() {
    let (patch, filled) = fill(
        &empty(),
        &json!({
            "steam": { "apiKey": "fake-key-1", "steamId64": "7".repeat(33) },
            "retroachievements": { "username": "u".repeat(101), "apiKey": "fake-key-2" },
            "thegamesdb": { "apiKey": "fake-key-3" }
        }),
    );
    assert_eq!(filled, [SharedService::Thegamesdb]);
    assert_eq!(patch, json!({ "thegamesdb": { "apiKey": "fake-key-3" } }));
    // At the limits they are taken.
    let (_, filled) = fill(
        &empty(),
        &json!({
            "steam": { "apiKey": "fake-key-1", "steamId64": "7".repeat(32) },
            "retroachievements": { "username": "u".repeat(100), "apiKey": "fake-key-2" }
        }),
    );
    assert_eq!(
        filled,
        [SharedService::Steam, SharedService::Retroachievements]
    );
}

#[test]
fn fill_ignores_unknown_services_and_unknown_extra_fields() {
    let (patch, filled) = fill(
        &empty(),
        &json!({
            "mobygames": { "apiKey": "fake-key-1" },
            "steamgriddb": { "apiKey": "fake-key-3", "extra": "x".repeat(1000), "enabled": 5 }
        }),
    );
    assert_eq!(filled, [SharedService::Steamgriddb]);
    assert_eq!(patch, json!({ "steamgriddb": { "apiKey": "fake-key-3" } }));
    assert!(patch.get("mobygames").is_none());
}

#[test]
fn fill_takes_nothing_from_a_service_whose_fields_are_all_blank() {
    let theirs = json!({ "steamgriddb": { "apiKey": "   " }, "thegamesdb": {} });
    assert_eq!(fill(&empty(), &theirs), (json!({}), vec![]));
}

#[test]
fn fill_round_trips_a_client_takes_everything_a_host_shares_when_it_has_nothing() {
    let host = scrapers(json!({
        "steamgriddb": { "apiKey": "fake-key-1" },
        "igdb": { "clientId": "fake-id", "clientSecret": "fake-secret" },
        "steam": { "apiKey": "fake-key-2", "steamId64": "76561190000000000" }
    }));
    let (patch, filled) = fill(&empty(), &share(&host));
    let mut names: Vec<&str> = filled.iter().map(|s| s.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["igdb", "steam", "steamgriddb"]);
    assert_eq!(patch, share(&host));
    assert_eq!(SHARED_LOGINS.len(), 6);
}

#[test]
fn fill_leaves_out_the_services_kept_the_same_another_way_igdb_both_ways() {
    let host = scrapers(json!({
        "steamgriddb": { "apiKey": "fake-key-1" },
        "igdb": { "clientId": "fake-id", "clientSecret": "fake-secret" }
    }));
    let result = logins_to_fill(
        &empty(),
        &share(&host),
        LoginsToFillOptions {
            skip: Some(vec![SharedService::Igdb]),
        },
    );
    assert_eq!(result.filled, [SharedService::Steamgriddb]);
    assert!(result.patch.igdb.is_none());
}
