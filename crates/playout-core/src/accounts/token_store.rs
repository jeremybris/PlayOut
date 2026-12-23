// userData/accounts.json: one entry per store with the encrypted credential and the import bookkeeping
// (docs/ARCHITECTURE.md §4.8 "Token store"). The encryption key is usable only once the host knows the userData
// folder, so blobs are decrypted lazily on first use; a blob that does not decrypt (DPAPI of another Windows user, a
// corrupt file) means "signed out", never an error.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::Engine as _;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::StoreSourceId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::types::AccountTokens;
use crate::logger::Logger;
use crate::store::json_store::{JsonStore, JsonStoreOptions};

pub use safe_storage::SafeStorage;

/// The part of Electron's safeStorage the store uses; injected so tests can run without the real key.
pub trait TokenCrypto: Send + Sync {
    fn is_encryption_available(&self) -> bool;
    fn encrypt_string(&self, plain_text: &str) -> anyhow::Result<Vec<u8>>;
    fn decrypt_string(&self, encrypted: &[u8]) -> anyhow::Result<String>;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountEntry {
    /// base64 of safeStorage.encryptString(JSON.stringify(tokens)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    /// Plain JSON tokens when encryption was unavailable (logged once).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<AccountTokens>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_import_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_import_count: Option<i64>,
}

/// PORT-NOTE: `accounts` is keyed by the source's name as text, as the file is: the TS normalizer keeps an entry
/// whatever its key (the `StoreSourceId` type was only a cast there).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountsFile {
    pub version: u32,
    pub accounts: IndexMap<String, AccountEntry>,
}

/// TS `Pick<AccountEntry, 'displayName' | 'lastImportAt' | 'lastImportCount'>`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_import_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_import_count: Option<i64>,
}

fn empty_file() -> AccountsFile {
    AccountsFile {
        version: 1,
        accounts: IndexMap::new(),
    }
}

/// `typeof value === 'string' && value`.
fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn normalize_entry(raw: &Value) -> Option<AccountEntry> {
    let raw = raw.as_object()?;
    let mut entry = AccountEntry::default();
    entry.encrypted = non_empty_string(raw.get("encrypted"));
    entry.plain = raw
        .get("plain")
        .filter(|plain| plain.is_object())
        .and_then(AccountTokens::from_value);
    entry.display_name = non_empty_string(raw.get("displayName"));
    entry.last_import_at = non_empty_string(raw.get("lastImportAt"));
    // `typeof n === 'number' && Number.isFinite(n)`. PORT-NOTE: the count is an integer here; a hand-edited
    // fraction loses its fractional part.
    entry.last_import_count = raw.get("lastImportCount").and_then(|count| {
        count.as_i64().or_else(|| {
            count
                .as_f64()
                .filter(|number| number.is_finite())
                .map(|number| number as i64)
        })
    });
    Some(entry)
}

/// Turn whatever accounts.json contained into a valid file; malformed entries are dropped.
pub fn normalize_accounts_file(raw: &Value) -> Option<AccountsFile> {
    let raw = raw.as_object()?;
    let mut out = empty_file();
    if let Some(accounts) = raw.get("accounts").and_then(Value::as_object) {
        for (source, value) in accounts {
            if let Some(entry) = normalize_entry(value) {
                out.accounts.insert(source.clone(), entry);
            }
        }
    }
    Some(out)
}

/// Electron's `safeStorage`: see [`SafeStorage`].
fn electron_crypto() -> Arc<dyn TokenCrypto> {
    Arc::new(SafeStorage::new(
        crate::host::host().user_data_dir().join("Local State"),
    ))
}

/// `Buffer.from(text, 'base64')`: Node skips what is not base64 and does not ask for padding.
fn decode_base64(text: &str) -> Vec<u8> {
    let cleaned: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_'))
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    // A dangling single character carries no byte: Node drops it.
    let usable = if cleaned.len() % 4 == 1 {
        &cleaned[..cleaned.len() - 1]
    } else {
        &cleaned[..]
    };
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(usable)
        .unwrap_or_default()
}

