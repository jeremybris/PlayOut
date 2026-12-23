// Tests of friends/steam_friends.rs (TS: steam-friends.test.ts). The logger is not mocked: the one test that reads
// what was logged installs a `tracing` subscriber of its own for its thread.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use futures::future::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};

use playout_shared::defaults::default_settings;
use playout_shared::friends::{
    friends_error_text, FriendPresence, FriendsError, FriendsErrorCode, SteamFriend,
};
use playout_shared::i18n::core::{Translate, TranslateVars};
use playout_shared::types::Settings;

use crate::i18n::t_main;
use crate::logger::create_logger;
use crate::scrapers::http::{HttpError, HttpErrorInfo};

use super::steam_friends::{
    create_friends_service, fetch_steam_friends, friends_error_code, parse_friend_list,
    parse_player_summaries, presence_of, safe_avatar, steam_key_of, FriendsService,
    FriendsServiceDeps, GetJson, ListOptions, SteamKey, FRIENDS_CACHE_MS, SUMMARY_BATCH,
};

const ME: &str = "76561197960287930";
const KEY: &str = "ABCDEF0123456789ABCDEF0123456789";

fn id(n: usize) -> String {
    format!("765611980{n:08}")
}

fn t() -> Translate {
    Arc::new(|key: &str, vars: Option<&TranslateVars>| t_main(key, vars))
}

fn error(code: FriendsErrorCode) -> FriendsError {
    FriendsError {
        code,
        message: friends_error_text(code, &t()),
    }
}

/// GetFriendList's answer (a trimmed real response).
fn friend_list() -> Value {
    json!({
        "friendslist": {
            "friends": [
                { "steamid": id(1), "relationship": "friend", "friend_since": 1500000000 },
                { "steamid": id(2), "relationship": "friend", "friend_since": 1500000001 },
                { "steamid": id(3), "relationship": "friend", "friend_since": 1500000002 },
                { "steamid": id(4), "relationship": "friend", "friend_since": 1500000003 }
            ]
        }
    })
}

/// GetPlayerSummaries' answer for those four (a trimmed real response).
fn summaries() -> Value {
    json!({
        "response": {
            "players": [
                {
                    "steamid": id(1),
                    "communityvisibilitystate": 3,
                    "personaname": "Kestrel",
                    "avatar": "https://avatars.steamstatic.com/abc.jpg",
                    "avatarmedium": "https://avatars.steamstatic.com/abc_medium.jpg",
                    "avatarfull": "https://avatars.steamstatic.com/abc_full.jpg",
                    "personastate": 1,
                    "gameid": "553850",
                    "gameextrainfo": "HELLDIVERS™ 2",
                    "lastlogoff": 1764000000
                },
                {
                    "steamid": id(2),
                    "personaname": "Aurora",
                    "avatarmedium": "http://avatars.steamstatic.com/plain_http.jpg",
                    "personastate": 3
                },
                {
                    "steamid": id(3),
                    "personaname": "Quinn",
                    "avatarmedium": "https://evil.example.com/a.jpg",
                    "personastate": 0,
                    // Steam shows no game for an offline friend; one that slips through is ignored.
                    "gameextrainfo": "Old Game",
                    "lastlogoff": 1763990000
                },
                { "steamid": id(4), "personaname": "", "personastate": 6 }
            ]
        }
    })
}

fn settings_with(api_key: &str, steam_id64: &str) -> Settings {
    let mut settings = default_settings();
    settings.scrapers.steam.api_key = api_key.to_string();
    settings.scrapers.steam.steam_id64 = steam_id64.to_string();
    settings
}

fn credential() -> SteamKey {
    SteamKey {
        key: KEY.to_string(),
        steam_id64: ME.to_string(),
    }
}

type MakeError = Arc<dyn Fn() -> anyhow::Error + Send + Sync>;
type SummariesRoute = Arc<dyn Fn(&[String]) -> Value + Send + Sync>;

#[derive(Default)]
struct Routes {
    list: Option<Value>,
    summaries: Option<SummariesRoute>,
    error: Option<MakeError>,
}

struct FakeSteam {
    get_json: GetJson,
    urls: Arc<Mutex<Vec<String>>>,
}

