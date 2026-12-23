use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::types::{
    AchievementsInfoListItem, AchievementsInfoPoints, AchievementsProvider,
};
use serde_json::{json, Value};

use super::epic::{
    epic_achievement_definitions, epic_player_achievements, epic_store_url, epic_token_accepted,
    is_epic_auth_error, map_epic_achievements, parse_epic_definitions, parse_epic_player,
    read_epic_achievements, reset_epic_caches, EpicAccountCredential, EpicAchievementDef,
    EpicCredentialFn, EpicDefinitions, EpicDefinitionsFn, EpicGraphqlError, EpicPlayerAchievement,
    EpicPlayerFn, EpicPriority, EpicRead, EpicReadDeps, EpicServiceAnswersFn, EpicTokenAcceptedFn,
    EPIC_STORE_USER_AGENT,
};
use super::gog::transport::testing::FetchMock;
use super::gog::transport::{http_error, http_message, http_status, BoxFut};
use super::gog::GogPriority;
use super::scan_scheduler::shared_failure;

// Made-up ids and tokens: every request goes to the scripted fetch (rate limiting is covered by the http tests; the
// limiter never waits in tests). The answers are shaped like the launcher store's GraphQL answers (the definitions one
// recorded unauthenticated for Hades, sandbox "min").
fn account() -> EpicAccountCredential {
    EpicAccountCredential {
        account_id: "0123456789abcdef0123456789abcdef".to_string(),
        access_token: "test-access-token".to_string(),
    }
}
fn fresh() -> EpicAccountCredential {
    EpicAccountCredential {
        access_token: "test-fresh-token".to_string(),
        ..account()
    }
}

fn definitions_answer(record: Value) -> Value {
    json!({ "data": { "Achievement": { "productAchievementsRecordBySandbox": record } } })
}
fn player_answer(records: Value) -> Value {
    json!({
        "data": { "PlayerAchievement": { "playerAchievementGameRecordsBySandbox": { "records": records } } }
    })
}
/// `{ ...answer, errors }`.
fn with_errors(mut answer: Value, errors: Value) -> Value {
    answer
        .as_object_mut()
        .expect("an object")
        .insert("errors".to_string(), errors);
    answer
}

fn hades_record() -> Value {
    json!({
        "totalAchievements": 3,
        "totalProductXP": 40,
        "achievements": [
            {
                "achievement": {
                    "name": "AchAccessAdminChamber",
                    "hidden": false,
                    "unlockedDisplayName": "Back to Work",
                    "unlockedDescription": "Earn access to and enter the Administrative Chamber",
                    "lockedDisplayName": "Back to Work",
                    "lockedDescription": "Earn access to and enter the Administrative Chamber",
                    "unlockedIconLink": "https://shared-static-prod.epicgames.com/epic-achievements/u1",
                    "lockedIconLink": "https://shared-static-prod.epicgames.com/epic-achievements/l1",
                    "XP": 5
                }
            },
            {
                "achievement": {
                    "name": "AchSecretEnding",
                    "hidden": true,
                    "unlockedDisplayName": "Family Reunion",
                    "unlockedDescription": "See the true ending",
                    "lockedDisplayName": "Hidden achievement",
                    "lockedDescription": "Keep playing to unlock",
                    "unlockedIconLink": "https://shared-static-prod.epicgames.com/epic-achievements/u2",
                    "lockedIconLink": "http://insecure.example/l2",
                    "XP": 25
                }
            },
            {
                "achievement": {
                    "name": "AchAresKills",
                    "hidden": false,
                    "unlockedDisplayName": "War-God's Bloodlust",
                    "lockedDisplayName": "War-God's Bloodlust",
                    "lockedDescription": "Fulfill the 'War-God's Bloodlust' Prophecy",
                    "XP": 10
                }
            }
        ]
    })
}

/// `beforeEach`: the scripted fetch, reset, and the caches forgotten.
fn setup() -> FetchMock {
    let mock = FetchMock::install();
    reset_epic_caches();
    mock
}

