use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::types::{AchievementsInfoListItem, AchievementsProvider};
use serde_json::{json, Value};

use super::gog::js::{js_date_parse, js_number, js_string, to_iso_string};
use super::gog::transport::testing::{json_reply, FetchMock, FetchReply};
use super::gog::transport::{http_error, http_status, BoxFut};
use super::gog::{
    gog_achievement_items, gog_client_of, gog_game_token, gog_lists_achievements,
    map_gog_achievements, read_gog_achievements, reset_gog_caches, GogAccountCredential,
    GogAccountFn, GogAchievementItem, GogAuthError, GogClient, GogClientOfFn, GogItemsFn,
    GogListsAchievementsFn, GogPriority, GogRead, GogReadDeps, GogTokenFn, PriorityPacer,
};

// Made-up ids and tokens: every request goes to the scripted fetch (rate limiting is covered by the http tests; the
// limiter never waits in tests).
fn account_credential() -> GogAccountCredential {
    GogAccountCredential {
        user_id: "4815162342".to_string(),
        refresh_token: "test-refresh-token".to_string(),
    }
}
fn account() -> GogAccountFn {
    Arc::new(|| -> BoxFut<anyhow::Result<Option<GogAccountCredential>>> {
        Box::pin(async { Ok(Some(account_credential())) })
    })
}
fn client() -> GogClient {
    GogClient {
        client_id: "50144443643664262".to_string(),
        client_secret: "test-secret".to_string(),
    }
}

/// `beforeEach`: the scripted fetch, reset, and the caches forgotten.
fn setup() -> FetchMock {
    let mock = FetchMock::install();
    reset_gog_caches();
    mock
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).expect("deflate");
    encoder.finish().expect("deflate")
}

fn is_auth_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<GogAuthError>().is_some()
}

// gogClientOf

#[tokio::test]
async fn reads_the_games_galaxy_client_from_its_compressed_build_manifest() {
    let mock = setup();
    mock.once_json(
        json!({ "items": [{ "link": "https://cdn.gog.com/manifest/abc" }] }),
        200,
    )
    .once(FetchReply::Response {
        status: 200,
        body: deflate(
            serde_json::to_string(&json!({ "clientId": "501", "clientSecret": "s" }))
                .unwrap()
                .as_bytes(),
        ),
    });
    assert_eq!(
        gog_client_of("1454587428", None).await.unwrap(),
        Some(GogClient {
            client_id: "501".to_string(),
            client_secret: "s".to_string()
        })
    );
    assert_eq!(
        mock.call(0).url,
        "https://content-system.gog.com/products/1454587428/os/windows/builds?generation=2"
    );
}

#[tokio::test]
async fn has_none_for_a_game_without_a_galaxy_build_or_client_id() {
    let mock = setup();
    mock.once_json(json!({ "items": [] }), 200);
    assert_eq!(gog_client_of("1", None).await.unwrap(), None);
    mock.once_json(
        json!({ "items": [{ "link": "https://cdn.gog.com/m" }] }),
        200,
    )
    .once(FetchReply::Response {
        status: 200,
        body: serde_json::to_vec(&json!({ "baseProductId": "1" })).unwrap(),
    });
    assert_eq!(gog_client_of("1", None).await.unwrap(), None);
}

// gogListsAchievements

#[tokio::test]
async fn reads_the_product_pages_features() {
    let mock = setup();
    mock.once_json(
        json!({ "_embedded": { "features": [{ "id": "achievements" }, { "id": "single" }] } }),
        200,
    );
    assert_eq!(gog_lists_achievements("1", None).await.unwrap(), Some(true));
    mock.once_json(
        json!({ "_embedded": { "features": [{ "id": "cloud_saves" }] } }),
        200,
    );
    assert_eq!(
        gog_lists_achievements("2", None).await.unwrap(),
        Some(false)
    );
    mock.once_json(json!({ "error": "x" }), 404);
    assert_eq!(gog_lists_achievements("3", None).await.unwrap(), None);
}

// gogGameToken

