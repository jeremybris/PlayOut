//! The IGDB login (Settings › Metadata › IGDB: Twitch client ID and client secret), kept the same on a host and its
//! paired clients, both ways. Twitch keeps one client secret per application: a new secret made for one PC ends the
//! old one on every other PC, so a fill-only-empty copy (host_logins.rs, the other services) would leave the others
//! with a dead login.
//!
//! Each PC stamps its pair with when the user last changed it there (`settings.scrapers.igdb.changed_at`; a pair taken
//! from another PC keeps that PC's stamp; none, from before this sync, counts as 0) and knows whether Twitch gave it a
//! token or refused it (igdb_login.rs). A client sends its pair, stamp and that knowledge to the host (POST
//! /v1/logins/igdb) whenever it reaches the host and shortly after the pair changes there; the host decides, answers
//! with its pair (after taking the client's when that won), and the client decides the same way on the answer.
//!
//! Which pair wins ([`pick_igdb_login`]), in order: an incomplete or malformed pair never wins, nor one Twitch refused
//! (on either PC); a PC without a pair or whose own pair was refused takes the other's; one whose pair works keeps it
//! against a pair nobody has tried yet (the other PC tries its own and the two agree at the next exchange); otherwise
//! the newest change wins, and on a tie the host's. Taking a pair copies its stamp too, so the next exchange finds the
//! same pair on both PCs and nothing goes back: an old secret is either known refused or older, and never returns.
//!
//! The pairs travel only between paired PCs, over the host's pinned TLS connection with the client's own token, while
//! "Share my logins" is on on both; they are never logged.

use std::sync::Arc;

use playout_shared::types::{CredentialService, IgdbCredentials};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::favorites_sync::MAX_FUTURE_MS;
use crate::achievements::scan_scheduler::date_parse_ms;
use crate::scrapers::igdb_login::IgdbLoginStatus;
use crate::store::settings_schema::CREDENTIAL_SCHEMAS;
use crate::util::text::js_trim;

/// Largest POST /v1/logins/igdb body (the host's request cap).
pub const MAX_IGDB_LOGIN_BODY_BYTES: usize = 4096;

/// One PC's IGDB login as the decision sees it. `changed_at`: milliseconds on this PC's clock (0 = never stamped).
#[derive(Clone, PartialEq, Eq)]
pub struct IgdbLoginSide {
    pub client_id: String,
    pub client_secret: String,
    pub changed_at: i64,
    pub works: IgdbLoginStatus,
}

/// The IGDB login as it travels (each PC's own clock).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IgdbLoginWire {
    pub client_id: String,
    pub client_secret: String,
    /// Milliseconds, 0 = never stamped.
    pub changed_at: i64,
    pub works: IgdbLoginStatus,
    pub now: i64,
}

// The pairs are never logged: a `{:?}` of one shows that there is a login, not the login.
impl std::fmt::Debug for IgdbLoginSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IgdbLoginSide")
            .field("complete", &complete(self))
            .field("changed_at", &self.changed_at)
            .field("works", &self.works)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for IgdbLoginWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IgdbLoginWire")
            .field("changed_at", &self.changed_at)
            .field("works", &self.works)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IgdbLoginChoice {
    Keep,
    Take,
    VerifyMine,
}

impl IgdbLoginChoice {
    pub fn as_str(&self) -> &'static str {
        match self {
            IgdbLoginChoice::Keep => "keep",
            IgdbLoginChoice::Take => "take",
            IgdbLoginChoice::VerifyMine => "verify-mine",
        }
    }
}

/// Clock differences below this are the request's own timing: ignored.
const MIN_SKEW_MS: i64 = 1000;
const MAX_FIELD: usize = 500;

/// A stamp (ISO) in milliseconds; none or unreadable = 0 (a pair from before the sync).
pub fn stamp_ms(iso: Option<&str>) -> i64 {
    iso.and_then(date_parse_ms).filter(|t| *t > 0).unwrap_or(0)
}

/// This PC's IGDB login, as the decision and the wire see it.
pub fn own_igdb_login(
    igdb: &IgdbCredentials,
    status: impl Fn(&str, &str) -> IgdbLoginStatus,
) -> IgdbLoginSide {
    let client_id = js_trim(&igdb.client_id).to_string();
    let client_secret = js_trim(&igdb.client_secret).to_string();
    let works = if !client_id.is_empty() && !client_secret.is_empty() {
        status(&client_id, &client_secret)
    } else {
        IgdbLoginStatus::Unknown
    };
    IgdbLoginSide {
        client_id,
        client_secret,
        changed_at: stamp_ms(igdb.changed_at.as_deref()),
        works,
    }
}

/// What a PC sends: its pair, stamp, knowledge and clock.
pub fn igdb_login_wire(side: &IgdbLoginSide, now: i64) -> IgdbLoginWire {
    IgdbLoginWire {
        client_id: side.client_id.clone(),
        client_secret: side.client_secret.clone(),
        changed_at: side.changed_at,
        works: side.works,
        now,
    }
}