fn graphql_error(err: &anyhow::Error) -> Option<&EpicGraphqlError> {
    err.downcast_ref::<EpicGraphqlError>()
}

// epicAchievementDefinitions

#[tokio::test]
async fn asks_the_launcher_stores_graphql_service_without_a_login_as_the_epic_launcher() {
    let mock = setup();
    mock.once_json(definitions_answer(hades_record()), 200);
    let defs = epic_achievement_definitions("min", Some("es-ES"), None)
        .await
        .unwrap()
        .unwrap();
    let call = mock.call(0);
    assert_eq!(call.url, "https://launcher.store.epicgames.com/graphql");
    assert_eq!(call.method, "POST");
    assert_eq!(call.header("User-Agent"), Some(EPIC_STORE_USER_AGENT));
    assert_eq!(call.header("Authorization"), None);
    let sent = call.json_body();
    assert_eq!(
        sent["variables"],
        json!({ "sandboxId": "min", "locale": "es-ES" })
    );
    assert!(sent["query"]
        .as_str()
        .unwrap()
        .contains("productAchievementsRecordBySandbox"));
    assert_eq!(defs.total, 3);
    assert_eq!(defs.xp, Some(40));
    assert_eq!(
        defs.achievements
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        vec!["AchAccessAdminChamber", "AchSecretEnding", "AchAresKills"]
    );
    // Only https icons are kept.
    assert_eq!(defs.achievements[1].locked_icon, None);
    // Read once per run (for a while).
    epic_achievement_definitions("min", Some("es-ES"), None)
        .await
        .unwrap();
    assert_eq!(mock.call_count(), 1);
}

