//! PlayOut metadata relay (Cloudflare Worker).
//!
//! ```text
//!   GET  /health      -> { ok: true }
//!   POST /suggest     { key, title, fields, appVersion, clientId }
//!                     -> { ok: true, pr: { number, url }, updated?: true } | { ok: false, error }
//!   POST /contribute  { clientId, appVersion, rows: GameDbRow[] (1-25) }
//!                     -> { ok: true, added, present, refused, later } | { ok: false, error }
//!   POST /suggest-recomp { url, game, systemId, blurb?, appVersion, clientId }
//!                     -> { ok: true, pr: { number, url }, updated?: false } | { ok: false, error }
//! ```
//!
//! A suggestion is validated (validate.rs), rate limited (ratelimit.rs: checked before GitHub is asked anything,
//! counted as a suggestion only once it is about to become a pull request), merged onto the current
//! games/<key>.json of the metadata repo and opened as a pull request labelled 'suggestion' from a branch
//! suggest/<key>-<id>. Nothing reaches main until the owner merges it. A game has at most one open suggestion
//! pull request: a later suggestion for it updates that one (its branch rebuilt on main's current head with both
//! suggestions combined, newest wins per field; `updated: true` in the answer), and one that takes everything
//! back to the cloud value closes it (409).
//!
//! A contribution brings games for the PlayOut database (the `database` branch of the same metadata repo): each
//! row is validated on its own (refused rows are reported, the rest go on), the request is rate limited with
//! counters of its own (in the DB_LIMITS Durable Object, db_limiter.rs, which counts atomically), and the rows
//! whose keys the database lacks are appended to their shards on that branch (database.rs, the only code that
//! writes there; never main, never suggest/...). A row the database has already is never changed. Rows it did not
//! get to are answered as `later`, with Retry-After.
//!
//! A recompilation suggestion (handle_suggest_recomp) is a GitHub repository someone added in PlayOut's
//! Recompilations browser: the repository is checked (public, a release with a download), rate limited in a
//! DB_LIMITS object of its own, written to recomps/<owner>__<repo>.json on a suggest/recomp/<file>-<id> branch
//! and opened as a pull request labelled 'recomp-suggestion'. At most one open pull request per repository; one
//! PlayOut lists already answers 409.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::LazyLock;

use async_trait::async_trait;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::appauth::{
    clear_app_token_cache, installation_token, AppAuthConfig, AppAuthDeps, AppPermissions,
    PermissionLevel, PrivateKeyError,
};
use crate::database::{
    append_rows, assert_db_repo, group_by_shard, AppendOptions, BeforeWrite, DbRepo, DbRepoRef,
};
use crate::database_format::game_db_shard_path;
use crate::db_limiter::{db_limits_of, DbLimits, DurableObjectNamespace, RECOMP_LIMITER_NAME};
use crate::github::{
    add_labels, branch_sha, comment_on_suggestion_pull, commit_file_on, create_branch,
    delete_branch, fast_forward_suggest_branch, get_pull, get_repo_info, github_status,
    is_recomp_suggestion, list_open_suggestions, list_releases, merge_base, open_pull_request,
    read_file, suggestion_pulls_for, tree_of, update_suggestion_pull, write_file,
    CommitFileOnOptions, GitHubError, OpenPull, OpenPullRequestOptions, PullPatch, PullRef,
    PullWhere, RefNotAllowedError, RepoFile, RepoRef, WriteFileOptions, MAX_PULL_PAGES,
};
use crate::http::{fetch_or_default, Fetch, FetchRef, HttpRequest, HttpResponse};
use crate::js;
use crate::platform::{log_error, now_or_default, random_uuid, IdFn, NowFn, SleepFn};
use crate::ratelimit::{
    count_turned_away, db_rate_limit_config, peek_rate_limit, rate_limit_config,
    recomp_rate_limit_config, take_rate_limit, CounterStore, DbRateLimitEnv, RateLimitConfig,
    RateLimitEnv, RateLimitResult, RateLimited, RecompRateLimitEnv,
};
use crate::summary::{
    changed_fields, log_entries_of, plain_text, pr_body, recomp_pr_body, PrBodyOptions,
    RecompPrBodyOptions,
};
use crate::validate::{
    merge_fields, stored_fields_of, validate_contribution, validate_recomp_suggestion,
    validate_suggestion, MetadataFields, StoredFields, Suggestion, MAX_BODY_BYTES,
};

// The Durable Object class of the database's rate limits: wrangler.toml binds it as DB_LIMITS.
pub use crate::db_limiter::DbRateLimiter;

/// The Worker's variables, secrets and bindings (wrangler.toml, SETUP.md).
#[derive(Clone, Default)]
pub struct Env {
    /// The relay's GitHub App (SETUP.md, step 5): its numeric App ID.
    pub github_app_id: Option<String>,
    /// The app's private key, the .pem GitHub downloads (PKCS#1 or PKCS#8).
    pub github_app_private_key: Option<String>,
    /// Optional; discovered from the repository when missing.
    pub github_app_installation_id: Option<String>,
    /// Fallback only, used when no GitHub App is configured: a plain token (fine-grained or classic).
    pub github_token: Option<String>,
    pub rate_limit: Option<Rc<dyn CounterStore>>,
    pub repo_owner: Option<String>,
    pub repo_name: Option<String>,
    pub base_branch: Option<String>,
    pub rate_ip_per_hour: Option<String>,
    pub rate_ip48_per_hour: Option<String>,
    pub rate_client_per_hour: Option<String>,
    pub rate_global_per_hour: Option<String>,
    /// No new suggestion while this many wait for review (default DEFAULT_MAX_OPEN_SUGGESTIONS).
    pub max_open_suggestions: Option<String>,
    /// The PlayOut database (/contribute). Both must be set, and name exactly database.rs DB_REPO, or /contribute
    /// answers 503.
    pub db_repo_owner: Option<String>,
    pub db_repo_name: Option<String>,
    /// Its branch; 'database' when missing (and nothing else is allowed).
    pub db_branch: Option<String>,
    /// The database's rate-limit counters (db_limiter.rs DbRateLimiter); /contribute answers 503 without it.
    pub db_limits: Option<Rc<dyn DurableObjectNamespace>>,
    pub rate_db_ip_per_hour: Option<String>,
    pub rate_db_ip48_per_hour: Option<String>,
    pub rate_db_client_per_hour: Option<String>,
    pub rate_db_global_per_hour: Option<String>,
    /// /suggest-recomp's limits (counted in DB_LIMITS too; it answers 503 without it).
    pub rate_recomp_ip_per_hour: Option<String>,
    pub rate_recomp_ip48_per_hour: Option<String>,
    pub rate_recomp_client_per_hour: Option<String>,
    pub rate_recomp_global_per_hour: Option<String>,
    /// Refusals of /suggest-recomp in total per hour (default
    /// DEFAULT_RECOMP_RATE_LIMITS.turned_away_global_per_hour).
    pub rate_recomp_turned_away_global_per_hour: Option<String>,
    /// No new recompilation suggestion while this many wait for review (default
    /// DEFAULT_MAX_OPEN_RECOMP_SUGGESTIONS).
    pub max_open_recomp_suggestions: Option<String>,
}

