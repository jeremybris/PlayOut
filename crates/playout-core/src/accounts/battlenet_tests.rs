use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::types::{ClientInfo, Game};
use serde_json::{json, Value};

use super::battlenet::{
    battlenet_install_spec, create_battlenet_account, is_dead_session_url, is_signed_in_url,
    map_battlenet_owned, BattlenetAccount, BattlenetProductRow, ClassicGames, GamesAndSubs,
};
use super::test_helpers::{context, scripted_window, ScriptedPage};
use super::types::{
    AccountContext, AccountTokens, AuthPage, AuthPageContext, AuthValue, AuthWindow,
    SessionExpiredError, StoreAccount, StoreUnavailableError,
};

fn row(
    code: &str,
    uid: &str,
    name: &str,
    product_type: &str,
    api_id: Option<i64>,
) -> BattlenetProductRow {
    BattlenetProductRow {
        code: code.to_string(),
        uid: uid.to_string(),
        name: name.to_string(),
        product_type: product_type.to_string(),
        api_id,
        media: None,
    }
}

fn products() -> Vec<BattlenetProductRow> {
    vec![
        row("WoW", "wow", "World of Warcraft", "default", Some(5730135)),
        row("Pro", "prometheus", "Overwatch", "default", Some(5272175)),
        row("D2", "Diablo II", "Diablo II", "classic", None),
        row(
            "D2X",
            "Diablo II Lord of Destruction",
            "Diablo II: Lord of Destruction",
            "classic",
            None,
        ),
        row("W3", "Warcraft III", "Warcraft III", "classic", None),
    ]
}

fn games_json() -> Value {
    json!({
        "gameAccounts": [
            { "titleId": 5730135, "localizedGameName": "World of Warcraft", "gameAccountName": "WoW1" },
            { "titleId": 5730135, "localizedGameName": "World of Warcraft", "gameAccountName": "WoW2" },
            { "titleId": 5272175, "localizedGameName": "Overwatch" },
            { "titleId": 99, "localizedGameName": "Unknown thing" }
        ]
    })
}

fn classic_json() -> Value {
    json!({
        "classicGames": [
            { "localizedGameName": "Diablo II", "regionalGameFranchiseIconFilename": "diablo-ii.png" },
            { "localizedGameName": "Diablo II: LoD", "regionalGameFranchiseIconFilename": "diablo-ii-lod.png" },
            { "localizedGameName": "Warcraft III", "regionalGameFranchiseIconFilename": "warcraft-iii.png" }
        ]
    })
}

fn games() -> GamesAndSubs {
    serde_json::from_value(games_json()).expect("games-and-subs")
}

fn classic() -> ClassicGames {
    serde_json::from_value(classic_json()).expect("classic-games")
}

fn page(url: &str) -> ScriptedPage {
    ScriptedPage {
        url: url.to_string(),
        ..ScriptedPage::default()
    }
}

fn page_js(url: &str, js: &str) -> ScriptedPage {
    ScriptedPage {
        js: Some(json!(js)),
        ..page(url)
    }
}

fn hidden_context(pages: Vec<ScriptedPage>) -> AccountContext {
    context(Some(Arc::new(scripted_window(pages))))
}

fn tokens(value: Value) -> AccountTokens {
    serde_json::from_value(value).expect("tokens")
}

fn cookie_tokens() -> AccountTokens {
    tokens(json!({ "kind": "cookie", "signedInAt": "x" }))
}

fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "battlenet:x",
        "source": "battlenet",
        "externalId": "x",
        "platformId": "pc",
        "title": "",
        "sortTitle": "",
        "installed": false,
        "launch": { "kind": "uri", "uri": "battlenet://x" },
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
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

fn client() -> ClientInfo {
    ClientInfo {
        installed: true,
        path: Some("C:\\Battle.net\\Battle.net.exe".to_string()),
        version: None,
    }
}

fn account() -> BattlenetAccount {
    create_battlenet_account(products)
}

// describe('battlenet owned mapping')

#[test]
fn dedupes_game_accounts_per_product_resolves_classic_titles_and_lists_unknown_ids() {
    let result = map_battlenet_owned(Some(&games()), Some(&classic()), &products());
    let ids: Vec<&str> = result
        .owned
        .iter()
        .map(|g| g.external_id.as_str())
        .collect();
    assert_eq!(ids, ["WoW", "Pro", "D2X", "W3"]);
    assert_eq!(result.owned[0].title, "World of Warcraft");
    let extra = result.owned[0].extra.as_ref().expect("extra");
    assert_eq!(extra.get("uid"), Some(&json!("wow")));
    assert_eq!(extra.get("battlenetProductType"), Some(&json!("default")));
    assert_eq!(result.unknown, ["Unknown thing (99)"]);
}

#[test]
fn recognises_the_sign_in_landing_pages_and_the_dead_session_redirect() {
    assert!(is_signed_in_url("https://account.battle.net/overview"));
    assert!(is_signed_in_url("https://account.battle.net/"));
    assert!(!is_signed_in_url(
        "https://account.battle.net/login/en/?ref=x"
    ));
    assert!(is_dead_session_url(
        "https://oauth.battle.net/authorize?response_type=code&client_id=057"
    ));
}

#[test]
fn builds_the_client_install_command() {
    assert_eq!(
        serde_json::to_value(battlenet_install_spec(
            "C:\\Battle.net\\Battle.net.exe",
            "wow"
        ))
        .expect("spec"),
        json!({
            "kind": "exec",
            "file": "C:\\Battle.net\\Battle.net.exe",
            "args": ["--install", "--game=wow"]
        })
    );
}