#[tokio::test]
async fn exchanges_the_accounts_refresh_token_in_a_post_body_never_the_url_and_keeps_the_game_token_in_memory(
) {
    let mock = setup();
    mock.once_json(
        json!({ "access_token": "game-token", "expires_in": 3600 }),
        200,
    );
    assert_eq!(
        gog_game_token(&client(), &account(), None)
            .await
            .unwrap()
            .as_deref(),
        Some("game-token")
    );
    let call = mock.call(0);
    assert_eq!(call.url, "https://auth.gog.com/token");
    assert!(!call.url.contains("refresh"));
    assert_eq!(call.method, "POST");
    assert_eq!(
        call.form("client_id").as_deref(),
        Some(client().client_id.as_str())
    );
    assert_eq!(call.form("grant_type").as_deref(), Some("refresh_token"));
    assert_eq!(
        call.form("refresh_token").as_deref(),
        Some(account_credential().refresh_token.as_str())
    );
    assert_eq!(call.form("without_new_session").as_deref(), Some("1"));
    // Kept until it is about to expire.
    assert_eq!(
        gog_game_token(&client(), &account(), None)
            .await
            .unwrap()
            .as_deref(),
        Some("game-token")
    );
    assert_eq!(mock.call_count(), 1);
}

#[tokio::test]
async fn reports_a_refused_account() {
    let mock = setup();
    mock.once_json(json!({ "error": "invalid_grant" }), 400);
    let err = gog_game_token(&client(), &account(), None)
        .await
        .unwrap_err();
    assert!(is_auth_error(&err));
    mock.once_json(json!({}), 401);
    let err = gog_game_token(&client(), &account(), None)
        .await
        .unwrap_err();
    assert!(is_auth_error(&err));
}

#[tokio::test]
async fn treats_a_refusal_of_the_games_own_client_as_that_games_failure_not_the_accounts() {
    let mock = setup();
    mock.once_json(json!({ "error": "invalid_client" }), 400);
    let err = gog_game_token(&client(), &account(), None)
        .await
        .unwrap_err();
    assert!(http_status(&err).is_some());
    assert!(!is_auth_error(&err));
    mock.once_json(json!({ "error": "forbidden" }), 403);
    let err = gog_game_token(&client(), &account(), None)
        .await
        .unwrap_err();
    assert!(!is_auth_error(&err));
}

#[tokio::test]
async fn reads_the_account_when_its_turn_comes_and_asks_once_more_when_a_refresh_replaced_its_token_meanwhile(
) {
    let mock = setup();
    let current = Arc::new(Mutex::new(GogAccountCredential {
        refresh_token: "old-token".to_string(),
        ..account_credential()
    }));
    let reads: GogAccountFn = {
        let current = Arc::clone(&current);
        Arc::new(
            move || -> BoxFut<anyhow::Result<Option<GogAccountCredential>>> {
                let now = current.lock().clone();
                Box::pin(async move { Ok(Some(now)) })
            },
        )
    };
    {
        let current = Arc::clone(&current);
        mock.once_with(move || {
            // PlayOut's own refresh of the account rotates its refresh token while this request is out.
            *current.lock() = GogAccountCredential {
                refresh_token: "new-token".to_string(),
                ..account_credential()
            };
            json_reply(json!({ "error": "invalid_grant" }), 400)
        });
    }
    mock.once_json(
        json!({ "access_token": "game-token", "expires_in": 3600 }),
        200,
    );
    assert_eq!(
        gog_game_token(&client(), &reads, None)
            .await
            .unwrap()
            .as_deref(),
        Some("game-token")
    );
    assert_eq!(
        mock.call(0).form("refresh_token").as_deref(),
        Some("old-token")
    );
    assert_eq!(
        mock.call(1).form("refresh_token").as_deref(),
        Some("new-token")
    );
}

