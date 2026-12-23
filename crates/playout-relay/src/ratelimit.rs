//! Rate limiting with a Workers KV namespace (binding RATE_LIMIT), counted per clock hour: per IP (IPv6 per /64,
//! see `ip_bucket`), per IPv6 /48 (`ip_block48`: one subscriber or cloud host that rotates /64s inside its
//! delegation), per PlayOut clientId and in total (a cap on everyone, against spam from many addresses).
//!
//! KV rather than the Rate Limiting binding: KV works on the free plan with no beta flags and its limits can be
//! per hour (the Rate Limiting binding only counts over 10 or 60 seconds). KV is eventually consistent, so a
//! burst from several Cloudflare locations at once can pass a few requests over the limit; that is fine here,
//! every suggestion still needs the owner's approval. Each accepted request costs 3 KV writes (4 from IPv6; free
//! plan: 1,000 a day).
//!
//! A request is counted once, by what became of it. One that opens a pull request counts as a suggestion
//! (`take_rate_limit`). One the relay turns away after asking GitHub about it (too many suggestions wait for
//! review, the suggestion matches the cloud record already, GitHub failed) counts in counters of its own
//! (`count_turned_away`: 2 KV writes, 3 from IPv6), so it takes nothing from the sender's suggestions and still
//! cannot be repeated without end: each one costs the relay up to three GitHub calls. `peek_rate_limit` reads
//! both sets before GitHub is asked anything.

use std::sync::LazyLock;

use async_trait::async_trait;
use futures::future::try_join_all;
use regex::Regex;
use serde_json::{Map, Value};

use crate::js;

static IPV4_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{1,3}(?:\.[0-9]{1,3}){3}$").expect("regex"));
static IPV6_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f:.]+$").expect("regex"));
static HEXTET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{1,4}$").expect("regex"));

/// The four numbers of a dotted quad (each read as `Number` reads it: "007" is 7).
fn quad(text: &str) -> Vec<u32> {
    text.split('.')
        .map(|p| p.parse::<u32>().unwrap_or(u32::MAX))
        .collect()
}

/// The rate-limit bucket of a client address. IPv4 counts per address. IPv6 counts per /64: one home or cloud
/// machine usually holds a whole /64 and could use a fresh address for every request, so the first four hextets
/// of the expanded address are the key. An IPv4-mapped IPv6 address (::ffff:a.b.c.d) counts as that IPv4 address.
/// Anything unparsable shares one 'unknown' bucket.
pub fn ip_bucket(ip: Option<&str>) -> String {
    let raw = js::trim(ip.unwrap_or(""));
    if IPV4_RE.is_match(raw) {
        let parts = quad(raw);
        return if parts.iter().all(|p| *p <= 255) {
            format!(
                "v4:{}",
                parts
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(".")
            )
        } else {
            "unknown".to_owned()
        };
    }
    let Some(hextets) = expand_ipv6(raw) else {
        return "unknown".to_owned();
    };
    if hextets[..5].iter().all(|h| *h == 0) && hextets[5] == 0xffff {
        return format!(
            "v4:{}.{}.{}.{}",
            hextets[6] >> 8,
            hextets[6] & 255,
            hextets[7] >> 8,
            hextets[7] & 255
        );
    }
    format!(
        "v6:{}::/64",
        hextets[..4]
            .iter()
            .map(|h| format!("{h:x}"))
            .collect::<Vec<_>>()
            .join(":")
    )
}

/// The /48 an IPv6 client address lies in (the first three hextets), or None for IPv4 (also IPv4-mapped) and
/// unparsable addresses. ISPs delegate a /56 or /60 to a home and cloud providers often a /48, so a per-/64 limit
/// alone lets one subscriber rotate through hundreds of /64s.
pub fn ip_block48(ip: Option<&str>) -> Option<String> {
    let bucket = ip_bucket(ip);
    if !bucket.starts_with("v6:") {
        return None;
    }
    let block = bucket[..bucket.len() - "::/64".len()]
        .split(':')
        .take(4)
        .collect::<Vec<_>>()
        .join(":");
    Some(format!("{block}::/48"))
}

