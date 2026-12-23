// Throwaway RSA keys made here with the `rsa` crate; no real key, no network.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{LazyLock, MutexGuard};

use async_trait::async_trait;
use base64::Engine;
use indexmap::IndexMap;
use regex::Regex;
use rsa::pkcs8::EncodePrivateKey;
use rsa::signature::Verifier;
use serde_json::{json, Value};

use super::fakes::{app_token_cache_lock, FakeDbLimits, FakeGitHub, FakeKV};
use crate::appauth::{
    clear_app_token_cache, installation_token, pem_to_pkcs8, pkcs1_to_pkcs8, sign_app_jwt,
    AppAuthConfig, AppAuthDeps, AppPermissions, PermissionLevel, TOKEN_REFRESH_MARGIN_MS,
};
use crate::http::{Fetch, FetchRef, HttpRequest, HttpResponse};
use crate::index::{handle, Deps, Env};
use crate::js;

/// Date.UTC(2026, 10, 16, 12, 30)
const NOW: i64 = 1_794_832_200_000;
const APP_ID: &str = "123456";
const INSTALLATION: i64 = 7890;

/// The keys of every test here (`beforeAll`).
struct Keys {
    public: rsa::RsaPublicKey,
    pkcs8_der: Vec<u8>,
    pkcs8_pem: String,
    pkcs1_pem: String,
}

static KEYS: LazyLock<Keys> = LazyLock::new(|| {
    let private =
        rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).expect("an RSA key is made");
    let pkcs8_der = private
        .to_pkcs8_der()
        .expect("the key exports as PKCS#8")
        .as_bytes()
        .to_vec();
    Keys {
        public: rsa::RsaPublicKey::from(&private),
        pkcs8_pem: pem("PRIVATE KEY", &pkcs8_der),
        pkcs1_pem: pem("RSA PRIVATE KEY", &pkcs1_of(&pkcs8_der)),
        pkcs8_der,
    }
});

