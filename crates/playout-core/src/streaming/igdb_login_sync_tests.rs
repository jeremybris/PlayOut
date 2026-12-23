// Port of src/main/streaming/igdb-login-sync.test.ts.

use std::sync::Arc;

use playout_shared::types::IgdbCredentials;
use serde_json::{json, Value};

use super::igdb_login_sync::{
    igdb_login_wire, own_igdb_login, parse_igdb_login, pick_igdb_login, stamp_ms, IgdbLoginChoice,
    IgdbLoginSide, PickIgdbLoginOptions,
};
use crate::scrapers::igdb_login::IgdbLoginStatus::{self, Rejected, Unknown, Works};
use IgdbLoginChoice::{Keep, Take, VerifyMine};

/// 2026-11-28T12:00:00Z
const NOW: i64 = 1_795_867_200_000;
const DAY: i64 = 24 * 60 * 60 * 1000;

fn side_of(
    secret: &str,
    works: IgdbLoginStatus,
    changed_at: i64,
    client_id: &str,
) -> IgdbLoginSide {
    IgdbLoginSide {
        client_id: client_id.to_string(),
        client_secret: secret.to_string(),
        changed_at,
        works,
    }
}

fn side(secret: &str, works: IgdbLoginStatus, changed_at: i64) -> IgdbLoginSide {
    side_of(secret, works, changed_at, "app-id")
}

/// A pair nobody tried, never stamped.
fn untried(secret: &str) -> IgdbLoginSide {
    side(secret, Unknown, 0)
}

fn options(i_am_host: bool) -> PickIgdbLoginOptions {
    PickIgdbLoginOptions {
        i_am_host,
        rejected_here: Arc::new(|_, _| false),
        verified: None,
    }
}

fn as_host() -> PickIgdbLoginOptions {
    options(true)
}

fn as_client() -> PickIgdbLoginOptions {
    options(false)
}

#[test]
fn now_is_the_date_of_the_original_tests() {
    assert_eq!(stamp_ms(Some("2026-11-28T12:00:00Z")), NOW);
}

// --- pickIgdbLogin ---

#[test]
fn rule_1_never_takes_an_incomplete_or_malformed_pair() {
    assert_eq!(
        pick_igdb_login(&untried(""), &side_of("", Works, NOW, ""), as_client()),
        Keep
    );
    assert_eq!(
        pick_igdb_login(&untried("old"), &side("", Works, NOW), as_client()),
        Keep
    );
    assert_eq!(
        pick_igdb_login(
            &untried("old"),
            &side(&"x".repeat(600), Works, NOW),
            as_client()
        ),
        Keep
    );
}

#[test]
fn rule_2_keeps_the_same_pair() {
    assert_eq!(
        pick_igdb_login(&side("s", Rejected, 1), &side("s", Works, NOW), as_client()),
        Keep
    );
}

#[test]
fn rule_3_never_takes_a_pair_twitch_refused_on_that_pc_or_this_one() {
    assert_eq!(
        pick_igdb_login(&untried(""), &side("bad", Rejected, NOW), as_client()),
        Keep
    );
    assert_eq!(
        pick_igdb_login(
            &side("old", Rejected, 0),
            &side("bad", Rejected, NOW),
            as_host()
        ),
        Keep
    );
    assert_eq!(
        pick_igdb_login(
            &side("old", Rejected, 0),
            &side("bad", Unknown, NOW),
            PickIgdbLoginOptions {
                i_am_host: true,
                rejected_here: Arc::new(|_, secret| secret == "bad"),
                verified: None,
            }
        ),
        Keep
    );
}

#[test]
fn rule_4_takes_a_pair_when_it_has_none() {
    assert_eq!(
        pick_igdb_login(&untried(""), &untried("new"), as_host()),
        Take
    );
    assert_eq!(
        pick_igdb_login(&side_of("", Unknown, 0, ""), &untried("new"), as_client()),
        Take
    );
}

#[test]
fn rule_5_takes_the_others_pair_when_its_own_was_refused_whatever_the_stamps() {
    assert_eq!(
        pick_igdb_login(
            &side("old", Rejected, NOW),
            &side("new", Unknown, 0),
            as_host()
        ),
        Take
    );
}

#[test]
fn rule_6_tries_its_own_untried_pair_first_when_the_others_works() {
    assert_eq!(
        pick_igdb_login(
            &side("mine", Unknown, NOW),
            &side("theirs", Works, 0),
            as_host()
        ),
        VerifyMine
    );
    // Still untried (Twitch not reachable): the newest change.
    let verified = || PickIgdbLoginOptions {
        verified: Some(true),
        ..as_host()
    };
    assert_eq!(
        pick_igdb_login(
            &side("mine", Unknown, NOW),
            &side("theirs", Works, 0),
            verified()
        ),
        Keep
    );
    assert_eq!(
        pick_igdb_login(
            &side("mine", Unknown, 0),
            &side("theirs", Works, NOW),
            verified()
        ),
        Take
    );
}