/// The eight 16-bit groups of an IPv6 address (with '::' and an embedded IPv4 tail); None when it is not one.
fn expand_ipv6(input: &str) -> Option<Vec<u32>> {
    // .replace(/^\[|\]$/g, '')
    let s = input.strip_prefix('[').unwrap_or(input);
    let s = s.strip_suffix(']').unwrap_or(s);
    // .replace(/%.*$/, ''): a zone id, when nothing but it follows on the line. (Where a line break follows the
    // '%' the pattern cannot match there; such an address fails the character check below either way.)
    let s = match s.find('%') {
        Some(at) if !s[at..].contains(['\n', '\r', '\u{2028}', '\u{2029}']) => &s[..at],
        _ => s,
    };
    let mut s = s.to_lowercase();
    if !s.contains(':') || !IPV6_CHARS_RE.is_match(&s) {
        return None;
    }
    // An IPv4 tail after the last colon.
    if let Some(colon) = s.rfind(':') {
        let tail = &s[colon + 1..];
        if IPV4_RE.is_match(tail) {
            let p = quad(tail);
            if p.iter().any(|x| *x > 255) {
                return None;
            }
            s = format!(
                "{}{:x}:{:x}",
                &s[..=colon],
                (p[0] << 8) | p[1],
                (p[2] << 8) | p[3]
            );
        }
    }
    if s.contains('.') {
        return None;
    }
    let halves: Vec<&str> = s.split("::").collect();
    if halves.len() > 2 {
        return None;
    }
    let group = |part: &str| -> Vec<String> {
        if part.is_empty() {
            Vec::new()
        } else {
            part.split(':').map(str::to_owned).collect()
        }
    };
    let head = group(halves[0]);
    let tail = if halves.len() == 2 {
        group(halves[1])
    } else {
        Vec::new()
    };
    let missing = 8 - head.len() as i64 - tail.len() as i64;
    if if halves.len() == 2 {
        missing < 1
    } else {
        missing != 0
    } {
        return None;
    }
    let mut all = head;
    if halves.len() == 2 {
        all.extend(std::iter::repeat_n("0".to_owned(), missing as usize));
    }
    all.extend(tail);
    if all.iter().any(|h| !HEXTET_RE.is_match(h)) {
        return None;
    }
    Some(
        all.iter()
            .map(|h| u32::from_str_radix(h, 16).unwrap_or(0))
            .collect(),
    )
}

/// The limits per clock hour. Numbers as JavaScript holds them: the Durable Object takes any number it is sent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimitConfig {
    pub ip_per_hour: f64,
    /// Per IPv6 /48 (IPv4 has no such bucket).
    pub ip48_per_hour: f64,
    pub client_per_hour: f64,
    pub global_per_hour: f64,
    /// The global counter of requests turned away, when it differs from `global_per_hour` (/suggest-recomp: a
    /// refusal costs a few GitHub reads, so a handful of addresses must not block every honest request for the
    /// hour).
    pub turned_away_global_per_hour: Option<f64>,
}

impl RateLimitConfig {
    /// The limits as the Durable Object is sent them (the TypeScript's property names).
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("ipPerHour".to_owned(), js::json_number(self.ip_per_hour));
        out.insert(
            "ip48PerHour".to_owned(),
            js::json_number(self.ip48_per_hour),
        );
        out.insert(
            "clientPerHour".to_owned(),
            js::json_number(self.client_per_hour),
        );
        out.insert(
            "globalPerHour".to_owned(),
            js::json_number(self.global_per_hour),
        );
        if let Some(x) = self.turned_away_global_per_hour {
            out.insert("turnedAwayGlobalPerHour".to_owned(), js::json_number(x));
        }
        Value::Object(out)
    }

    /// The limits a request to the Durable Object carries; None unless every one is a number.
    pub fn from_json(value: &Value) -> Option<Self> {
        let limits = value.as_object()?;
        let number = |k: &str| limits.get(k).and_then(Value::as_f64);
        let turned_away = match limits.get("turnedAwayGlobalPerHour") {
            None => None,
            Some(v) => Some(v.as_f64()?),
        };
        Some(Self {
            ip_per_hour: number("ipPerHour")?,
            ip48_per_hour: number("ip48PerHour")?,
            client_per_hour: number("clientPerHour")?,
            global_per_hour: number("globalPerHour")?,
            turned_away_global_per_hour: turned_away,
        })
    }
}

/// A full counter: how long until it empties (seconds) and which one it is ('ip', 'ip48', 'client', 'global').
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimited {
    pub retry_after: i64,
    pub scope: String,
}

/// `{ ok: true } | { ok: false, retryAfter, scope }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitResult {
    Ok,
    Limited(RateLimited),
}

impl RateLimitResult {
    pub fn ok(&self) -> bool {
        matches!(self, RateLimitResult::Ok)
    }