/// `beforeEach(() => clearAppTokenCache())`. The cache is the process's, and cargo runs tests side by side: the
/// guard keeps the tests that sign in as the app one after the other.
fn before_each() -> MutexGuard<'static, ()> {
    let guard = app_token_cache_lock();
    clear_app_token_cache();
    guard
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn pem(label: &str, der: &[u8]) -> String {
    let text = b64(der);
    let lines: Vec<&str> = text
        .as_bytes()
        .chunks(64)
        .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

struct Tlv {
    tag: u8,
    start: usize,
    end: usize,
}

/// Reads one DER TLV at `at`: its tag, the start of its content and the end.
fn tlv(der: &[u8], at: usize) -> Tlv {
    let tag = der[at];
    let mut len = usize::from(der[at + 1]);
    let mut start = at + 2;
    if len & 0x80 != 0 {
        let n = len & 0x7f;
        len = 0;
        for i in 0..n {
            len = len * 256 + usize::from(der[start + i]);
        }
        start += n;
    }
    Tlv {
        tag,
        start,
        end: start + len,
    }
}

/// The RSAPrivateKey (PKCS#1) inside a PKCS#8 PrivateKeyInfo, parsed independently of the code under test.
fn pkcs1_of(pkcs8: &[u8]) -> Vec<u8> {
    let outer = tlv(pkcs8, 0);
    let version = tlv(pkcs8, outer.start);
    let alg = tlv(pkcs8, version.end);
    let octet = tlv(pkcs8, alg.end);
    assert_eq!(octet.tag, 0x04);
    pkcs8[octet.start..octet.end].to_vec()
}

fn from_b64url(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .expect("the part is base64url")
}

fn decode_json(part: &str) -> Value {
    serde_json::from_slice(&from_b64url(part)).expect("the part is JSON")
}

fn verify_jwt(jwt: &str) -> bool {
    let parts: Vec<&str> = jwt.split('.').collect();
    let [h, p, sig] = parts[..] else {
        return false;
    };
    let key = rsa::pkcs1v15::VerifyingKey::<rsa::sha2::Sha256>::new(KEYS.public.clone());
    let Ok(signature) = rsa::pkcs1v15::Signature::try_from(from_b64url(sig).as_slice()) else {
        return false;
    };
    key.verify(format!("{h}.{p}").as_bytes(), &signature)
        .is_ok()
}

#[derive(Debug, Clone, PartialEq)]
struct AppCall {
    method: String,
    path: String,
    auth: Option<String>,
    body: Option<Value>,
}

#[derive(Default, Clone, Copy)]
struct AppOptions {
    installed: Option<bool>,
    token_status: Option<u16>,
}

/// GitHub's app endpoints (installation lookup, access tokens) in front of a FakeGitHub repository. Repository
/// calls must carry the installation token the fake handed out last.
struct AppGitHub {
    gh: Rc<FakeGitHub>,
    opts: AppOptions,
    app_calls: RefCell<Vec<AppCall>>,
    issued: Cell<u32>,
    current_token: RefCell<String>,
    expires_at: Cell<i64>,
}

fn respond(status: u16, body: &Value) -> HttpResponse {
    HttpResponse::new(status, js::json_stringify(body)).header("Content-Type", "application/json")
}

#[async_trait(?Send)]
impl Fetch for AppGitHub {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        let url = url::Url::parse(&request.url)?;
        let method = request.method.clone();
        let auth = request.headers.get("Authorization");
        let body: Option<Value> = match &request.body {
            Some(bytes) if !bytes.is_empty() => Some(serde_json::from_slice(bytes)?),
            _ => None,
        };
        if url.path() == "/repos/jeremybris/PlayOut-metadata/installation" {
            self.app_calls.borrow_mut().push(AppCall {
                method,
                path: url.path().to_owned(),
                auth,
                body: None,
            });
            if self.opts.installed == Some(false) {
                return Ok(respond(404, &json!({ "message": "Not Found" })));
            }
            return Ok(respond(200, &json!({ "id": INSTALLATION })));
        }
        if url.path().starts_with("/app/") {
            self.app_calls.borrow_mut().push(AppCall {
                method,
                path: url.path().to_owned(),
                auth,
                body,
            });
            if let Some(status) = self.opts.token_status {
                return Ok(respond(status, &json!({ "message": "nope" })));
            }
            self.issued.set(self.issued.get() + 1);
            *self.current_token.borrow_mut() = format!("ghs_fake{}", self.issued.get());
            return Ok(respond(
                201,
                &json!({
                    "token": *self.current_token.borrow(),
                    "expires_at": js::to_iso_string(self.expires_at.get())?
                }),
            ));
        }
        if auth != Some(format!("Bearer {}", self.current_token.borrow())) {
            return Ok(respond(401, &json!({ "message": "Bad credentials" })));
        }
        self.gh.fetch(request).await
    }
}

fn app_github(gh: &Rc<FakeGitHub>, opts: AppOptions) -> Rc<AppGitHub> {
    Rc::new(AppGitHub {
        gh: Rc::clone(gh),
        opts,
        app_calls: RefCell::default(),
        issued: Cell::new(0),
        current_token: RefCell::default(),
        expires_at: Cell::new(NOW + 60 * 60 * 1000),
    })
}

impl AppGitHub {
    fn as_fetch(self: &Rc<Self>) -> FetchRef {
        self.clone()
    }

    fn calls(&self) -> Vec<AppCall> {
        self.app_calls.borrow().clone()
    }

    fn bodies(&self) -> Vec<Option<Value>> {
        self.app_calls
            .borrow()
            .iter()
            .map(|c| c.body.clone())
            .collect()
    }
}

fn cfg() -> AppAuthConfig {
    AppAuthConfig {
        app_id: APP_ID.to_owned(),
        private_key: KEYS.pkcs1_pem.clone(),
        installation_id: None,
        owner: "jeremybris".to_owned(),
        repo: "PlayOut-metadata".to_owned(),
        permissions: None,
    }
}

fn permissions(list: &[(&str, PermissionLevel)]) -> AppPermissions {
    list.iter()
        .map(|(name, level)| ((*name).to_owned(), *level))
        .collect::<IndexMap<_, _>>()
}

