// Port of src/main/achievements/steam.test.ts.
//
// PORT-NOTE: the TS tests stubbed the global `fetch`. The requests of steam.rs (and of the steam_store functions it
// calls) go through `crate::scrapers::http`, so `stub_fetch` below is the one place that touches that module's test
// seam: it installs a fetch that routes by URL prefix and records every request. Everything else in this file only
// uses `Route`, `Call` and `Stub`.
//
// The TS also replaced `RateLimiter` with one that never waits ("it would only slow the suite down"); the real
// limiters run here, which costs a few short waits and changes no expectation.

use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{AchievementsInfo, AchievementsInfoListItem, AchievementsProvider};
use serde_json::{json, Value};

use super::steam::{
    steam_achievement_count, steam_achievements_progress, steam_achievements_with_token,
    steam_game_achievements, SteamAuthError, SteamCredential, SteamKeyCredential, SteamProgress,
    SteamTokenCredential, PROGRESS_BATCH,
};
use crate::scrapers::http::{set_fetch_for_tests, FetchRequest, FetchResponse, HttpError};

#[derive(Clone)]
enum Body {
    Text(String),
    Json(Value),
}

#[derive(Clone)]
struct Route {
    status: u16,
    body: Option<Body>,
    content_type: Option<&'static str>,
}

impl Route {
    fn json(status: u16, body: Value) -> Route {
        Route {
            status,
            body: Some(Body::Json(body)),
            content_type: None,
        }
    }

    fn text(status: u16, body: &str) -> Route {
        Route {
            status,
            body: Some(Body::Text(body.to_string())),
            content_type: None,
        }
    }

    fn empty(status: u16) -> Route {
        Route {
            status,
            body: None,
            content_type: None,
        }
    }

    fn xml(status: u16, body: &str) -> Route {
        Route {
            content_type: Some("text/xml"),
            ..Route::text(status, body)
        }
    }
}

#[derive(Clone, Debug)]
struct Call {
    url: String,
    method: String,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    body: Option<String>,
}

impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// `new URL(call.url).searchParams.get(name)`.
    fn query(&self, name: &str) -> Option<String> {
        url::Url::parse(&self.url)
            .ok()?
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    /// `[...new URLSearchParams(call.body).entries()]`.
    fn form(&self) -> Vec<(String, String)> {
        url::form_urlencoded::parse(self.body.as_deref().unwrap_or("").as_bytes())
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    fn form_get(&self, name: &str) -> Option<String> {
        self.form()
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }
}

type RouteFn = Arc<dyn Fn(&Call) -> Route + Send + Sync>;

/// A route that always answers the same.
fn fixed(route: Route) -> RouteFn {
    Arc::new(move |_| route.clone())
}

struct Stub {
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Stub {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }
}

/// The stub is the process's one fetch: the tests of this file run one at a time.
static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// afterEach: `vi.unstubAllGlobals()`.
struct Unstub<'a> {
    _serial: tokio::sync::MutexGuard<'a, ()>,
}

impl Drop for Unstub<'_> {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

async fn serial() -> Unstub<'static> {
    Unstub {
        _serial: FETCH.lock().await,
    }
}

/// fetch stub keyed by URL prefix; records every request with its body.
fn stub_fetch(routes: Vec<(&str, RouteFn)>) -> Stub {
    let routes: Vec<(String, RouteFn)> = routes
        .into_iter()
        .map(|(prefix, route)| (prefix.to_string(), route))
        .collect();
    let calls: Arc<Mutex<Vec<Call>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let call = Call {
            url: request.url.clone(),
            method: request.method.to_uppercase(),
            headers: request
                .headers
                .iter()
                .map(|(name, value)| (name.to_lowercase(), value.clone()))
                .collect(),
            body: request
                .body
                .as_ref()
                .map(|body| String::from_utf8_lossy(body).into_owned()),
        };
        recorded.lock().push(call.clone());
        let response = match routes
            .iter()
            .find(|(prefix, _)| call.url.starts_with(prefix.as_str()))
        {
            None => FetchResponse {
                status: 404,
                headers: Vec::new(),
                body: b"not found".to_vec(),
                ..Default::default()
            },
            Some((_, route)) => {
                let route = route(&call);
                FetchResponse {
                    status: route.status,
                    headers: vec![(
                        "content-type".to_string(),
                        route.content_type.unwrap_or("application/json").to_string(),
                    )],
                    body: match route.body {
                        None => Vec::new(),
                        Some(Body::Text(text)) => text.into_bytes(),
                        Some(Body::Json(value)) => value.to_string().into_bytes(),
                    },
                    ..Default::default()
                }
            }
        };
        async move { Ok(response) }.boxed()
    })));
    Stub { calls }
}

