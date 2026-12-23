//! The port of credentials.test.ts.

use playout_shared::types::{
    CredentialService, IgdbCredentials, ScreenscraperCredentials, ServiceCredentials,
    SteamCredentials, SteamgriddbCredentials, ThegamesdbCredentials,
};

use super::credentials::{
    credentials_ready, credentials_signature, igdb_missing_half, screen_scraper_needs_dev,
};
use crate::testing::ui_test;

fn steamgriddb(api_key: &str) -> ServiceCredentials {
    ServiceCredentials::Steamgriddb(SteamgriddbCredentials {
        api_key: api_key.to_string(),
    })
}

fn igdb(client_id: &str, client_secret: &str) -> IgdbCredentials {
    IgdbCredentials {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        changed_at: None,
    }
}

fn ss(user: &str, password: &str, dev_id: &str, dev_password: &str) -> ScreenscraperCredentials {
    ScreenscraperCredentials {
        dev_id: dev_id.to_string(),
        dev_password: dev_password.to_string(),
        user: user.to_string(),
        password: password.to_string(),
    }
}

// --- credentials_ready -------------------------------------------------------------------------------------------

#[test]
fn needs_a_non_blank_key_for_the_single_key_services() {
    use CredentialService::{Steamgriddb, Thegamesdb};
    assert!(!credentials_ready(Steamgriddb, &steamgriddb(" ")));
    assert!(credentials_ready(Steamgriddb, &steamgriddb("k")));
    let thegamesdb = ServiceCredentials::Thegamesdb(ThegamesdbCredentials {
        api_key: "k".to_string(),
    });
    assert!(credentials_ready(Thegamesdb, &thegamesdb));
}

#[test]
fn waits_for_both_igdb_fields() {
    let ready = |id: &str, secret: &str| {
        credentials_ready(
            CredentialService::Igdb,
            &ServiceCredentials::Igdb(igdb(id, secret)),
        )
    };
    assert!(!ready("id", ""));
    assert!(ready("id", "s"));
}

#[test]
fn tests_screenscraper_only_for_complete_pairs() {
    let ready = |user: &str, password: &str, dev_id: &str, dev_password: &str| {
        credentials_ready(
            CredentialService::Screenscraper,
            &ServiceCredentials::Screenscraper(ss(user, password, dev_id, dev_password)),
        )
    };
    assert!(!ready("", "", "", ""));
    assert!(!ready("", "", "d", ""));
    assert!(ready("", "", "d", "p"));
    // Developer pair done, user login half typed: wait.
    assert!(!ready("me", "", "d", "p"));
    assert!(ready("me", "x", "d", "p"));
    // A full user login without any developer field: tested, the answer asks for the developer pair.
    assert!(ready("me", "x", "", ""));
    // ...but not while the developer pair is half typed.
    assert!(!ready("me", "x", "d", ""));
}

#[test]
fn waits_while_a_steamid64_is_still_being_typed() {
    let ready = |api_key: &str, steam_id64: &str| {
        credentials_ready(
            CredentialService::Steam,
            &ServiceCredentials::Steam(SteamCredentials {
                api_key: api_key.to_string(),
                steam_id64: steam_id64.to_string(),
            }),
        )
    };
    assert!(ready("k", ""));
    assert!(!ready("k", "7656119"));
    assert!(ready("k", "76561198000000001"));
    assert!(ready("k", "7656x"));
    assert!(!ready("", "76561198000000001"));
}

// --- credentials_signature ---------------------------------------------------------------------------------------

#[test]
fn ignores_surrounding_spaces_except_in_passwords() {
    assert_eq!(
        credentials_signature(&steamgriddb(" k ")),
        credentials_signature(&steamgriddb("k"))
    );
    assert_ne!(
        credentials_signature(&ServiceCredentials::Screenscraper(ss("u", " x", "d", "p"))),
        credentials_signature(&ServiceCredentials::Screenscraper(ss("u", "x", "d", "p")))
    );
}

// --- igdb_missing_half -------------------------------------------------------------------------------------------

#[test]
fn names_the_missing_igdb_field_only_when_exactly_one_is_filled_in() {
    ui_test(async {
        let missing = |id: &str, secret: &str| igdb_missing_half(&igdb(id, secret));
        assert!(missing("id", " ").is_some_and(|text| text.contains("client secret")));
        assert!(missing("", "secret").is_some_and(|text| text.contains("client ID")));
        assert_eq!(missing("", ""), None);
        assert_eq!(missing("id", "secret"), None);
    });
}

// --- screen_scraper_needs_dev ------------------------------------------------------------------------------------

#[test]
fn warns_only_for_a_user_account_without_the_developer_id_and_password() {
    ui_test(async {
        let needs = |user: &str, password: &str, dev_id: &str, dev_password: &str| {
            screen_scraper_needs_dev(&ss(user, password, dev_id, dev_password))
        };
        assert!(needs("me", "pw", "", "")
            .is_some_and(|text| text.contains("developer ID and password")));
        assert!(needs("me", "pw", "dev", "").is_some_and(|text| text.contains("developer ID")));
        assert_eq!(needs("me", "pw", "dev", "devpw"), None);
        assert_eq!(needs("", "", "", ""), None);
        assert_eq!(needs("me", "", "", ""), None);
        assert_eq!(needs("", "", "dev", "devpw"), None);
    });
}