#[tokio::test]
async fn gives_no_token_when_the_account_was_signed_out_meanwhile() {
    let mock = setup();
    let signed_in = Arc::new(AtomicBool::new(true));
    let reads: GogAccountFn = {
        let signed_in = Arc::clone(&signed_in);
        Arc::new(
            move || -> BoxFut<anyhow::Result<Option<GogAccountCredential>>> {
                let now = if signed_in.swap(false, Ordering::SeqCst) {
                    Some(account_credential())
                } else {
                    None
                };
                Box::pin(async move { Ok(now) })
            },
        )
    };
    assert_eq!(gog_game_token(&client(), &reads, None).await.unwrap(), None);
    assert_eq!(mock.call_count(), 0);
}

// gogAchievementItems

#[tokio::test]
async fn reads_every_page_and_has_none_for_a_404() {
    let mock = setup();
    let user_id = account_credential().user_id;
    mock.once_json(
        json!({ "items": [{ "achievement_key": "a" }], "page_token": "next" }),
        200,
    )
    .once_json(
        json!({ "items": [{ "achievement_key": "b" }], "page_token": "0" }),
        200,
    );
    let items = gog_achievement_items(&client(), &user_id, "game-token", Some("es-ES"), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        mock.call(0).url,
        format!(
            "https://gameplay.gog.com/clients/{}/users/{}/achievements",
            client().client_id,
            user_id
        )
    );
    assert!(mock.call(1).url.contains("page_token=next"));
    assert_eq!(
        mock.call(0).header("Authorization"),
        Some("Bearer game-token")
    );
    assert_eq!(mock.call(0).header("X-Gog-Lc"), Some("es-ES"));
    mock.once_json(json!({}), 404);
    assert_eq!(
        gog_achievement_items(&client(), &user_id, "game-token", None, None)
            .await
            .unwrap(),
        None
    );
    // A refused game token is the game's failure (thrown as is), not the account's.
    mock.once_json(json!({}), 401);
    let err = gog_achievement_items(&client(), &user_id, "t", None, None)
        .await
        .unwrap_err();
    assert!(http_status(&err).is_some());
    assert!(!is_auth_error(&err));
}

// mapGogAchievements

#[test]
fn maps_unlocks_icons_and_hidden_achievements_skipping_duplicates() {
    let info = map_gog_achievements(&[
        GogAchievementItem {
            achievement_key: json!("WIN"),
            name: json!("Winner"),
            description: json!("Win once."),
            date_unlocked: json!("2026-10-01T12:00:00+0000"),
            image_url_unlocked: json!("https://images.gog.com/u.png"),
            image_url_locked: json!("https://images.gog.com/l.png"),
            visible: json!(true),
            ..Default::default()
        },
        GogAchievementItem {
            achievement_key: json!("SECRET"),
            name: json!("Secret"),
            visible: json!(false),
            date_unlocked: Value::Null,
            ..Default::default()
        },
        GogAchievementItem {
            achievement_key: json!("WIN"),
            name: json!("Again"),
            ..Default::default()
        },
        GogAchievementItem {
            achievement_id: json!(7),
            name: json!("Bad icon"),
            image_url_locked: json!("http://insecure/l.png"),
            ..Default::default()
        },
    ]);
    assert_eq!(info.provider, Some(AchievementsProvider::Gog));
    assert_eq!(info.total, 3);
    assert_eq!(info.unlocked, 1);
    assert_eq!(info.list[0].id, "WIN");
    assert!(info.list[0].unlocked);
    assert_eq!(
        info.list[0].icon.as_deref(),
        Some("https://images.gog.com/u.png")
    );
    assert_eq!(
        info.list[0].unlocked_at.as_deref(),
        Some("2026-10-01T12:00:00.000Z")
    );
    assert_eq!(info.list[1].id, "SECRET");
    assert!(!info.list[1].unlocked);
    assert_eq!(info.list[1].hidden, Some(true));
    assert_eq!(
        info.list[2],
        AchievementsInfoListItem {
            id: "7".to_string(),
            name: "Bad icon".to_string(),
            unlocked: false,
            ..Default::default()
        }
    );
}

// readGogAchievements

/// The calls the replaced dependencies got (`vi.fn` records).
#[derive(Default)]
struct Calls {
    client_of: Mutex<Vec<(String, GogPriority)>>,
    token: Mutex<Vec<GogPriority>>,
    items: AtomicUsize,
}