#[tokio::test]
async fn takes_total_achievements_null_or_0_as_no_achievements() {
    let mock = setup();
    mock.once_json(
        definitions_answer(
            json!({ "totalAchievements": null, "totalProductXP": null, "achievements": null }),
        ),
        200,
    );
    assert_eq!(
        epic_achievement_definitions("nothing", None, None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        parse_epic_definitions(&definitions_answer(json!({ "totalAchievements": 0 }))).unwrap(),
        None
    );
}

#[test]
fn throws_on_an_answer_of_another_shape_epic_changed_the_service_never_none() {
    assert!(parse_epic_definitions(
        &json!({ "errors": [{ "message": "Cannot query field \"x\"" }] })
    )
    .is_err());
    assert!(parse_epic_definitions(&definitions_answer(Value::Null)).is_err());
    assert!(
        parse_epic_definitions(&definitions_answer(json!({ "totalAchievements": "many" })))
            .is_err()
    );
}

#[tokio::test]
async fn never_takes_a_null_count_next_to_graphql_errors_as_none_a_partial_failure() {
    let mock = setup();
    let partial = with_errors(
        definitions_answer(json!({ "totalAchievements": null, "achievements": null })),
        json!([{ "message": "Internal server error", "path": ["Achievement"] }]),
    );
    assert!(parse_epic_definitions(&partial).is_err());
    // Nothing is cached from it: the next read asks Epic again.
    mock.once_json(partial, 200).once_json(
        definitions_answer(json!({ "totalAchievements": null })),
        200,
    );
    let err = epic_achievement_definitions("partial", None, None)
        .await
        .unwrap_err();
    assert!(graphql_error(&err).is_some());
    assert_eq!(
        epic_achievement_definitions("partial", None, None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(mock.call_count(), 2);
}

// isEpicAuthError

#[test]
fn tells_a_refused_token_from_epics_structured_fields_and_auth_wording_in_the_message_only() {
    assert!(is_epic_auth_error(
        &json!({ "message": "x", "status": 401 })
    ));
    assert!(is_epic_auth_error(
        &json!({ "message": "x", "extensions": { "code": "UNAUTHENTICATED" } })
    ));
    assert!(is_epic_auth_error(&json!({
        "message": "Failed to fetch",
        "serviceResponse": serde_json::to_string(&json!({
            "errorCode": "errors.com.epicgames.common.authentication.token_verification_failed",
            "numericErrorCode": 1014
        }))
        .unwrap()
    })));
    assert!(is_epic_auth_error(&json!({ "message": "Unauthorized" })));
    // Not about the token: a parse error, schema wording, an id that happens to contain "token".
    assert!(!is_epic_auth_error(
        &json!({ "message": "Syntax Error: Unexpected token <" })
    ));
    assert!(!is_epic_auth_error(
        &json!({ "message": "Field \"permission\" is not defined by type X" })
    ));
    assert!(!is_epic_auth_error(
        &json!({ "message": "Internal error", "correlationId": "token-1234-authorization" })
    ));
    assert!(!is_epic_auth_error(&json!("Unauthorized")));
}

// epicPlayerAchievements

#[tokio::test]
async fn sends_the_accounts_launcher_token_as_a_bearer_token_and_reads_every_record() {
    let mock = setup();
    mock.once_json(
        player_answer(json!([
            {
                "totalXP": 5,
                "totalUnlocked": 1,
                "playerAchievements": [
                    {
                        "playerAchievement": {
                            "achievementName": "AchAccessAdminChamber",
                            "unlocked": true,
                            "unlockDate": "2024-03-02T10:00:00.000Z",
                            "XP": 5
                        }
                    },
                    { "playerAchievement": { "achievementName": "AchAresKills", "unlocked": false } }
                ]
            }
        ])),
        200,
    );
    let player = epic_player_achievements(&account(), "min", None)
        .await
        .unwrap();
    let call = mock.call(0);
    assert_eq!(
        call.header("Authorization"),
        Some("bearer test-access-token")
    );
    assert_eq!(
        call.json_body()["variables"],
        json!({ "epicAccountId": account().account_id, "sandboxId": "min" })
    );
    assert_eq!(
        player,
        Some(vec![
            EpicPlayerAchievement {
                name: "AchAccessAdminChamber".to_string(),
                unlocked: true,
                unlock_date: Some("2024-03-02T10:00:00.000Z".to_string()),
            },
            EpicPlayerAchievement {
                name: "AchAresKills".to_string(),
                unlocked: false,
                unlock_date: None,
            },
        ])
    );
}

#[tokio::test]
async fn gives_null_for_no_records_nothing_unlocked_or_a_token_epic_ignored_the_caller_checks_the_token(
) {
    let mock = setup();
    // Recorded shape: Epic answers a request without a valid token exactly like this.
    mock.once_json(player_answer(Value::Null), 200);
    assert_eq!(
        epic_player_achievements(&account(), "min", None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(parse_epic_player(&player_answer(json!([]))).unwrap(), None);
}

#[test]
fn throws_on_errors_next_to_data_an_auth_error_is_a_refused_token_a_parse_error_is_not() {
    let refused = with_errors(
        player_answer(Value::Null),
        json!([
            {
                "message": "Failed to fetch",
                "serviceResponse":
                    "{\"errorCode\":\"errors.com.epicgames.common.authentication.token_verification_failed\"}"
            }
        ]),
    );
    let auth_err = parse_epic_player(&refused).unwrap_err();
    assert!(auth_err.auth);
    let syntax_err = parse_epic_player(
        &json!({ "errors": [{ "message": "Syntax Error: Unexpected token <" }] }),
    )
    .unwrap_err();
    assert!(!syntax_err.auth);
}

// epicTokenAccepted

#[tokio::test]
async fn asks_epics_token_check_as_legendary_does_once_per_token() {
    let mock = setup();
    mock.once_json(
        json!({ "account_id": account().account_id, "expires_in": 7000 }),
        200,
    );
    assert!(epic_token_accepted(&account(), None).await.unwrap());
    assert_eq!(
        mock.call(0).url,
        "https://account-public-service-prod03.ol.epicgames.com/account/api/oauth/verify"
    );
    assert_eq!(
        mock.call(0).header("Authorization"),
        Some("bearer test-access-token")
    );
    assert!(epic_token_accepted(&account(), None).await.unwrap());
    assert_eq!(mock.call_count(), 1);
}

#[tokio::test]
async fn is_false_for_a_refused_token_or_another_account_and_throws_when_epic_could_not_be_asked() {
    let mock = setup();
    mock.once_json(json!({ "errorCode": "invalid_token" }), 401);
    assert!(!epic_token_accepted(&account(), None).await.unwrap());
    mock.once_json(json!({ "account_id": "someone-else" }), 200);
    assert!(!epic_token_accepted(&fresh(), None).await.unwrap());
    mock.always_failing("fetch failed");
    assert!(epic_token_accepted(&fresh(), None).await.is_err());
}

// mapEpicAchievements

fn hades_defs() -> EpicDefinitions {
    parse_epic_definitions(&definitions_answer(hades_record()))
        .unwrap()
        .unwrap()
}

fn unlock(name: &str, unlocked: bool, unlock_date: Option<&str>) -> EpicPlayerAchievement {
    EpicPlayerAchievement {
        name: name.to_string(),
        unlocked,
        unlock_date: unlock_date.map(str::to_string),
    }
}

#[test]
fn joins_the_unlocks_to_the_definitions_by_name_with_xp_as_points() {
    let info = map_epic_achievements(
        &hades_defs(),
        &[
            unlock(
                "AchAccessAdminChamber",
                true,
                Some("2024-03-02T10:00:00.000Z"),
            ),
            unlock("AchAresKills", false, Some("0001-01-01T00:00:00.000Z")),
            unlock("SomethingElse", true, None),
        ],
        Some("https://store.epicgames.com/en-US/p/hades"),
    );
    assert_eq!(info.provider, Some(AchievementsProvider::Epic));
    assert_eq!(info.total, 3);
    assert_eq!(info.unlocked, 1);
    assert_eq!(
        info.points,
        Some(AchievementsInfoPoints {
            earned: 5,
            total: 40
        })
    );
    assert_eq!(
        info.url.as_deref(),
        Some("https://store.epicgames.com/en-US/p/hades")
    );
    assert_eq!(
        info.list[0],
        AchievementsInfoListItem {
            id: "AchAccessAdminChamber".to_string(),
            name: "Back to Work".to_string(),
            description: Some("Earn access to and enter the Administrative Chamber".to_string()),
            unlocked: true,
            unlocked_at: Some("2024-03-02T10:00:00.000Z".to_string()),
            icon: Some("https://shared-static-prod.epicgames.com/epic-achievements/u1".to_string()),
            points: Some(5),
            ..Default::default()
        }
    );
    // Not unlocked: no date, the locked texts and icon (here only the unlocked icon is https).
    assert_eq!(info.list[2].id, "AchAresKills");
    assert!(!info.list[2].unlocked);
    assert_eq!(info.list[2].points, Some(10));
    assert_eq!(info.list[2].unlocked_at, None);
}

#[test]
fn keeps_a_hidden_achievement_hidden_until_it_is_unlocked() {
    let locked = map_epic_achievements(&hades_defs(), &[], None).list[1].clone();
    assert_eq!(locked.hidden, Some(true));
    assert!(!locked.unlocked);
    assert_eq!(locked.name, "Hidden achievement");
    let unlocked = map_epic_achievements(
        &hades_defs(),
        &[unlock("AchSecretEnding", true, None)],
        None,
    )
    .list[1]
        .clone();
    assert_eq!(unlocked.hidden, Some(true));
    assert!(unlocked.unlocked);
    assert_eq!(unlocked.name, "Family Reunion");
    assert_eq!(unlocked.description.as_deref(), Some("See the true ending"));
    assert_eq!(
        unlocked.icon.as_deref(),
        Some("https://shared-static-prod.epicgames.com/epic-achievements/u2")
    );
}

// readEpicAchievements

fn defs() -> EpicDefinitions {
    EpicDefinitions {
        total: 2,
        xp: Some(20),
        achievements: vec![
            EpicAchievementDef {
                name: "A".to_string(),
                hidden: false,
                unlocked_name: Some("First".to_string()),
                xp: Some(10),
                ..Default::default()
            },
            EpicAchievementDef {
                name: "B".to_string(),
                hidden: false,
                unlocked_name: Some("Second".to_string()),
                xp: Some(10),
                ..Default::default()
            },
        ],
    }
}

/// The calls the replaced dependencies got (`vi.fn` records).
#[derive(Default)]
struct Calls {
    credential: Mutex<Vec<bool>>,
    definitions: Mutex<Vec<(String, String, EpicPriority)>>,
    player: Mutex<Vec<(EpicAccountCredential, String, EpicPriority)>>,
    token_accepted: Mutex<Vec<(EpicAccountCredential, EpicPriority)>>,
}

impl Calls {
    fn refreshed(&self) -> bool {
        self.credential.lock().contains(&true)
    }
}

type CredentialAnswer = anyhow::Result<Option<EpicAccountCredential>>;
type DefinitionsAnswer = anyhow::Result<Option<EpicDefinitions>>;
type PlayerAnswer = anyhow::Result<Option<Vec<EpicPlayerAchievement>>>;

fn credential_fn(
    calls: &Arc<Calls>,
    answer: impl Fn(bool) -> CredentialAnswer + Send + Sync + 'static,
) -> EpicCredentialFn {
    let calls = Arc::clone(calls);
    Arc::new(move |refresh| -> BoxFut<CredentialAnswer> {
        calls.credential.lock().push(refresh);
        let answer = answer(refresh);
        Box::pin(async move { answer })
    })
}

fn definitions_fn(
    calls: &Arc<Calls>,
    answer: impl Fn() -> DefinitionsAnswer + Send + Sync + 'static,
) -> EpicDefinitionsFn {
    let calls = Arc::clone(calls);
    Arc::new(
        move |sandbox_id, locale, priority| -> BoxFut<DefinitionsAnswer> {
            calls
                .definitions
                .lock()
                .push((sandbox_id, locale, priority));
            let answer = answer();
            Box::pin(async move { answer })
        },
    )
}

/// `player` answering with what `answer` gives for the n-th call (0-based).
fn player_fn(
    calls: &Arc<Calls>,
    answer: impl Fn(usize) -> PlayerAnswer + Send + Sync + 'static,
) -> EpicPlayerFn {
    let calls = Arc::clone(calls);
    Arc::new(
        move |credential, sandbox_id, priority| -> BoxFut<PlayerAnswer> {
            let n = {
                let mut seen = calls.player.lock();
                seen.push((credential, sandbox_id, priority));
                seen.len() - 1
            };
            let answer = answer(n);
            Box::pin(async move { answer })
        },
    )
}

fn accepted_fn(
    calls: &Arc<Calls>,
    answer: impl Fn(&EpicAccountCredential) -> anyhow::Result<bool> + Send + Sync + 'static,
) -> EpicTokenAcceptedFn {
    let calls = Arc::clone(calls);
    Arc::new(
        move |credential, priority| -> BoxFut<anyhow::Result<bool>> {
            let answer = answer(&credential);
            calls.token_accepted.lock().push((credential, priority));
            Box::pin(async move { answer })
        },
    )
}

fn answers_fn(answers: bool) -> EpicServiceAnswersFn {
    Arc::new(move |_, _| -> BoxFut<bool> { Box::pin(async move { answers }) })
}

fn deps(calls: &Arc<Calls>) -> EpicReadDeps {
    EpicReadDeps {
        credential: credential_fn(calls, |refresh| {
            Ok(Some(if refresh { fresh() } else { account() }))
        }),
        definitions: Some(definitions_fn(calls, || Ok(Some(defs())))),
        player: Some(player_fn(calls, |_| {
            Ok(Some(vec![unlock("B", true, None)]))
        })),
        token_accepted: None,
        service_answers: None,
        locale: None,
        store_url: None,
    }
}

fn http(message: &str, status: u16, url: &str) -> anyhow::Error {
    http_error(message.to_string(), status, url, None).into()
}

/// `toBe(err)`: the very HttpError the dependency failed with (not one made from it).
fn assert_is(err: &anyhow::Error, status: i64, message: &str) {
    assert_eq!(http_status(err), Some(status));
    assert_eq!(http_message(err).as_deref(), Some(message));
}

#[tokio::test]
async fn lists_the_definitions_with_the_unlocks() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        store_url: Some("https://store.epicgames.com/p/x".to_string()),
        ..deps(&calls)
    };
    match read_epic_achievements("ns", &d, Some(GogPriority::Page))
        .await
        .unwrap()
    {
        EpicRead::List { info } => {
            assert_eq!(info.provider, Some(AchievementsProvider::Epic));
            assert_eq!(info.total, 2);
            assert_eq!(info.unlocked, 1);
            assert_eq!(info.url.as_deref(), Some("https://store.epicgames.com/p/x"));
        }
        other => panic!("expected a list, got {other:?}"),
    }
    assert_eq!(
        *calls.definitions.lock(),
        vec![("ns".to_string(), "en-US".to_string(), GogPriority::Page)]
    );
    assert_eq!(
        *calls.player.lock(),
        vec![(account(), "ns".to_string(), GogPriority::Page)]
    );
}

#[tokio::test]
async fn is_signed_out_without_an_epic_account_and_asks_epic_nothing() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        credential: credential_fn(&calls, |_| Ok(None)),
        ..deps(&calls)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap(),
        EpicRead::SignedOut
    );
    assert!(calls.definitions.lock().is_empty());
}

#[tokio::test]
async fn is_none_only_when_the_definitions_say_so_the_unlocks_are_not_asked() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        definitions: Some(definitions_fn(&calls, || Ok(None))),
        ..deps(&calls)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap(),
        EpicRead::None
    );
    assert!(calls.player.lock().is_empty());
    // A count with no list is not "none".
    let empty = EpicReadDeps {
        definitions: Some(definitions_fn(&calls, || {
            Ok(Some(EpicDefinitions {
                total: 4,
                xp: None,
                achievements: Vec::new(),
            }))
        })),
        ..deps(&calls)
    };
    assert_eq!(
        read_epic_achievements("ns", &empty, None).await.unwrap(),
        EpicRead::Unknown
    );
}

