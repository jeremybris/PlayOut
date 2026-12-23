//! PlayOut metadata relay: the Rust port of upstream/metadata-relay (a Cloudflare Worker).
//!
//! PlayOut sends it metadata suggestions (POST /suggest), games for the PlayOut database (POST /contribute) and
//! recompilation suggestions (POST /suggest-recomp); the relay validates and rate limits them and turns them into
//! pull requests and commits on jeremybris/PlayOut-metadata, signed in as its own GitHub App. SETUP.md says how
//! it is deployed.
//!
//! The library holds all of the logic, on plain data (`http::HttpRequest`, `http::HttpResponse`) and behind
//! seams for everything the Worker runtime provides: `http::Fetch` (outgoing calls), `ratelimit::CounterStore`
//! (Workers KV), `db_limiter::DurableObjectNamespace` / `DurableObjectStorage` (the Durable Object),
//! `appauth::Rs256Signer` (WebCrypto) and `index::Deps` (clock, ids, waits). A native build fills them with
//! `platform`'s defaults, so the tests are plain `cargo test`; the Worker itself is src/worker_entry.rs, behind
//! the cargo feature `worker` (target wasm32-unknown-unknown).

pub mod appauth;
pub mod database;
pub mod database_format;
pub mod db_limiter;
pub mod github;
pub mod http;
pub mod index;
pub mod js;
// `Date.parse`: the app's own file, which needs only chrono (the Worker takes no other part of playout-shared).
#[allow(dead_code)]
#[path = "../../playout-shared/src/js_date.rs"]
mod js_date;
pub mod platform;
pub mod platforms;
pub mod ratelimit;
pub mod recomp_consoles;
pub mod summary;
pub mod validate;

#[cfg(feature = "worker")]
pub mod worker_entry;

#[cfg(test)]
mod tests;

pub use index::{
    handle, handle_contribute, handle_suggest, handle_suggest_recomp, recomp_file_key,
    DbRateLimiter, Deps, Env, BACKLOG_RETRY_AFTER, DB_LATER_RETRY_AFTER,
    DEFAULT_MAX_OPEN_RECOMP_SUGGESTIONS, DEFAULT_MAX_OPEN_SUGGESTIONS, MAX_DB_GITHUB_CALLS,
    RECOMP_SUGGESTION_LABEL,
};
