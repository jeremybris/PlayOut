//! The PlayOut database's rate-limit counters (/contribute), in one Durable Object (binding DB_LIMITS).
//!
//! The suggestions count in Workers KV, which is eventually consistent and has no atomic increment: requests sent
//! at the same moment all read the same count and all pass. That is fine where a pull request review follows, but
//! a contribution is committed straight to the database branch. A Durable Object runs one request at a time and
//! holds its input gate while it waits on its own storage, so reading a counter and writing it back happen
//! together: a limit of N lets exactly N contributions through, however many arrive at once. It also keeps these
//! counters out of the KV namespace, whose writes (free plan: 1,000 a day) the suggestions need.
//!
//! The counting itself is ratelimit.rs's (peek_rate_limit, take_rate_limit, count_turned_away), run inside the
//! object over its storage. Every counter belongs to the current clock hour, so the storage is emptied when the
//! hour moves on.

use std::rc::Rc;
use std::str::FromStr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::http::{FetchRef, HttpRequest, HttpResponse};
use crate::js;
use crate::ratelimit::{
    count_turned_away, hour_of, peek_rate_limit, take_rate_limit, CounterStore, PutOptions,
    RateLimitConfig, RateLimitResult, RateLimited, DB_RATE_LIMIT_PREFIX,
};

/// What a request asks: 'peek' reads only, 'take' checks and counts one contribution, 'turned-away' counts one
/// refusal, 'turned-away-address' counts one against the sender's address only (an honest answer, not a probe).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DbLimitOp {
    #[serde(rename = "peek")]
    Peek,
    #[serde(rename = "take")]
    Take,
    #[serde(rename = "turned-away")]
    TurnedAway,
    #[serde(rename = "turned-away-address")]
    TurnedAwayAddress,
}

impl DbLimitOp {
    pub fn as_str(self) -> &'static str {
        match self {
            DbLimitOp::Peek => "peek",
            DbLimitOp::Take => "take",
            DbLimitOp::TurnedAway => "turned-away",
            DbLimitOp::TurnedAwayAddress => "turned-away-address",
        }
    }
}

impl FromStr for DbLimitOp {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "peek" => Ok(DbLimitOp::Peek),
            "take" => Ok(DbLimitOp::Take),
            "turned-away" => Ok(DbLimitOp::TurnedAway),
            "turned-away-address" => Ok(DbLimitOp::TurnedAwayAddress),
            _ => Err(()),
        }
    }
}

struct DbLimitRequest {
    op: DbLimitOp,
    ip: String,
    client_id: String,
    limits: RateLimitConfig,
    now: i64,
}

/// The name of the one object every relay instance counts in (all contributions share the global limit).
pub const DB_LIMITER_NAME: &str = "playout-database";
/// The object the recompilation suggestions (/suggest-recomp) count in: the same class, counters of their own.
pub const RECOMP_LIMITER_NAME: &str = "playout-recomps";

/// The storage key of the clock hour the stored counters belong to.
const HOUR_KEY: &str = "hour";

/// The request a body holds, None unless it is one (`isRequest`).
fn request_of(body: &Value) -> Option<DbLimitRequest> {
    let r = body.as_object()?;
    let op = DbLimitOp::from_str(r.get("op")?.as_str()?).ok()?;
    let ip = r.get("ip")?.as_str()?.to_owned();
    let client_id = r.get("clientId")?.as_str()?.to_owned();
    let now = match r.get("now")? {
        Value::Number(n) => js::number_of(n),
        _ => return None,
    };
    if !now.is_finite() {
        return None;
    }
    let limits = RateLimitConfig::from_json(r.get("limits")?)?;
    // The clock's whole milliseconds: every counter key and every wait is the same for the fraction dropped
    // (hours start on whole milliseconds, waits are rounded up to whole seconds).
    Some(DbLimitRequest {
        op,
        ip,
        client_id,
        limits,
        now: now.floor() as i64,
    })
}

/// A Durable Object's own storage (`DurableObjectState.storage`), as far as the limiter uses it. Values are what
/// it stores: a number (the hour) or text (a counter).
#[async_trait(?Send)]
pub trait DurableObjectStorage {
    /// The value stored under `key`, None when there is none.
    async fn get(&self, key: &str) -> anyhow::Result<Option<Value>>;
    async fn put(&self, key: &str, value: Value) -> anyhow::Result<()>;
    async fn delete_all(&self) -> anyhow::Result<()>;
}

/// A Durable Object namespace binding (DB_LIMITS), as far as the relay uses it.
pub trait DurableObjectNamespace {
    /// `ns.get(ns.idFromName(name))`: the stub of the object of that name. Its `fetch` runs the object's.
    fn stub_for_name(&self, name: &str) -> anyhow::Result<FetchRef>;
}

/// The counters of one hour, over the object's storage.
struct HourStore {
    storage: Rc<dyn DurableObjectStorage>,
}

#[async_trait(?Send)]
impl CounterStore for HourStore {
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(match self.storage.get(key).await? {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text),
            Some(other) => Some(js::string_of(&other)),
        })
    }

    // The TTL is KV's; here the hour's change empties the storage instead.
    async fn put(
        &self,
        key: &str,
        value: &str,
        _options: Option<PutOptions>,
    ) -> anyhow::Result<()> {
        self.storage.put(key, Value::String(value.to_owned())).await
    }
}

/// The Durable Object class (wrangler.toml: durable_objects binding DB_LIMITS, migration new_sqlite_classes).
pub struct DbRateLimiter {
    storage: Rc<dyn DurableObjectStorage>,
}