impl Env {
    fn rate_limit_env(&self) -> RateLimitEnv {
        RateLimitEnv {
            rate_ip_per_hour: self.rate_ip_per_hour.clone(),
            rate_ip48_per_hour: self.rate_ip48_per_hour.clone(),
            rate_client_per_hour: self.rate_client_per_hour.clone(),
            rate_global_per_hour: self.rate_global_per_hour.clone(),
        }
    }

    fn db_rate_limit_env(&self) -> DbRateLimitEnv {
        DbRateLimitEnv {
            rate_db_ip_per_hour: self.rate_db_ip_per_hour.clone(),
            rate_db_ip48_per_hour: self.rate_db_ip48_per_hour.clone(),
            rate_db_client_per_hour: self.rate_db_client_per_hour.clone(),
            rate_db_global_per_hour: self.rate_db_global_per_hour.clone(),
        }
    }

    fn recomp_rate_limit_env(&self) -> RecompRateLimitEnv {
        RecompRateLimitEnv {
            rate_recomp_ip_per_hour: self.rate_recomp_ip_per_hour.clone(),
            rate_recomp_ip48_per_hour: self.rate_recomp_ip48_per_hour.clone(),
            rate_recomp_client_per_hour: self.rate_recomp_client_per_hour.clone(),
            rate_recomp_global_per_hour: self.rate_recomp_global_per_hour.clone(),
            rate_recomp_turned_away_global_per_hour: self
                .rate_recomp_turned_away_global_per_hour
                .clone(),
        }
    }
}

/// Retry-After (seconds) when too many suggestions wait for review.
pub const BACKLOG_RETRY_AFTER: i64 = 3600;
/// Without MAX_OPEN_SUGGESTIONS: the value wrangler.toml deploys, kept equal to it by hand.
pub const DEFAULT_MAX_OPEN_SUGGESTIONS: i64 = 300;

/// A variable as a count: a whole number above 0, else `default`.
fn count_of(value: Option<&str>, default: i64) -> i64 {
    // Number(undefined) is NaN.
    let x = value.map_or(f64::NAN, js::number_from_str);
    if js::is_integer(x) && x > 0.0 {
        x as i64
    } else {
        default
    }
}

fn max_open_suggestions(env: &Env) -> i64 {
    count_of(
        env.max_open_suggestions.as_deref(),
        DEFAULT_MAX_OPEN_SUGGESTIONS,
    )
}

/// Without MAX_OPEN_RECOMP_SUGGESTIONS: the value wrangler.toml deploys, kept equal to it by hand. The
/// recompilation suggestions have a backlog of their own, apart from the game suggestions' (which they never
/// fill).
pub const DEFAULT_MAX_OPEN_RECOMP_SUGGESTIONS: i64 = 30;

fn max_open_recomp_suggestions(env: &Env) -> i64 {
    count_of(
        env.max_open_recomp_suggestions.as_deref(),
        DEFAULT_MAX_OPEN_RECOMP_SUGGESTIONS,
    )
}

/// A variable that is set to something (`Boolean(value)`).
fn set(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

fn uses_app(env: &Env) -> bool {
    set(&env.github_app_id).is_some() && set(&env.github_app_private_key).is_some()
}

/// True when the relay can authenticate to GitHub (a GitHub App, or the fallback token).
fn has_github_auth(env: &Env) -> bool {
    uses_app(env) || set(&env.github_token).is_some()
}

/// The bearer token for a repository: the GitHub App's installation token (limited to that repository and to
/// `permissions`, by default what /suggest needs), else GITHUB_TOKEN.
async fn github_token(
    env: &Env,
    owner: &str,
    repo: &str,
    deps: &Deps,
    permissions: Option<AppPermissions>,
) -> anyhow::Result<String> {
    if uses_app(env) {
        return installation_token(
            &AppAuthConfig {
                app_id: js::trim(env.github_app_id.as_deref().unwrap_or("")).to_owned(),
                private_key: env.github_app_private_key.clone().unwrap_or_default(),
                installation_id: env
                    .github_app_installation_id
                    .as_deref()
                    .map(js::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
                owner: owner.to_owned(),
                repo: repo.to_owned(),
                permissions,
            },
            &AppAuthDeps {
                fetch: deps.fetch.clone(),
                now: deps.now.clone(),
            },
        )
        .await;
    }
    Ok(env.github_token.clone().unwrap_or_default())
}

/// Test hooks: a fake fetch for GitHub, a fixed clock and id, and a wait that returns at once.
#[derive(Clone, Default)]
pub struct Deps {
    pub fetch: Option<FetchRef>,
    pub now: Option<NowFn>,
    pub id: Option<IdFn>,
    pub sleep: Option<SleepFn>,
}

fn json(body: &Value, status: u16, headers: &[(&str, String)]) -> HttpResponse {
    let mut response = HttpResponse::new(status, js::json_stringify(body))
        .header("Content-Type", "application/json; charset=utf-8");
    for (name, value) in headers {
        response.headers.set(name, value);
    }
    response
}

fn fail(error: &str, status: u16, headers: &[(&str, String)]) -> HttpResponse {
    json(&json!({ "ok": false, "error": error }), status, headers)
}

fn short_id() -> String {
    random_uuid().replace('-', "").chars().take(8).collect()
}

fn new_id(deps: &Deps) -> String {
    deps.id.as_ref().map_or_else(short_id, |id| id())
}

static JSON_TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)^application/json\b").expect("regex"));

/// Whether the request says its body is JSON.
fn is_json(request: &HttpRequest) -> bool {
    JSON_TYPE_RE.is_match(&request.headers.get("Content-Type").unwrap_or_default())
}

fn read_body(request: &HttpRequest) -> Option<String> {
    let declared = js::number_from_str(
        &request
            .headers
            .get("Content-Length")
            .unwrap_or_else(|| "0".to_owned()),
    );
    if declared > MAX_BODY_BYTES as f64 {
        return None;
    }
    let text = request.text();
    if text.len() > MAX_BODY_BYTES {
        None
    } else {
        Some(text)
    }
}

/// A games/<key>.json record as an object, or None when the text is not one.
fn record_of(text: &str) -> Option<Map<String, Value>> {
    // A broken file is replaced by the suggestion; the PR diff shows it.
    match js::json_parse(text) {
        Some(Value::Object(record)) => Some(record),
        _ => None,
    }
}

/// The file a suggestion writes: main's record with `fields`.
fn record_text(
    s: &Suggestion,
    record: &Map<String, Value>,
    fields: &StoredFields,
    at: &str,
) -> String {
    let title = match fields.get("title") {
        Some(title) if !title.is_null() => title.clone(),
        _ => match record.get("title") {
            Some(Value::String(title)) => Value::String(title.clone()),
            _ => Value::String(s.title.clone()),
        },
    };
    let mut out = Map::new();
    out.insert("key".to_owned(), Value::String(s.key.clone()));
    out.insert("title".to_owned(), title);
    out.insert("fields".to_owned(), Value::Object(fields.clone()));
    out.insert("updatedAt".to_owned(), Value::String(at.to_owned()));
    format!("{}\n", js::json_stringify_pretty(&Value::Object(out)))
}

/// '2026-11-16 12:30 UTC' for a pull request's log.
fn shown_time(iso: &str) -> String {
    format!("{} UTC", js::utf16_prefix(iso, 16).replacen('T', " ", 1))
}

/// main as the relay read it for this request.
struct MainState {
    sha: String,
    file: Option<RepoFile>,
    record: Map<String, Value>,
    fields: StoredFields,
}

/// What an open suggestion pull request suggests (`suggested`), and what it would suggest with the new suggestion
/// on top (`combined`).
struct UpdatePlan {
    suggested: StoredFields,
    combined: StoredFields,
}

/// What an open suggestion pull request suggests, and what it would suggest with `s` on top: the fields its
/// head's file changes against the commit it was made from (the merge base with main: so a value main gained
/// since is not taken back), laid onto main's current fields, then the new suggestion's fields (newest wins per
/// field).
async fn plan_update(
    repo: &RepoRef,
    pull: &OpenPull,
    path: &str,
    main: &MainState,
    s: &Suggestion,
) -> anyhow::Result<UpdatePlan> {
    let mut delta: MetadataFields = Map::new();
    let head = read_file(repo, path, &pull.head_sha).await?;
    let head_record = head.as_ref().and_then(|head| record_of(&head.text));
    if let Some(head_record) = head_record {
        let from = merge_base(repo, &main.sha, &pull.head_sha).await?;
        let base_file = if from == main.sha {
            main.file.clone()
        } else {
            read_file(repo, path, &from).await?
        };
        let base_fields = match &base_file {
            Some(base_file) => stored_fields_of(record_of(&base_file.text).as_ref()),
            None => Map::new(),
        };
        let head_fields = stored_fields_of(Some(&head_record));
        for k in changed_fields(&base_fields, &head_fields) {
            let value = head_fields.get(&k).cloned().unwrap_or(Value::Null);
            delta.insert(k, value);
        }
    }
    // An unreadable head file suggests nothing: the new suggestion replaces it.
    let suggested = merge_fields(&main.fields, &delta);
    let combined = merge_fields(&suggested, &s.fields);
    Ok(UpdatePlan {
        suggested,
        combined,
    })
}

struct RebuildOptions<'a> {
    path: &'a str,
    main: &'a MainState,
    combined: StoredFields,
    s: &'a Suggestion,
    at: &'a str,
    message: &'a str,
}