/// A clock a test can move.
fn clock(now: &Rc<Cell<i64>>) -> AppAuthDeps {
    let now = Rc::clone(now);
    AppAuthDeps {
        fetch: None,
        now: Some(Rc::new(move || now.get())),
    }
}

fn deps_at(app: &Rc<AppGitHub>, now: &Rc<Cell<i64>>) -> AppAuthDeps {
    AppAuthDeps {
        fetch: Some(app.as_fetch()),
        ..clock(now)
    }
}

// describe('private key')

#[test]
fn wraps_pkcs1_into_exactly_the_pkcs8_webcrypto_exports() {
    assert_eq!(pkcs1_to_pkcs8(&pkcs1_of(&KEYS.pkcs8_der)), KEYS.pkcs8_der);
    assert_eq!(
        pem_to_pkcs8(&KEYS.pkcs1_pem).expect("a key"),
        KEYS.pkcs8_der
    );
}

#[test]
fn takes_pkcs8_as_is_crlf_and_one_line_keys_with_literal_n() {
    assert_eq!(
        pem_to_pkcs8(&KEYS.pkcs8_pem).expect("a key"),
        KEYS.pkcs8_der
    );
    assert_eq!(
        pem_to_pkcs8(&KEYS.pkcs1_pem.replace('\n', "\r\n")).expect("a key"),
        KEYS.pkcs8_der
    );
    assert_eq!(
        pem_to_pkcs8(&KEYS.pkcs1_pem.replace('\n', "\\n")).expect("a key"),
        KEYS.pkcs8_der
    );
}

#[test]
fn refuses_something_that_is_not_a_private_key() {
    let err = pem_to_pkcs8("ghp_notakey").expect_err("not a key");
    assert!(err.to_string().contains("not a PEM private key"));
    assert!(pem_to_pkcs8("-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----").is_err());
}

#[test]
fn encodes_long_der_lengths() {
    let big = vec![0u8; 70000];
    let out = pkcs1_to_pkcs8(&big);
    assert_eq!(out[..2], [0x30, 0x83]);
    assert_eq!(out.len(), 70000 + 5 + 18 + 5); // 0x04/0x30 + 0x83 + 3 length bytes each, 18-byte prefix
}

// describe('app JWT')

#[tokio::test]
async fn is_rs256_iat_60_s_back_exp_9_min_ahead_iss_the_app_id_and_verifies_with_the_public_key() {
    let signature_re = Regex::new(r"^[A-Za-z0-9_-]+$").expect("regex");
    for key in [&KEYS.pkcs1_pem, &KEYS.pkcs8_pem] {
        let jwt = sign_app_jwt(APP_ID, key, NOW)
            .await
            .expect("the JWT is signed");
        let parts: Vec<&str> = jwt.split('.').collect();
        let [h, p, s] = parts[..] else {
            panic!("a JWT has three parts");
        };
        assert!(signature_re.is_match(s));
        assert_eq!(decode_json(h), json!({ "alg": "RS256", "typ": "JWT" }));
        let now = NOW.div_euclid(1000);
        assert_eq!(
            decode_json(p),
            json!({ "iat": now - 60, "exp": now + 540, "iss": 123456 })
        );
        assert!(verify_jwt(&jwt));
    }
}

#[tokio::test]
async fn does_not_verify_once_tampered_with() {
    let jwt = sign_app_jwt(APP_ID, &KEYS.pkcs1_pem, NOW)
        .await
        .expect("the JWT is signed");
    let parts: Vec<&str> = jwt.split('.').collect();
    let (h, s) = (parts[0], parts[2]);
    let payload = b64(js::json_stringify(&json!({ "iss": 1 })).as_bytes());
    let forged = format!("{h}.{}.{s}", payload.trim_end_matches('='));
    assert!(!verify_jwt(&forged));
}

// describe('installation token')