#[tokio::test]
async fn refreshes_a_refused_token_once_then_counts_the_account_as_signed_out() {
    let _mock = setup();
    let refused = || http("HTTP 401", 401, "https://epic");
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&calls, move |n| {
            if n == 0 {
                Err(refused())
            } else {
                Ok(Some(Vec::new()))
            }
        })),
        ..deps(&calls)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap().kind(),
        "list"
    );
    assert_eq!(calls.credential.lock().last(), Some(&true));
    assert_eq!(calls.player.lock()[1].0, fresh());

    let always = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&always, move |_| Err(refused()))),
        ..deps(&always)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap(),
        EpicRead::SignedOut
    );
    assert_eq!(always.player.lock().len(), 2);
    // GraphQL's own "not authenticated" answer counts the same.
    let gql = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&gql, |_| {
            Err(EpicGraphqlError::new("Epic gave no x: token", true).into())
        })),
        ..deps(&gql)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap(),
        EpicRead::SignedOut
    );
}

#[tokio::test]
async fn is_signed_out_when_the_refresh_finds_no_account() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        credential: credential_fn(&calls, |refresh| {
            Ok(if refresh { None } else { Some(account()) })
        }),
        player: Some(player_fn(&calls, |_| Err(http("HTTP 401", 401, "x")))),
        ..deps(&calls)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap(),
        EpicRead::SignedOut
    );
}

