//! GitHub App authentication for the relay.
//!
//! The relay signs in as a GitHub App the owner creates in their own account (SETUP.md, step 5): no second GitHub
//! account. With the app's id and private key it signs a short-lived JWT (RS256: WebCrypto inside the Worker, the
//! `rsa` crate on a native build), exchanges it for an installation access token limited to one repository and
//! the permissions it needs there (contents + pull requests on the metadata repository for suggestions; contents
//! only on the PlayOut database), and keeps that token in memory until about five minutes before it expires. Pull
//! requests it opens show as `<app name>[bot]`.
//!
//! Secrets and tokens are never logged or put into error messages.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex, MutexGuard};

use async_trait::async_trait;
use base64::Engine;
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::github::{api_request, refused, GitHubError, API};
use crate::http::{fetch_or_default, FetchRef};
use crate::js;
use crate::platform::{now_or_default, NowFn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppAuthConfig {
    pub app_id: String,
    /// The PEM GitHub hands out (PKCS#1 "BEGIN RSA PRIVATE KEY"), or PKCS#8 "BEGIN PRIVATE KEY".
    pub private_key: String,
    /// Optional; discovered from the repository otherwise.
    pub installation_id: Option<String>,
    pub owner: String,
    pub repo: String,
    /// What the token may do (a subset of what the app was granted, or GitHub answers 422). Default
    /// DEFAULT_APP_PERMISSIONS, what /suggest needs; the database token asks for contents only.
    pub permissions: Option<AppPermissions>,
}

/// How far a permission goes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PermissionLevel {
    #[serde(rename = "read")]
    Read,
    #[serde(rename = "write")]
    Write,
}

impl PermissionLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionLevel::Read => "read",
            PermissionLevel::Write => "write",
        }
    }
}

impl FromStr for PermissionLevel {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "read" => Ok(PermissionLevel::Read),
            "write" => Ok(PermissionLevel::Write),
            _ => Err(()),
        }
    }
}

/// Permission name -> level, in the order they are sent.
pub type AppPermissions = IndexMap<String, PermissionLevel>;

/// The permissions of the metadata repository's token (/suggest: commit to suggest/ branches, open pull
/// requests).
pub static DEFAULT_APP_PERMISSIONS: LazyLock<AppPermissions> = LazyLock::new(|| {
    IndexMap::from([
        ("contents".to_owned(), PermissionLevel::Write),
        ("pull_requests".to_owned(), PermissionLevel::Write),
    ])
});

#[derive(Clone, Default)]
pub struct AppAuthDeps {
    pub fetch: Option<FetchRef>,
    /// Milliseconds since the epoch.
    pub now: Option<NowFn>,
}

/// Refresh a cached installation token this long before GitHub's expires_at.
pub const TOKEN_REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PrivateKeyError(pub String);

// ---------------------------------------------------------------------------------------------------------------
// PEM -> PKCS#8

fn der_length(n: usize) -> Vec<u8> {
    if n < 0x80 {
        return vec![n as u8];
    }
    let mut bytes: Vec<u8> = Vec::new();
    let mut x = n;
    while x > 0 {
        bytes.insert(0, (x & 0xff) as u8);
        x /= 256;
    }
    let mut out = vec![0x80 | bytes.len() as u8];
    out.extend(bytes);
    out
}

/// version 0 + AlgorithmIdentifier { rsaEncryption (1.2.840.113549.1.1.1), NULL } of a PKCS#8 PrivateKeyInfo.
const PKCS8_RSA_PREFIX: [u8; 18] = [
    0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01,
    0x05, 0x00,
];

/// Wraps a PKCS#1 RSAPrivateKey (DER) in a PKCS#8 PrivateKeyInfo, the form WebCrypto's importKey takes.
pub fn pkcs1_to_pkcs8(pkcs1: &[u8]) -> Vec<u8> {
    let mut inner: Vec<u8> = PKCS8_RSA_PREFIX.to_vec();
    inner.push(0x04);
    inner.extend(der_length(pkcs1.len()));
    inner.extend_from_slice(pkcs1);
    let mut out = vec![0x30];
    out.extend(der_length(inner.len()));
    out.extend(inner);
    out
}

// /-----BEGIN (RSA PRIVATE KEY|PRIVATE KEY)-----([\s\S]*?)-----END \1-----/, one pattern per label (the `regex`
// crate has no back-references); the earlier of the two matches is the one JavaScript finds.
static PKCS1_PEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN RSA PRIVATE KEY-----((?s:.*?))-----END RSA PRIVATE KEY-----")
        .expect("regex")
});
static PKCS8_PEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN PRIVATE KEY-----((?s:.*?))-----END PRIVATE KEY-----").expect("regex")
});