#[tokio::test]
async fn discovers_the_installation_asks_for_a_token_limited_to_the_repo_and_caches_it() {
    let _cache = before_each();
    let gh = FakeGitHub::new(&[]);
    let app = app_github(&gh, AppOptions::default());
    let now = Rc::new(Cell::new(NOW));
    let deps = deps_at(&app, &now);
    assert_eq!(
        installation_token(&cfg(), &deps).await.expect("a token"),
        "ghs_fake1"
    );
    let calls: Vec<String> = app
        .calls()
        .iter()
        .map(|c| format!("{} {}", c.method, c.path))
        .collect();
    assert_eq!(
        calls,
        vec![
            "GET /repos/jeremybris/PlayOut-metadata/installation".to_owned(),
            format!("POST /app/installations/{INSTALLATION}/access_tokens"),
        ]
    );
    assert_eq!(
        app.calls()[1].body,
        Some(json!({
            "repositories": ["PlayOut-metadata"],
            "permissions": { "contents": "write", "pull_requests": "write" }
        }))
    );
    // both calls are signed with a valid app JWT
    let bearer_re =
        Regex::new(r"^Bearer [A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$").expect("regex");
    for c in app.calls() {
        let auth = c.auth.expect("the call is signed");
        assert!(bearer_re.is_match(&auth));
        assert!(verify_jwt(&auth[7..]));
    }

    // cached until 5 minutes before expires_at
    now.set(app.expires_at.get() - TOKEN_REFRESH_MARGIN_MS - 1);
    assert_eq!(
        installation_token(&cfg(), &deps).await.expect("a token"),
        "ghs_fake1"
    );
    assert_eq!(app.calls().len(), 2);

    // then refreshed, without looking the installation up again
    now.set(app.expires_at.get() - TOKEN_REFRESH_MARGIN_MS);
    app.expires_at.set(now.get() + 60 * 60 * 1000);
    assert_eq!(
        installation_token(&cfg(), &deps).await.expect("a token"),
        "ghs_fake2"
    );
    let methods: Vec<String> = app.calls().iter().map(|c| c.method.clone()).collect();
    assert_eq!(methods, vec!["GET", "POST", "POST"]);
}

#[tokio::test]
async fn uses_a_configured_installation_id_without_discovery() {
    let _cache = before_each();
    let app = app_github(&FakeGitHub::new(&[]), AppOptions::default());
    let deps = deps_at(&app, &Rc::new(Cell::new(NOW)));
    let with_id = AppAuthConfig {
        installation_id: Some("42".to_owned()),
        ..cfg()
    };
    assert_eq!(
        installation_token(&with_id, &deps).await.expect("a token"),
        "ghs_fake1"
    );
    let paths: Vec<String> = app.calls().iter().map(|c| c.path.clone()).collect();
    assert_eq!(paths, vec!["/app/installations/42/access_tokens"]);
}

#[tokio::test]
async fn fails_without_leaking_the_key_when_the_app_is_not_installed() {
    let _cache = before_each();
    let app = app_github(
        &FakeGitHub::new(&[]),
        AppOptions {
            installed: Some(false),
            ..AppOptions::default()
        },
    );
    let err = installation_token(&cfg(), &deps_at(&app, &Rc::new(Cell::new(NOW))))
        .await
        .expect_err("the app is not installed");
    let message = err.to_string();
    assert!(message.contains("404"));
    assert!(!message.contains("PRIVATE KEY"));
}

// describe('POST /suggest as the GitHub App')

struct Setup {
    gh: Rc<FakeGitHub>,
    app: Rc<AppGitHub>,
    env: Env,
    n: Rc<Cell<u32>>,
}

impl Setup {
    async fn send(&self, fields: Value) -> HttpResponse {
        let request = HttpRequest::new("POST", "https://relay.example/suggest")
            .header("Content-Type", "application/json")
            .header("CF-Connecting-IP", "203.0.113.7")
            .body(js::json_stringify(&json!({
                "key": "steam-620",
                "title": "Portal 2",
                "fields": fields,
                "appVersion": "0.1.139",
                "clientId": "client-0001"
            })));
        let n = Rc::clone(&self.n);
        let deps = Deps {
            fetch: Some(self.app.as_fetch()),
            now: Some(Rc::new(|| NOW)),
            id: Some(Rc::new(move || {
                n.set(n.get() + 1);
                format!("id{}", n.get())
            })),
            sleep: None,
        };
        handle(&request, &self.env, Some(&deps))
            .await
            .expect("the relay answers")
    }
}