/// Rebuilds a suggestion pull request on main's current head: one new commit with main's tree and the combined
/// record, whose parents are the branch's head as read and main's head, then the branch moved onto it in one step
/// (the pull request never shows an empty or half-written state, and never goes stale or conflicts: its merge
/// base is main's head, so it shows exactly the combined change), then the body: the table for the combined
/// change and the log with this suggestion added.
///
/// The move is a fast-forward, not a forced push: if another request moved the branch since it was read, GitHub
/// refuses it (422) and nothing is overwritten. The pull request is then read again and the combination redone
/// once on its new head; a second refusal (or a pull request closed meanwhile) is an error, and the caller
/// answers 502 so the client sends the suggestion again.
async fn rebuild_pull(
    repo: &RepoRef,
    pull: &OpenPull,
    opts: RebuildOptions<'_>,
) -> anyhow::Result<()> {
    let RebuildOptions {
        path,
        main,
        s,
        at,
        message,
        ..
    } = opts;
    let mut combined = opts.combined;
    let mut current = pull.clone();
    let base_tree = tree_of(repo, &main.sha).await?;
    let mut attempt = 1;
    loop {
        let commit = commit_file_on(
            repo,
            &CommitFileOnOptions {
                base_tree: base_tree.clone(),
                parents: if current.head_sha == main.sha {
                    vec![main.sha.clone()]
                } else {
                    vec![current.head_sha.clone(), main.sha.clone()]
                },
                path: path.to_owned(),
                text: record_text(s, &main.record, &combined, at),
                message: message.to_owned(),
            },
        )
        .await?;
        match fast_forward_suggest_branch(repo, &current.head_ref, &commit).await {
            Ok(()) => break,
            Err(e) => {
                if github_status(&e) != 422 || attempt >= 2 {
                    return Err(e);
                }
            }
        }
        // Another update moved the branch since it was read: combine with what it suggests now.
        let fresh = get_pull(repo, current.number).await?;
        let fresh = match fresh {
            Some(fresh) if fresh.open && fresh.pull.head_ref == current.head_ref => fresh.pull,
            _ => {
                return Err(
                    GitHubError::new("the suggestion pull request changed meanwhile", 409).into(),
                )
            }
        };
        current = fresh;
        let plan = plan_update(repo, &current, path, main, s).await?;
        if changed_fields(&main.fields, &plan.combined).is_empty() {
            return Err(
                GitHubError::new("the suggestion pull request changed meanwhile", 409).into(),
            );
        }
        // It has this suggestion already (the same one sent twice at once): nothing to write.
        if changed_fields(&plan.suggested, &plan.combined).is_empty() {
            return Ok(());
        }
        combined = plan.combined;
        attempt += 1;
    }
    let log = log_entries_of(&current.body);
    let updated = update_suggestion_pull(
        repo,
        &PullRef::from(&current),
        &PullPatch {
            body: Some(pr_body(&PrBodyOptions {
                key: s.key.clone(),
                title: s.title.clone(),
                before: main.fields.clone(),
                after: combined,
                suggestion: s.fields.clone(),
                app_version: s.app_version.clone(),
                is_new_file: main.file.is_none(),
                at: Some(shown_time(at)),
                earlier: Some(log.entries),
                earlier_trimmed: Some(log.trimmed),
            })),
            closed: false,
        },
    )
    .await;
    if let Err(e) = updated {
        // The branch has the combined change; only the description is behind.
        log_error(&format!("suggest: PR body not updated {e}"));
    }
    Ok(())
}

/// Closes a suggestion pull request the newest suggestion took back entirely, then notes why and deletes its
/// branch. Closed first: a close GitHub refuses is an error (502) and leaves the pull request exactly as it was,
/// with no note claiming it was closed.
async fn withdraw_pull(repo: &RepoRef, pull: &OpenPull) -> anyhow::Result<()> {
    let pull_ref = PullRef::from(pull);
    update_suggestion_pull(
        repo,
        &pull_ref,
        &PullPatch {
            body: None,
            closed: true,
        },
    )
    .await?;
    // Closed without the note, when it fails.
    let _ = comment_on_suggestion_pull(
        repo,
        &pull_ref,
        "Closed by the metadata relay: a newer suggestion for this game sets every field back to its current cloud value, so nothing is left to change.",
    )
    .await;
    // Left for the owner to delete, when it fails.
    let _ = delete_branch(repo, &pull.head_ref).await;
    Ok(())
}

/// The pull request a request just opened.
struct OurPull {
    number: i64,
    head_ref: String,
    author: String,
}

struct FoldOptions<'a> {
    path: &'a str,
    main: &'a MainState,
    s: &'a Suggestion,
    at: &'a str,
    message: &'a str,
}