/// Runs before every [`TokenStore::set`] (tests: a store whose writes are slow).
pub type BeforeSet = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

pub struct TokenStore {
    store: JsonStore<AccountsFile>,
    cache: Mutex<HashMap<StoreSourceId, Option<AccountTokens>>>,
    crypto: Mutex<Option<Arc<dyn TokenCrypto>>>,
    warned_plain: AtomicBool,
    log: Logger,
    before_set: Mutex<Option<BeforeSet>>,
}

impl TokenStore {
    pub fn new(
        file: impl Into<PathBuf>,
        log: Logger,
        crypto: Option<Arc<dyn TokenCrypto>>,
    ) -> Self {
        TokenStore {
            store: JsonStore::new(
                JsonStoreOptions::new(file, empty_file)
                    .normalize(|raw| normalize_accounts_file(&raw)),
            ),
            cache: Mutex::new(HashMap::new()),
            crypto: Mutex::new(crypto),
            warned_plain: AtomicBool::new(false),
            log,
            before_set: Mutex::new(None),
        }
    }

    pub async fn load(&self) -> anyhow::Result<()> {
        self.store.load().await?;
        Ok(())
    }

    /// PORT-NOTE: added (no TS counterpart). The TS test subclassed the store to make `set` slow; a struct has no
    /// subclass, so the wait is a hook that runs first in `set`.
    pub fn on_before_set(&self, hook: Option<BeforeSet>) {
        *self.before_set.lock() = hook;
    }

    fn crypto_api(&self) -> Arc<dyn TokenCrypto> {
        self.crypto
            .lock()
            .get_or_insert_with(electron_crypto)
            .clone()
    }

    fn entry(&self, source: StoreSourceId) -> Option<AccountEntry> {
        self.store
            .read(|data| data.accounts.get(source.as_str()).cloned())
    }

    /// The decrypted tokens of a source, or `None` when none are stored or the blob does not decrypt.
    pub async fn get(&self, source: StoreSourceId) -> Option<AccountTokens> {
        if let Some(cached) = self.cache.lock().get(&source) {
            return cached.clone();
        }
        let entry = self.entry(source);
        let mut tokens: Option<AccountTokens> = None;
        let encrypted = entry.as_ref().and_then(|entry| entry.encrypted.clone());
        if let Some(encrypted) = encrypted.filter(|blob| !blob.is_empty()) {
            let parsed = self
                .crypto_api()
                .decrypt_string(&decode_base64(&encrypted))
                .and_then(|text| Ok(serde_json::from_str::<Value>(&text)?));
            match parsed {
                Ok(parsed) => match AccountTokens::from_value(&parsed) {
                    Some(parsed) => tokens = Some(parsed),
                    None => self.log.warn(format!(
                        "{source}: stored credential has an unexpected shape; treating as signed out"
                    )),
                },
                Err(err) => self.log.warn(format!(
                    "{source}: stored credential could not be decrypted ({err}); treating as signed out"
                )),
            }
        } else if let Some(plain) = entry.and_then(|entry| entry.plain) {
            tokens = Some(plain);
        }
        // A credential stored or forgotten on another thread meanwhile is newer than what was read above.
        self.cache.lock().entry(source).or_insert(tokens).clone()
    }

    pub fn has(&self, source: StoreSourceId) -> bool {
        self.entry(source).is_some_and(|entry| {
            entry.encrypted.is_some_and(|blob| !blob.is_empty()) || entry.plain.is_some()
        })
    }