/// `env`: the variables of the test, over a KV and RATE_CLIENT_PER_HOUR 50.
fn setup(env: Env, opts: AppOptions) -> Setup {
    let gh = FakeGitHub::new(&[]);
    let app = app_github(&gh, opts);
    let full_env = Env {
        rate_limit: Some(FakeKV::new().as_kv()),
        rate_client_per_hour: Some("50".to_owned()),
        ..env
    };
    Setup {
        gh,
        app,
        env: full_env,
        n: Rc::new(Cell::new(0)),
    }
}

fn app_env(private_key: &str) -> Env {
    Env {
        github_app_id: Some(APP_ID.to_owned()),
        github_app_private_key: Some(private_key.to_owned()),
        ..Env::default()
    }
}

fn error_of(res: &HttpResponse) -> String {
    res.json().expect("the answer is JSON")["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn opens_the_pr_with_the_installation_token_and_reuses_it_for_the_next_suggestion() {
    let _cache = before_each();
    let s = setup(app_env(&KEYS.pkcs1_pem), AppOptions::default());
    let res = s.send(json!({ "developers": ["Valve"] })).await;
    assert_eq!(res.status, 200);
    assert_eq!(s.gh.pulls.borrow().len(), 1);
    assert_eq!(s.gh.pulls.borrow()[0].head, "suggest/steam-620-id1");
    assert_eq!(s.gh.pulls.borrow()[0].labels, vec!["suggestion"]);
    assert!(!s.gh.calls.borrow().is_empty());
    assert!(s
        .gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.auth.as_deref() == Some("Bearer ghs_fake1")));
    assert_eq!(s.gh.branch("main").expect("main").files.len(), 0);

    assert_eq!(s.send(json!({ "localPlayers": 2 })).await.status, 200);
    assert_eq!(s.app.calls().len(), 2); // one discovery, one token: the second suggestion used the cache
}

#[tokio::test]
async fn prefers_the_app_over_the_fallback_github_token() {
    let _cache = before_each();
    let s = setup(
        Env {
            github_token: Some("old-token".to_owned()),
            ..app_env(&KEYS.pkcs8_pem)
        },
        AppOptions::default(),
    );
    assert_eq!(s.send(json!({ "localPlayers": 2 })).await.status, 200);
    assert!(s
        .gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.auth.as_deref() == Some("Bearer ghs_fake1")));
}

#[tokio::test]
async fn answers_503_when_neither_the_app_nor_a_token_is_configured() {
    let _cache = before_each();
    let none = setup(Env::default(), AppOptions::default());
    assert_eq!(none.send(json!({ "localPlayers": 2 })).await.status, 503);
    let id_only = setup(
        Env {
            github_app_id: Some(APP_ID.to_owned()),
            ..Env::default()
        },
        AppOptions::default(),
    );
    assert_eq!(id_only.send(json!({ "localPlayers": 2 })).await.status, 503);
    let key_only = setup(
        Env {
            github_app_private_key: Some(KEYS.pkcs1_pem.clone()),
            ..Env::default()
        },
        AppOptions::default(),
    );
    assert_eq!(
        key_only.send(json!({ "localPlayers": 2 })).await.status,
        503
    );
}

#[tokio::test]
async fn answers_503_for_a_broken_key_and_502_when_github_refuses_the_app_without_a_branch() {
    let _cache = before_each();
    let broken = setup(app_env("not a key"), AppOptions::default());
    let r1 = broken.send(json!({ "localPlayers": 2 })).await;
    assert_eq!(r1.status, 503);
    assert!(!error_of(&r1).contains("not a key"));

    let refused = setup(
        app_env(&KEYS.pkcs1_pem),
        AppOptions {
            token_status: Some(401),
            ..AppOptions::default()
        },
    );
    let r2 = refused.send(json!({ "localPlayers": 2 })).await;
    assert_eq!(r2.status, 502);
    assert!(error_of(&r2).contains("GitHub App"));
    assert_eq!(refused.gh.calls.borrow().len(), 0);
}