fn client_of_fn(calls: &Arc<Calls>, client: Option<GogClient>) -> GogClientOfFn {
    let calls = Arc::clone(calls);
    Arc::new(
        move |product_id, priority| -> BoxFut<anyhow::Result<Option<GogClient>>> {
            calls.client_of.lock().push((product_id, priority));
            let client = client.clone();
            Box::pin(async move { Ok(client) })
        },
    )
}

fn lists_fn(lists: Option<bool>) -> GogListsAchievementsFn {
    Arc::new(move |_, _| -> BoxFut<anyhow::Result<Option<bool>>> {
        Box::pin(async move { Ok(lists) })
    })
}

fn token_fn(calls: &Arc<Calls>) -> GogTokenFn {
    let calls = Arc::clone(calls);
    Arc::new(
        move |_, _, priority| -> BoxFut<anyhow::Result<Option<String>>> {
            calls.token.lock().push(priority);
            Box::pin(async { Ok(Some("game-token".to_string())) })
        },
    )
}

type ItemsAnswer = anyhow::Result<Option<Vec<GogAchievementItem>>>;

/// `items` answering with what `answer` gives for the n-th call (0-based).
fn items_fn(
    calls: &Arc<Calls>,
    answer: impl Fn(usize) -> ItemsAnswer + Send + Sync + 'static,
) -> GogItemsFn {
    let calls = Arc::clone(calls);
    Arc::new(move |_, _, _, _, _| -> BoxFut<ItemsAnswer> {
        let n = calls.items.fetch_add(1, Ordering::SeqCst);
        let answer = answer(n);
        Box::pin(async move { answer })
    })
}

fn default_items() -> Vec<GogAchievementItem> {
    vec![GogAchievementItem {
        achievement_key: json!("a"),
        name: json!("A"),
        date_unlocked: json!("2026-01-01"),
        ..Default::default()
    }]
}

fn deps(calls: &Arc<Calls>) -> GogReadDeps {
    GogReadDeps {
        account: account(),
        client_of: Some(client_of_fn(calls, Some(client()))),
        lists_achievements: Some(lists_fn(Some(true))),
        token: Some(token_fn(calls)),
        items: Some(items_fn(calls, |_| Ok(Some(default_items())))),
        locale: None,
    }
}

fn refused() -> anyhow::Error {
    http_error("HTTP 401".to_string(), 401, "https://gameplay", None).into()
}

#[tokio::test]
async fn reads_nothing_while_signed_out() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = GogReadDeps {
        account: Arc::new(|| -> BoxFut<anyhow::Result<Option<GogAccountCredential>>> {
            Box::pin(async { Ok(None) })
        }),
        ..deps(&calls)
    };
    assert_eq!(
        read_gog_achievements("1", &d, None).await.unwrap(),
        GogRead::SignedOut
    );
    assert!(calls.client_of.lock().is_empty());
}

#[tokio::test]
async fn gives_the_list_and_reads_a_products_client_once() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = deps(&calls);
    match read_gog_achievements("1", &d, None).await.unwrap() {
        GogRead::List { info } => {
            assert_eq!(info.total, 1);
            assert_eq!(info.unlocked, 1);
        }
        other => panic!("expected a list, got {other:?}"),
    }
    read_gog_achievements("1", &d, None).await.unwrap();
    assert_eq!(calls.client_of.lock().len(), 1);
}

#[tokio::test]
async fn asks_once_more_with_a_new_game_token_when_gog_refused_the_one_it_had() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = GogReadDeps {
        items: Some(items_fn(&calls, |n| {
            if n == 0 {
                Err(refused())
            } else {
                Ok(Some(vec![GogAchievementItem {
                    achievement_key: json!("a"),
                    name: json!("A"),
                    ..Default::default()
                }]))
            }
        })),
        ..deps(&calls)
    };
    assert_eq!(
        read_gog_achievements("1", &d, None).await.unwrap().kind(),
        "list"
    );
    assert_eq!(calls.token.lock().len(), 2);
    // A second refusal is the game's failure.
    reset_gog_caches();
    let again = Arc::new(Calls::default());
    let d = GogReadDeps {
        items: Some(items_fn(&again, |_| Err(refused()))),
        ..deps(&again)
    };
    let err = read_gog_achievements("1", &d, None).await.unwrap_err();
    assert_eq!(http_status(&err), Some(401));
}