impl DbRateLimiter {
    /// `storage`: the object's own (`state.storage`).
    pub fn new(storage: Rc<dyn DurableObjectStorage>) -> Self {
        Self { storage }
    }

    /// The counters of the request's hour; older hours' counters are deleted first.
    async fn store_for(&self, now: i64) -> anyhow::Result<HourStore> {
        let hour = hour_of(now);
        let stored = self.storage.get(HOUR_KEY).await?;
        let current = match &stored {
            None => false,
            // `stored < hour` is false for anything that is no number below the hour.
            Some(value) => !value.as_f64().is_some_and(|stored| stored < hour as f64),
        };
        if !current {
            self.storage.delete_all().await?;
            self.storage.put(HOUR_KEY, json!(hour)).await?;
        }
        Ok(HourStore {
            storage: Rc::clone(&self.storage),
        })
    }

    pub async fn fetch(&self, request: &HttpRequest) -> anyhow::Result<HttpResponse> {
        let body = request.json().unwrap_or(Value::Null);
        let Some(DbLimitRequest {
            op,
            ip,
            client_id,
            limits,
            now,
        }) = request_of(&body)
        else {
            return Ok(HttpResponse::new(400, "bad request"));
        };
        let store = self.store_for(now).await?;
        let mut result = RateLimitResult::Ok;
        match op {
            DbLimitOp::Peek => {
                result = peek_rate_limit(
                    &store,
                    &ip,
                    &client_id,
                    &limits,
                    Some(now),
                    Some(DB_RATE_LIMIT_PREFIX),
                )
                .await?;
            }
            DbLimitOp::Take => {
                result = take_rate_limit(
                    &store,
                    &ip,
                    &client_id,
                    &limits,
                    Some(now),
                    Some(DB_RATE_LIMIT_PREFIX),
                )
                .await?;
            }
            DbLimitOp::TurnedAway | DbLimitOp::TurnedAwayAddress => {
                count_turned_away(
                    &store,
                    &ip,
                    &limits,
                    Some(now),
                    Some(DB_RATE_LIMIT_PREFIX),
                    Some(op == DbLimitOp::TurnedAwayAddress),
                )
                .await?;
            }
        }
        Ok(
            HttpResponse::new(200, js::json_stringify(&result.to_json()))
                .header("Content-Type", "application/json; charset=utf-8"),
        )
    }
}

/// JavaScript's truthiness of a JSON value (None: undefined).
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            let n = js::number_of(n);
            n != 0.0 && !n.is_nan()
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// `Number(value)` of a JSON value (None: undefined).
fn number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => js::number_of(n),
        Some(Value::String(s)) => js::number_from_str(s),
        Some(other) => js::number_from_str(&js::string_of(other)),
    }
}

/// One /contribute request's view of the counters: its address, PlayOut install, limits and clock.
pub struct DbLimits {
    stub: anyhow::Result<FetchRef>,
    ip: String,
    client_id: String,
    limits: RateLimitConfig,
    now: i64,
}

impl DbLimits {
    async fn ask(&self, op: DbLimitOp) -> anyhow::Result<RateLimitResult> {
        let stub = match &self.stub {
            Ok(stub) => stub,
            Err(e) => return Err(anyhow::anyhow!("{e}")),
        };
        let body = json!({
            "op": op.as_str(),
            "ip": self.ip,
            "clientId": self.client_id,
            "limits": self.limits.to_json(),
            "now": self.now
        });
        let res = stub
            .fetch(
                HttpRequest::new("POST", "https://db-limits.internal/")
                    .header("Content-Type", "application/json")
                    .body(js::json_stringify(&body)),
            )
            .await?;
        if !res.ok() {
            anyhow::bail!("rate-limit counters answered {}", res.status);
        }
        let r = res.json()?;
        if truthy(r.get("ok")) {
            return Ok(RateLimitResult::Ok);
        }
        // Math.max(1, Number(r.retryAfter) || 3600)
        let retry_after = number(r.get("retryAfter"));
        let retry_after = if retry_after == 0.0 || retry_after.is_nan() {
            3600.0
        } else {
            retry_after
        };
        Ok(RateLimitResult::Limited(RateLimited {
            retry_after: retry_after.max(1.0) as i64,
            scope: r
                .get("scope")
                .map_or_else(|| "undefined".to_owned(), js::string_of),
        }))
    }

    pub async fn peek(&self) -> anyhow::Result<RateLimitResult> {
        self.ask(DbLimitOp::Peek).await
    }

    pub async fn take(&self) -> anyhow::Result<RateLimitResult> {
        self.ask(DbLimitOp::Take).await
    }

    pub async fn turned_away(&self) -> anyhow::Result<()> {
        self.ask(DbLimitOp::TurnedAway).await?;
        Ok(())
    }

    /// A refusal counted against the sender's address only.
    pub async fn turned_away_address(&self) -> anyhow::Result<()> {
        self.ask(DbLimitOp::TurnedAwayAddress).await?;
        Ok(())
    }
}

/// Asks the DB_LIMITS Durable Object (`name`: which one; the database's when None); its calls fail when it cannot
/// answer (the caller treats that as a failure).
pub fn db_limits_of(
    ns: &dyn DurableObjectNamespace,
    ip: &str,
    client_id: &str,
    limits: &RateLimitConfig,
    now: i64,
    name: Option<&str>,
) -> DbLimits {
    DbLimits {
        // A namespace that cannot name its object fails every call, as the stub's fetch would.
        stub: ns.stub_for_name(name.unwrap_or(DB_LIMITER_NAME)),
        ip: ip.to_owned(),
        client_id: client_id.to_owned(),
        limits: *limits,
        now,
    }
}
