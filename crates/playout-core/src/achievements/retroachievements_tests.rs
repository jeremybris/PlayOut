use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, AchievementsInfoPoints, AchievementsProvider,
};
use serde_json::{json, Value};

use super::gog::transport::testing::FetchMock;
use super::retroachievements::{
    configure_retro_achievements, ra_completion_progress, ra_game_list, ra_game_progress,
    ra_profile, ra_recently_played, CallOptions, ConfigureRetroAchievementsOptions, RaAuthError,
    RaCredentials, RaGame, RaProfile, RaProgress, RaRecentGame, RA_MEDIA,
};

// Made-up credentials: every request goes to the scripted fetch (rate limiting is covered by the http tests; the
// limiter never waits in tests).
fn creds() -> RaCredentials {
    RaCredentials {
        username: " TestUser ".to_string(),
        api_key: " test-key-123 ".to_string(),
    }
}

/// `beforeEach`: the scripted fetch, reset, and the user agent set.
fn setup() -> FetchMock {
    let mock = FetchMock::install();
    configure_retro_achievements(ConfigureRetroAchievementsOptions {
        user_agent: "PlayOut/9.9.9".to_string(),
    });
    mock
}

fn is_auth_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RaAuthError>().is_some()
}

// raProfile

#[tokio::test]
async fn maps_the_profile_and_resolves_the_avatar_on_the_media_host() {
    let mock = setup();
    mock.once_json(
        json!({
            "User": "TestUser",
            "UserPic": "/UserPic/TestUser.png",
            "TotalPoints": 1234,
            "TotalSoftcorePoints": 56
        }),
        200,
    );
    assert_eq!(
        ra_profile(&creds(), CallOptions::default()).await.unwrap(),
        Some(RaProfile {
            user: "TestUser".to_string(),
            avatar: Some(format!("{RA_MEDIA}/UserPic/TestUser.png")),
            points: 1234,
            softcore_points: 56,
        })
    );
}

#[tokio::test]
async fn sends_the_trimmed_username_and_key_as_z_and_y_and_a_user_agent() {
    let mock = setup();
    mock.once_json(json!({ "User": "TestUser" }), 200);
    ra_profile(&creds(), CallOptions::default()).await.unwrap();
    let call = mock.call(0);
    let url = call.parsed_url();
    assert_eq!(
        format!("{}{}", url.origin().ascii_serialization(), url.path()),
        "https://retroachievements.org/API/API_GetUserProfile.php"
    );
    assert_eq!(call.query("z").as_deref(), Some("TestUser"));
    assert_eq!(call.query("y").as_deref(), Some("test-key-123"));
    assert_eq!(call.query("u").as_deref(), Some("TestUser"));
    assert_eq!(call.header("user-agent"), Some("PlayOut/9.9.9"));
}

#[tokio::test]
async fn defaults_missing_points_to_0_and_leaves_the_avatar_out_when_there_is_none() {
    let mock = setup();
    mock.once_json(json!({ "User": "TestUser" }), 200);
    assert_eq!(
        ra_profile(&creds(), CallOptions::default()).await.unwrap(),
        Some(RaProfile {
            user: "TestUser".to_string(),
            avatar: None,
            points: 0,
            softcore_points: 0,
        })
    );
}