#[tokio::test]
async fn passes_a_page_opens_priority_to_every_request() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = deps(&calls);
    read_gog_achievements("1", &d, Some(GogPriority::Page))
        .await
        .unwrap();
    assert_eq!(
        *calls.client_of.lock(),
        vec![("1".to_string(), GogPriority::Page)]
    );
    assert_eq!(*calls.token.lock(), vec![GogPriority::Page]);
}

#[tokio::test]
async fn says_none_only_when_the_product_page_lists_no_achievements_either() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = GogReadDeps {
        items: Some(items_fn(&calls, |_| Ok(None))),
        lists_achievements: Some(lists_fn(Some(false))),
        ..deps(&calls)
    };
    assert_eq!(
        read_gog_achievements("1", &d, None).await.unwrap(),
        GogRead::None
    );
    reset_gog_caches();
    let d = GogReadDeps {
        items: Some(items_fn(&calls, |_| Ok(Some(Vec::new())))),
        ..deps(&calls)
    };
    assert_eq!(
        read_gog_achievements("1", &d, None).await.unwrap(),
        GogRead::Unknown
    );
    reset_gog_caches();
    let d = GogReadDeps {
        client_of: Some(client_of_fn(&calls, None)),
        lists_achievements: Some(lists_fn(None)),
        ..deps(&calls)
    };
    assert_eq!(
        read_gog_achievements("1", &d, None).await.unwrap(),
        GogRead::Unknown
    );
}

// Not in the original tests: what the port has to reproduce by hand.

#[tokio::test]
async fn the_pacer_serves_a_waiting_page_open_before_the_scan_but_after_the_request_already_next() {
    let served: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let pacer = PriorityPacer::new(Arc::new(|| -> BoxFut<()> {
        Box::pin(tokio::task::yield_now())
    }));
    let take = |name: &'static str, priority: GogPriority| {
        let served = Arc::clone(&served);
        let pacer = &pacer;
        async move {
            pacer.take(priority).await;
            served.lock().push(name);
        }
    };
    tokio::join!(
        take("scan 1", GogPriority::Scan),
        take("scan 2", GogPriority::Scan),
        take("page", GogPriority::Page),
    );
    assert_eq!(*served.lock(), vec!["scan 1", "page", "scan 2"]);
    // Idle again: the next request starts a new round.
    take("scan 3", GogPriority::Scan).await;
    assert_eq!(served.lock().last(), Some(&"scan 3"));
}

#[test]
fn reads_dates_as_v8_does() {
    let iso = |s: &str| js_date_parse(s).map(|date| to_iso_string(&date));
    for (text, expected) in [
        ("2026-10-01T12:00:00+0000", "2026-10-01T12:00:00.000Z"),
        ("2023-10-01 12:00:00Z", "2023-10-01T12:00:00.000Z"),
        ("2023-10-01 12:00:00+0000", "2023-10-01T12:00:00.000Z"),
        ("2023-10-01T12:00:00.1234567Z", "2023-10-01T12:00:00.123Z"),
        ("2022-08-23Z", "2022-08-23T00:00:00.000Z"),
        ("2026-01-01", "2026-01-01T00:00:00.000Z"),
    ] {
        assert_eq!(iso(text).as_deref(), Some(expected), "{text}");
    }
    // Without a zone: local time, with a space as with a "T".
    assert!(iso("2023-10-01 12:00:00").is_some());
    assert_eq!(iso("2023-10-01 12:00:00"), iso("2023-10-01T12:00:00"));
    for text in ["2016-12-31T23:59:60Z", "2023-10-1T12:00:00Z", "soon"] {
        assert_eq!(iso(text), None, "{text}");
    }
}