/// A text of the message, at most [`MAX_FIELD`] long.
fn field<'a>(raw: &'a Value, name: &str) -> Option<&'a str> {
    raw.get(name)?
        .as_str()
        .filter(|text| text.encode_utf16().count() <= MAX_FIELD)
}

/// Another PC's IGDB login from its message, its stamp on this PC's clock (`skew_ms`: their clock minus this PC's; a
/// stamp more than a day ahead of this PC's clock counts as 0, so a wrong clock never wins for good). None when it is
/// not a readable login message.
pub fn parse_igdb_login(raw: &Value, now: i64, skew_ms: i64) -> Option<IgdbLoginSide> {
    let client_id = field(raw, "clientId")?;
    let client_secret = field(raw, "clientSecret")?;
    // A key that is there but not a stamp (null too) makes the whole message unreadable, as zod's `optional` does.
    let changed_at = match raw.get("changedAt") {
        None => 0.0,
        Some(value) => value.as_f64().filter(|at| at.is_finite() && *at >= 0.0)?,
    };
    let works = match raw.get("works") {
        None => IgdbLoginStatus::Unknown,
        Some(value) => value.as_str()?.parse().ok()?,
    };
    let skew = if skew_ms.abs() >= MIN_SKEW_MS {
        skew_ms
    } else {
        0
    };
    // In floating point until it is known to be in range: the number is the other PC's.
    let mut at = if changed_at > 0.0 {
        changed_at - skew as f64
    } else {
        0.0
    };
    if at > (now + MAX_FUTURE_MS) as f64 || at < 0.0 {
        at = 0.0;
    }
    Some(IgdbLoginSide {
        client_id: js_trim(client_id).to_string(),
        client_secret: js_trim(client_secret).to_string(),
        changed_at: at as i64,
        works,
    })
}

fn complete(side: &IgdbLoginSide) -> bool {
    !side.client_id.is_empty() && !side.client_secret.is_empty()
}

fn same(a: &IgdbLoginSide, b: &IgdbLoginSide) -> bool {
    a.client_id == b.client_id && a.client_secret == b.client_secret
}

/// The options of [`pick_igdb_login`].
#[derive(Clone)]
pub struct PickIgdbLoginOptions {
    pub i_am_host: bool,
    /// Whether this PC saw Twitch refuse a pair (its refusal memory): `(client_id, client_secret)`.
    pub rejected_here: Arc<dyn Fn(&str, &str) -> bool + Send + Sync>,
    /// This PC's own pair was tried since the last decision (it may still be unknown).
    pub verified: Option<bool>,
}

/// Whether the settings file accepts the pair.
fn accepted_by_settings(side: &IgdbLoginSide) -> bool {
    CREDENTIAL_SCHEMAS
        .get(&CredentialService::Igdb)
        .is_some_and(|schema| {
            schema
                .parse(&json!({
                    "clientId": side.client_id,
                    "clientSecret": side.client_secret,
                }))
                .is_ok()
        })
}

/// Whether this PC keeps its IGDB login or takes the other PC's (see the module's comment for the order of the
/// rules). `VerifyMine`: this PC's own pair was never tried and the other's works; ask Twitch for a token with this
/// PC's own pair first, then decide again with `verified` (a pair that still could not be tried goes by its stamp).
pub fn pick_igdb_login(
    mine: &IgdbLoginSide,
    theirs: &IgdbLoginSide,
    options: PickIgdbLoginOptions,
) -> IgdbLoginChoice {
    // 1. Only a complete pair that the settings file accepts.
    if !complete(theirs) || !accepted_by_settings(theirs) {
        return IgdbLoginChoice::Keep;
    }
    // 2. The same pair: nothing to take.
    if complete(mine) && same(mine, theirs) {
        return IgdbLoginChoice::Keep;
    }
    // 3. Never a pair Twitch refused (on that PC or this one).
    if theirs.works == IgdbLoginStatus::Rejected
        || (options.rejected_here)(&theirs.client_id, &theirs.client_secret)
    {
        return IgdbLoginChoice::Keep;
    }
    // 4, 5. No pair of its own, or its own refused: the other's.
    if !complete(mine) || mine.works == IgdbLoginStatus::Rejected {
        return IgdbLoginChoice::Take;
    }
    // 6. Its own never tried, the other's works: try its own first.
    if mine.works == IgdbLoginStatus::Unknown
        && theirs.works == IgdbLoginStatus::Works
        && options.verified != Some(true)
    {
        return IgdbLoginChoice::VerifyMine;
    }
    // 7. A working pair stays against an untried one; otherwise the newest change, a tie the host's.
    if mine.works == IgdbLoginStatus::Works && theirs.works == IgdbLoginStatus::Unknown {
        return IgdbLoginChoice::Keep;
    }
    let take = if theirs.changed_at != mine.changed_at {
        theirs.changed_at > mine.changed_at
    } else {
        !options.i_am_host
    };
    if take {
        IgdbLoginChoice::Take
    } else {
        IgdbLoginChoice::Keep
    }
}