#[tokio::test]
async fn returns_null_for_an_unknown_user_answered_with_an_empty_array() {
    let mock = setup();
    mock.once_json(json!([]), 200);
    assert_eq!(
        ra_profile(&creds(), CallOptions::default()).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn returns_null_for_an_unknown_user_answered_with_404() {
    let mock = setup();
    mock.once_json(json!({ "message": "Not found" }), 404);
    assert_eq!(
        ra_profile(&creds(), CallOptions::default()).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn throws_ra_auth_error_for_a_401_unauthenticated_response() {
    let mock = setup();
    mock.once_json(json!({ "message": "Unauthenticated." }), 401);
    let err = ra_profile(&creds(), CallOptions::default())
        .await
        .unwrap_err();
    assert!(is_auth_error(&err));
}

#[tokio::test]
async fn throws_ra_auth_error_for_a_200_body_carrying_the_refusal() {
    let mock = setup();
    mock.once_json(
        json!({ "message": "Unauthenticated.", "errors": [{ "status": 401, "code": "unauthorized" }] }),
        200,
    );
    let err = ra_profile(&creds(), CallOptions::default())
        .await
        .unwrap_err();
    assert!(is_auth_error(&err));
}

// raGameList

#[tokio::test]
async fn maps_rows_lower_cases_hashes_and_skips_rows_without_an_id() {
    let mock = setup();
    mock.once_json(
        json!([
            {
                "ID": 1,
                "Title": "Sonic the Hedgehog",
                "ConsoleID": 1,
                "NumAchievements": 23,
                "Points": 400,
                "ImageIcon": "/Images/012345.png",
                "Hashes": ["ABCDEF0123456789ABCDEF0123456789", "deadbeefdeadbeefdeadbeefdeadbeef"]
            },
            { "Title": "No ID", "ConsoleID": 1, "Hashes": ["FFFF"] },
            { "ID": 2, "Title": "Bare" }
        ]),
        200,
    );
    let games = ra_game_list(1, &creds()).await.unwrap();
    assert_eq!(
        games,
        vec![
            RaGame {
                id: 1,
                title: "Sonic the Hedgehog".to_string(),
                console_id: 1,
                achievements: 23,
                points: 400,
                icon: Some(format!("{RA_MEDIA}/Images/012345.png")),
                hashes: vec![
                    "abcdef0123456789abcdef0123456789".to_string(),
                    "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
                ],
            },
            RaGame {
                id: 2,
                title: "Bare".to_string(),
                console_id: 1,
                achievements: 0,
                points: 0,
                icon: None,
                hashes: Vec::new(),
            },
        ]
    );
    let call = mock.call(0);
    assert_eq!(call.parsed_url().path(), "/API/API_GetGameList.php");
    assert_eq!(call.query("i").as_deref(), Some("1"));
    assert_eq!(call.query("h").as_deref(), Some("1"));
    assert_eq!(call.query("f").as_deref(), Some("1"));
}

#[tokio::test]
async fn returns_an_empty_list_for_a_non_array_body() {
    let mock = setup();
    mock.once_json(Value::Null, 200);
    assert_eq!(ra_game_list(1, &creds()).await.unwrap(), Vec::new());
}

// raCompletionProgress

#[tokio::test]
async fn pages_through_every_result_and_keeps_softcore_and_hardcore_counts_apart() {
    let mock = setup();
    let first_page: Vec<Value> = (0..500)
        .map(|i| {
            json!({ "GameID": i + 1, "MaxPossible": 10, "NumAwarded": 4, "NumAwardedHardcore": 2 })
        })
        .collect();
    mock.once_json(
        json!({ "Count": 500, "Total": 501, "Results": first_page }),
        200,
    )
    .once_json(
        json!({
            "Count": 1,
            "Total": 501,
            // A server that counts hardcore apart: the larger count is the number unlocked.
            "Results": [{ "GameID": 9001, "MaxPossible": 30, "NumAwarded": 3, "NumAwardedHardcore": 7 }]
        }),
        200,
    );
    let progress = ra_completion_progress(&creds()).await.unwrap();
    assert_eq!(mock.call_count(), 2);
    assert_eq!(mock.call(0).query("o").as_deref(), Some("0"));
    assert_eq!(mock.call(0).query("c").as_deref(), Some("500"));
    assert_eq!(mock.call(1).query("o").as_deref(), Some("500"));
    assert_eq!(progress.len(), 501);
    assert_eq!(
        progress[0],
        RaProgress {
            game_id: 1,
            unlocked: 4,
            unlocked_hardcore: 2,
            total: 10
        }
    );
    assert_eq!(
        progress[500],
        RaProgress {
            game_id: 9001,
            unlocked: 7,
            unlocked_hardcore: 7,
            total: 30
        }
    );
}

#[tokio::test]
async fn stops_after_one_page_when_it_holds_everything() {
    let mock = setup();
    mock.once_json(
        json!({
            "Count": 2,
            "Total": 2,
            "Results": [
                { "GameID": 5, "MaxPossible": 12, "NumAwarded": 12, "NumAwardedHardcore": 0 },
                { "GameID": 0, "MaxPossible": 1, "NumAwarded": 1 }
            ]
        }),
        200,
    );
    assert_eq!(
        ra_completion_progress(&creds()).await.unwrap(),
        vec![RaProgress {
            game_id: 5,
            unlocked: 12,
            unlocked_hardcore: 0,
            total: 12
        }]
    );
    assert_eq!(mock.call_count(), 1);
}

// raGameProgress

#[tokio::test]
async fn maps_achievements_in_display_order_with_unlocks_badges_and_points() {
    let mock = setup();
    mock.once_json(
        json!({
            "ID": 1,
            "Title": "Sonic the Hedgehog",
            "NumAchievements": 3,
            "Achievements": {
                "30": {
                    "ID": 30,
                    "Title": "Locked one",
                    "Description": "Not yet",
                    "Points": 25,
                    "BadgeName": "00030",
                    "DisplayOrder": 3
                },
                "10": {
                    "ID": 10,
                    "Title": "Hardcore one",
                    "Description": " Beat it ",
                    "Points": 10,
                    "BadgeName": "00010",
                    "DisplayOrder": 1,
                    "DateEarned": "2024-01-01 10:00:00",
                    "DateEarnedHardcore": "2024-01-02 11:30:00"
                },
                "20": {
                    "ID": 20,
                    "Title": "Softcore one",
                    "Points": 5,
                    "BadgeName": "00020",
                    "DisplayOrder": 2,
                    "DateEarned": "2024-03-04 05:06:07"
                }
            }
        }),
        200,
    );
    let info = ra_game_progress(1, &creds()).await.unwrap();
    assert_eq!(
        info,
        Some(AchievementsInfo {
            provider: Some(AchievementsProvider::Retroachievements),
            total: 3,
            unlocked: 2,
            points: Some(AchievementsInfoPoints {
                earned: 15,
                total: 40
            }),
            url: Some("https://retroachievements.org/game/1".to_string()),
            list: vec![
                AchievementsInfoListItem {
                    id: "10".to_string(),
                    name: "Hardcore one".to_string(),
                    description: Some("Beat it".to_string()),
                    unlocked: true,
                    unlocked_at: Some("2024-01-02T11:30:00.000Z".to_string()),
                    icon: Some(format!("{RA_MEDIA}/Badge/00010.png")),
                    hidden: None,
                    points: Some(10),
                    hardcore: Some(true),
                },
                AchievementsInfoListItem {
                    id: "20".to_string(),
                    name: "Softcore one".to_string(),
                    description: None,
                    unlocked: true,
                    unlocked_at: Some("2024-03-04T05:06:07.000Z".to_string()),
                    icon: Some(format!("{RA_MEDIA}/Badge/00020.png")),
                    hidden: None,
                    points: Some(5),
                    hardcore: None,
                },
                AchievementsInfoListItem {
                    id: "30".to_string(),
                    name: "Locked one".to_string(),
                    description: Some("Not yet".to_string()),
                    unlocked: false,
                    unlocked_at: None,
                    icon: Some(format!("{RA_MEDIA}/Badge/00030_lock.png")),
                    hidden: None,
                    points: Some(25),
                    hardcore: None,
                },
            ],
        })
    );
    let call = mock.call(0);
    assert_eq!(
        call.parsed_url().path(),
        "/API/API_GetGameInfoAndUserProgress.php"
    );
    assert_eq!(call.query("g").as_deref(), Some("1"));
    assert_eq!(call.query("u").as_deref(), Some("TestUser"));
}

#[tokio::test]
async fn returns_null_when_the_game_has_no_achievements_php_empty_map() {
    let mock = setup();
    mock.once_json(json!({ "ID": 2, "Title": "None", "Achievements": [] }), 200);
    assert_eq!(ra_game_progress(2, &creds()).await.unwrap(), None);
}

/// Not in the original tests: a sort key that is no number must not upset (or panic) the sort.
#[tokio::test]
async fn sorts_rows_whose_display_order_is_no_number() {
    let mock = setup();
    let rows: serde_json::Map<String, Value> = (1..=60)
        .map(|id| {
            let order = if id % 3 == 0 {
                json!("x")
            } else {
                json!(61 - id)
            };
            (
                id.to_string(),
                json!({ "ID": id, "Title": "A", "DisplayOrder": order }),
            )
        })
        .collect();
    mock.once_json(json!({ "ID": 1, "Achievements": rows }), 200);
    let info = ra_game_progress(1, &creds()).await.unwrap().unwrap();
    assert_eq!(info.total, 60);
    assert_eq!(info.list[0].id, "3");
    assert_eq!(info.list[59].id, "1");
}

// raRecentlyPlayed

#[tokio::test]
async fn reads_the_users_recently_played_games_with_their_progress() {
    let mock = setup();
    mock.once_json(
        json!([
            {
                "GameID": 319,
                "LastPlayed": "2026-11-20 18:30:00",
                "NumPossibleAchievements": 77,
                "NumAchieved": 20,
                "NumAchievedHardcore": 25
            },
            { "GameID": 0 },
            { "GameID": 228, "NumPossibleAchievements": 96 }
        ]),
        200,
    );
    let games = ra_recently_played(&creds(), Some(500)).await.unwrap();
    let call = mock.call(0);
    assert_eq!(
        call.parsed_url().path(),
        "/API/API_GetUserRecentlyPlayedGames.php"
    );
    assert_eq!(call.query("u").as_deref(), Some("TestUser"));
    // At most 50 a request.
    assert_eq!(call.query("c").as_deref(), Some("50"));
    assert_eq!(
        games,
        vec![
            RaRecentGame {
                game_id: 319,
                unlocked: 25,
                unlocked_hardcore: 25,
                total: 77,
                last_played: Some("2026-11-20T18:30:00.000Z".to_string()),
            },
            RaRecentGame {
                game_id: 228,
                unlocked: 0,
                unlocked_hardcore: 0,
                total: 96,
                last_played: None,
            },
        ]
    );
}