/// After opening `ours`: when another open suggestion pull request for the same game has a lower number (opened
/// by a request at the same moment), this suggestion goes into that one and `ours` is closed and its branch
/// deleted. The pull request it went into, or None when `ours` stays (nothing earlier, or any step failed: `ours`
/// is a complete suggestion then). One page of the newest pull requests is enough: a race is seconds old.
async fn fold_into_earlier(
    repo: &RepoRef,
    ours: &OurPull,
    where_: &PullWhere,
    opts: &FoldOptions<'_>,
) -> Option<OpenPull> {
    let folded: anyhow::Result<Option<OpenPull>> = async {
        // Number.MAX_SAFE_INTEGER
        let open = list_open_suggestions(repo, 9_007_199_254_740_991, Some(1), None, None).await?;
        // The earlier one may not have its label yet (its request adds it just after opening it): one opened under
        // the same login as ours is the relay's too, whether that is the app or a GITHUB_TOKEN's user.
        let with_author = PullWhere {
            author: Some(ours.author.clone()),
            ..where_.clone()
        };
        let Some(target) = suggestion_pulls_for(&open.pulls, &opts.s.key, &with_author)
            .into_iter()
            .find(|p| p.number < ours.number)
        else {
            return Ok(None);
        };
        let plan = plan_update(repo, &target, opts.path, opts.main, opts.s).await?;
        if changed_fields(&opts.main.fields, &plan.combined).is_empty() {
            return Ok(None);
        }
        if !changed_fields(&plan.suggested, &plan.combined).is_empty() {
            rebuild_pull(
                repo,
                &target,
                RebuildOptions {
                    path: opts.path,
                    main: opts.main,
                    combined: plan.combined,
                    s: opts.s,
                    at: opts.at,
                    message: opts.message,
                },
            )
            .await?;
        }
        let ours_ref = PullRef {
            number: ours.number,
            head_ref: ours.head_ref.clone(),
        };
        if let Err(e) = update_suggestion_pull(
            repo,
            &ours_ref,
            &PullPatch {
                body: None,
                closed: true,
            },
        )
        .await
        {
            // Both stay open; the owner closes the duplicate (the earlier one has this suggestion too).
            log_error(&format!("suggest: duplicate PR not closed {e}"));
            return Ok(Some(target));
        }
        // Closed without the note, when it fails.
        let _ = comment_on_suggestion_pull(
            repo,
            &ours_ref,
            &format!(
                "Combined into #{}, the open suggestion for the same game.",
                target.number
            ),
        )
        .await;
        // Left for the owner to delete, when it fails.
        let _ = delete_branch(repo, &ours.head_ref).await;
        Ok(Some(target))
    }
    .await;
    match folded {
        Ok(target) => target,
        Err(e) => {
            log_error(&format!("suggest: not combined {e}"));
            None
        }
    }
}

/// The answer for a full counter: "too many <what> (<scope>); try again later", with Retry-After.
fn too_many(what: &str, limit: &RateLimited) -> HttpResponse {
    fail(
        &format!("too many {what} ({}); try again later", limit.scope),
        429,
        &[("Retry-After", limit.retry_after.to_string())],
    )
}

/// The KV counters of one /suggest request, which is counted once.
struct SuggestCounters<'a> {
    kv: &'a dyn CounterStore,
    ip: &'a str,
    limits: RateLimitConfig,
    now: i64,
    counted: Cell<bool>,
}

impl SuggestCounters<'_> {
    async fn turned_away(&self) {
        if self.counted.replace(true) {
            return;
        }
        if let Err(e) =
            count_turned_away(self.kv, self.ip, &self.limits, Some(self.now), None, None).await
        {
            log_error(&format!("rate-limit store failed {e}"));
        }
    }
}

/// The answer that names a pull request: `{ ok: true, pr: { number, url }, updated? }`.
fn pr_answer(number: i64, url: &str, updated: Option<bool>) -> HttpResponse {
    let mut body = Map::new();
    body.insert("ok".to_owned(), Value::Bool(true));
    body.insert("pr".to_owned(), json!({ "number": number, "url": url }));
    if let Some(updated) = updated {
        body.insert("updated".to_owned(), Value::Bool(updated));
    }
    json(&Value::Object(body), 200, &[])
}

