//! userData/streaming/secrets.json: everything Streaming must keep private, as one safeStorage (DPAPI) blob like the
//! store credentials in accounts/token_store.rs. The host side keeps its paired clients (only a hash of each token),
//! the client side its paired hosts (the token and the pinned certificate fingerprint), plus the Sunshine password and
//! the router mappings that must be deleted on the next start. One blob rather than one per entry: the lists are
//! small, change together (pairing writes both sides' bookkeeping) and nothing in them is worth reading without the
//! rest.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

use async_trait::async_trait;
use base64::Engine as _;
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::upnp::PortProtocol;
use crate::accounts::token_store::{SafeStorage, TokenCrypto};
use crate::logger::Logger;
use crate::store::json_store::{JsonStore, JsonStoreOptions};

/// A client paired with this PC (host side). The token itself is never stored, only its SHA-256.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StoredClient {
    pub id: String,
    pub name: String,
    pub token_hash: String,
    pub paired_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    /// The address it last connected from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// A host this PC paired with (client side).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StoredHost {
    pub id: String,
    pub name: String,
    /// SHA-256 of the host's certificate: every connection is pinned to it.
    pub fingerprint: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wan_address: Option<String>,
    pub port: u16,
    pub paired_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
}

/// A port mapping the router only took as permanent (lease 0): deleted on the next start or when hosting stops.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StoredMapping {
    pub protocol: PortProtocol,
    pub external_port: u16,
}

/// What the blob holds (the fields in the order the TypeScript version wrote them).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingSecrets {
    pub clients: Vec<StoredClient>,
    pub hosts: Vec<StoredHost>,
    pub permanent_mappings: Vec<StoredMapping>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sunshine_password: Option<String>,
    /// A paired client was removed while Sunshine was not running: Sunshine forgets its Moonlight clients at its next
    /// start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sunshine_unpair_pending: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct SecretsFile {
    version: u32,
    /// base64 of safeStorage.encryptString(JSON.stringify(secrets)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted: Option<String>,
    /// Plain secrets when encryption is unavailable (logged once).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plain: Option<Value>,
}

impl Default for SecretsFile {
    fn default() -> Self {
        SecretsFile {
            version: 1,
            encrypted: None,
            plain: None,
        }
    }
}

pub fn empty_secrets() -> StreamingSecrets {
    StreamingSecrets::default()
}

static HEX_64: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").expect("static regex"));

/// A text of 1 to `max` characters (UTF-16 units, as JS counts them).
fn text(v: Option<&Value>, max: usize) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= max)
        .map(str::to_string)
}

/// A SHA-256 in lower-case hex.
fn hash(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| HEX_64.is_match(s))
        .map(str::to_string)
}

fn port(v: Option<&Value>) -> Option<u16> {
    let v = v?;
    let number = v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|n| n.fract() == 0.0 && (1.0..=65535.0).contains(n))
            .map(|n| n as i64)
    })?;
    u16::try_from(number).ok().filter(|port| *port >= 1)
}

fn stored_client(c: &Map<String, Value>) -> Option<StoredClient> {
    Some(StoredClient {
        id: text(c.get("id"), 128)?,
        name: text(c.get("name"), 128)?,
        token_hash: hash(c.get("tokenHash"))?,
        paired_at: text(c.get("pairedAt"), 64)?,
        last_seen: text(c.get("lastSeen"), 64),
        address: text(c.get("address"), 255),
    })
}

fn stored_host(h: &Map<String, Value>) -> Option<StoredHost> {
    Some(StoredHost {
        id: text(h.get("id"), 128)?,
        name: text(h.get("name"), 128)?,
        fingerprint: hash(h.get("fingerprint"))?,
        token: text(h.get("token"), 256)?,
        lan_address: text(h.get("lanAddress"), 255),
        wan_address: text(h.get("wanAddress"), 255),
        port: port(h.get("port"))?,
        paired_at: text(h.get("pairedAt"), 64)?,
        last_seen: text(h.get("lastSeen"), 64),
    })
}

fn stored_mapping(m: &Map<String, Value>) -> Option<StoredMapping> {
    Some(StoredMapping {
        protocol: match m.get("protocol")?.as_str()? {
            "TCP" => PortProtocol::Tcp,
            "UDP" => PortProtocol::Udp,
            _ => return None,
        },
        external_port: port(m.get("externalPort"))?,
    })
}

/// The entries of a list that are valid ones; none when it is no list.
fn entries<T>(list: Option<&Value>, read: impl Fn(&Map<String, Value>) -> Option<T>) -> Vec<T> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(read)
        .collect()
}

/// Whatever the file held, reduced to valid entries: a damaged entry is dropped, never an error.
pub fn normalize_secrets(raw: &Value) -> StreamingSecrets {
    let Some(raw) = raw.as_object() else {
        return empty_secrets();
    };
    StreamingSecrets {
        clients: entries(raw.get("clients"), stored_client),
        hosts: entries(raw.get("hosts"), stored_host),
        permanent_mappings: entries(raw.get("permanentMappings"), stored_mapping),
        sunshine_password: text(raw.get("sunshinePassword"), 256),
        sunshine_unpair_pending: (raw.get("sunshineUnpairPending") == Some(&Value::Bool(true)))
            .then_some(true),
    }
}

fn normalize_file(raw: &Value) -> Option<SecretsFile> {
    let raw = raw.as_object()?;
    Some(SecretsFile {
        version: 1,
        encrypted: raw
            .get("encrypted")
            .and_then(Value::as_str)
            .filter(|blob| !blob.is_empty())
            .map(str::to_string),
        plain: raw.get("plain").filter(|plain| plain.is_object()).cloned(),
    })
}

