//! PIN pairing between two PlayOut PCs. The host shows a one-time 4-digit PIN; the client proves it knows the PIN
//! without sending it, with an HMAC keyed by the PIN over the host certificate's fingerprint (the one the client saw)
//! and the client's id. Five wrong proofs lock out that address for ten minutes and twenty from anywhere lock pairing
//! for everyone, so the 10 000 PINs cannot be tried online (and one stranger cannot keep everyone from pairing), and
//! a machine that only watches the network learns nothing (the proof travels inside TLS).
//!
//! What this does NOT stop: a machine actively in the middle during the pairing minutes. It presents its own
//! certificate, receives the proof for that certificate, tries all 10 000 PINs offline in milliseconds and then pairs
//! with the real host in one attempt. Against that, pairing is trust-on-first-use; closing it needs a PAKE (SPAKE2 or
//! CPace with the fingerprint in the transcript), which changes the /v1/pair exchange and the service's pair handler.
//!
//! Pure apart from the crypto: the clock is injected, the service turns the numbers into status and events.

use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use indexmap::IndexMap;
use parking_lot::Mutex;
use rand::rngs::OsRng;
use rand::{Rng, RngCore};
use sha2::{Digest, Sha256};

use crate::i18n::t_main;

/// What [`PinPairing::verify`] says of a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PinVerifyResult {
    Ok,
    Wrong,
    Expired,
    Locked,
    /// No PIN is shown.
    None,
}

impl PinVerifyResult {
    pub fn as_str(&self) -> &'static str {
        match self {
            PinVerifyResult::Ok => "ok",
            PinVerifyResult::Wrong => "wrong",
            PinVerifyResult::Expired => "expired",
            PinVerifyResult::Locked => "locked",
            PinVerifyResult::None => "none",
        }
    }
}

/// A clock (ms since the epoch).
pub type PairingClock = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Clone, Default)]
pub struct PinPairingOptions {
    pub now: Option<PairingClock>,
    /// How long a PIN can be used (default 5 minutes).
    pub ttl_ms: Option<i64>,
    /// Wrong proofs from one address before that address is locked out (default 5).
    pub max_failures: Option<u32>,
    /// Wrong proofs from all addresses together before pairing locks for everyone (default 20).
    pub max_total_failures: Option<u32>,
    /// How long the lock lasts (default 10 minutes).
    pub lock_ms: Option<i64>,
    /// How long the PIN of a successful pairing stays readable for Moonlight's pairing (default 2 minutes).
    pub last_pin_ms: Option<i64>,
    /// PIN source (tests); defaults to a crypto-random 0000-9999.
    pub random_pin: Option<Arc<dyn Fn() -> String + Send + Sync>>,
}

/// A PIN on show and when it stops working (TS: the inline `{ pin, expiresAt }`; ms since the epoch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPin {
    pub pin: String,
    pub expires_at: i64,
}

/// Pairing is locked for everyone until `until` (ms since the epoch).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PairingLockedError {
    pub until: i64,
    message: String,
}

impl PairingLockedError {
    pub fn new(until: i64) -> Self {
        PairingLockedError {
            until,
            message: t_main("mainStreaming.pair.lockedHost", None),
        }
    }
}

/// The wrong proofs from one address.
#[derive(Default)]
struct SourceFailures {
    failures: u32,
    lock_end: Option<i64>,
}

#[derive(Default)]
struct State {
    active: Option<PairingPin>,
    failures: u32,
    lock_end: Option<i64>,
    /// The PIN that just paired, and until when it can be read.
    last: Option<(String, i64)>,
    /// Wrong proofs per address. Anyone who reaches the port could otherwise lock pairing for everyone with five bad
    /// proofs each time the user shows a PIN; per address, such a caller only locks out itself, and the total cap
    /// still bounds how many of the 10 000 PINs can be tried.
    by_source: IndexMap<String, SourceFailures>,
}

/// Most addresses whose wrong proofs are remembered before the ones not locked out are forgotten.
const MAX_SOURCES: usize = 4096;

/// The pairing window of a host (see the module's comment).
pub struct PinPairing {
    now: PairingClock,
    ttl_ms: i64,
    max_failures: u32,
    max_total_failures: u32,
    lock_ms: i64,
    last_pin_ms: i64,
    random_pin: Arc<dyn Fn() -> String + Send + Sync>,
    state: Mutex<State>,
}

pub fn create_pin_pairing(options: PinPairingOptions) -> PinPairing {
    let max_failures = options.max_failures.unwrap_or(5);
    PinPairing {
        now: options
            .now
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
        ttl_ms: options.ttl_ms.unwrap_or(5 * 60_000),
        max_failures,
        max_total_failures: max_failures.max(options.max_total_failures.unwrap_or(20)),
        lock_ms: options.lock_ms.unwrap_or(10 * 60_000),
        last_pin_ms: options.last_pin_ms.unwrap_or(2 * 60_000),
        random_pin: options.random_pin.unwrap_or_else(|| Arc::new(new_pin)),
        state: Mutex::new(State::default()),
    }
}

impl PinPairing {
    /// When the lock for everyone ends, while it holds; a lock that is over is forgotten here.
    fn locked_now(&self, state: &mut State) -> Option<i64> {
        let end = state.lock_end?;
        if (self.now)() < end {
            return Some(end);
        }
        // The lock is over: wrong guesses from before it no longer count.
        state.lock_end = None;
        state.failures = 0;
        state.by_source.clear();
        None
    }