fn param(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// A fake Steam Web API: answers by method, records each URL.
fn fake_steam(routes: Routes) -> FakeSteam {
    let urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let routes = Arc::new(routes);
    let recorded = urls.clone();
    let get_json: GetJson = Arc::new(move |url: String| {
        let routes = routes.clone();
        let recorded = recorded.clone();
        async move {
            recorded.lock().push(url.clone());
            // A real request never answers at once (in TS every await gave way to the other callers).
            tokio::task::yield_now().await;
            if let Some(make) = &routes.error {
                return Err(make());
            }
            let u = url::Url::parse(&url)?;
            if u.path().contains("GetFriendList") {
                return Ok(routes.list.clone().unwrap_or_else(friend_list));
            }
            if u.path().contains("GetPlayerSummaries") {
                let ids: Vec<String> = param(&u, "steamids")
                    .unwrap_or_default()
                    .split(',')
                    .map(str::to_string)
                    .collect();
                return Ok(match &routes.summaries {
                    Some(route) => route(&ids),
                    None => summaries(),
                });
            }
            Err(anyhow!("unexpected {}", u.path()))
        }
        .boxed()
    });
    FakeSteam { get_json, urls }
}

fn http_error(message: &str, status: u16, url: &str) -> anyhow::Error {
    anyhow::Error::new(HttpError::new(
        message,
        HttpErrorInfo {
            status: status.into(),
            url: url.into(),
            ..Default::default()
        },
    ))
}

// --- Steam friends parsing ---------------------------------------------------------------

#[test]
fn reads_the_friend_ids_each_once_friends_only() {
    assert_eq!(
        parse_friend_list(&friend_list()),
        vec![id(1), id(2), id(3), id(4)]
    );
    assert_eq!(
        parse_friend_list(&json!({
            "friendslist": {
                "friends": [
                    { "steamid": id(1), "relationship": "friend" },
                    { "steamid": id(1), "relationship": "friend" },
                    { "steamid": "123", "relationship": "friend" },
                    { "steamid": id(9), "relationship": "requestrecipient" }
                ]
            }
        })),
        vec![id(1)]
    );
    // Steam answers an empty object for an account without friends.
    assert_eq!(parse_friend_list(&json!({})), Vec::<String>::new());
    assert_eq!(parse_friend_list(&Value::Null), Vec::<String>::new());
}

#[test]
fn maps_every_personastate_unknown_values_as_offline() {
    let all: Vec<FriendPresence> = (0..=6).map(|n| presence_of(&json!(n))).collect();
    assert_eq!(
        all,
        vec![
            FriendPresence::Offline,
            FriendPresence::Online,
            FriendPresence::Busy,
            FriendPresence::Away,
            FriendPresence::Snooze,
            FriendPresence::Trade,
            FriendPresence::Play,
        ]
    );
    assert_eq!(presence_of(&json!(7)), FriendPresence::Offline);
    // TS: undefined (a missing member reads as null here).
    assert_eq!(presence_of(&Value::Null), FriendPresence::Offline);
    assert_eq!(presence_of(&json!("1")), FriendPresence::Online);
}

#[test]
fn keeps_only_https_pictures_from_steam() {
    let avatar = |url: &str| safe_avatar(&json!(url));
    assert_eq!(
        avatar("https://avatars.steamstatic.com/a.jpg").as_deref(),
        Some("https://avatars.steamstatic.com/a.jpg")
    );
    assert!(avatar("https://steamcdn-a.akamaihd.net/a.jpg").is_some());
    assert!(avatar("http://avatars.steamstatic.com/a.jpg").is_none());
    assert!(avatar("https://evil.example.com/a.jpg").is_none());
    assert!(avatar("https://steamstatic.com.evil.example/a.jpg").is_none());
    assert!(avatar("https://evil.akamaihd.net/x.jpg").is_none());
    assert!(avatar("https://akamaihd.net/x.jpg").is_none());
    assert!(avatar("https://x.steamcdn-a.akamaihd.net/a.jpg").is_none());
    assert!(avatar("https://avatars.akamai.steamstatic.com/a.jpg").is_some());
    assert!(avatar("https://steamstatic.com/a.jpg").is_some());
    assert!(avatar("javascript:alert(1)").is_none());
    assert!(safe_avatar(&json!(42)).is_none());
}

#[test]
fn reads_names_pictures_status_game_and_last_online() {
    let friends = parse_player_summaries(&summaries());
    assert_eq!(
        friends,
        vec![
            SteamFriend {
                steam_id: id(1),
                name: "Kestrel".to_string(),
                presence: FriendPresence::Online,
                avatar_url: Some("https://avatars.steamstatic.com/abc_medium.jpg".to_string()),
                game: Some("HELLDIVERS™ 2".to_string()),
                game_id: Some("553850".to_string()),
                last_online_at: Some(1764000000 * 1000),
            },
            SteamFriend {
                steam_id: id(2),
                name: "Aurora".to_string(),
                presence: FriendPresence::Away,
                avatar_url: None,
                game: None,
                game_id: None,
                last_online_at: None,
            },
            SteamFriend {
                steam_id: id(3),
                name: "Quinn".to_string(),
                presence: FriendPresence::Offline,
                avatar_url: None,
                game: None,
                game_id: None,
                last_online_at: Some(1763990000 * 1000),
            },
            // No name: the id stands in.
            SteamFriend {
                steam_id: id(4),
                name: id(4),
                presence: FriendPresence::Play,
                avatar_url: None,
                game: None,
                game_id: None,
                last_online_at: None,
            },
        ]
    );
    assert_eq!(
        parse_player_summaries(&json!({ "response": {} })),
        Vec::<SteamFriend>::new()
    );
}

#[test]
fn reads_the_key_and_steam_id64_from_settings_both_or_nothing() {
    assert_eq!(
        steam_key_of(&settings_with(&format!(" {KEY} "), &format!(" {ME} "))),
        Some(credential())
    );
    assert_eq!(steam_key_of(&settings_with("", ME)), None);
    assert_eq!(steam_key_of(&settings_with(KEY, "")), None);
    assert_eq!(steam_key_of(&settings_with(KEY, "12345")), None);
}

// --- fetch_steam_friends -----------------------------------------------------------------

#[tokio::test]
async fn asks_for_the_friends_then_their_summaries() {
    let steam = fake_steam(Routes::default());
    let friends = fetch_steam_friends(&credential(), Some(steam.get_json.clone()))
        .await
        .unwrap();
    assert_eq!(
        friends.iter().map(|f| f.name.clone()).collect::<Vec<_>>(),
        vec![
            "Kestrel".to_string(),
            "Aurora".to_string(),
            "Quinn".to_string(),
            id(4)
        ]
    );
    let urls: Vec<url::Url> = steam
        .urls
        .lock()
        .iter()
        .map(|u| url::Url::parse(u).unwrap())
        .collect();
    assert_eq!(urls.len(), 2);
    let (list, summaries) = (&urls[0], &urls[1]);
    assert_eq!(list.path(), "/ISteamUser/GetFriendList/v1/");
    assert_eq!(param(list, "steamid").as_deref(), Some(ME));
    assert_eq!(param(list, "relationship").as_deref(), Some("friend"));
    assert_eq!(summaries.path(), "/ISteamUser/GetPlayerSummaries/v2/");
    assert_eq!(
        param(summaries, "steamids"),
        Some((1..=4).map(id).collect::<Vec<_>>().join(","))
    );
}

#[tokio::test]
async fn asks_for_the_summaries_summary_batch_friends_at_a_time() {
    assert_eq!(SUMMARY_BATCH, 100);
    let ids: Vec<String> = (1..=250).map(id).collect();
    let steam = fake_steam(Routes {
        list: Some(json!({
            "friendslist": {
                "friends": ids
                    .iter()
                    .map(|steamid| json!({ "steamid": steamid, "relationship": "friend" }))
                    .collect::<Vec<_>>()
            }
        })),
        summaries: Some(Arc::new(|batch: &[String]| {
            json!({
                "response": {
                    "players": batch
                        .iter()
                        .map(|steamid| json!({
                            "steamid": steamid,
                            "personaname": format!("p{steamid}"),
                            "personastate": 1
                        }))
                        .collect::<Vec<_>>()
                }
            })
        })),
        error: None,
    });
    let friends = fetch_steam_friends(&credential(), Some(steam.get_json.clone()))
        .await
        .unwrap();
    assert_eq!(friends.len(), 250);
    let batches: Vec<Vec<String>> = steam
        .urls
        .lock()
        .iter()
        .skip(1)
        .map(|u| {
            param(&url::Url::parse(u).unwrap(), "steamids")
                .unwrap()
                .split(',')
                .map(str::to_string)
                .collect()
        })
        .collect();
    assert_eq!(
        batches.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![100, 100, 50]
    );
    assert_eq!(batches.concat(), ids);
}

#[tokio::test]
async fn makes_no_summary_call_without_friends() {
    let steam = fake_steam(Routes {
        list: Some(json!({})),
        ..Default::default()
    });
    assert_eq!(
        fetch_steam_friends(&credential(), Some(steam.get_json.clone()))
            .await
            .unwrap(),
        Vec::<SteamFriend>::new()
    );
    assert_eq!(steam.urls.lock().len(), 1);
}

// --- friends errors ----------------------------------------------------------------------

#[test]
fn maps_401_to_a_private_list_403_to_a_refused_key_the_rest_to_the_network() {
    assert_eq!(
        friends_error_code(&http_error("HTTP 401", 401, "u")),
        FriendsErrorCode::Private
    );
    assert_eq!(
        friends_error_code(&http_error("HTTP 403", 403, "u")),
        FriendsErrorCode::KeyRefused
    );
    assert_eq!(
        friends_error_code(&http_error("HTTP 500", 500, "u")),
        FriendsErrorCode::Network
    );
    assert_eq!(
        friends_error_code(&http_error("timeout", 0, "u")),
        FriendsErrorCode::Network
    );
    assert_eq!(
        friends_error_code(&anyhow!("fetch failed")),
        FriendsErrorCode::Network
    );
}

// --- friends service ---------------------------------------------------------------------

struct Harness {
    friends: FriendsService,
    urls: Arc<Mutex<Vec<String>>>,
    clock: Arc<AtomicI64>,
    calls: Arc<Mutex<Vec<String>>>,
}

fn service_with(settings: Settings, get_json: GetJson, urls: Arc<Mutex<Vec<String>>>) -> Harness {
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let now = clock.clone();
    let closed = calls.clone();
    let opened = calls.clone();
    let friends = create_friends_service(FriendsServiceDeps {
        settings: Arc::new(move || settings.clone()),
        log: create_logger("friends"),
        get_json: Some(get_json),
        now: Some(Arc::new(move || now.load(Ordering::SeqCst))),
        close_overlay: Arc::new(move || {
            let closed = closed.clone();
            async move {
                closed.lock().push("close".to_string());
                Ok(())
            }
            .boxed()
        }),
        open_external: Arc::new(move |uri: String| {
            let opened = opened.clone();
            async move {
                opened.lock().push(format!("open {uri}"));
                Ok(())
            }
            .boxed()
        }),
    });
    Harness {
        friends,
        urls,
        clock,
        calls,
    }
}

fn service_on(steam: FakeSteam) -> Harness {
    service_with(settings_with(KEY, ME), steam.get_json, steam.urls)
}

fn service() -> Harness {
    service_on(fake_steam(Routes::default()))
}

const REFRESH: Option<ListOptions> = Some(ListOptions {
    refresh: Some(true),
});

#[tokio::test]
async fn says_what_to_set_up_without_a_key_or_steam_id64_asking_nothing() {
    let steam = fake_steam(Routes::default());
    let h = service_with(settings_with("", ""), steam.get_json, steam.urls);
    let status = h.friends.list(None).await;
    assert_eq!(status.friends, Vec::<SteamFriend>::new());
    assert_eq!(status.error, Some(error(FriendsErrorCode::NoCredentials)));
    assert!(h.urls.lock().is_empty());
}

#[tokio::test]
async fn serves_an_answer_under_30_s_old_again_and_asks_again_after() {
    let h = service();
    let first = h.friends.list_shared(None).await;
    assert_eq!(first.friends.len(), 4);
    assert_eq!(h.urls.lock().len(), 2);
    h.clock.fetch_add(FRIENDS_CACHE_MS - 1, Ordering::SeqCst);
    assert!(Arc::ptr_eq(&h.friends.list_shared(None).await, &first));
    assert_eq!(h.urls.lock().len(), 2);
    h.clock.fetch_add(1, Ordering::SeqCst);
    let second = h.friends.list_shared(None).await;
    assert!(!Arc::ptr_eq(&second, &first));
    assert_eq!(second.fetched_at, h.clock.load(Ordering::SeqCst));
    assert_eq!(h.urls.lock().len(), 4);
}

#[tokio::test]
async fn asks_again_on_refresh_cache_or_not() {
    let h = service();
    h.friends.list(None).await;
    h.friends.list(REFRESH).await;
    assert_eq!(h.urls.lock().len(), 4);
}

#[tokio::test]
async fn shares_one_request_between_calls_made_while_it_runs() {
    let h = service();
    let (a, b) = tokio::join!(h.friends.list_shared(None), h.friends.list_shared(REFRESH));
    assert!(Arc::ptr_eq(&a, &b));
    assert_eq!(h.urls.lock().len(), 2);
}

/// Not in the TS: a JS promise runs on by itself, a Rust future only while something polls it.
#[tokio::test]
async fn finishes_and_keeps_a_read_whose_caller_went_away() {
    let h = service();
    // Polled once, then dropped.
    assert!(h.friends.list(None).now_or_never().is_none());
    let status = h.friends.list_shared(None).await;
    assert_eq!(status.friends.len(), 4);
    assert_eq!(h.urls.lock().len(), 2);
    assert!(Arc::ptr_eq(&h.friends.list_shared(None).await, &status));
    assert_eq!(h.urls.lock().len(), 2);
}

/// Every `tracing` event of this thread, as text (what the TS read from the mocked logger's calls).
struct CaptureLog {
    lines: Arc<Mutex<Vec<String>>>,
    next_span: AtomicU64,
}

struct CaptureVisitor(String);

impl tracing::field::Visit for CaptureVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        let _ = write!(self.0, "{}={value} ", field.name());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for CaptureLog {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed).max(1))
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = CaptureVisitor(String::new());
        event.record(&mut visitor);
        self.lines.lock().push(visitor.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test]