    /// As the Durable Object answers it.
    pub fn to_json(&self) -> Value {
        match self {
            RateLimitResult::Ok => serde_json::json!({ "ok": true }),
            RateLimitResult::Limited(l) => {
                serde_json::json!({ "ok": false, "retryAfter": l.retry_after, "scope": l.scope })
            }
        }
    }
}

struct Bucket {
    scope: &'static str,
    key: String,
    limit: f64,
}

/// The clock hour `now` (ms) lies in: every counter counts within one.
pub fn hour_of(now: i64) -> i64 {
    now.div_euclid(3_600_000)
}

/// `put`'s options: KV's `expirationTtl`, in seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PutOptions {
    pub expiration_ttl: Option<u64>,
}

/// Where the counters live: the RATE_LIMIT KV namespace for suggestions, the database's Durable Object
/// (db_limiter.rs) for contributions. Only these two calls are used, and a KV namespace has both.
#[async_trait(?Send)]
pub trait CounterStore {
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>>;
    async fn put(&self, key: &str, value: &str, options: Option<PutOptions>) -> anyhow::Result<()>;
}

/// The counters of accepted suggestions.
fn suggestion_buckets(
    ip: &str,
    client_id: &str,
    config: &RateLimitConfig,
    hour: i64,
    prefix: &str,
) -> Vec<Bucket> {
    let mut buckets = vec![Bucket {
        scope: "ip",
        key: format!("{prefix}rl:ip:{}:{hour}", ip_bucket(Some(ip))),
        limit: config.ip_per_hour,
    }];
    if let Some(block) = ip_block48(Some(ip)) {
        buckets.push(Bucket {
            scope: "ip48",
            key: format!("{prefix}rl:ip48:{block}:{hour}"),
            limit: config.ip48_per_hour,
        });
    }
    buckets.push(Bucket {
        scope: "client",
        key: format!("{prefix}rl:client:{client_id}:{hour}"),
        limit: config.client_per_hour,
    });
    buckets.push(Bucket {
        scope: "global",
        key: format!("{prefix}rl:global:{hour}"),
        limit: config.global_per_hour,
    });
    buckets
}

/// The counters of requests turned away after GitHub was asked: per address and in total, with the limits of the
/// suggestions. None per clientId: that is the sender's own word, and a fresh one per request would make it no
/// limit.
fn turned_away_buckets(ip: &str, config: &RateLimitConfig, hour: i64, prefix: &str) -> Vec<Bucket> {
    let mut buckets = vec![Bucket {
        scope: "ip",
        key: format!("{prefix}rl:no:ip:{}:{hour}", ip_bucket(Some(ip))),
        limit: config.ip_per_hour,
    }];
    if let Some(block) = ip_block48(Some(ip)) {
        buckets.push(Bucket {
            scope: "ip48",
            key: format!("{prefix}rl:no:ip48:{block}:{hour}"),
            limit: config.ip48_per_hour,
        });
    }
    buckets.push(Bucket {
        scope: "global",
        key: format!("{prefix}rl:no:global:{hour}"),
        limit: config
            .turned_away_global_per_hour
            .unwrap_or(config.global_per_hour),
    });
    buckets
}

async fn read_counts(kv: &dyn CounterStore, buckets: &[Bucket]) -> anyhow::Result<Vec<f64>> {
    try_join_all(buckets.iter().map(|b| async move {
        // Number(value ?? '0') || 0
        let n = js::number_from_str(kv.get(&b.key).await?.as_deref().unwrap_or("0"));
        anyhow::Ok(if n.is_nan() { 0.0 } else { n })
    }))
    .await
}

/// The first bucket that is full, as the refusal to answer with.
fn first_full(buckets: &[Bucket], counts: &[f64], now: i64) -> RateLimitResult {
    let left_ms = (hour_of(now) + 1) * 3_600_000 - now;
    let retry_after = ((left_ms + 999).div_euclid(1000)).max(1);
    for (bucket, count) in buckets.iter().zip(counts) {
        if *count >= bucket.limit {
            return RateLimitResult::Limited(RateLimited {
                retry_after,
                scope: bucket.scope.to_owned(),
            });
        }
    }
    RateLimitResult::Ok
}

async fn add_one(kv: &dyn CounterStore, buckets: &[Bucket], counts: &[f64]) -> anyhow::Result<()> {
    // Kept a little past the hour (KV's minimum TTL is 60 s).
    try_join_all(buckets.iter().zip(counts).map(|(b, count)| async move {
        kv.put(
            &b.key,
            &js::number_to_string(count + 1.0),
            Some(PutOptions {
                expiration_ttl: Some(3_700),
            }),
        )
        .await
    }))
    .await?;
    Ok(())
}