    fn source_locked(&self, state: &mut State, source: &str) -> bool {
        let Some(end) = state.by_source.get(source).and_then(|s| s.lock_end) else {
            return false;
        };
        if (self.now)() < end {
            return true;
        }
        state.by_source.shift_remove(source);
        false
    }

    fn count_source(&self, state: &mut State, source: &str) {
        // A bounded table: when it is full, entries that are not locked out are forgotten first.
        if !state.by_source.contains_key(source) && state.by_source.len() >= MAX_SOURCES {
            state.by_source.retain(|_, s| s.lock_end.is_some());
        }
        let entry = state.by_source.entry(source.to_string()).or_default();
        entry.failures += 1;
        if entry.failures >= self.max_failures {
            entry.lock_end = Some((self.now)() + self.lock_ms);
        }
    }

    /// Show a new PIN (replaces the current one). Refused while pairing is locked.
    pub fn start(&self) -> Result<PairingPin, PairingLockedError> {
        let mut state = self.state.lock();
        if let Some(until) = self.locked_now(&mut state) {
            return Err(PairingLockedError::new(until));
        }
        let active = PairingPin {
            pin: (self.random_pin)(),
            expires_at: (self.now)() + self.ttl_ms,
        };
        state.active = Some(active.clone());
        Ok(active)
    }

    pub fn cancel(&self) {
        self.state.lock().active = None;
    }

    /// The PIN that can be used now, or None (none started, expired, used or locked).
    pub fn current(&self) -> Option<PairingPin> {
        let mut state = self.state.lock();
        if self.locked_now(&mut state).is_some() {
            return None;
        }
        if state
            .active
            .as_ref()
            .is_some_and(|active| (self.now)() >= active.expires_at)
        {
            state.active = None;
        }
        state.active.clone()
    }

    /// When the lock for everyone ends (ms since epoch), or None when pairing is not locked.
    pub fn locked_until(&self) -> Option<i64> {
        self.locked_now(&mut self.state.lock())
    }

    /// The PIN of the pairing that just succeeded, for a short while (Moonlight pairs with the same PIN).
    pub fn last_pin(&self) -> Option<String> {
        let mut state = self.state.lock();
        if state
            .last
            .as_ref()
            .is_some_and(|(_, until)| (self.now)() >= *until)
        {
            state.last = None;
        }
        state.last.as_ref().map(|(pin, _)| pin.clone())
    }

    /// `source` is the caller's address (default: none, one shared entry): its wrong PINs lock out that address
    /// first, everyone only at the total cap.
    pub fn verify(
        &self,
        proof_hex: &str,
        fingerprint: &str,
        client_id: &str,
        source: Option<&str>,
    ) -> PinVerifyResult {
        let source = source.unwrap_or("");
        let mut state = self.state.lock();
        if self.locked_now(&mut state).is_some() || self.source_locked(&mut state, source) {
            return PinVerifyResult::Locked;
        }
        let Some(active) = state.active.clone() else {
            return PinVerifyResult::None;
        };
        if (self.now)() >= active.expires_at {
            state.active = None;
            return PinVerifyResult::Expired;
        }
        if proof_matches(
            proof_hex,
            &pairing_proof(&active.pin, fingerprint, client_id),
        ) {
            state.last = Some((active.pin, (self.now)() + self.last_pin_ms));
            state.active = None;
            state.failures = 0;
            state.by_source.shift_remove(source);
            return PinVerifyResult::Ok;
        }
        state.failures += 1;
        self.count_source(&mut state, source);
        if state.failures >= self.max_total_failures {
            // The PIN is gone too: after the lock the user starts a new one, so guesses made before it are worthless.
            state.active = None;
            state.lock_end = Some((self.now)() + self.lock_ms);
        }
        PinVerifyResult::Wrong
    }
}

/// A crypto-random 4-digit PIN, '0000'-'9999'.
pub fn new_pin() -> String {
    format!("{:04}", OsRng.gen_range(0..10_000))
}

/// A PIN Moonlight and Sunshine pair with: exactly 4 digits (what `new_pin` makes). The one rule for the host
/// service, the streaming service and the Sunshine call, so a PIN one of them takes is never refused by the next.
pub fn is_moonlight_pin(pin: &str) -> bool {
    pin.len() == 4 && pin.bytes().all(|b| b.is_ascii_digit())
}

/// HMAC-SHA256(key = pin, message = `<fingerprint>|<client_id>`), lowercase hex.
pub fn pairing_proof(pin: &str, fingerprint: &str, client_id: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(pin.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(format!("{}|{client_id}", fingerprint.to_lowercase()).as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `timingSafeEqual`: takes the same time wherever the two differ.
fn timing_safe_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && std::hint::black_box(a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y))) == 0
}

/// Two SHA-256 values in hex, whatever their case; `given` may be anything.
fn hex_matches(given: &str, expected: &str) -> bool {
    if !is_sha256_hex(given) {
        return false;
    }
    match (hex::decode(given), hex::decode(expected)) {
        (Ok(given), Ok(expected)) => timing_safe_equal(&given, &expected),
        _ => false,
    }
}

fn proof_matches(given: &str, expected: &str) -> bool {
    hex_matches(given, expected)
}

/// A client's access token: 32 random bytes, base64url. The host keeps only its hash.
pub fn new_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// SHA-256 of a token, lowercase hex: what the host stores for each paired client.
pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn token_matches(token: &str, hash_hex: &str) -> bool {
    !token.is_empty() && hex_matches(hash_hex, &hash_token(token))
}