const STEAM_ID: &str = "76561198000000101";
const PROGRESS: &str = "https://api.steampowered.com/IPlayerService/GetAchievementsProgress/v1/";
const GAME_ACHIEVEMENTS: &str =
    "https://api.steampowered.com/IPlayerService/GetGameAchievements/v1/";
const TOP_ACHIEVEMENTS: &str =
    "https://api.steampowered.com/IPlayerService/GetTopAchievementsForGames/v1/";
const PLAYER: &str = "https://api.steampowered.com/ISteamUserStats/GetPlayerAchievements/v1/";
const SCHEMA: &str = "https://api.steampowered.com/ISteamUserStats/GetSchemaForGame/v2/";
const STORE_DETAILS: &str = "https://store.steampowered.com/api/appdetails";
const COMMUNITY: &str =
    "https://steamcommunity.com/profiles/76561198000000101/stats/620/achievements/";
const ICONS: &str = "https://cdn.cloudflare.steamstatic.com/steamcommunity/public/images/apps/620";

fn token() -> SteamTokenCredential {
    SteamTokenCredential {
        steam_id64: STEAM_ID.to_string(),
        access_token: "TOKEN123".to_string(),
    }
}

fn token_credential() -> SteamCredential {
    SteamCredential::Token(token())
}

fn key_credential() -> SteamCredential {
    SteamCredential::Key(SteamKeyCredential {
        steam_id64: STEAM_ID.to_string(),
        key: "KEY123".to_string(),
    })
}

fn progress_body(rows: &[(i64, i64, i64)]) -> Route {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(appid, unlocked, total)| json!({ "appid": appid, "unlocked": unlocked, "total": total }))
        .collect();
    Route::json(200, json!({ "response": { "achievement_progress": rows } }))
}

/// Three live achievements plus an archived one, shaped like GetGameAchievements for app 620.
fn defs() -> Route {
    Route::json(
        200,
        json!({
            "response": {
                "achievements": [
                    {
                        "internal_name": "ACH.WAKE_UP",
                        "localized_name": "Wake Up Call",
                        "localized_desc": "Survive the manual override",
                        "icon": "aaa111.jpg",
                        "icon_gray": "aaa111_gray.jpg",
                        "hidden": false
                    },
                    {
                        "internal_name": "ACH.LASER",
                        "localized_name": " Undiscouraged ",
                        "localized_desc": "",
                        "icon": "bbb222.jpg",
                        "icon_gray": "bbb222_gray.jpg",
                        "hidden": true
                    },
                    {
                        "internal_name": "ACH.BRIDGE",
                        "localized_name": "Bridge Over Troubling Water",
                        "icon": "ccc333.jpg",
                        "icon_gray": "ccc333_gray.jpg"
                    },
                    {
                        "internal_name": "ACH.OLD",
                        "localized_name": "Retired",
                        "icon": "ddd444.jpg",
                        "archived": true
                    },
                    { "localized_name": "No internal name", "icon": "eee555.jpg" }
                ]
            }
        }),
    )
}

/// `call.url.split('?')[0]`.
fn paths(calls: &[Call]) -> Vec<String> {
    calls
        .iter()
        .map(|call| call.url.split('?').next().unwrap_or("").to_string())
        .collect()
}

fn is_auth_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<SteamAuthError>().is_some()
}

/// `/key=|access_token=/`.
fn has_credential(url: &str) -> bool {
    url.contains("key=") || url.contains("access_token=")
}

// --- steamAchievementsProgress ---