#[tokio::test]
async fn signs_in_afresh_after_github_refuses_a_cached_token() {
    let _cache = before_each();
    let s = setup(app_env(&KEYS.pkcs1_pem), AppOptions::default());
    assert_eq!(s.send(json!({ "localPlayers": 1 })).await.status, 200);
    *s.app.current_token.borrow_mut() = "revoked-elsewhere".to_owned(); // GitHub no longer takes ghs_fake1
    assert_eq!(s.send(json!({ "localPlayers": 2 })).await.status, 502);
    assert_eq!(s.send(json!({ "localPlayers": 3 })).await.status, 200);
    assert_eq!(
        s.gh.calls.borrow().last().expect("a call").auth.as_deref(),
        Some("Bearer ghs_fake2")
    );
}

// describe('token permissions')

#[tokio::test]
async fn asks_for_contents_and_pull_requests_by_default_and_only_what_is_named_otherwise_each_cached_apart(
) {
    let _cache = before_each();
    let app = app_github(&FakeGitHub::new(&[]), AppOptions::default());
    let deps = deps_at(&app, &Rc::new(Cell::new(NOW)));
    let with = |repo: &str, perms: Option<AppPermissions>| AppAuthConfig {
        installation_id: Some("42".to_owned()),
        repo: repo.to_owned(),
        permissions: perms,
        ..cfg()
    };
    let write = || Some(permissions(&[("contents", PermissionLevel::Write)]));
    let read = || Some(permissions(&[("contents", PermissionLevel::Read)]));
    assert_eq!(
        installation_token(&with("PlayOut-metadata", None), &deps)
            .await
            .expect("a token"),
        "ghs_fake1"
    );
    assert_eq!(
        installation_token(&with("PlayOut-metadata", write()), &deps)
            .await
            .expect("a token"),
        "ghs_fake2"
    );
    assert_eq!(
        app.bodies(),
        vec![
            Some(json!({
                "repositories": ["PlayOut-metadata"],
                "permissions": { "contents": "write", "pull_requests": "write" }
            })),
            Some(
                json!({ "repositories": ["PlayOut-metadata"], "permissions": { "contents": "write" } })
            ),
        ]
    );
    // Same repository, other permissions: a token of its own.
    assert_eq!(
        installation_token(&with("PlayOut-metadata", read()), &deps)
            .await
            .expect("a token"),
        "ghs_fake3"
    );
    assert_eq!(
        installation_token(&with("PlayOut-metadata", None), &deps)
            .await
            .expect("a token"),
        "ghs_fake1"
    );
    assert_eq!(app.calls().len(), 3);
    // Another repository, same permissions: a token of its own too.
    assert_eq!(
        installation_token(&with("Other", write()), &deps)
            .await
            .expect("a token"),
        "ghs_fake4"
    );
    assert_eq!(
        app.calls().last().expect("a call").body,
        Some(json!({ "repositories": ["Other"], "permissions": { "contents": "write" } }))
    );
}

fn portal_row() -> Value {
    json!({
        "key": "steam-620",
        "title": "Portal 2",
        "platform": "pc",
        "releaseDate": "2011",
        "genres": ["Puzzle"],
        "tags": [],
        "developers": [],
        "publishers": [],
        "localPlayers": 2,
        "steamAppId": 620
    })
}

fn database_env() -> Env {
    Env {
        rate_limit: Some(FakeKV::new().as_kv()),
        db_limits: Some(FakeDbLimits::new().as_namespace()),
        github_app_id: Some(APP_ID.to_owned()),
        github_app_private_key: Some(KEYS.pkcs1_pem.clone()),
        github_app_installation_id: Some(INSTALLATION.to_string()),
        db_repo_owner: Some("jeremybris".to_owned()),
        db_repo_name: Some("PlayOut-metadata".to_owned()),
        db_branch: Some("database".to_owned()),
        ..Env::default()
    }
}