    pub async fn set(&self, source: StoreSourceId, tokens: &AccountTokens) -> anyhow::Result<()> {
        let before = self.before_set.lock().clone();
        if let Some(before) = before {
            before().await;
        }
        let crypto = self.crypto_api();
        let text = serde_json::to_string(&tokens.to_value())?;
        let (encrypted, plain) = if crypto.is_encryption_available() {
            let blob = crypto.encrypt_string(&text)?;
            (
                Some(base64::engine::general_purpose::STANDARD.encode(blob)),
                None,
            )
        } else {
            if !self.warned_plain.swap(true, Ordering::SeqCst) {
                self.log.warn(
                    "safeStorage encryption is not available; store credentials are kept as plain JSON in accounts.json",
                );
            }
            (None, Some(tokens.clone()))
        };
        self.store.set(|data| {
            let entry = data
                .accounts
                .entry(source.as_str().to_string())
                .or_default();
            // An empty blob is no blob (`if (!entry.encrypted) delete entry.encrypted`).
            entry.encrypted = encrypted.filter(|blob| !blob.is_empty());
            entry.plain = plain;
        });
        self.cache.lock().insert(source, Some(tokens.clone()));
        Ok(())
    }

    /// Forget the credential but keep nothing else either: a signed-out row has no last import.
    pub fn delete(&self, source: StoreSourceId) {
        self.store.set(|data| {
            // `delete`: the other entries keep their order.
            data.accounts.shift_remove(source.as_str());
        });
        self.cache.lock().insert(source, None);
    }

    pub fn meta(&self, source: StoreSourceId) -> AccountMeta {
        match self.entry(source) {
            None => AccountMeta::default(),
            Some(entry) => AccountMeta {
                display_name: entry.display_name,
                last_import_at: entry.last_import_at,
                last_import_count: entry.last_import_count,
            },
        }
    }

    /// Values that are `None` in the patch are left as they are.
    pub fn set_meta(&self, source: StoreSourceId, patch: AccountMeta) {
        self.store.set(|data| {
            let entry = data
                .accounts
                .entry(source.as_str().to_string())
                .or_default();
            if let Some(display_name) = patch.display_name {
                entry.display_name = Some(display_name);
            }
            if let Some(last_import_at) = patch.last_import_at {
                entry.last_import_at = Some(last_import_at);
            }
            if let Some(last_import_count) = patch.last_import_count {
                entry.last_import_count = Some(last_import_count);
            }
        });
    }

    /// PORT-NOTE: the TS promise could reject and every caller logged that; the store's own flush never fails here
    /// (a failed write is logged and reported by `JsonStore`), so there is nothing to hand back.
    pub async fn flush(&self) {
        self.store.flush().await;
    }
}

/// Electron's `safeStorage`, as Chromium's OSCrypt does it on Windows, so the credentials the Electron app stored
/// still decrypt: a blob is `"v10"` + a 12-byte nonce + AES-256-GCM(text) (the tag at the end), under a random key
/// kept in `<userData>/Local State` (`os_crypt.encrypted_key`: base64 of `"DPAPI"` + the key protected with DPAPI
/// for this Windows user). A blob without the prefix is DPAPI on the text itself (Chromium before version 80).
///
/// PORT-NOTE: Electron owned this file format; nothing in the TypeScript source spelled it out.
mod safe_storage {
    use std::path::PathBuf;

    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    use anyhow::{anyhow, bail, Context};
    use base64::Engine as _;
    use parking_lot::Mutex;
    use rand::RngCore;
    use serde_json::{json, Value};

    use super::TokenCrypto;

    const ENCRYPTION_VERSION_PREFIX: &[u8] = b"v10";
    const DPAPI_KEY_PREFIX: &[u8] = b"DPAPI";
    const KEY_LENGTH: usize = 32;
    const NONCE_LENGTH: usize = 12;

    pub struct SafeStorage {
        local_state: PathBuf,
        /// `None`: not read yet. `Some(None)`: no key can be had (no DPAPI, a key of another user).
        key: Mutex<Option<Option<[u8; KEY_LENGTH]>>>,
    }

    impl SafeStorage {
        /// `local_state`: the `Local State` file of the userData folder.
        pub fn new(local_state: impl Into<PathBuf>) -> Self {
            SafeStorage {
                local_state: local_state.into(),
                key: Mutex::new(None),
            }
        }