// describe('battlenet account')

#[tokio::test]
async fn signs_in_when_the_account_overview_appears() {
    let account = account();
    let tokens = account
        .sign_in(
            &scripted_window(vec![
                page("https://account.battle.net/login/en/"),
                page("https://account.battle.net/overview"),
            ]),
            &context(None),
        )
        .await
        .expect("sign in");
    let tokens = serde_json::to_value(tokens.expect("tokens")).expect("json");
    assert_eq!(tokens["kind"], json!("cookie"));
    assert!(account
        .sign_in(
            &scripted_window(vec![page("https://account.battle.net/login/en/")]),
            &context(None),
        )
        .await
        .expect("sign in")
        .is_none());
}

#[tokio::test]
async fn refreshes_through_the_hidden_window_and_reads_the_account_api() {
    let account = account();
    let hidden = hidden_context(vec![page_js(
        "https://account.battle.net/overview",
        "{\"authenticated\":true,\"accountId\":12345}",
    )]);
    let fresh = account
        .refresh(&cookie_tokens(), &hidden)
        .await
        .expect("refresh")
        .expect("fresh tokens");
    let fresh_json = serde_json::to_value(&fresh).expect("json");
    assert_eq!(fresh_json["kind"], json!("cookie"));
    assert_eq!(fresh_json["accountId"], json!("12345"));
    assert_eq!(
        account
            .display_name(&fresh, &context(None))
            .await
            .expect("display name")
            .as_deref(),
        Some("Account 12345")
    );
    let dead = hidden_context(vec![ScriptedPage {
        loaded: Some(false),
        ..page("https://oauth.battle.net/authorize?response_type=code")
    }]);
    assert!(account
        .refresh(&cookie_tokens(), &dead)
        .await
        .expect("refresh")
        .is_none());
    // Nothing loaded at all (offline, timeout): the session is unknown, not dead.
    let err = account
        .refresh(&cookie_tokens(), &hidden_context(vec![]))
        .await
        .expect_err("unknown session");
    assert!(err.downcast_ref::<StoreUnavailableError>().is_some());
    // A JSON document on another origin is never read: it counts as a login redirect.
    let elsewhere = hidden_context(vec![
        page("https://account.battle.net/overview"),
        page_js(
            "https://evil.example/api/",
            "{\"authenticated\":true,\"accountId\":1}",
        ),
    ]);
    assert!(account
        .refresh(&cookie_tokens(), &elsewhere)
        .await
        .expect("refresh")
        .is_none());
}

/// A hidden window that answers its first load with games-and-subs and every later one with classic-games.
struct ApiWindow {
    calls: AtomicUsize,
}

#[async_trait]
impl AuthWindow for ApiWindow {
    async fn run_erased(&self, page: AuthPage<AuthValue>) -> anyhow::Result<Option<AuthValue>> {
        let body = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            games_json().to_string()
        } else {
            classic_json().to_string()
        };
        let Some(on_navigate) = page.on_navigate.clone() else {
            return Ok(None);
        };
        on_navigate(AuthPageContext::new(
            "https://account.battle.net/api/x",
            true,
            Arc::new(move |_script: String| {
                let body = body.clone();
                Box::pin(async move { Ok(json!(body)) })
            }),
        ))
        .await
    }
}

#[tokio::test]
async fn reads_games_and_subs_and_classic_games_through_the_partition() {
    let account = account();
    let hidden: Arc<dyn AuthWindow> = Arc::new(ApiWindow {
        calls: AtomicUsize::new(0),
    });
    let owned = account
        .fetch_owned(&cookie_tokens(), &context(Some(hidden)))
        .await
        .expect("owned");
    let ids: Vec<&str> = owned.iter().map(|g| g.external_id.as_str()).collect();
    assert_eq!(ids, ["WoW", "Pro", "D2X", "W3"]);
    let login_shell = hidden_context(vec![page_js(
        "https://account.battle.net/login/en/",
        "<html>login</html>",
    )]);
    let err = account
        .fetch_owned(&cookie_tokens(), &login_shell)
        .await
        .expect_err("expired");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some());
}

#[test]
fn installs_through_the_client_exe_never_classic_titles_or_without_the_client() {
    let account = account();
    let client = client();
    assert_eq!(
        serde_json::to_value(account.install_spec(
            &game(json!({ "externalId": "WoW", "extra": { "uid": "wow" } })),
            &client
        ))
        .expect("spec"),
        json!({
            "kind": "exec",
            "file": "C:\\Battle.net\\Battle.net.exe",
            "args": ["--install", "--game=wow"]
        })
    );
    let spec = serde_json::to_value(
        account.install_spec(&game(json!({ "externalId": "Pro", "extra": {} })), &client),
    )
    .expect("spec");
    assert_eq!(spec["args"], json!(["--install", "--game=prometheus"]));
    let classic = game(json!({ "externalId": "D2", "title": "Diablo II", "extra": {} }));
    assert!(account.install_spec(&classic, &client).is_none());
    assert!(account
        .install_error(&classic, &client)
        .expect("install error")
        .contains("classic"));
    assert!(account
        .install_spec(
            &game(json!({ "externalId": "WoW", "extra": { "uid": "wow" } })),
            &ClientInfo {
                installed: false,
                ..ClientInfo::default()
            }
        )
        .is_none());
}