#[tokio::test]
async fn contribute_signs_in_for_the_database_with_contents_write_only() {
    let _cache = before_each();
    let gh = FakeGitHub::new(&[]);
    let app = app_github(&gh, AppOptions::default());
    let request = HttpRequest::new("POST", "https://relay.example/contribute")
        .header("Content-Type", "application/json")
        .body(js::json_stringify(&json!({
            "clientId": "client-0001",
            "appVersion": "0.9.40",
            "rows": [portal_row()]
        })));
    let deps = Deps {
        fetch: Some(app.as_fetch()),
        now: Some(Rc::new(|| NOW)),
        ..Deps::default()
    };
    let res = handle(&request, &database_env(), Some(&deps))
        .await
        .expect("the relay answers");
    assert_eq!(res.status, 200);
    assert_eq!(
        app.bodies(),
        vec![Some(
            json!({ "repositories": ["PlayOut-metadata"], "permissions": { "contents": "write" } })
        )]
    );
    assert!(!gh.calls.borrow().is_empty());
    assert!(gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.auth.as_deref() == Some("Bearer ghs_fake1")));
    assert!(gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.branch.as_deref() == Some("database")));
    assert!(gh.db_calls().iter().any(|c| c.method == "PUT"));
}

#[tokio::test]
async fn suggest_and_contribute_on_the_same_repository_each_sign_in_with_their_own_permissions() {
    let _cache = before_each();
    let gh = FakeGitHub::new(&[]);
    let app = app_github(&gh, AppOptions::default());
    let env = database_env();
    let post = |path: &'static str, body: Value| {
        let (app, env) = (Rc::clone(&app), env.clone());
        async move {
            let request = HttpRequest::new("POST", &format!("https://relay.example{path}"))
                .header("Content-Type", "application/json")
                .body(js::json_stringify(&body));
            let deps = Deps {
                fetch: Some(app.as_fetch()),
                now: Some(Rc::new(|| NOW)),
                id: Some(Rc::new(|| "id1".to_owned())),
                sleep: None,
            };
            handle(&request, &env, Some(&deps))
                .await
                .expect("the relay answers")
        }
    };
    let suggested = post(
        "/suggest",
        json!({
            "key": "steam-620",
            "title": "Portal 2",
            "fields": { "localPlayers": 2 },
            "appVersion": "0.9.40",
            "clientId": "client-0001"
        }),
    )
    .await;
    assert_eq!(suggested.status, 200);
    let suggest_calls = gh.calls.borrow().len();
    let contributed = post(
        "/contribute",
        json!({ "clientId": "client-0001", "appVersion": "0.9.40", "rows": [portal_row()] }),
    )
    .await;
    assert_eq!(contributed.status, 200);
    assert_eq!(
        app.bodies(),
        vec![
            Some(json!({
                "repositories": ["PlayOut-metadata"],
                "permissions": { "contents": "write", "pull_requests": "write" }
            })),
            Some(
                json!({ "repositories": ["PlayOut-metadata"], "permissions": { "contents": "write" } })
            ),
        ]
    );
    let calls = gh.all_calls();
    let (by_suggest, by_contribute) = calls.split_at(suggest_calls);
    assert!(by_suggest
        .iter()
        .all(|c| c.auth.as_deref() == Some("Bearer ghs_fake1")
            && c.branch.as_deref() != Some("database")));
    assert!(by_contribute
        .iter()
        .all(|c| c.auth.as_deref() == Some("Bearer ghs_fake2")
            && c.branch.as_deref() == Some("database")));
    assert_eq!(gh.branch("main").expect("main").files.len(), 0);
    let heads: Vec<String> = gh.pulls.borrow().iter().map(|p| p.head.clone()).collect();
    assert_eq!(heads, vec!["suggest/steam-620-id1"]);
}