/// `deps`: the runtime's fetch, clock and ids when None.
pub async fn handle_suggest(
    request: &HttpRequest,
    env: &Env,
    deps: Option<&Deps>,
) -> anyhow::Result<HttpResponse> {
    let no_deps = Deps::default();
    let deps = deps.unwrap_or(&no_deps);
    if !has_github_auth(env) {
        return Ok(fail(
            "relay is not configured (GITHUB_APP_ID / GITHUB_APP_PRIVATE_KEY missing)",
            503,
            &[],
        ));
    }
    let Some(kv) = env.rate_limit.as_deref() else {
        return Ok(fail(
            "relay is not configured (RATE_LIMIT KV missing)",
            503,
            &[],
        ));
    };
    if !is_json(request) {
        return Ok(fail("Content-Type must be application/json", 415, &[]));
    }

    let Some(text) = read_body(request) else {
        return Ok(fail("request is larger than 64 KB", 413, &[]));
    };
    let s = match validate_suggestion(&text) {
        Ok(s) => s,
        Err(error) => return Ok(fail(&error, 400, &[])),
    };

    // Every request that gets this far is counted once, by its outcome: as a suggestion when it is about to
    // become a pull request, else as a request turned away (ratelimit.rs). Counting all of them as suggestions
    // made one that changes nothing, or that arrives while too many wait for review, cost the sender one of the
    // hour's suggestions; counting none of those would make the GitHub calls below free to repeat without end.
    let ip = request
        .headers
        .get("CF-Connecting-IP")
        .unwrap_or_else(|| "unknown".to_owned());
    let limits = rate_limit_config(&env.rate_limit_env(), None);
    let now = now_or_default(deps.now.as_ref());
    let counters = SuggestCounters {
        kv,
        ip: &ip,
        limits,
        now,
        counted: Cell::new(false),
    };
    if let RateLimitResult::Limited(limit) =
        peek_rate_limit(kv, &ip, &s.client_id, &limits, Some(now), None).await?
    {
        return Ok(too_many("suggestions", &limit));
    }

    let owner = set(&env.repo_owner).unwrap_or("jeremybris").to_owned();
    let repo_name = set(&env.repo_name).unwrap_or("PlayOut-metadata").to_owned();
    let token = match github_token(env, &owner, &repo_name, deps, None).await {
        Ok(token) => token,
        Err(e) => {
            // Never the key or a token: PrivateKeyError and GitHubError messages carry neither.
            log_error(&format!("GitHub sign-in failed {e}"));
            counters.turned_away().await;
            if e.is::<PrivateKeyError>() {
                return Ok(fail("relay is not configured (GitHub App key)", 503, &[]));
            }
            // A reinstalled app has a new installation id, a revoked one no token: look both up afresh next time.
            if matches!(github_status(&e), 401 | 404) {
                clear_app_token_cache();
            }
            return Ok(fail(
                "relay cannot reach the metadata repository (GitHub App)",
                502,
                &[],
            ));
        }
    };
    let repo = RepoRef {
        owner: owner.clone(),
        repo: repo_name.clone(),
        token,
        fetch: deps.fetch.clone(),
    };
    let base = set(&env.base_branch).unwrap_or("main").to_owned();
    let where_ = PullWhere {
        owner,
        repo: repo_name,
        base: base.clone(),
        author: None,
    };
    let path = format!("games/{}.json", s.key);
    let branch = format!("suggest/{}-{}", s.key, new_id(deps));
    let at = js::to_iso_string(now)?;
    let message = format!("Suggestion: {} ({})", plain_text(&s.title, None), s.key);
    let branch_created = Cell::new(false);

    let outcome: anyhow::Result<HttpResponse> = async {
        // At most one open suggestion per game: a later one for the same game updates that pull request instead
        // of opening another (two pull requests creating the same new file conflict as soon as one is merged).
        let cap = max_open_suggestions(env);
        // Paging goes on past the cap until this game's pull request is seen (within MAX_PULL_PAGES): an update is
        // accepted over the cap, and an older one may sit behind the newest pull requests.
        let of_this_game = |p: &OpenPull| {
            !suggestion_pulls_for(std::slice::from_ref(p), &s.key, &where_).is_empty()
        };
        let open =
            list_open_suggestions(&repo, cap, Some(MAX_PULL_PAGES), Some(&of_this_game), None)
                .await?;
        let existing = suggestion_pulls_for(&open.pulls, &s.key, &where_)
            .into_iter()
            .next();
        // Spam that gets past the rate limits cannot pile up without limit: past the cap, nothing new until the
        // owner has gone through the open ones (an update adds no pull request).
        if existing.is_none() && open.count >= cap {
            counters.turned_away().await;
            return Ok(fail(
                "too many suggestions wait for review; try again later",
                429,
                &[("Retry-After", BACKLOG_RETRY_AFTER.to_string())],
            ));
        }
        let base_sha = branch_sha(&repo, &base).await?;
        let current = read_file(&repo, &path, &base).await?;
        let record = current
            .as_ref()
            .and_then(|current| record_of(&current.text))
            .unwrap_or_default();
        let fields = stored_fields_of(Some(&record));
        let main = MainState {
            sha: base_sha.clone(),
            file: current.clone(),
            record,
            fields,
        };
        let before = &main.fields;

        if let Some(existing) = existing {
            let plan = plan_update(&repo, &existing, &path, &main, &s).await?;
            if changed_fields(before, &plan.combined).is_empty() {
                // The newest suggestion takes everything back to the cloud value: nothing is left to suggest.
                counters.turned_away().await;
                withdraw_pull(&repo, &existing).await?;
                return Ok(fail(
                    "the suggestion matches the cloud record already",
                    409,
                    &[],
                ));
            }
            if changed_fields(&plan.suggested, &plan.combined).is_empty() {
                // The pull request suggests exactly this already (a suggestion sent again): nothing to write.
                counters.turned_away().await;
                return Ok(pr_answer(existing.number, &existing.url, Some(true)));
            }
            counters.counted.set(true);
            let limit = take_rate_limit(kv, &ip, &s.client_id, &limits, Some(now), None).await?;
            if let RateLimitResult::Limited(limit) = limit {
                return Ok(too_many("suggestions", &limit));
            }
            rebuild_pull(
                &repo,
                &existing,
                RebuildOptions {
                    path: &path,
                    main: &main,
                    combined: plan.combined,
                    s: &s,
                    at: &at,
                    message: &message,
                },
            )
            .await?;
            return Ok(pr_answer(existing.number, &existing.url, Some(true)));
        }

        let after = merge_fields(before, &s.fields);
        if changed_fields(before, &after).is_empty() {
            counters.turned_away().await;
            return Ok(fail(
                "the suggestion matches the cloud record already",
                409,
                &[],
            ));
        }
        // A real suggestion: only now does it take one of the hour's (checked again: others arrived meanwhile).
        counters.counted.set(true);
        let limit = take_rate_limit(kv, &ip, &s.client_id, &limits, Some(now), None).await?;
        if let RateLimitResult::Limited(limit) = limit {
            return Ok(too_many("suggestions", &limit));
        }

        create_branch(&repo, &branch, &base_sha).await?;
        branch_created.set(true);
        write_file(
            &repo,
            &WriteFileOptions {
                path: path.clone(),
                branch: branch.clone(),
                text: record_text(&s, &main.record, &after, &at),
                message: message.clone(),
                sha: current.as_ref().map(|current| current.sha.clone()),
            },
        )
        .await?;
        let pr = open_pull_request(
            &repo,
            &OpenPullRequestOptions {
                title: format!("Suggestion: {}", plain_text(&s.title, None)),
                head: branch.clone(),
                base: base.clone(),
                body: pr_body(&PrBodyOptions {
                    key: s.key.clone(),
                    title: s.title.clone(),
                    before: before.clone(),
                    after,
                    suggestion: s.fields.clone(),
                    app_version: s.app_version.clone(),
                    is_new_file: current.is_none(),
                    at: Some(shown_time(&at)),
                    earlier: None,
                    earlier_trimmed: None,
                }),
            },
        )
        .await?;
        // The pull request stands from here on: nothing below may delete its branch.
        branch_created.set(false);
        // The PR stands without its label, when this fails.
        let _ = add_labels(&repo, pr.number, &["suggestion".to_owned()]).await;
        // Two suggestions for one game sent at the same moment both found no pull request and opened one each:
        // the later one (higher number) folds itself into the earliest and closes, so they end as one.
        let ours = OurPull {
            number: pr.number,
            head_ref: branch.clone(),
            author: pr.author.clone(),
        };
        let into = fold_into_earlier(
            &repo,
            &ours,
            &where_,
            &FoldOptions {
                path: &path,
                main: &main,
                s: &s,
                at: &at,
                message: &message,
            },
        )
        .await;
        if let Some(into) = into {
            return Ok(pr_answer(into.number, &into.url, Some(true)));
        }
        Ok(pr_answer(pr.number, &pr.url, None))
    }
    .await;

    match outcome {
        Ok(response) => Ok(response),
        Err(e) => {
            counters.turned_away().await;
            if branch_created.get() {
                // Left for the owner to delete, when it fails.
                let _ = delete_branch(&repo, &branch).await;
            }
            let status = github_status(&e);
            // A cached installation token GitHub no longer takes (app reinstalled, key rotated): sign in afresh
            // next time.
            if status == 401 && uses_app(env) {
                clear_app_token_cache();
            }
            log_error(&format!("suggest failed {e}"));
            Ok(fail(
                if status == 401 || status == 403 {
                    "relay cannot reach the metadata repository (token)"
                } else {
                    "GitHub did not accept the suggestion; try again later"
                },
                502,
                &[],
            ))
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// POST /contribute: games for the PlayOut database

/// At most this many GitHub calls per /contribute request (Workers' free plan allows 50 subrequests per request;
/// the sign-in takes up to two more). A shard that would not fit is left for a later request (`later`).
pub const MAX_DB_GITHUB_CALLS: u32 = 44;
/// A shard needs at least this many calls: one read and one write.
const CALLS_PER_SHARD: u32 = 2;
/// Retry-After (seconds) with games left for later after GitHub failed or the call budget ran out.
pub const DB_LATER_RETRY_AFTER: i64 = 60;
/// Retry-After (seconds) when the DB_LIMITS Durable Object did not answer.
const DB_LIMITS_RETRY_AFTER: i64 = 300;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct CallBudgetError(String);

#[derive(Debug, thiserror::Error)]
#[error("rate limited")]
struct RateLimitedError {
    limit: RateLimited,
}

/// The database repository wrangler.toml names.
struct DbRepoNames {
    owner: String,
    repo: String,
    branch: String,
}

/// The database repository wrangler.toml names, or why the relay may not write it.
fn db_repo_of(env: &Env) -> Result<DbRepoNames, String> {
    let owner = env.db_repo_owner.as_deref().map(js::trim).unwrap_or("");
    let repo = env.db_repo_name.as_deref().map(js::trim).unwrap_or("");
    if owner.is_empty() || repo.is_empty() {
        return Err("relay is not configured (DB_REPO_OWNER / DB_REPO_NAME missing)".to_owned());
    }
    let branch = env
        .db_branch
        .as_deref()
        .map(js::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or("database");
    if assert_db_repo(&DbRepo {
        owner,
        repo,
        branch,
    })
    .is_err()
    {
        return Err(
            "relay is not configured (DB_REPO_* names a repository the relay may not write)"
                .to_owned(),
        );
    }
    Ok(DbRepoNames {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        branch: branch.to_owned(),
    })
}

/// The counters of one /contribute or /suggest-recomp request, which is counted once.
struct DbCounters {
    counters: DbLimits,
    counted: Cell<bool>,
}

impl DbCounters {
    /// `address_only`: an honest answer (listed already, suggested already) counts against the sender's address
    /// only, so it never fills the global counter of refusals that every sender shares.
    async fn turned_away(&self, address_only: bool) {
        if self.counted.replace(true) {
            return;
        }
        let counted = if address_only {
            self.counters.turned_away_address().await
        } else {
            self.counters.turned_away().await
        };
        if let Err(e) = counted {
            log_error(&format!("rate-limit store failed {e}"));
        }
    }
}

/// The fetch of one /contribute request: at most MAX_DB_GITHUB_CALLS calls go through.
struct BudgetFetch {
    base: FetchRef,
    calls: Rc<Cell<u32>>,
}

#[async_trait(?Send)]
impl Fetch for BudgetFetch {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        self.calls.set(self.calls.get() + 1);
        if self.calls.get() > MAX_DB_GITHUB_CALLS {
            return Err(CallBudgetError("call budget used up".to_owned()).into());
        }
        self.base.fetch(request).await
    }
}

/// `deps`: the runtime's fetch, clock and waits when None.
pub async fn handle_contribute(
    request: &HttpRequest,
    env: &Env,
    deps: Option<&Deps>,
) -> anyhow::Result<HttpResponse> {
    let no_deps = Deps::default();
    let deps = deps.unwrap_or(&no_deps);
    if !has_github_auth(env) {
        return Ok(fail(
            "relay is not configured (GITHUB_APP_ID / GITHUB_APP_PRIVATE_KEY missing)",
            503,
            &[],
        ));
    }
    let Some(db_limits) = env.db_limits.as_deref() else {
        return Ok(fail(
            "relay is not configured (DB_LIMITS Durable Object missing)",
            503,
            &[],
        ));
    };
    let db = match db_repo_of(env) {
        Ok(db) => db,
        Err(error) => return Ok(fail(&error, 503, &[])),
    };
    if !is_json(request) {
        return Ok(fail("Content-Type must be application/json", 415, &[]));
    }

    let Some(text) = read_body(request) else {
        return Ok(fail("request is larger than 64 KB", 413, &[]));
    };
    let c = match validate_contribution(&text) {
        Ok(c) => c,
        Err(error) => return Ok(fail(&error, 400, &[])),
    };
    let refused = serde_json::to_value(&c.refused)?;
    if c.rows.is_empty() {
        return Ok(json(
            &json!({ "ok": false, "error": "no game in the request can go in the database", "refused": refused }),
            400,
            &[],
        ));
    }

    // As with suggestions: a request is counted once, as a contribution when it is about to write a shard, else
    // as turned away. These counters are the database's own, with their own limits, in the DB_LIMITS Durable
    // Object: unlike KV it counts atomically, so requests sent at the same moment cannot all slip under a limit.
    let ip = request
        .headers
        .get("CF-Connecting-IP")
        .unwrap_or_else(|| "unknown".to_owned());
    let now = now_or_default(deps.now.as_ref());
    let counters = DbCounters {
        counters: db_limits_of(
            db_limits,
            &ip,
            &c.client_id,
            &db_rate_limit_config(&env.db_rate_limit_env()),
            now,
            None,
        ),
        counted: Cell::new(false),
    };
    let allowed = match counters.counters.peek().await {
        Ok(allowed) => allowed,
        Err(e) => {
            log_error(&format!("rate-limit store failed {e}"));
            return Ok(fail(
                "the rate limits cannot be checked; try again later",
                503,
                &[("Retry-After", DB_LIMITS_RETRY_AFTER.to_string())],
            ));
        }
    };
    if let RateLimitResult::Limited(limit) = allowed {
        return Ok(too_many("contributions", &limit));
    }

    // Contents only: the database takes commits, never pull requests.
    let permissions: AppPermissions =
        IndexMap::from([("contents".to_owned(), PermissionLevel::Write)]);
    let token = match github_token(env, &db.owner, &db.repo, deps, Some(permissions)).await {
        Ok(token) => token,
        Err(e) => {
            log_error(&format!("GitHub sign-in failed {e}"));
            counters.turned_away(false).await;
            if e.is::<PrivateKeyError>() {
                return Ok(fail("relay is not configured (GitHub App key)", 503, &[]));
            }
            if matches!(github_status(&e), 401 | 404) {
                clear_app_token_cache();
            }
            return Ok(fail(
                "relay cannot reach the PlayOut database (GitHub App)",
                502,
                &[],
            ));
        }
    };

    let calls = Rc::new(Cell::new(0u32));
    let budget_fetch: FetchRef = Rc::new(BudgetFetch {
        base: fetch_or_default(deps.fetch.as_ref()),
        calls: Rc::clone(&calls),
    });
    let db_ref = DbRepoRef {
        owner: db.owner,
        repo: db.repo,
        branch: db.branch,
        token,
        fetch: Some(budget_fetch),
        sleep: deps.sleep.clone(),
        random: None,
    };
    let counters_ref = &counters;
    let take_once = || -> BeforeWrite<'_> {
        Box::new(move |_added: &[String]| {
            Box::pin(async move {
                if counters_ref.counted.replace(true) {
                    return Ok(());
                }
                match counters_ref.counters.take().await? {
                    RateLimitResult::Ok => Ok(()),
                    RateLimitResult::Limited(limit) => Err(RateLimitedError { limit }.into()),
                }
            })
        })
    };

    let mut added: Vec<String> = Vec::new();
    let mut present: Vec<String> = Vec::new();
    let mut later: Vec<String> = Vec::new();
    let mut failure: Option<anyhow::Error> = None;
    for (path, rows) in group_by_shard(&c.rows, game_db_shard_path) {
        if failure.is_some() || calls.get() + CALLS_PER_SHARD > MAX_DB_GITHUB_CALLS {
            later.extend(rows.iter().map(|r| r.key.clone()));
            continue;
        }
        match append_rows(
            &db_ref,
            &path,
            &rows,
            AppendOptions {
                before_write: Some(take_once()),
            },
        )
        .await
        {
            Ok(r) => {
                added.extend(r.added);
                present.extend(r.present);
            }
            Err(e) => {
                failure = Some(e);
                later.extend(rows.iter().map(|r| r.key.clone()));
            }
        }
    }

    let rate_limited = failure
        .as_ref()
        .and_then(|e| e.downcast_ref::<RateLimitedError>())
        .map(|e| e.limit.clone());
    if let Some(failure) = &failure {
        let status = github_status(failure);
        if status == 401 && uses_app(env) {
            clear_app_token_cache();
        }
        if rate_limited.is_none() && !failure.is::<CallBudgetError>() {
            log_error(&format!("contribute failed {failure}"));
        }
    }
    // Nothing done at all: the request failed as a whole.
    if let (Some(failure), true, true) = (&failure, added.is_empty(), present.is_empty()) {
        if let Some(limit) = &rate_limited {
            return Ok(too_many("contributions", limit));
        }
        counters.turned_away(false).await;
        let status = github_status(failure);
        return Ok(fail(
            if status == 401 || status == 403 {
                "relay cannot reach the PlayOut database (token)"
            } else {
                "GitHub did not accept the games; try again later"
            },
            502,
            &[],
        ));
    }
    // Every game was in the database already: turned away, it took none of the hour's contributions.
    if added.is_empty() {
        counters.turned_away(false).await;
    }
    // Games left for later are the sender's to send again (PlayOut keeps them queued). When a rate limit stopped
    // the request part way, Retry-After says when that limit opens again; after a GitHub failure, a short wait.
    let retry_after = match &rate_limited {
        Some(limit) => Some(limit.retry_after),
        None if !later.is_empty() => Some(DB_LATER_RETRY_AFTER),
        None => None,
    };
    let headers: Vec<(&str, String)> = retry_after
        .map(|seconds| ("Retry-After", seconds.to_string()))
        .into_iter()
        .collect();
    Ok(json(
        &json!({ "ok": true, "added": added, "present": present, "refused": refused, "later": later }),
        200,
        &headers,
    ))
}

// ---------------------------------------------------------------------------------------------------------------
// POST /suggest-recomp: a recompilation added in PlayOut's Recompilations browser

/// The label of a recompilation suggestion's pull request (PlayOut's owner screens list 'suggestion' only).
pub const RECOMP_SUGGESTION_LABEL: &str = "recomp-suggestion";

/// The file name (without .json) of a recompilation's record: "<owner>__<repo>" in lower case. GitHub owners
/// cannot hold '_', so it splits one way only; the metadata repository's validate.mjs recompFileKey is the same.
pub fn recomp_file_key(full_name: &str) -> String {
    full_name.replacen('/', "__", 1).to_lowercase()
}

static RECOMP_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]{1,32}$").expect("regex"));
static RECOMP_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,200}$").expect("regex"));