#[tokio::test]
async fn posts_a_form_with_the_access_token_steam_id_and_indexed_app_ids_and_maps_the_rows() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![(
        PROGRESS,
        fixed(progress_body(&[(620, 3, 51), (400, 0, 15), (0, 1, 1)])),
    )]);
    let out = steam_achievements_progress(&[620, 400], &token_credential())
        .await
        .expect("the progress");
    assert_eq!(
        out.into_iter().collect::<Vec<_>>(),
        vec![
            (
                620,
                SteamProgress {
                    unlocked: 3,
                    total: 51
                }
            ),
            (
                400,
                SteamProgress {
                    unlocked: 0,
                    total: 15
                }
            ),
        ]
    );
    let calls = stub.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.url, PROGRESS);
    assert_eq!(call.method, "POST");
    assert_eq!(
        call.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(call.form_get("access_token").as_deref(), Some("TOKEN123"));
    assert_eq!(call.form_get("key"), None);
    assert_eq!(call.form_get("steamid").as_deref(), Some(STEAM_ID));
    assert_eq!(call.form_get("appids[0]").as_deref(), Some("620"));
    assert_eq!(call.form_get("appids[1]").as_deref(), Some("400"));
    // The credential never travels in the URL.
    assert!(!call.url.contains("TOKEN123"));
}

#[tokio::test]
async fn reads_each_app_with_get_player_achievements_when_given_a_web_api_key_get_achievements_progress_refuses_keys(
) {
    let _serial = serial().await;
    let stub = stub_fetch(vec![(
        PLAYER,
        Arc::new(|call: &Call| {
            if call.query("appid").as_deref() == Some("10") {
                return Route::json(
                    200,
                    json!({
                        "playerstats": {
                            "success": true,
                            "achievements": [
                                { "apiname": "A", "achieved": 1 },
                                { "apiname": "B", "achieved": 0 },
                                { "apiname": "C", "achieved": 1 }
                            ]
                        }
                    }),
                );
            }
            // A game without achievements.
            Route::json(
                400,
                json!({ "playerstats": { "error": "Requested app has no stats", "success": false } }),
            )
        }),
    )]);
    let out = steam_achievements_progress(&[10, 2640], &key_credential())
        .await
        .expect("the progress");
    assert_eq!(
        out.into_iter().collect::<Vec<_>>(),
        vec![(
            10,
            SteamProgress {
                unlocked: 2,
                total: 3
            }
        )]
    );
    let calls = stub.calls();
    assert_eq!(
        calls.iter().map(|c| c.method.as_str()).collect::<Vec<_>>(),
        vec!["GET", "GET"]
    );
    assert!(!calls.iter().any(|c| c.url.starts_with(PROGRESS)));
    assert_eq!(calls[0].query("key").as_deref(), Some("KEY123"));
    assert_eq!(calls[0].query("steamid").as_deref(), Some(STEAM_ID));
    assert_eq!(calls[0].query("appid").as_deref(), Some("10"));
}

#[tokio::test]
async fn throws_steam_auth_error_when_steam_answers_a_key_401_or_403() {
    let _serial = serial().await;
    for status in [401, 403] {
        stub_fetch(vec![(PLAYER, fixed(Route::text(status, "Forbidden")))]);
        let err = steam_achievements_progress(&[620], &key_credential())
            .await
            .expect_err("a refused key");
        assert!(is_auth_error(&err), "status {status}: {err}");
    }
}

#[tokio::test]
async fn splits_the_app_ids_into_batches_of_progress_batch_indexing_each_batch_from_0() {
    let _serial = serial().await;
    let ids: Vec<i64> = (1..=(PROGRESS_BATCH as i64 * 2 + 5)).collect();
    let app_ids = |call: &Call| -> Vec<(String, String)> {
        call.form()
            .into_iter()
            .filter(|(key, _)| key.starts_with("appids["))
            .collect()
    };
    let stub = stub_fetch(vec![(
        PROGRESS,
        Arc::new(move |call: &Call| {
            let rows: Vec<(i64, i64, i64)> = app_ids(call)
                .into_iter()
                .map(|(_, value)| (value.parse().expect("an app id"), 1, 2))
                .collect();
            progress_body(&rows)
        }),
    )]);
    let out = steam_achievements_progress(&ids, &token_credential())
        .await
        .expect("the progress");
    let calls = stub.calls();
    assert_eq!(calls.len(), 3);
    let batches: Vec<Vec<(String, String)>> = calls.iter().map(app_ids).collect();
    assert_eq!(
        batches.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![PROGRESS_BATCH, PROGRESS_BATCH, 5]
    );
    assert_eq!(
        batches[1][0],
        ("appids[0]".to_string(), (PROGRESS_BATCH + 1).to_string())
    );
    assert_eq!(
        batches[2][4],
        ("appids[4]".to_string(), ids.len().to_string())
    );
    assert_eq!(out.len(), ids.len());
}