        fn key(&self) -> Option<[u8; KEY_LENGTH]> {
            let mut key = self.key.lock();
            if key.is_none() {
                *key = Some(self.init_key().ok());
            }
            (*key).flatten()
        }

        /// OSCrypt's Init: the key of `Local State`, or a new one written there.
        fn init_key(&self) -> anyhow::Result<[u8; KEY_LENGTH]> {
            if !dpapi::AVAILABLE {
                bail!("DPAPI is not available on this system");
            }
            let mut state: Value = match std::fs::read(&self.local_state) {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({})),
                Err(_) => json!({}),
            };
            let stored = state
                .get("os_crypt")
                .and_then(|os_crypt| os_crypt.get("encrypted_key"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            if let Some(stored) = stored {
                let protected = base64::engine::general_purpose::STANDARD
                    .decode(stored.trim())
                    .context("os_crypt.encrypted_key is not base64")?;
                let Some(protected) = protected.strip_prefix(DPAPI_KEY_PREFIX) else {
                    bail!("os_crypt.encrypted_key has no DPAPI prefix");
                };
                let key = dpapi::unprotect(protected)?;
                return <[u8; KEY_LENGTH]>::try_from(key.as_slice())
                    .map_err(|_| anyhow!("os_crypt.encrypted_key has an unexpected length"));
            }
            let mut key = [0u8; KEY_LENGTH];
            rand::thread_rng().fill_bytes(&mut key);
            let mut protected = DPAPI_KEY_PREFIX.to_vec();
            protected.extend(dpapi::protect(&key)?);
            let encoded = base64::engine::general_purpose::STANDARD.encode(protected);
            if !state.is_object() {
                state = json!({});
            }
            if let Some(root) = state.as_object_mut() {
                let os_crypt = root.entry("os_crypt").or_insert_with(|| json!({}));
                if !os_crypt.is_object() {
                    *os_crypt = json!({});
                }
                if let Some(os_crypt) = os_crypt.as_object_mut() {
                    os_crypt.insert("encrypted_key".to_string(), Value::String(encoded));
                }
            }
            if let Some(dir) = self.local_state.parent() {
                std::fs::create_dir_all(dir)?;
            }
            // A key that is not on disk would encrypt credentials nothing can read back on the next start.
            std::fs::write(&self.local_state, serde_json::to_vec(&state)?)
                .context("writing the encryption key to Local State")?;
            Ok(key)
        }
    }

    impl TokenCrypto for SafeStorage {
        fn is_encryption_available(&self) -> bool {
            self.key().is_some()
        }

        fn encrypt_string(&self, plain_text: &str) -> anyhow::Result<Vec<u8>> {
            let Some(key) = self.key() else {
                bail!("Error while encrypting the text provided to safeStorage.encryptString. Encryption is not available.");
            };
            let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| anyhow!("bad key length"))?;
            let mut nonce = [0u8; NONCE_LENGTH];
            rand::thread_rng().fill_bytes(&mut nonce);
            let sealed = cipher
                .encrypt(Nonce::from_slice(&nonce), plain_text.as_bytes())
                .map_err(|_| {
                    anyhow!(
                        "Error while encrypting the text provided to safeStorage.encryptString."
                    )
                })?;
            let mut out = ENCRYPTION_VERSION_PREFIX.to_vec();
            out.extend_from_slice(&nonce);
            out.extend(sealed);
            Ok(out)
        }