#[tokio::test]
async fn pauses_everything_not_signed_out_when_the_token_could_not_be_refreshed() {
    let _mock = setup();
    // The expiry refresh at the start fails.
    let first = Arc::new(Calls::default());
    let d = EpicReadDeps {
        credential: credential_fn(&first, |_| Err(http("fetch failed", 0, "https://oauth"))),
        ..deps(&first)
    };
    let err1 = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert!(http_status(&err1).is_some());
    assert!(shared_failure(&err1));
    assert!(first.definitions.lock().is_empty());
    // The refresh after a 401 fails.
    let second = Arc::new(Calls::default());
    let d = EpicReadDeps {
        credential: credential_fn(&second, |refresh| {
            if refresh {
                Err(anyhow::anyhow!("getaddrinfo ENOTFOUND"))
            } else {
                Ok(Some(account()))
            }
        }),
        player: Some(player_fn(&second, |_| Err(http("HTTP 401", 401, "x")))),
        ..deps(&second)
    };
    let err2 = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert!(shared_failure(&err2));
}

#[tokio::test]
async fn takes_no_records_as_nothing_unlocked_only_once_epic_accepts_the_token() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&calls, |_| Ok(None))),
        token_accepted: Some(accepted_fn(&calls, |_| Ok(true))),
        ..deps(&calls)
    };
    match read_epic_achievements("ns", &d, None).await.unwrap() {
        EpicRead::List { info } => {
            assert_eq!(info.total, 2);
            assert_eq!(info.unlocked, 0);
        }
        other => panic!("expected a list, got {other:?}"),
    }
    assert_eq!(
        *calls.token_accepted.lock(),
        vec![(account(), GogPriority::Scan)]
    );
}