#[tokio::test]
async fn makes_no_request_for_an_empty_list() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![]);
    let out = steam_achievements_progress(&[], &token_credential())
        .await
        .expect("the progress");
    assert_eq!(out.len(), 0);
    assert_eq!(stub.calls().len(), 0);
}

#[tokio::test]
async fn throws_steam_auth_error_when_steam_answers_401_or_403() {
    let _serial = serial().await;
    for status in [401, 403] {
        stub_fetch(vec![(PROGRESS, fixed(Route::text(status, "Unauthorized")))]);
        let err = steam_achievements_progress(&[620], &token_credential())
            .await
            .expect_err("a refused token");
        assert!(is_auth_error(&err), "status {status}: {err}");
    }
}

#[tokio::test]
async fn rethrows_other_http_failures_unchanged() {
    let _serial = serial().await;
    stub_fetch(vec![(PROGRESS, fixed(Route::text(404, "gone")))]);
    let err = steam_achievements_progress(&[620], &token_credential())
        .await
        .expect_err("a failed request");
    assert!(!is_auth_error(&err));
    assert_eq!(
        err.downcast_ref::<HttpError>()
            .map(|http| http.status as i64),
        Some(404)
    );
}

// --- steamAchievementsWithToken ---

/// One entry of the expected list.
fn item(
    id: &str,
    name: &str,
    description: Option<&str>,
    unlocked: bool,
    icon: &str,
    hidden: bool,
) -> AchievementsInfoListItem {
    AchievementsInfoListItem {
        id: id.to_string(),
        name: name.to_string(),
        description: description.map(str::to_string),
        unlocked,
        unlocked_at: None,
        icon: Some(format!("{ICONS}/{icon}")),
        hidden: Some(hidden),
        ..Default::default()
    }
}

#[tokio::test]
async fn merges_the_definitions_with_the_top_achievements_unlocks_by_icon_file_then_by_name() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![
        (GAME_ACHIEVEMENTS, fixed(defs())),
        (PROGRESS, fixed(progress_body(&[(620, 2, 3)]))),
        (
            TOP_ACHIEVEMENTS,
            fixed(Route::json(
                200,
                json!({
                    "response": {
                        "games": [
                            {
                                "appid": 620,
                                "total_achievements": 3,
                                "achievements": [
                                    // Matched by icon file name though the name differs.
                                    { "name": "Renamed", "icon": format!("{ICONS}/AAA111.jpg") },
                                    // No icon match: matched by trimmed, case-folded name.
                                    { "name": "undiscouraged", "icon": "unknown.jpg" }
                                ]
                            }
                        ]
                    }
                }),
            )),
        ),
    ]);
    let info = steam_achievements_with_token(620, &token())
        .await
        .expect("the achievements");
    assert_eq!(
        info,
        Some(AchievementsInfo {
            provider: Some(AchievementsProvider::Steam),
            total: 3,
            unlocked: 2,
            list: vec![
                item(
                    "ACH.WAKE_UP",
                    "Wake Up Call",
                    Some("Survive the manual override"),
                    true,
                    "aaa111.jpg",
                    false
                ),
                item("ACH.LASER", "Undiscouraged", None, true, "bbb222.jpg", true),
                item(
                    "ACH.BRIDGE",
                    "Bridge Over Troubling Water",
                    None,
                    false,
                    "ccc333_gray.jpg",
                    false
                ),
            ],
            ..Default::default()
        })
    );
    let calls = stub.calls();
    assert_eq!(calls[0].query("appid").as_deref(), Some("620"));
    assert_eq!(calls[0].query("access_token"), None);
    let top = calls
        .iter()
        .find(|c| c.url.starts_with(TOP_ACHIEVEMENTS))
        .expect("the top achievements request");
    assert_eq!(top.query("access_token").as_deref(), Some("TOKEN123"));
    assert_eq!(top.query("steamid").as_deref(), Some(STEAM_ID));
    assert_eq!(top.query("appids[0]").as_deref(), Some("620"));
    assert_eq!(top.query("max_achievements").as_deref(), Some("3"));
    // The full list matched the progress count: no community fallback.
    assert!(!calls
        .iter()
        .any(|c| c.url.starts_with("https://steamcommunity.com")));
}