        fn decrypt_string(&self, encrypted: &[u8]) -> anyhow::Result<String> {
            let failed = || {
                anyhow!(
                    "Error while decrypting the ciphertext provided to safeStorage.decryptString."
                )
            };
            let Some(rest) = encrypted.strip_prefix(ENCRYPTION_VERSION_PREFIX) else {
                // Data from before the key existed: DPAPI on the text itself.
                let plain = dpapi::unprotect(encrypted).map_err(|_| failed())?;
                return String::from_utf8(plain).map_err(|_| failed());
            };
            let key = self.key().ok_or_else(failed)?;
            if rest.len() < NONCE_LENGTH {
                return Err(failed());
            }
            let (nonce, sealed) = rest.split_at(NONCE_LENGTH);
            let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| failed())?;
            let plain = cipher
                .decrypt(Nonce::from_slice(nonce), sealed)
                .map_err(|_| failed())?;
            String::from_utf8(plain).map_err(|_| failed())
        }
    }

    /// The Windows Data Protection API: data only this Windows user can read back.
    #[cfg(windows)]
    mod dpapi {
        use std::ffi::c_void;

        use anyhow::bail;

        pub const AVAILABLE: bool = true;

        #[repr(C)]
        struct DataBlob {
            cb_data: u32,
            pb_data: *mut u8,
        }

        #[link(name = "crypt32")]
        extern "system" {
            fn CryptProtectData(
                data_in: *const DataBlob,
                description: *const u16,
                optional_entropy: *const DataBlob,
                reserved: *const c_void,
                prompt: *const c_void,
                flags: u32,
                data_out: *mut DataBlob,
            ) -> i32;
            fn CryptUnprotectData(
                data_in: *const DataBlob,
                description: *mut *mut u16,
                optional_entropy: *const DataBlob,
                reserved: *const c_void,
                prompt: *const c_void,
                flags: u32,
                data_out: *mut DataBlob,
            ) -> i32;
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn LocalFree(memory: *mut c_void) -> *mut c_void;
        }

        /// Copy the blob the system allocated and free it.
        fn take(out: DataBlob) -> Vec<u8> {
            if out.pb_data.is_null() {
                return Vec::new();
            }
            // SAFETY: the system returned `cb_data` bytes at `pb_data`, allocated with LocalAlloc; they are copied
            // before the block is freed and not used afterwards.
            unsafe {
                let bytes = std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec();
                LocalFree(out.pb_data.cast());
                bytes
            }
        }

        pub fn protect(data: &[u8]) -> anyhow::Result<Vec<u8>> {
            let input = DataBlob {
                cb_data: u32::try_from(data.len())?,
                pb_data: data.as_ptr().cast_mut(),
            };
            let mut out = DataBlob {
                cb_data: 0,
                pb_data: std::ptr::null_mut(),
            };
            // SAFETY: `input` points at `data`, which outlives the call and is only read; `out` is written by the
            // system. The other parameters are optional and null.
            let ok = unsafe {
                CryptProtectData(
                    &input,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut out,
                )
            };
            if ok == 0 {
                bail!(
                    "CryptProtectData failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            Ok(take(out))
        }

        pub fn unprotect(data: &[u8]) -> anyhow::Result<Vec<u8>> {
            let input = DataBlob {
                cb_data: u32::try_from(data.len())?,
                pb_data: data.as_ptr().cast_mut(),
            };
            let mut out = DataBlob {
                cb_data: 0,
                pb_data: std::ptr::null_mut(),
            };
            // SAFETY: as in `protect`.
            let ok = unsafe {
                CryptUnprotectData(
                    &input,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut out,
                )
            };
            if ok == 0 {
                bail!(
                    "CryptUnprotectData failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            Ok(take(out))
        }
    }

    // NOT-PORTED: Electron's safeStorage on Linux and macOS (the desktop keyring / Keychain). There encryption
    // counts as unavailable, which the token store already handles by keeping the tokens as plain JSON.
    #[cfg(not(windows))]
    mod dpapi {
        use anyhow::bail;

        pub const AVAILABLE: bool = false;

        pub fn protect(_data: &[u8]) -> anyhow::Result<Vec<u8>> {
            bail!("DPAPI is not available on this system")
        }

        pub fn unprotect(_data: &[u8]) -> anyhow::Result<Vec<u8>> {
            bail!("DPAPI is not available on this system")
        }
    }
}