/// The PKCS#8 DER of a PEM private key. Accepts PKCS#1 ("RSA PRIVATE KEY") and PKCS#8 ("PRIVATE KEY"), with real
/// line breaks, CRLF or literal "\n" sequences (a key pasted as one line).
pub fn pem_to_pkcs8(pem: &str) -> Result<Vec<u8>, PrivateKeyError> {
    let unescaped = pem.replace("\\n", "\n");
    let text = js::trim(&unescaped);
    let pkcs1 = PKCS1_PEM_RE.captures(text);
    let pkcs8 = PKCS8_PEM_RE.captures(text);
    let start = |m: &regex::Captures<'_>| m.get(0).map_or(usize::MAX, |whole| whole.start());
    let (m, is_pkcs1) = match (pkcs1, pkcs8) {
        (Some(a), Some(b)) => {
            if start(&a) <= start(&b) {
                (a, true)
            } else {
                (b, false)
            }
        }
        (Some(a), None) => (a, true),
        (None, Some(b)) => (b, false),
        (None, None) => {
            return Err(PrivateKeyError(
                "GITHUB_APP_PRIVATE_KEY is not a PEM private key".to_owned(),
            ))
        }
    };
    let body: String = m
        .get(1)
        .map_or("", |b| b.as_str())
        .chars()
        .filter(|c| !js::is_whitespace(*c))
        .collect();
    let der = js::atob(&body)
        .ok_or_else(|| PrivateKeyError("GITHUB_APP_PRIVATE_KEY is not valid base64".to_owned()))?;
    Ok(if is_pkcs1 { pkcs1_to_pkcs8(&der) } else { der })
}

// ---------------------------------------------------------------------------------------------------------------
// JWT

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn base64url_json(value: &Value) -> String {
    base64url(js::json_stringify(value).as_bytes())
}

/// What signs the app's JWT: RSASSA-PKCS1-v1_5 with SHA-256 (RS256). WebCrypto (`crypto.subtle`) inside the
/// Worker, `RustRs256Signer` on a native build.
#[async_trait(?Send)]
pub trait Rs256Signer {
    /// The signature of `data` with the RSA private key `pkcs8` (PKCS#8 DER). A key that cannot be imported is a
    /// `PrivateKeyError`.
    async fn sign(&self, pkcs8: &[u8], data: &[u8]) -> anyhow::Result<Vec<u8>>;
}

/// What `importSigningKey` threw for a key WebCrypto would not import.
pub(crate) fn key_not_imported() -> PrivateKeyError {
    PrivateKeyError("GITHUB_APP_PRIVATE_KEY could not be imported as an RSA key".to_owned())
}

/// RS256 with the `rsa` crate: what stands in for WebCrypto outside the Worker.
#[cfg(not(target_arch = "wasm32"))]
pub struct RustRs256Signer;

#[cfg(not(target_arch = "wasm32"))]
#[async_trait(?Send)]
impl Rs256Signer for RustRs256Signer {
    async fn sign(&self, pkcs8: &[u8], data: &[u8]) -> anyhow::Result<Vec<u8>> {
        use rsa::pkcs8::DecodePrivateKey;
        use rsa::signature::{SignatureEncoding, Signer};

        let key = rsa::RsaPrivateKey::from_pkcs8_der(pkcs8).map_err(|_| key_not_imported())?;
        let signer = rsa::pkcs1v15::SigningKey::<rsa::sha2::Sha256>::new(key);
        // The error says nothing of the key.
        let signature = signer
            .try_sign(data)
            .map_err(|_| anyhow::anyhow!("the app JWT could not be signed"))?;
        Ok(signature.to_vec())
    }
}

/// The app's JWT: RS256, issued 60 s in the past (clock drift), valid 9 minutes (GitHub allows at most 10).
pub async fn sign_app_jwt(app_id: &str, private_key: &str, now_ms: i64) -> anyhow::Result<String> {
    sign_app_jwt_with(
        crate::platform::default_signer().as_ref(),
        app_id,
        private_key,
        now_ms,
    )
    .await
}

/// `sign_app_jwt` with the signer named.
pub async fn sign_app_jwt_with(
    signer: &dyn Rs256Signer,
    app_id: &str,
    private_key: &str,
    now_ms: i64,
) -> anyhow::Result<String> {
    let now = now_ms.div_euclid(1000);
    // /^\d+$/.test(appId) ? Number(appId) : appId
    let iss = if !app_id.is_empty() && app_id.bytes().all(|b| b.is_ascii_digit()) {
        js::json_number(js::number_from_str(app_id))
    } else {
        Value::String(app_id.to_owned())
    };
    let signing_input = format!(
        "{}.{}",
        base64url_json(&json!({ "alg": "RS256", "typ": "JWT" })),
        base64url_json(&json!({ "iat": now - 60, "exp": now + 9 * 60, "iss": iss }))
    );
    let pkcs8 = pem_to_pkcs8(private_key)?;
    let signature = signer.sign(&pkcs8, signing_input.as_bytes()).await?;
    Ok(format!("{signing_input}.{}", base64url(&signature)))
}