#[tokio::test]
async fn skips_the_unlock_lookups_when_the_player_has_none() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![
        (GAME_ACHIEVEMENTS, fixed(defs())),
        (PROGRESS, fixed(progress_body(&[(620, 0, 3)]))),
    ]);
    let info = steam_achievements_with_token(620, &token())
        .await
        .expect("the achievements")
        .expect("a list");
    assert_eq!(info.unlocked, 0);
    assert!(info.list.iter().all(|a| !a.unlocked));
    assert_eq!(
        paths(&stub.calls()),
        vec![GAME_ACHIEVEMENTS.to_string(), PROGRESS.to_string()]
    );
}

#[tokio::test]
async fn reads_the_public_stats_page_with_unlock_times_when_the_top_list_is_short_of_the_count() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![
        (GAME_ACHIEVEMENTS, fixed(defs())),
        (PROGRESS, fixed(progress_body(&[(620, 3, 3)]))),
        (
            TOP_ACHIEVEMENTS,
            fixed(Route::json(
                200,
                json!({
                    "response": { "games": [{ "appid": 620, "achievements": [{ "name": "x", "icon": "aaa111.jpg" }] }] }
                }),
            )),
        ),
        (
            COMMUNITY,
            fixed(Route::xml(
                200,
                r#"<?xml version="1.0" encoding="UTF-8"?>
<playerstats>
  <achievements>
    <achievement closed="1"><apiname>ach.wake_up</apiname><unlockTimestamp>1303084800</unlockTimestamp></achievement>
    <achievement closed="1"><apiname>ACH.LASER</apiname><unlockTimestamp>1303171200</unlockTimestamp></achievement>
    <achievement closed="1"><apiname>ACH.BRIDGE</apiname></achievement>
    <achievement closed="0"><apiname>ACH.OLD</apiname></achievement>
  </achievements>
</playerstats>"#,
            )),
        ),
    ]);
    let info = steam_achievements_with_token(620, &token())
        .await
        .expect("the achievements")
        .expect("a list");
    assert_eq!(info.unlocked, 3);
    assert_eq!(
        info.list
            .iter()
            .map(|a| (a.id.as_str(), a.unlocked, a.unlocked_at.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("ACH.WAKE_UP", true, Some("2011-04-18T00:00:00.000Z")),
            ("ACH.LASER", true, Some("2011-04-19T00:00:00.000Z")),
            ("ACH.BRIDGE", true, None),
        ]
    );
    let calls = stub.calls();
    let community = calls
        .iter()
        .find(|c| c.url.starts_with(COMMUNITY))
        .expect("the stats page request");
    assert_eq!(community.query("xml").as_deref(), Some("1"));
    assert!(!community.url.contains("TOKEN123"));
}

#[tokio::test]
async fn keeps_the_unlocked_count_from_progress_when_the_list_stays_short_private_profile() {
    let _serial = serial().await;
    stub_fetch(vec![
        (GAME_ACHIEVEMENTS, fixed(defs())),
        (PROGRESS, fixed(progress_body(&[(620, 2, 3)]))),
        (
            TOP_ACHIEVEMENTS,
            fixed(Route::json(
                200,
                json!({
                    "response": { "games": [{ "appid": 620, "achievements": [{ "name": "x", "icon": "aaa111.jpg" }] }] }
                }),
            )),
        ),
        (
            COMMUNITY,
            fixed(Route::xml(
                200,
                r#"<?xml version="1.0"?><response><error>This profile is private.</error></response>"#,
            )),
        ),
    ]);
    let info = steam_achievements_with_token(620, &token())
        .await
        .expect("the achievements")
        .expect("a list");
    assert_eq!(info.total, 3);
    assert_eq!(
        info.list
            .iter()
            .filter(|a| a.unlocked)
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        vec!["ACH.WAKE_UP"]
    );
    assert_eq!(info.unlocked, 2);
}