#[tokio::test]
async fn refreshes_a_token_epic_ignores_no_records_the_check_says_no_then_counts_the_account_as_signed_out(
) {
    let _mock = setup();
    // A fresh token Epic accepts: its answer counts.
    let ok = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&ok, |_| Ok(None))),
        token_accepted: Some(accepted_fn(&ok, |c| Ok(*c == fresh()))),
        ..deps(&ok)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap().kind(),
        "list"
    );
    assert_eq!(ok.credential.lock().last(), Some(&true));
    // Never accepted: signed out, never a 0/N list.
    let never = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&never, |_| Ok(None))),
        token_accepted: Some(accepted_fn(&never, |_| Ok(false))),
        ..deps(&never)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap(),
        EpicRead::SignedOut
    );
    // The check could not be made: everything waits, nothing is written.
    let unreachable = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&unreachable, |_| Ok(None))),
        token_accepted: Some(accepted_fn(&unreachable, |_| {
            Err(http("HTTP 503", 503, "v"))
        })),
        ..deps(&unreachable)
    };
    let err = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert!(shared_failure(&err));
}

#[tokio::test]
async fn takes_graphql_auth_errors_next_to_no_records_as_a_refused_token_refresh_then_signed_out() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&calls, |_| {
            let refused_answer = with_errors(
                player_answer(Value::Null),
                json!([{ "message": "Unauthorized", "status": 401 }]),
            );
            Ok(parse_epic_player(&refused_answer)?)
        })),
        token_accepted: Some(accepted_fn(&calls, |_| Ok(true))),
        ..deps(&calls)
    };
    assert_eq!(
        read_epic_achievements("ns", &d, None).await.unwrap(),
        EpicRead::SignedOut
    );
    assert_eq!(calls.player.lock().len(), 2);
    assert!(calls.refreshed());
    assert!(calls.token_accepted.lock().is_empty());
    // A parse error is not about the token: no refresh, this game's failure.
    let syntax = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&syntax, |_| {
            Ok(parse_epic_player(
                &json!({ "errors": [{ "message": "Syntax Error: Unexpected token <" }] }),
            )?)
        })),
        ..deps(&syntax)
    };
    let err = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert!(graphql_error(&err).is_some());
    assert!(!syntax.refreshed());
}