/// Electron's `safeStorage` (see [`SafeStorage`]).
fn electron_crypto() -> Arc<dyn TokenCrypto> {
    Arc::new(SafeStorage::new(
        crate::host::host().user_data_dir().join("Local State"),
    ))
}

/// `Buffer.from(text, 'base64')`: Node skips what is not base64 and does not ask for padding.
fn decode_base64(text: &str) -> Vec<u8> {
    let cleaned: String = text
        .chars()
        .take_while(|c| *c != '=')
        .filter_map(|c| match c {
            '-' => Some('+'),
            '_' => Some('/'),
            c if c.is_ascii_alphanumeric() || c == '+' || c == '/' => Some(c),
            _ => None,
        })
        .collect();
    // A dangling single character carries no byte: Node drops it.
    let usable = if cleaned.len() % 4 == 1 {
        &cleaned[..cleaned.len() - 1]
    } else {
        &cleaned[..]
    };
    // A last character with bits left over is no error to Node either.
    base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    )
    .decode(usable)
    .unwrap_or_default()
}

/// A change to the secrets, made on a draft.
pub type SecretsMutation = Box<dyn FnOnce(&mut StreamingSecrets) + Send>;

#[async_trait]
pub trait SecretsStore: Send + Sync {
    /// Read and decrypt the file; a blob that does not decrypt (another Windows user, damage) starts empty.
    async fn load(&self) -> anyhow::Result<()>;
    /// The secrets in memory (after load), as a copy: change them through update().
    fn get(&self) -> StreamingSecrets;
    /// Change the secrets and save them (encrypted, debounced).
    async fn update(&self, mutate: SecretsMutation) -> anyhow::Result<()>;
    async fn flush(&self) -> anyhow::Result<()>;
}

/// The [`SecretsStore`] over secrets.json (what [`create_secrets_store`] makes).
pub struct JsonSecretsStore {
    store: JsonStore<SecretsFile>,
    log: Logger,
    crypto: OnceLock<Arc<dyn TokenCrypto>>,
    current: RwLock<StreamingSecrets>,
    /// One update at a time, from its draft to the document it hands to the store.
    updating: Mutex<()>,
    warned_plain: AtomicBool,
}

/// `crypto`: Electron's safeStorage unless given (tests).
pub fn create_secrets_store(
    file: impl Into<PathBuf>,
    log: Logger,
    crypto: Option<Arc<dyn TokenCrypto>>,
) -> JsonSecretsStore {
    let api = OnceLock::new();
    if let Some(crypto) = crypto {
        let _ = api.set(crypto);
    }
    JsonSecretsStore {
        store: JsonStore::new(
            JsonStoreOptions::new(file, SecretsFile::default)
                .normalize(|raw: Value| normalize_file(&raw)),
        ),
        log,
        crypto: api,
        current: RwLock::new(empty_secrets()),
        updating: Mutex::new(()),
        warned_plain: AtomicBool::new(false),
    }
}

impl JsonSecretsStore {
    /// The encryption, made on first use: its key is usable only once the host knows the userData folder.
    fn crypto_api(&self) -> &dyn TokenCrypto {
        self.crypto.get_or_init(electron_crypto).as_ref()
    }

    fn decrypt(&self, encrypted: &str) -> anyhow::Result<StreamingSecrets> {
        let plain = self
            .crypto_api()
            .decrypt_string(&decode_base64(encrypted))?;
        Ok(normalize_secrets(&serde_json::from_str::<Value>(&plain)?))
    }
}

#[async_trait]
impl SecretsStore for JsonSecretsStore {
    async fn load(&self) -> anyhow::Result<()> {
        self.store.load().await?;
        let data = self.store.get();
        let secrets = match &data.encrypted {
            Some(encrypted) => self.decrypt(encrypted).unwrap_or_else(|err| {
                // Pairings made by another Windows account cannot be read here: they are lost, not an error to stop
                // on.
                self.log.warn(format!(
                    "streaming secrets could not be decrypted ({err}); starting empty"
                ));
                empty_secrets()
            }),
            None => normalize_secrets(data.plain.as_ref().unwrap_or(&Value::Null)),
        };
        *self.current.write() = secrets;
        Ok(())
    }

    fn get(&self) -> StreamingSecrets {
        self.current.read().clone()
    }

    // PORT-NOTE: the TS changed the secrets in memory as update() was called and only the encryption waited; here
    // nothing happens before the future is awaited. The mutation may read the store (get) but not update it.
    async fn update(&self, mutate: SecretsMutation) -> anyhow::Result<()> {
        let _updating = self.updating.lock();
        let mut next = self.get();
        mutate(&mut next);
        let next = normalize_secrets(&serde_json::to_value(&next)?);
        *self.current.write() = next.clone();
        let crypto = self.crypto_api();
        let file = if crypto.is_encryption_available() {
            let blob = crypto.encrypt_string(&serde_json::to_string(&next)?)?;
            SecretsFile {
                encrypted: Some(base64::engine::general_purpose::STANDARD.encode(blob)),
                ..Default::default()
            }
        } else {
            if !self.warned_plain.swap(true, Ordering::SeqCst) {
                self.log.warn(
                    "safeStorage encryption is not available; streaming pairings are kept as plain JSON",
                );
            }
            SecretsFile {
                plain: Some(serde_json::to_value(&next)?),
                ..Default::default()
            }
        };
        self.store.replace(file);
        Ok(())
    }

    async fn flush(&self) -> anyhow::Result<()> {
        self.store.flush().await;
        Ok(())
    }
}