#[test]
fn rule_7_a_working_pair_stays_against_an_untried_one_otherwise_the_newest_change_wins() {
    assert_eq!(
        pick_igdb_login(
            &side("mine", Works, 0),
            &side("theirs", Unknown, NOW),
            as_host()
        ),
        Keep
    );
    assert_eq!(
        pick_igdb_login(
            &side("mine", Works, 1),
            &side("theirs", Works, 2),
            as_host()
        ),
        Take
    );
    assert_eq!(
        pick_igdb_login(
            &side("mine", Works, 2),
            &side("theirs", Works, 1),
            as_client()
        ),
        Keep
    );
    assert_eq!(
        pick_igdb_login(
            &side("mine", Unknown, 5),
            &side("theirs", Unknown, 9),
            as_host()
        ),
        Take
    );
    // A stale "works" with an older stamp loses to a newer working pair.
    assert_eq!(
        pick_igdb_login(
            &side("stale", Works, NOW - DAY),
            &side("fresh", Works, NOW),
            as_host()
        ),
        Take
    );
}

#[test]
fn ties_go_to_the_hosts_pair() {
    assert_eq!(
        pick_igdb_login(&untried("host"), &untried("client"), as_host()),
        Keep
    );
    assert_eq!(
        pick_igdb_login(&untried("client"), &untried("host"), as_client()),
        Take
    );
    assert_eq!(
        pick_igdb_login(
            &side("client", Works, 0),
            &side("host", Works, 0),
            as_client()
        ),
        Take
    );
}

#[test]
fn the_users_case_a_new_secret_typed_on_the_client_replaces_the_hosts_dead_one_and_nothing_goes_back(
) {
    // Twitch keeps one secret per app: the host's old one is now refused; both stamps from before the sync (0).
    let host = side("old-secret", Rejected, 0);
    let client = side("new-secret", Unknown, NOW);
    assert_eq!(pick_igdb_login(&host, &client, as_host()), Take);
    // The host's answer (now the client's pair, with its stamp) changes nothing on the client.
    let host_after = IgdbLoginSide {
        works: Unknown,
        ..client.clone()
    };
    assert_eq!(pick_igdb_login(&client, &host_after, as_client()), Keep);
    // The old secret never returns: refused on the host, and older.
    assert_eq!(
        pick_igdb_login(&client, &side("old-secret", Rejected, 0), as_client()),
        Keep
    );
    assert_eq!(
        pick_igdb_login(
            &side("new-secret", Works, NOW),
            &side("old-secret", Unknown, 0),
            as_client()
        ),
        Keep
    );
    // Same when the host had not noticed the refusal yet: the newer stamp wins.
    assert_eq!(
        pick_igdb_login(&side("old-secret", Unknown, 0), &client, as_host()),
        Take
    );
}

#[test]
fn a_third_pc_with_the_stale_pair_cannot_bring_it_back_once_the_new_one_works() {
    let fresh = side("new-secret", Works, NOW);
    let stale = side("old-secret", Works, 0);
    assert_eq!(pick_igdb_login(&fresh, &stale, as_host()), Keep);
    assert_eq!(pick_igdb_login(&stale, &fresh, as_client()), Take);
}

// --- parseIgdbLogin ---

#[test]
fn reads_a_login_message_the_stamp_on_this_pc_clock() {
    let wire = serde_json::to_value(igdb_login_wire(
        &side_of(" s ", Works, NOW - 10_000, " id "),
        NOW,
    ))
    .unwrap();
    assert!(
        parse_igdb_login(&wire, NOW, 0) == Some(side_of("s", Works, NOW - 10_000, "id")),
        "{wire}"
    );
    // Their clock is a minute ahead.
    let mut ahead = wire.clone();
    ahead["changedAt"] = json!(NOW + 60_000);
    assert_eq!(
        parse_igdb_login(&ahead, NOW, 60_000).unwrap().changed_at,
        NOW
    );
    // Under a second of difference is the request's own timing.
    assert_eq!(
        parse_igdb_login(&wire, NOW, 500).unwrap().changed_at,
        NOW - 10_000
    );
}

#[test]
fn counts_a_stamp_more_than_a_day_ahead_as_never_stamped_and_refuses_what_is_not_a_login() {
    let ahead = parse_igdb_login(
        &json!({ "clientId": "a", "clientSecret": "b", "changedAt": NOW + 2 * DAY }),
        NOW,
        0,
    )
    .unwrap();
    assert_eq!((ahead.changed_at, ahead.works), (0, Unknown));
    for refused in [
        Value::Null,
        json!({ "clientId": 1, "clientSecret": "b" }),
        json!({ "clientId": "a", "clientSecret": "b", "works": "maybe" }),
    ] {
        assert_eq!(parse_igdb_login(&refused, NOW, 0), None, "{refused}");
    }
}

// --- ownIgdbLogin ---

#[test]
fn reads_this_pcs_pair_its_stamp_none_is_0_and_what_twitch_said_of_it() {
    let status = |id: &str, secret: &str| {
        if id == "id" && secret == "s" {
            Works
        } else {
            Unknown
        }
    };
    let login = |id: &str, secret: &str, changed_at: Option<&str>| IgdbCredentials {
        client_id: id.to_string(),
        client_secret: secret.to_string(),
        changed_at: changed_at.map(str::to_string),
    };
    assert!(own_igdb_login(&login(" id", "s ", None), status) == side_of("s", Works, 0, "id"));
    assert!(
        own_igdb_login(&login("", "", Some("2026-11-28T12:00:00.000Z")), status)
            == side_of("", Unknown, NOW, "")
    );
    assert_eq!(stamp_ms(Some("")), 0);
    assert_eq!(stamp_ms(Some("garbage")), 0);
}