#[tokio::test]
async fn refreshes_on_a_server_error_only_when_the_service_answers_otherwise_at_most_once_a_while()
{
    let _mock = setup();
    let down = || http("HTTP 500", 500, "https://epic");
    // The service answers a public request: the 500 may be the token's. One refresh, then this game's failure.
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&calls, move |_| Err(down()))),
        service_answers: Some(answers_fn(true)),
        ..deps(&calls)
    };
    let err = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert_is(&err, 500, "HTTP 500");
    assert!(calls.refreshed());
    // The next game is not refreshed again.
    let next = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&next, move |_| Err(down()))),
        service_answers: Some(answers_fn(true)),
        ..deps(&next)
    };
    let err = read_epic_achievements("ns2", &d, None).await.unwrap_err();
    assert_is(&err, 500, "HTTP 500");
    assert!(!next.refreshed());
    assert_eq!(next.player.lock().len(), 1);

    reset_epic_caches();
    let blocked = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&blocked, |_| {
            Err(http("HTTP 403", 403, "https://epic"))
        })),
        ..deps(&blocked)
    };
    let err = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert_is(&err, 403, "HTTP 403");
    let broken = Arc::new(Calls::default());
    let d = EpicReadDeps {
        definitions: Some(definitions_fn(&broken, || {
            Err(EpicGraphqlError::new("x", false).into())
        })),
        ..deps(&broken)
    };
    let err = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert!(graphql_error(&err).is_some());
}

