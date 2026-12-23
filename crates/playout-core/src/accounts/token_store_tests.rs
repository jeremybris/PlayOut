// Port of src/main/accounts/token-store.test.ts.
use std::sync::Arc;

use serde_json::{json, Value};

use playout_shared::types::StoreSourceId;

use super::test_helpers::silent_log;
use super::token_store::{
    normalize_accounts_file, AccountEntry, AccountMeta, AccountsFile, SafeStorage, TokenCrypto,
    TokenStore,
};
use super::types::AccountTokens;

/// A reversible stand-in for DPAPI: the reversed text, prefixed so a foreign blob is recognisable.
struct FakeCrypto {
    available: bool,
    fail_decrypt: bool,
}

impl TokenCrypto for FakeCrypto {
    fn is_encryption_available(&self) -> bool {
        self.available
    }

    fn encrypt_string(&self, plain_text: &str) -> anyhow::Result<Vec<u8>> {
        let reversed: String = plain_text.chars().rev().collect();
        Ok(format!("enc:{reversed}").into_bytes())
    }

    fn decrypt_string(&self, encrypted: &[u8]) -> anyhow::Result<String> {
        let text = String::from_utf8_lossy(encrypted).into_owned();
        match text.strip_prefix("enc:") {
            Some(rest) if !self.fail_decrypt => Ok(rest.chars().rev().collect()),
            _ => Err(anyhow::anyhow!("decryption failed")),
        }
    }
}

fn fake_crypto(available: bool, fail_decrypt: bool) -> Option<Arc<dyn TokenCrypto>> {
    Some(Arc::new(FakeCrypto {
        available,
        fail_decrypt,
    }))
}

fn tokens(value: Value) -> AccountTokens {
    AccountTokens::from_value(&value).expect("tokens")
}

async fn read_json(file: &std::path::Path) -> (String, Value) {
    let raw = tokio::fs::read_to_string(file)
        .await
        .expect("accounts.json");
    let parsed = serde_json::from_str(&raw).expect("json");
    (raw, parsed)
}

// describe('TokenStore')

#[tokio::test]
async fn round_trips_encrypted_tokens_through_accounts_json_and_never_stores_them_in_clear() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("accounts.json");
    let store = TokenStore::new(&file, silent_log(), fake_crypto(true, false));
    store.load().await.expect("load");
    assert_eq!(store.get(StoreSourceId::Steam).await, None);
    store
        .set(
            StoreSourceId::Steam,
            &tokens(json!({ "kind": "web", "steamId64": "1", "webapiToken": "secret-token" })),
        )
        .await
        .expect("set");
    store.set_meta(
        StoreSourceId::Steam,
        AccountMeta {
            display_name: Some("example_user".to_string()),
            last_import_at: Some("2026-11-01T00:00:00.000Z".to_string()),
            last_import_count: Some(12),
        },
    );
    store.flush().await;
    let (raw, parsed) = read_json(&file).await;
    assert!(!raw.contains("secret-token"));
    assert!(parsed["accounts"]["steam"]["encrypted"].is_string());

    let reopened = TokenStore::new(&file, silent_log(), fake_crypto(true, false));
    reopened.load().await.expect("load");
    assert_eq!(
        reopened.get(StoreSourceId::Steam).await,
        Some(tokens(
            json!({ "kind": "web", "steamId64": "1", "webapiToken": "secret-token" })
        ))
    );
    assert_eq!(
        reopened.meta(StoreSourceId::Steam),
        AccountMeta {
            display_name: Some("example_user".to_string()),
            last_import_at: Some("2026-11-01T00:00:00.000Z".to_string()),
            last_import_count: Some(12),
        }
    );
    assert!(reopened.has(StoreSourceId::Steam));
    assert!(!reopened.has(StoreSourceId::Epic));
}

#[tokio::test]
async fn treats_a_blob_that_does_not_decrypt_as_signed_out() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("accounts.json");
    let store = TokenStore::new(&file, silent_log(), fake_crypto(true, false));
    store.load().await.expect("load");
    store
        .set(
            StoreSourceId::Gog,
            &tokens(json!({ "kind": "oauth", "accessToken": "a" })),
        )
        .await
        .expect("set");
    store.flush().await;
    let other = TokenStore::new(&file, silent_log(), fake_crypto(true, true));
    other.load().await.expect("load");
    assert_eq!(other.get(StoreSourceId::Gog).await, None);
    assert!(other.has(StoreSourceId::Gog));
}