#[tokio::test]
async fn survives_a_failing_stats_page_and_never_counts_more_unlocks_than_the_list_has() {
    let _serial = serial().await;
    stub_fetch(vec![
        (GAME_ACHIEVEMENTS, fixed(defs())),
        // Archived achievements count in progress but not in the list.
        (PROGRESS, fixed(progress_body(&[(620, 4, 4)]))),
        (
            TOP_ACHIEVEMENTS,
            fixed(Route::json(200, json!({ "response": { "games": [] } }))),
        ),
        (COMMUNITY, fixed(Route::text(500, "oops"))),
    ]);
    let info = steam_achievements_with_token(620, &token())
        .await
        .expect("the achievements")
        .expect("a list");
    assert_eq!(info.unlocked, 3);
    assert!(!info.list.iter().any(|a| a.unlocked));
}

#[tokio::test]
async fn returns_null_when_the_game_has_no_live_achievement_definitions() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![(
        GAME_ACHIEVEMENTS,
        fixed(Route::json(
            200,
            json!({ "response": { "achievements": [{ "internal_name": "A", "archived": true }] } }),
        )),
    )]);
    assert_eq!(
        steam_achievements_with_token(620, &token())
            .await
            .expect("an answer"),
        None
    );
    stub_fetch(vec![(
        GAME_ACHIEVEMENTS,
        fixed(Route::json(200, json!({ "response": {} }))),
    )]);
    assert_eq!(
        steam_achievements_with_token(620, &token())
            .await
            .expect("an answer"),
        None
    );
    // No progress request once the definitions are empty.
    assert_eq!(paths(&stub.calls()), vec![GAME_ACHIEVEMENTS.to_string()]);
}

#[tokio::test]
async fn throws_steam_auth_error_when_the_top_achievements_call_is_refused() {
    let _serial = serial().await;
    stub_fetch(vec![
        (GAME_ACHIEVEMENTS, fixed(defs())),
        (PROGRESS, fixed(progress_body(&[(620, 1, 3)]))),
        (TOP_ACHIEVEMENTS, fixed(Route::text(401, "Unauthorized"))),
    ]);
    let err = steam_achievements_with_token(620, &token())
        .await
        .expect_err("a refused token");
    assert!(is_auth_error(&err));
}

// --- steamGameAchievements ---

#[tokio::test]
async fn uses_the_i_steam_user_stats_key_path_when_given_a_web_api_key() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![
        (
            SCHEMA,
            fixed(Route::json(
                200,
                json!({
                    "game": {
                        "availableGameStats": {
                            "achievements": [
                                {
                                    "name": "ACH.WAKE_UP",
                                    "displayName": "Wake Up Call",
                                    "hidden": 0,
                                    "icon": "https://cdn/a.jpg",
                                    "icongray": "https://cdn/a_gray.jpg"
                                }
                            ]
                        }
                    }
                }),
            )),
        ),
        (
            PLAYER,
            fixed(Route::json(
                200,
                json!({
                    "playerstats": {
                        "achievements": [{ "apiname": "ACH.WAKE_UP", "achieved": 1, "unlocktime": 1303084800 }],
                        "success": true
                    }
                }),
            )),
        ),
    ]);
    let info = steam_game_achievements(620, &key_credential())
        .await
        .expect("the achievements")
        .expect("a list");
    assert_eq!(info.provider, Some(AchievementsProvider::Steam));
    assert_eq!(info.total, 1);
    assert_eq!(info.unlocked, 1);
    assert_eq!(info.list.len(), 1);
    assert_eq!(info.list[0].id, "ACH.WAKE_UP");
    assert!(info.list[0].unlocked);
    assert_eq!(
        info.list[0].unlocked_at.as_deref(),
        Some("2011-04-18T00:00:00.000Z")
    );
    let calls = stub.calls();
    assert!(calls.iter().all(|c| c.url.contains("/ISteamUserStats/")));
    assert!(calls.iter().all(|c| c.url.contains("key=KEY123")));
}