#[tokio::test]
async fn pauses_everything_on_an_outage_no_refresh_when_the_service_does_not_answer_at_all() {
    let _mock = setup();
    let calls = Arc::new(Calls::default());
    let d = EpicReadDeps {
        player: Some(player_fn(&calls, |_| {
            Err(http("HTTP 502", 502, "https://epic"))
        })),
        service_answers: Some(answers_fn(false)),
        ..deps(&calls)
    };
    let err = read_epic_achievements("ns", &d, None).await.unwrap_err();
    assert!(shared_failure(&err));
    assert!(!calls.refreshed());
}

#[tokio::test]
async fn pauses_everything_after_server_errors_or_error_pages_for_several_games_in_a_row() {
    let _mock = setup();
    let down = || http("HTTP 500", 500, "https://epic");
    let page = || http("invalid JSON from https://epic", 200, "https://epic");
    async fn read(err: fn() -> anyhow::Error) -> anyhow::Error {
        let calls = Arc::new(Calls::default());
        let d = EpicReadDeps {
            definitions: Some(definitions_fn(&calls, move || Err(err()))),
            ..deps(&calls)
        };
        read_epic_achievements("ns", &d, None).await.unwrap_err()
    }
    assert_is(&read(down).await, 500, "HTTP 500");
    assert_is(&read(page).await, 200, "invalid JSON from https://epic");
    assert!(shared_failure(&read(down).await));
    // A game read in between starts the count over.
    reset_epic_caches();
    assert_is(&read(down).await, 500, "HTTP 500");
    let calls = Arc::new(Calls::default());
    assert_eq!(
        read_epic_achievements("ok", &deps(&calls), None)
            .await
            .unwrap()
            .kind(),
        "list"
    );
    assert_is(&read(down).await, 500, "HTTP 500");
    assert_is(&read(down).await, 500, "HTTP 500");
}

// epicStoreUrl

#[test]
fn keeps_only_https_pages_of_the_epic_store() {
    assert_eq!(
        epic_store_url(&json!("https://store.epicgames.com/en-US/p/hades")).as_deref(),
        Some("https://store.epicgames.com/en-US/p/hades")
    );
    assert_eq!(
        epic_store_url(&json!("http://store.epicgames.com/p/x")),
        None
    );
    assert_eq!(
        epic_store_url(&json!("https://store.epicgames.com.evil.example/p/x")),
        None
    );
    assert_eq!(epic_store_url(&json!("javascript:alert(1)")), None);
    assert_eq!(epic_store_url(&Value::Null), None);
}