/// Each expectation is what `Date.parse` gives in Node.
#[test]
fn reads_free_form_dates_and_refuses_what_v8_refuses() {
    let iso = |s: &str| js_date_parse(s).map(|date| to_iso_string(&date));
    for (text, expected) in [
        ("2023-10-01T24:00:00Z", "2023-10-02T00:00:00.000Z"),
        ("2023-02-31", "2023-03-03T00:00:00.000Z"),
        ("2023-02-31T00:00:00Z", "2023-03-03T00:00:00.000Z"),
        ("2023-10-01t12:00:00z", "2023-10-01T12:00:00.000Z"),
        ("2023-10-01T12:00:00+0530", "2023-10-01T06:30:00.000Z"),
        ("2023-10-01T12:00:00+05:30", "2023-10-01T06:30:00.000Z"),
        ("2023-10-01T12:00:00.1Z", "2023-10-01T12:00:00.100Z"),
        ("2023-10-1 12:00:00Z", "2023-10-01T12:00:00.000Z"),
        ("2023-10-01 12:00:00 UTC", "2023-10-01T12:00:00.000Z"),
        ("Sat, 01 Oct 2023 12:00:00 GMT", "2023-10-01T12:00:00.000Z"),
        ("2023", "2023-01-01T00:00:00.000Z"),
        ("2023-10", "2023-10-01T00:00:00.000Z"),
        ("+002023-10-01T00:00:00Z", "2023-10-01T00:00:00.000Z"),
        ("+012023-10-01T00:00:00Z", "+012023-10-01T00:00:00.000Z"),
        ("-000001-01-01T00:00:00Z", "-000001-01-01T00:00:00.000Z"),
        ("0001-01-01T00:00:00+0000", "0001-01-01T00:00:00.000Z"),
    ] {
        assert_eq!(iso(text).as_deref(), Some(expected), "{text}");
    }
    // Local time, whatever the spelling: a text with a space around it is not the ISO form of a date alone.
    let local = iso("2023-10-01T00:00:00");
    assert!(local.is_some());
    for text in [
        "2023-10-1",
        " 2023-10-01",
        "2023-10-01 ",
        "2023/10/01",
        "Oct 1, 2023",
        "1 October 2023",
        "10/1/2023 12:00 AM",
    ] {
        assert_eq!(iso(text), local, "{text}");
    }
    for text in [
        "",
        "Z",
        "2023-13-01",
        "2023-1-1T12:00:00Z",
        "2023-10-01T12",
        "2023-10-01T12:00:00+00",
        "2023-10-01T12:00:00 +0000",
        "2023-10-01T12:00:00,5Z",
        "2016-12-31 23:59:60",
        "1696161600",
    ] {
        assert_eq!(iso(text), None, "{text}");
    }
}

#[test]
fn reads_and_writes_numbers_as_javascript_does() {
    for (value, expected) in [
        (json!(7), "7"),
        (json!(1.0), "1"),
        (json!(-0.0), "0"),
        (json!(0.5), "0.5"),
        (json!(1e-6), "0.000001"),
        (json!(1e-7), "1e-7"),
        (json!(1e20), "100000000000000000000"),
        (json!(1e21), "1e+21"),
        (json!(1.5e22), "1.5e+22"),
    ] {
        assert_eq!(js_string(&value), expected);
    }
    assert_eq!(js_number(&json!("0x1F")), 31.0);
    assert_eq!(js_number(&json!(" 42 ")), 42.0);
    assert!(js_number(&json!("0x+5")).is_nan());
    assert!(js_number(&json!("0x")).is_nan());
}

#[tokio::test]
async fn takes_an_answer_of_null_as_a_failure_never_as_none() {
    let mock = setup();
    mock.once_json(Value::Null, 200);
    assert!(gog_client_of("1", None).await.is_err());
    mock.once_json(Value::Null, 200);
    assert!(gog_lists_achievements("1", None).await.is_err());
    mock.once_json(Value::Null, 200);
    assert!(gog_achievement_items(&client(), "1", "t", None, None)
        .await
        .is_err());
}