/// The open pull requests the relay opened for one recompilation file: head suggest/recomp/<file>-<id> here.
fn recomp_pulls_for(pulls: &[OpenPull], file: &str, where_: &PullWhere) -> Vec<OpenPull> {
    let prefix = format!("suggest/recomp/{file}-");
    let repo = format!("{}/{}", where_.owner, where_.repo).to_lowercase();
    let mut out: Vec<OpenPull> = pulls
        .iter()
        .filter(|p| {
            p.head_ref
                .strip_prefix(&prefix)
                .is_some_and(|id| RECOMP_ID_RE.is_match(id))
                && p.head_repo.to_lowercase() == repo
                && p.base_ref == where_.base
        })
        .cloned()
        .collect();
    out.sort_by_key(|p| p.number);
    out
}

/// `deps`: the runtime's fetch, clock and ids when None.
pub async fn handle_suggest_recomp(
    request: &HttpRequest,
    env: &Env,
    deps: Option<&Deps>,
) -> anyhow::Result<HttpResponse> {
    let no_deps = Deps::default();
    let deps = deps.unwrap_or(&no_deps);
    if !has_github_auth(env) {
        return Ok(fail(
            "relay is not configured (GITHUB_APP_ID / GITHUB_APP_PRIVATE_KEY missing)",
            503,
            &[],
        ));
    }
    let Some(db_limits) = env.db_limits.as_deref() else {
        return Ok(fail(
            "relay is not configured (DB_LIMITS Durable Object missing)",
            503,
            &[],
        ));
    };
    if !is_json(request) {
        return Ok(fail("Content-Type must be application/json", 415, &[]));
    }
    let Some(text) = read_body(request) else {
        return Ok(fail("request is larger than 64 KB", 413, &[]));
    };
    let s = match validate_recomp_suggestion(&text) {
        Ok(s) => s,
        Err(error) => return Ok(fail(&error, 400, &[])),
    };

    // Counted once, by outcome, as /suggest and /contribute are: read before GitHub is asked anything, turned away
    // on every refusal after that, taken only right before the branch is created.
    let ip = request
        .headers
        .get("CF-Connecting-IP")
        .unwrap_or_else(|| "unknown".to_owned());
    let now = now_or_default(deps.now.as_ref());
    let counters = DbCounters {
        counters: db_limits_of(
            db_limits,
            &ip,
            &s.client_id,
            &recomp_rate_limit_config(&env.recomp_rate_limit_env()),
            now,
            Some(RECOMP_LIMITER_NAME),
        ),
        counted: Cell::new(false),
    };
    let allowed = match counters.counters.peek().await {
        Ok(allowed) => allowed,
        Err(e) => {
            log_error(&format!("rate-limit store failed {e}"));
            return Ok(fail(
                "the rate limits cannot be checked; try again later",
                503,
                &[("Retry-After", DB_LIMITS_RETRY_AFTER.to_string())],
            ));
        }
    };
    if let RateLimitResult::Limited(limit) = allowed {
        return Ok(too_many("recompilation suggestions", &limit));
    }

    let owner = set(&env.repo_owner).unwrap_or("jeremybris").to_owned();
    let repo_name = set(&env.repo_name).unwrap_or("PlayOut-metadata").to_owned();
    let token = match github_token(env, &owner, &repo_name, deps, None).await {
        Ok(token) => token,
        Err(e) => {
            log_error(&format!("GitHub sign-in failed {e}"));
            counters.turned_away(false).await;
            if e.is::<PrivateKeyError>() {
                return Ok(fail("relay is not configured (GitHub App key)", 503, &[]));
            }
            if matches!(github_status(&e), 401 | 404) {
                clear_app_token_cache();
            }
            return Ok(fail(
                "relay cannot reach the metadata repository (GitHub App)",
                502,
                &[],
            ));
        }
    };
    let repo = RepoRef {
        owner: owner.clone(),
        repo: repo_name.clone(),
        token: token.clone(),
        fetch: deps.fetch.clone(),
    };
    // The recompilation's own repository, read only (the same installation token: GitHub lets it read public
    // repositories; when it cannot, the request fails with 502 rather than reading without signing in).
    let target = RepoRef {
        owner: js::encode_uri_component(&s.owner),
        repo: js::encode_uri_component(&s.repo),
        token,
        fetch: deps.fetch.clone(),
    };
    let base = set(&env.base_branch).unwrap_or("main").to_owned();
    let where_ = PullWhere {
        owner,
        repo: repo_name,
        base: base.clone(),
        author: None,
    };
    let branch = std::cell::RefCell::new(String::new());
    let branch_created = Cell::new(false);

    let outcome: anyhow::Result<HttpResponse> = async {
        let info = get_repo_info(&target).await?;
        let info = match info {
            Some(info)
                if !info.private && !info.disabled && {
                    // /^[^/]+\/[^/]+$/
                    let parts: Vec<&str> = info.full_name.split('/').collect();
                    parts.len() == 2 && parts.iter().all(|part| !part.is_empty())
                } =>
            {
                info
            }
            _ => {
                counters.turned_away(false).await;
                return Ok(fail(
                    "the repository was not found, is private or is disabled",
                    400,
                    &[],
                ));
            }
        };
        let full_name = info.full_name.clone();
        let releases = list_releases(&target).await?;
        if !releases.iter().any(|r| !r.draft && r.assets > 0) {
            counters.turned_away(false).await;
            return Ok(fail(
                "the repository has no release with a download",
                400,
                &[],
            ));
        }
        let file = recomp_file_key(&full_name);
        let path = format!("recomps/{file}.json");
        if !RECOMP_FILE_RE.is_match(&file)
            || file.ends_with(".lock")
            || file.ends_with('.')
            || file.contains("..")
        {
            counters.turned_away(false).await;
            return Ok(fail("the repository name cannot be stored", 400, &[]));
        }
        if read_file(&repo, &path, &base).await?.is_some() {
            counters.turned_away(true).await;
            return Ok(fail("PlayOut lists this recompilation already", 409, &[]));
        }
        let cap = max_open_recomp_suggestions(env);
        let of_this =
            |p: &OpenPull| !recomp_pulls_for(std::slice::from_ref(p), &file, &where_).is_empty();
        let open = list_open_suggestions(
            &repo,
            cap,
            Some(MAX_PULL_PAGES),
            Some(&of_this),
            Some(&is_recomp_suggestion),
        )
        .await?;
        if let Some(existing) = recomp_pulls_for(&open.pulls, &file, &where_)
            .into_iter()
            .next()
        {
            // Suggested already (by anyone): nothing to write.
            counters.turned_away(true).await;
            return Ok(pr_answer(existing.number, &existing.url, Some(false)));
        }
        if open.count >= cap {
            counters.turned_away(false).await;
            return Ok(fail(
                "too many suggestions wait for review; try again later",
                429,
                &[("Retry-After", BACKLOG_RETRY_AFTER.to_string())],
            ));
        }
        counters.counted.set(true);
        if let RateLimitResult::Limited(limit) = counters.counters.take().await? {
            return Ok(too_many("recompilation suggestions", &limit));
        }

        let base_sha = branch_sha(&repo, &base).await?;
        let at = js::to_iso_string(now)?;
        let mut record = Map::new();
        record.insert(
            "id".to_owned(),
            Value::String(format!("github:{}", full_name.to_lowercase())),
        );
        record.insert("repo".to_owned(), Value::String(full_name.clone()));
        record.insert(
            "repoUrl".to_owned(),
            Value::String(format!("https://github.com/{full_name}")),
        );
        record.insert("game".to_owned(), Value::String(s.game.clone()));
        record.insert("systemId".to_owned(), Value::String(s.system_id.clone()));
        if !s.blurb.is_empty() {
            record.insert("blurb".to_owned(), Value::String(s.blurb.clone()));
        }
        record.insert("addedAt".to_owned(), Value::String(at.clone()));
        record.insert("updatedAt".to_owned(), Value::String(at.clone()));
        let new_branch = format!("suggest/recomp/{file}-{}", new_id(deps));
        branch.replace(new_branch.clone());
        create_branch(&repo, &new_branch, &base_sha).await?;
        branch_created.set(true);
        let title = format!(
            "Recompilation: {} ({})",
            plain_text(&s.game, None),
            plain_text(&full_name, None)
        );
        write_file(
            &repo,
            &WriteFileOptions {
                path: path.clone(),
                branch: new_branch.clone(),
                text: format!("{}\n", js::json_stringify_pretty(&Value::Object(record))),
                message: title.clone(),
                sha: None,
            },
        )
        .await?;
        let pr = open_pull_request(
            &repo,
            &OpenPullRequestOptions {
                title,
                head: new_branch,
                base: base.clone(),
                body: recomp_pr_body(&RecompPrBodyOptions {
                    repo: full_name,
                    path,
                    game: s.game.clone(),
                    system_id: s.system_id.clone(),
                    blurb: s.blurb.clone(),
                    archived: info.archived,
                    fork: info.fork,
                    app_version: s.app_version.clone(),
                    at: shown_time(&at),
                }),
            },
        )
        .await?;
        branch_created.set(false);
        // The PR stands without its label, when this fails (the repository's check knows it by its branch).
        let _ = add_labels(&repo, pr.number, &[RECOMP_SUGGESTION_LABEL.to_owned()]).await;
        Ok(pr_answer(pr.number, &pr.url, None))
    }
    .await;

    match outcome {
        Ok(response) => Ok(response),
        Err(e) => {
            counters.turned_away(false).await;
            if branch_created.get() {
                // Left for the owner to delete, when it fails.
                let _ = delete_branch(&repo, &branch.borrow()).await;
            }
            // A branch name the relay may not write: the repository's name cannot be stored (sending it again
            // changes nothing).
            if let Some(refused) = e.downcast_ref::<RefNotAllowedError>() {
                log_error(&format!("suggest-recomp refused a branch {refused}"));
                return Ok(fail("the repository name cannot be stored", 400, &[]));
            }
            let status = github_status(&e);
            if status == 401 && uses_app(env) {
                clear_app_token_cache();
            }
            log_error(&format!("suggest-recomp failed {e}"));
            Ok(fail(
                if status == 401 || status == 403 {
                    "relay cannot read the repository or reach the metadata repository (token)"
                } else {
                    "GitHub did not accept the suggestion; try again later"
                },
                502,
                &[],
            ))
        }
    }
}

/// The relay: one request in, its answer out. `deps`: the runtime's own when None.
pub async fn handle(
    request: &HttpRequest,
    env: &Env,
    deps: Option<&Deps>,
) -> anyhow::Result<HttpResponse> {
    let url = url::Url::parse(&request.url)?;
    let post_only = || fail("method not allowed", 405, &[("Allow", "POST".to_owned())]);
    match url.path() {
        "/health" => {
            if request.method != "GET" && request.method != "HEAD" {
                return Ok(fail("method not allowed", 405, &[]));
            }
            Ok(json(&json!({ "ok": true }), 200, &[]))
        }
        "/suggest" => {
            if request.method != "POST" {
                return Ok(post_only());
            }
            handle_suggest(request, env, deps).await
        }
        "/contribute" => {
            if request.method != "POST" {
                return Ok(post_only());
            }
            handle_contribute(request, env, deps).await
        }
        "/suggest-recomp" => {
            if request.method != "POST" {
                return Ok(post_only());
            }
            handle_suggest_recomp(request, env, deps).await
        }
        _ => Ok(fail("not found", 404, &[])),
    }
}