/// Whether a request may go on to GitHub: no counter of suggestions and none of turned-away requests is full.
/// Reads only, counts nothing; the request is counted by `take_rate_limit` or `count_turned_away` once its
/// outcome is known.
///
/// `now`: ms, the runtime's clock when None. `prefix`: before every counter's key ('' when None): 'db:' keeps the
/// PlayOut database's counters apart from the suggestions'.
pub async fn peek_rate_limit(
    kv: &dyn CounterStore,
    ip: &str,
    client_id: &str,
    config: &RateLimitConfig,
    now: Option<i64>,
    prefix: Option<&str>,
) -> anyhow::Result<RateLimitResult> {
    let now = now.unwrap_or_else(crate::platform::now_ms);
    let prefix = prefix.unwrap_or("");
    let hour = hour_of(now);
    let mut buckets = suggestion_buckets(ip, client_id, config, hour, prefix);
    buckets.extend(turned_away_buckets(ip, config, hour, prefix));
    let counts = read_counts(kv, &buckets).await?;
    Ok(first_full(&buckets, &counts, now))
}

/// Checks and, when allowed, counts one suggestion. `ip`: the client address (CF-Connecting-IP), counted per
/// `ip_bucket`. `now` in ms (tests pass a fixed clock).
pub async fn take_rate_limit(
    kv: &dyn CounterStore,
    ip: &str,
    client_id: &str,
    config: &RateLimitConfig,
    now: Option<i64>,
    prefix: Option<&str>,
) -> anyhow::Result<RateLimitResult> {
    let now = now.unwrap_or_else(crate::platform::now_ms);
    let buckets = suggestion_buckets(ip, client_id, config, hour_of(now), prefix.unwrap_or(""));
    let counts = read_counts(kv, &buckets).await?;
    let full = first_full(&buckets, &counts, now);
    if !full.ok() {
        return Ok(full);
    }
    add_one(kv, &buckets, &counts).await?;
    Ok(RateLimitResult::Ok)
}

/// Counts one request the relay turned away after asking GitHub about it (`peek_rate_limit` reads these
/// counters). `address_only`: count it against the sender's address only (an honest answer, such as "listed
/// already", not a probe).
pub async fn count_turned_away(
    kv: &dyn CounterStore,
    ip: &str,
    config: &RateLimitConfig,
    now: Option<i64>,
    prefix: Option<&str>,
    address_only: Option<bool>,
) -> anyhow::Result<()> {
    let now = now.unwrap_or_else(crate::platform::now_ms);
    let mut buckets = turned_away_buckets(ip, config, hour_of(now), prefix.unwrap_or(""));
    if address_only.unwrap_or(false) {
        buckets.retain(|b| b.scope != "global");
    }
    let counts = read_counts(kv, &buckets).await?;
    add_one(kv, &buckets, &counts).await
}

/// The limits a deployment without the RATE_*_PER_HOUR variables runs with: the values wrangler.toml deploys,
/// kept equal to them by hand. `client_per_hour` is also what PlayOut paces its waiting edits by and tells the
/// user (src/shared/metadata-cloud.ts RELAY_SUGGESTIONS_PER_HOUR): change the three together.
pub const DEFAULT_RATE_LIMITS: RateLimitConfig = RateLimitConfig {
    ip_per_hour: 40.0,
    ip48_per_hour: 60.0,
    client_per_hour: 30.0,
    global_per_hour: 120.0,
    turned_away_global_per_hour: None,
};

/// The variables `rate_limit_config` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RateLimitEnv {
    pub rate_ip_per_hour: Option<String>,
    pub rate_ip48_per_hour: Option<String>,
    pub rate_client_per_hour: Option<String>,
    pub rate_global_per_hour: Option<String>,
}

/// A variable as a limit: a whole number above 0, else `default`.
fn limit_of(value: Option<&str>, default: f64) -> f64 {
    // Number(undefined) is NaN.
    let x = value.map_or(f64::NAN, js::number_from_str);
    if js::is_integer(x) && x > 0.0 {
        x
    } else {
        default
    }
}