// ---------------------------------------------------------------------------------------------------------------
// Installation token

async fn app_request(
    do_fetch: &FetchRef,
    jwt: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> anyhow::Result<Value> {
    let res = do_fetch
        .fetch(api_request(
            &format!("{API}{path}"),
            method,
            jwt,
            None,
            body.as_ref(),
        ))
        .await?;
    if !res.ok() {
        // The path holds ids only, never a secret.
        return Err(refused("GitHub app", method, path, &res).into());
    }
    res.json()
}

struct CachedToken {
    token: String,
    /// Milliseconds since the epoch at which the cache stops using it.
    refresh_at: i64,
}

static TOKEN_CACHE: LazyLock<Mutex<HashMap<String, CachedToken>>> = LazyLock::new(Default::default);
static INSTALLATION_CACHE: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(Default::default);

fn locked<T>(cache: &Mutex<T>) -> MutexGuard<'_, T> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Forgets cached tokens and installation ids (tests; or after GitHub refuses a cached token).
pub fn clear_app_token_cache() {
    locked(&TOKEN_CACHE).clear();
    locked(&INSTALLATION_CACHE).clear();
}

fn permissions_of(cfg: &AppAuthConfig) -> &AppPermissions {
    cfg.permissions.as_ref().unwrap_or(&DEFAULT_APP_PERMISSIONS)
}

fn cache_key(cfg: &AppAuthConfig) -> String {
    let mut perms: Vec<(&String, &PermissionLevel)> = permissions_of(cfg).iter().collect();
    perms.sort_by(|(a, _), (b, _)| js::compare_strings(a, b));
    let perms = perms
        .iter()
        .map(|(name, level)| format!("{name}:{}", level.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    format!("{}|{perms}", installation_key(cfg))
}

/// The installation lookup is per repository, whatever the token's permissions.
fn installation_key(cfg: &AppAuthConfig) -> String {
    format!(
        "{}|{}|{}/{}",
        cfg.app_id,
        cfg.installation_id.as_deref().unwrap_or(""),
        cfg.owner,
        cfg.repo
    )
}

/// An installation access token for `cfg.owner/cfg.repo`, from the in-memory cache while it has more than
/// TOKEN_REFRESH_MARGIN_MS left, otherwise a fresh one (limited to that repository and cfg.permissions,
/// contents + pull requests write by default).
pub async fn installation_token(cfg: &AppAuthConfig, deps: &AppAuthDeps) -> anyhow::Result<String> {
    let now = now_or_default(deps.now.as_ref());
    let key = cache_key(cfg);
    if let Some(cached) = locked(&TOKEN_CACHE).get(&key) {
        if now < cached.refresh_at {
            return Ok(cached.token.clone());
        }
    }

    let do_fetch = fetch_or_default(deps.fetch.as_ref());
    let jwt = sign_app_jwt(&cfg.app_id, &cfg.private_key, now).await?;

    let known = cfg
        .installation_id
        .clone()
        .filter(|id| !id.is_empty())
        .or_else(|| {
            locked(&INSTALLATION_CACHE)
                .get(&installation_key(cfg))
                .cloned()
        })
        .filter(|id| !id.is_empty());
    let installation_id = match known {
        Some(id) => id,
        None => {
            let inst = app_request(
                &do_fetch,
                &jwt,
                "GET",
                &format!(
                    "/repos/{}/{}/installation",
                    js::encode_uri_component(&cfg.owner),
                    js::encode_uri_component(&cfg.repo)
                ),
                None,
            )
            .await?;
            let Some(id) = inst.get("id").and_then(Value::as_f64) else {
                return Err(
                    GitHubError::new("GitHub did not name the app installation", 502).into(),
                );
            };
            let id = js::number_to_string(id);
            locked(&INSTALLATION_CACHE).insert(installation_key(cfg), id.clone());
            id
        }
    };

    let permissions: Map<String, Value> = permissions_of(cfg)
        .iter()
        .map(|(name, level)| (name.clone(), Value::String(level.as_str().to_owned())))
        .collect();
    let res = app_request(
        &do_fetch,
        &jwt,
        "POST",
        &format!(
            "/app/installations/{}/access_tokens",
            js::encode_uri_component(&installation_id)
        ),
        Some(json!({ "repositories": [cfg.repo], "permissions": permissions })),
    )
    .await?;
    let token = match res.get("token") {
        Some(Value::String(token)) if !token.is_empty() => token.clone(),
        _ => return Err(GitHubError::new("GitHub returned no installation token", 502).into()),
    };
    // Installation tokens last an hour; assume that when GitHub leaves expires_at out.
    let expires_at = res
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(js::date_parse)
        .unwrap_or(now + 60 * 60 * 1000);
    locked(&TOKEN_CACHE).insert(
        key,
        CachedToken {
            token: token.clone(),
            refresh_at: expires_at - TOKEN_REFRESH_MARGIN_MS,
        },
    );
    Ok(token)
}