async fn answers_a_private_list_plainly_and_never_logs_the_key() {
    let url = format!("https://api.steampowered.com/ISteamUser/GetFriendList/v1/?key={KEY}");
    let make: MakeError = Arc::new(move || {
        http_error(
            "HTTP 401 from https://api.steampowered.com/?key=***",
            401,
            &url,
        )
    });
    // The harness is made first: making its logger may install the app's own (global) subscriber.
    let h = service_on(fake_steam(Routes {
        error: Some(make),
        ..Default::default()
    }));
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(CaptureLog {
        lines: lines.clone(),
        next_span: AtomicU64::new(1),
    });
    let status = h.friends.list(None).await;
    drop(guard);
    assert_eq!(status.error, Some(error(FriendsErrorCode::Private)));
    assert_eq!(status.friends, Vec::<SteamFriend>::new());
    let logged = lines.lock().join("\n");
    assert!(logged.contains("HTTP 401"), "logged: {logged}");
    assert!(!logged.contains(KEY));
    assert!(!logged.contains("api.steampowered.com"));
}

/// The fake Steam behind a switch that makes every request fail like a dropped connection, counting the requests.
fn flaky(steam: &FakeSteam) -> (GetJson, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let fail = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(AtomicUsize::new(0));
    let inner = steam.get_json.clone();
    let (failing, counted) = (fail.clone(), asked.clone());
    let get_json: GetJson = Arc::new(move |url: String| {
        counted.fetch_add(1, Ordering::SeqCst);
        if failing.load(Ordering::SeqCst) {
            // TS: new TypeError('fetch failed').
            return async { Err(anyhow!("fetch failed")) }.boxed();
        }
        inner(url)
    });
    (get_json, fail, asked)
}