#[tokio::test]
async fn returns_null_on_the_key_path_when_the_game_has_no_achievements() {
    let _serial = serial().await;
    stub_fetch(vec![(
        SCHEMA,
        fixed(Route::json(
            200,
            json!({ "game": { "gameName": "No stats" } }),
        )),
    )]);
    assert_eq!(
        steam_game_achievements(620, &key_credential())
            .await
            .expect("an answer"),
        None
    );
}

#[tokio::test]
async fn uses_the_i_player_service_token_path_when_given_an_access_token() {
    let _serial = serial().await;
    let stub = stub_fetch(vec![
        (GAME_ACHIEVEMENTS, fixed(defs())),
        (PROGRESS, fixed(progress_body(&[(620, 0, 3)]))),
    ]);
    let info = steam_game_achievements(620, &token_credential())
        .await
        .expect("the achievements")
        .expect("a list");
    assert_eq!(info.provider, Some(AchievementsProvider::Steam));
    assert_eq!(info.total, 3);
    assert_eq!(info.unlocked, 0);
    assert!(!stub
        .calls()
        .iter()
        .any(|c| c.url.contains("/ISteamUserStats/")));
}

// --- steamAchievementCount ---

#[tokio::test]
async fn counts_the_live_achievements_without_any_credential_and_0_is_steams_answer_for_a_game_without_any(
) {
    let _serial = serial().await;
    let stub = stub_fetch(vec![(GAME_ACHIEVEMENTS, fixed(defs()))]);
    assert_eq!(
        steam_achievement_count(620).await.expect("a count"),
        Some(3)
    );
    assert!(!has_credential(&stub.calls()[0].url));
    // Call of Duty: United Offensive (2640): an empty response, and the store page lists none either.
    let cod = stub_fetch(vec![
        (
            GAME_ACHIEVEMENTS,
            fixed(Route::json(200, json!({ "response": {} }))),
        ),
        (
            STORE_DETAILS,
            fixed(Route::json(
                200,
                json!({ "2640": { "success": true, "data": [] } }),
            )),
        ),
    ]);
    assert_eq!(
        steam_achievement_count(2640).await.expect("a count"),
        Some(0)
    );
    let calls = cod.calls();
    assert!(calls[1].url.contains("filters=achievements"));
    assert!(!has_credential(&calls[1].url));
}

#[tokio::test]
async fn does_not_take_one_empty_answer_for_none_the_store_page_has_the_last_word() {
    let _serial = serial().await;
    // GetGameAchievements answers empty for an app it cannot resolve right now; the store lists 51.
    stub_fetch(vec![
        (
            GAME_ACHIEVEMENTS,
            fixed(Route::json(200, json!({ "response": {} }))),
        ),
        (
            STORE_DETAILS,
            fixed(Route::json(
                200,
                json!({ "620": { "success": true, "data": { "achievements": { "total": 51 } } } }),
            )),
        ),
    ]);
    assert_eq!(
        steam_achievement_count(620).await.expect("a count"),
        Some(51)
    );
    // An app the store does not know: nothing can be said.
    stub_fetch(vec![
        (
            GAME_ACHIEVEMENTS,
            fixed(Route::json(200, json!({ "response": {} }))),
        ),
        (
            STORE_DETAILS,
            fixed(Route::json(200, json!({ "9999999": { "success": false } }))),
        ),
    ]);
    assert_eq!(
        steam_achievement_count(9999999).await.expect("an answer"),
        None
    );
    // The store could not be asked: a failure, not "none".
    stub_fetch(vec![
        (
            GAME_ACHIEVEMENTS,
            fixed(Route::json(200, json!({ "response": {} }))),
        ),
        (STORE_DETAILS, fixed(Route::empty(503))),
    ]);
    assert!(steam_achievement_count(2640).await.is_err());
}

#[tokio::test]
async fn throws_when_steam_could_not_be_asked_which_says_nothing_about_the_game() {
    let _serial = serial().await;
    stub_fetch(vec![(GAME_ACHIEVEMENTS, fixed(Route::empty(429)))]);
    assert!(steam_achievement_count(2640).await.is_err());
    stub_fetch(vec![(
        GAME_ACHIEVEMENTS,
        fixed(Route::json(200, json!({}))),
    )]);
    assert!(steam_achievement_count(2640).await.is_err());
}