#[tokio::test]
async fn falls_back_to_plain_json_when_encryption_is_unavailable() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("accounts.json");
    let store = TokenStore::new(&file, silent_log(), fake_crypto(false, false));
    store.load().await.expect("load");
    store
        .set(
            StoreSourceId::Epic,
            &tokens(json!({ "kind": "oauth", "accessToken": "a" })),
        )
        .await
        .expect("set");
    store.flush().await;
    let (_, parsed) = read_json(&file).await;
    assert_eq!(
        parsed["accounts"]["epic"]["plain"],
        json!({ "kind": "oauth", "accessToken": "a" })
    );
    assert!(parsed["accounts"]["epic"].get("encrypted").is_none());
    let reopened = TokenStore::new(&file, silent_log(), fake_crypto(false, false));
    reopened.load().await.expect("load");
    assert_eq!(
        reopened.get(StoreSourceId::Epic).await,
        Some(tokens(json!({ "kind": "oauth", "accessToken": "a" })))
    );
}

#[tokio::test]
async fn deletes_an_account_entirely() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = TokenStore::new(
        dir.path().join("accounts.json"),
        silent_log(),
        fake_crypto(true, false),
    );
    store.load().await.expect("load");
    store
        .set(
            StoreSourceId::Xbox,
            &tokens(json!({ "kind": "msa", "xid": "1" })),
        )
        .await
        .expect("set");
    store.set_meta(
        StoreSourceId::Xbox,
        AccountMeta {
            last_import_count: Some(3),
            ..AccountMeta::default()
        },
    );
    store.delete(StoreSourceId::Xbox);
    assert_eq!(store.get(StoreSourceId::Xbox).await, None);
    assert_eq!(store.meta(StoreSourceId::Xbox), AccountMeta::default());
}

#[test]
fn normalizes_a_hand_edited_file() {
    assert_eq!(normalize_accounts_file(&Value::Null), None);
    assert_eq!(
        normalize_accounts_file(&json!({
            "accounts": { "steam": { "encrypted": "abc", "lastImportCount": "x" }, "bogus": 5 }
        })),
        Some(AccountsFile {
            version: 1,
            accounts: [(
                "steam".to_string(),
                AccountEntry {
                    encrypted: Some("abc".to_string()),
                    ..AccountEntry::default()
                }
            )]
            .into_iter()
            .collect(),
        })
    );
}

// PORT-NOTE: added (no TS counterpart). Electron's safeStorage was Electron's own; here its format is this
// module's, so the round trip through the key file is checked where the system can protect the key.
#[test]
fn safe_storage_round_trips_through_the_key_of_local_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let local_state = dir.path().join("Local State");
    let storage = SafeStorage::new(&local_state);
    if !cfg!(windows) {
        assert!(!storage.is_encryption_available());
        assert!(storage.encrypt_string("text").is_err());
        return;
    }
    assert!(storage.is_encryption_available());
    let blob = storage
        .encrypt_string("{\"kind\":\"web\"}")
        .expect("encrypt");
    assert!(blob.starts_with(b"v10"));
    assert_eq!(
        storage.decrypt_string(&blob).expect("decrypt"),
        "{\"kind\":\"web\"}"
    );
    // The key is in Local State as Chromium keeps it, and a second instance (the next start) reads it back.
    let state: Value =
        serde_json::from_slice(&std::fs::read(&local_state).expect("Local State")).expect("json");
    assert!(state["os_crypt"]["encrypted_key"].is_string());
    let again = SafeStorage::new(&local_state);
    assert_eq!(
        again.decrypt_string(&blob).expect("decrypt"),
        "{\"kind\":\"web\"}"
    );
    // A blob that was changed does not decrypt.
    let mut broken = blob.clone();
    if let Some(last) = broken.last_mut() {
        *last ^= 1;
    }
    assert!(again.decrypt_string(&broken).is_err());
}