#[tokio::test]
async fn keeps_the_friends_already_read_when_steam_cannot_be_reached() {
    let steam = fake_steam(Routes::default());
    let (get_json, fail, _asked) = flaky(&steam);
    let h = service_with(settings_with(KEY, ME), get_json, steam.urls.clone());
    let good = h.friends.list(None).await;
    fail.store(true, Ordering::SeqCst);
    h.clock.fetch_add(FRIENDS_CACHE_MS, Ordering::SeqCst);
    let status = h.friends.list(None).await;
    assert_eq!(status.error, Some(error(FriendsErrorCode::Network)));
    assert_eq!(status.friends, good.friends);
    assert_eq!(status.fetched_at, good.fetched_at);
}

#[tokio::test]
async fn still_serves_the_cache_for_30_s_after_a_network_error_keeps_the_older_list() {
    let steam = fake_steam(Routes::default());
    let (get_json, fail, asked) = flaky(&steam);
    let h = service_with(settings_with(KEY, ME), get_json, steam.urls.clone());
    let good = h.friends.list_shared(None).await;
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    fail.store(true, Ordering::SeqCst);
    h.clock.fetch_add(FRIENDS_CACHE_MS, Ordering::SeqCst);
    let failed = h.friends.list_shared(None).await;
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    assert_eq!(failed.fetched_at, good.fetched_at);
    h.clock.fetch_add(FRIENDS_CACHE_MS - 1, Ordering::SeqCst);
    assert!(Arc::ptr_eq(&h.friends.list_shared(None).await, &failed));
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    h.clock.fetch_add(1, Ordering::SeqCst);
    h.friends.list_shared(None).await;
    assert_eq!(asked.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn opens_steam_chat_for_a_steam_id64_only_after_closing_the_overlay() {
    let h = service();
    h.friends.message(&id(1)).await.unwrap();
    assert_eq!(
        *h.calls.lock(),
        vec![
            "close".to_string(),
            format!("open steam://friends/message/{}", id(1))
        ]
    );
    // The TS list ended with the number 42: a `&str` parameter cannot be given one.
    for bad in [
        String::new(),
        "123".to_string(),
        format!("{}0", id(1)),
        "steam://run/1".to_string(),
        format!("{}/../x", id(1)),
    ] {
        let err = h.friends.message(&bad).await.unwrap_err();
        assert!(err.to_string().contains("Not a SteamID64"), "{bad}: {err}");
    }
    assert_eq!(h.calls.lock().len(), 2);
}