/// `defaults`: DEFAULT_RATE_LIMITS when None.
pub fn rate_limit_config(
    env: &RateLimitEnv,
    defaults: Option<&RateLimitConfig>,
) -> RateLimitConfig {
    let defaults = defaults.unwrap_or(&DEFAULT_RATE_LIMITS);
    RateLimitConfig {
        ip_per_hour: limit_of(env.rate_ip_per_hour.as_deref(), defaults.ip_per_hour),
        ip48_per_hour: limit_of(env.rate_ip48_per_hour.as_deref(), defaults.ip48_per_hour),
        client_per_hour: limit_of(
            env.rate_client_per_hour.as_deref(),
            defaults.client_per_hour,
        ),
        global_per_hour: limit_of(
            env.rate_global_per_hour.as_deref(),
            defaults.global_per_hour,
        ),
        turned_away_global_per_hour: None,
    }
}

/// The key prefix of the PlayOut database's counters (/contribute), kept in its Durable Object (db_limiter.rs).
pub const DB_RATE_LIMIT_PREFIX: &str = "db:";

/// The limits of /contribute (one request adds up to 25 games) without the RATE_DB_*_PER_HOUR variables: the
/// values wrangler.toml deploys, kept equal to them by hand. Lower than the suggestions': nobody reviews these
/// writes. They are counted in a Durable Object, not in KV, so they hold exactly under concurrent requests and
/// take nothing from the KV namespace's writes (free plan: 1,000 a day) that the suggestions need.
pub const DEFAULT_DB_RATE_LIMITS: RateLimitConfig = RateLimitConfig {
    ip_per_hour: 20.0,
    ip48_per_hour: 40.0,
    client_per_hour: 12.0,
    global_per_hour: 30.0,
    turned_away_global_per_hour: None,
};

/// The variables `db_rate_limit_config` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbRateLimitEnv {
    pub rate_db_ip_per_hour: Option<String>,
    pub rate_db_ip48_per_hour: Option<String>,
    pub rate_db_client_per_hour: Option<String>,
    pub rate_db_global_per_hour: Option<String>,
}

pub fn db_rate_limit_config(env: &DbRateLimitEnv) -> RateLimitConfig {
    rate_limit_config(
        &RateLimitEnv {
            rate_ip_per_hour: env.rate_db_ip_per_hour.clone(),
            rate_ip48_per_hour: env.rate_db_ip48_per_hour.clone(),
            rate_client_per_hour: env.rate_db_client_per_hour.clone(),
            rate_global_per_hour: env.rate_db_global_per_hour.clone(),
        },
        Some(&DEFAULT_DB_RATE_LIMITS),
    )
}

/// The limits of /suggest-recomp (a recompilation added in PlayOut's browser, opened as a pull request) without
/// the RATE_RECOMP_*_PER_HOUR variables: the values wrangler.toml deploys, kept equal to them by hand. Counted in
/// a DB_LIMITS Durable Object of their own (RECOMP_LIMITER_NAME), apart from the suggestions' KV counters and the
/// database's: each costs the relay up to eight GitHub calls, and a person adds a few recompilations, not dozens.
pub const DEFAULT_RECOMP_RATE_LIMITS: RateLimitConfig = RateLimitConfig {
    ip_per_hour: 10.0,
    ip48_per_hour: 15.0,
    client_per_hour: 5.0,
    global_per_hour: 30.0,
    // Refusals in total: far above the accepted ones, so a few addresses sending links that fail the checks
    // cannot block every honest suggestion for the rest of the hour (each refusal costs at most four GitHub
    // reads).
    turned_away_global_per_hour: Some(400.0),
};

/// The variables `recomp_rate_limit_config` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecompRateLimitEnv {
    pub rate_recomp_ip_per_hour: Option<String>,
    pub rate_recomp_ip48_per_hour: Option<String>,
    pub rate_recomp_client_per_hour: Option<String>,
    pub rate_recomp_global_per_hour: Option<String>,
    pub rate_recomp_turned_away_global_per_hour: Option<String>,
}

pub fn recomp_rate_limit_config(env: &RecompRateLimitEnv) -> RateLimitConfig {
    let base = rate_limit_config(
        &RateLimitEnv {
            rate_ip_per_hour: env.rate_recomp_ip_per_hour.clone(),
            rate_ip48_per_hour: env.rate_recomp_ip48_per_hour.clone(),
            rate_client_per_hour: env.rate_recomp_client_per_hour.clone(),
            rate_global_per_hour: env.rate_recomp_global_per_hour.clone(),
        },
        Some(&DEFAULT_RECOMP_RATE_LIMITS),
    );
    RateLimitConfig {
        turned_away_global_per_hour: DEFAULT_RECOMP_RATE_LIMITS.turned_away_global_per_hour.map(
            |default| {
                limit_of(
                    env.rate_recomp_turned_away_global_per_hour.as_deref(),
                    default,
                )
            },
        ),
        ..base
    }
}
