//! The only code that writes to the PlayOut database: the `database` branch of jeremybris/PlayOut-metadata.
//!
//! The metadata repository's `main` only the owner changes (github.rs writes nothing but `suggest/` branches,
//! which become pull requests the owner approves). The database is a branch of its own in the same repository and
//! takes new games straight on it: append only. A shard gets rows for keys it does not hold yet; a row that is
//! there, valid or not, is never changed or removed. Everything here is refused, before GitHub is asked anything,
//! unless it names exactly that repository and exactly the `database` branch (DB_REPO; never `main`, never
//! `suggest/...`) and a shard path (data/<prefix>/<nn>.csv), whatever the caller passes. On GitHub's side the
//! main ruleset leaves out only the `database` branch, and a ruleset of its own blocks force pushes and deletions
//! there (SETUP.md, "PlayOut database"), so history cannot be rewritten either.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::LazyLock;

use futures::future::LocalBoxFuture;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use crate::database_format::{
    compare_keys, csv_cell, game_db_cell_of, parse_csv_records, GameDbColumn, GameDbRow,
    GAME_DB_COLUMNS,
};
use crate::github::{
    api_request, from_base64, github_status, refused, to_base64, GitHubError, RepoFile, API,
};
use crate::http::{fetch_or_default, FetchRef, HttpResponse};
use crate::js;
use crate::platform::{RandomFn, SleepFn};
use crate::summary::plain_text;

/// A repository and one of its branches, by name.
pub trait DbRepoNamed {
    fn owner(&self) -> &str;
    fn repo(&self) -> &str;
    fn branch(&self) -> &str;
}

/// A repository and branch written out (DB_REPO is the one the relay may write).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbRepo<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub branch: &'a str,
}

impl DbRepoNamed for DbRepo<'_> {
    fn owner(&self) -> &str {
        self.owner
    }
    fn repo(&self) -> &str {
        self.repo
    }
    fn branch(&self) -> &str {
        self.branch
    }
}

/// The one repository and branch the relay may write directly (the metadata repository's `database` branch,
/// never its `main`). wrangler.toml's DB_* variables must name these.
pub const DB_REPO: DbRepo<'static> = DbRepo {
    owner: "jeremybris",
    repo: "PlayOut-metadata",
    branch: "database",
};

/// The only files the relay may write in it: a shard of the database.
static SHARD_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^data/[a-z0-9]+/[0-9]{2}\.csv$").expect("regex"));

/// How often a write that lost a race with another commit (stale sha) is tried again after the first attempt.
pub const DB_WRITE_RETRIES: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DbWriteNotAllowedError(pub String);

#[derive(Clone)]
pub struct DbRepoRef {
    pub owner: String,
    pub repo: String,
    pub branch: String,
    pub token: String,
    /// Injected in tests; the runtime's fetch otherwise.
    pub fetch: Option<FetchRef>,
    /// Waits between retries (tests pass one that returns at once).
    pub sleep: Option<SleepFn>,
    /// A number in [0, 1) for the retry jitter (the runtime's random numbers otherwise).
    pub random: Option<RandomFn>,
}

impl DbRepoNamed for DbRepoRef {
    fn owner(&self) -> &str {
        &self.owner
    }
    fn repo(&self) -> &str {
        &self.repo
    }
    fn branch(&self) -> &str {
        &self.branch
    }
}

/// An error unless the reference names exactly the database repository and its `database` branch.
pub fn assert_db_repo(r: &dyn DbRepoNamed) -> Result<(), DbWriteNotAllowedError> {
    if r.owner() != DB_REPO.owner || r.repo() != DB_REPO.repo || r.branch() != DB_REPO.branch {
        return Err(DbWriteNotAllowedError(format!(
            "the relay only writes {}/{} on {} (refused: {}/{} on {})",
            DB_REPO.owner,
            DB_REPO.repo,
            DB_REPO.branch,
            r.owner(),
            r.repo(),
            r.branch()
        )));
    }
    Ok(())
}

/// Whether `path` is a shard of the database (data/<prefix>/<nn>.csv), the only kind of file the relay writes.
pub fn is_shard_path(path: &str) -> bool {
    SHARD_PATH_RE.is_match(path)
}

/// An error unless `path` is a shard of the database (data/<prefix>/<nn>.csv).
pub fn assert_shard_path(path: &str) -> Result<(), DbWriteNotAllowedError> {
    if !is_shard_path(path) {
        return Err(DbWriteNotAllowedError(format!(
            "the relay only writes data/<prefix>/<nn>.csv (refused: {path})"
        )));
    }
    Ok(())
}

async fn call(
    r: &DbRepoRef,
    method: &str,
    path: &str,
    body: Option<&Value>,
    accept: Option<&str>,
) -> anyhow::Result<HttpResponse> {
    let do_fetch = fetch_or_default(r.fetch.as_ref());
    let url = format!(
        "{API}/repos/{}/{}{path}",
        js::encode_uri_component(&r.owner),
        js::encode_uri_component(&r.repo)
    );
    let res = do_fetch
        .fetch(api_request(&url, method, &r.token, accept, body))
        .await?;
    if !res.ok() {
        return Err(refused("GitHub", method, path, &res).into());
    }
    Ok(res)
}

fn contents_path(path: &str) -> String {
    format!(
        "/contents/{}",
        path.split('/')
            .map(js::encode_uri_component)
            .collect::<Vec<_>>()
            .join("/")
    )
}

/// A shard's text and blob sha on the database branch; None when the file does not exist yet (nor does the
/// repository's data, which reads as an empty database). The contents API inlines files up to 1 MB only; a
/// bigger shard is read again as raw text.
pub async fn read_shard(r: &DbRepoRef, path: &str) -> anyhow::Result<Option<RepoFile>> {
    assert_db_repo(r)?;
    assert_shard_path(path)?;
    let at = format!(
        "{}?ref={}",
        contents_path(path),
        js::encode_uri_component(&r.branch)
    );
    let res = match call(r, "GET", &at, None, None).await {
        Ok(res) => res.json()?,
        Err(e) if github_status(&e) == 404 => return Ok(None),
        Err(e) => return Err(e),
    };
    let sha = match (res.get("sha"), res.get("type")) {
        (Some(Value::String(sha)), None) => sha.clone(),
        (Some(Value::String(sha)), Some(Value::String(kind))) if kind == "file" => sha.clone(),
        _ => {
            return Err(GitHubError::new(
                format!("GitHub returned {path} in an unexpected form"),
                502,
            )
            .into())
        }
    };
    if let (Some("base64"), Some(Value::String(content))) = (
        res.get("encoding").and_then(Value::as_str),
        res.get("content"),
    ) {
        return Ok(Some(RepoFile {
            text: from_base64(content)?,
            sha,
        }));
    }
    // Over 1 MB: the JSON has the sha but no content ("encoding": "none").
    let raw = call(r, "GET", &at, None, Some("application/vnd.github.raw")).await?;
    Ok(Some(RepoFile {
        text: raw.text(),
        sha,
    }))
}

/// A shard's new text, the keys added to it and the keys it held already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedShard {
    pub text: String,
    pub added: Vec<String>,
    pub present: Vec<String>,
}

/// A shard's text with the rows whose keys it lacks added: every existing record is kept (also one this version
/// cannot read, and columns a later version added), all sorted by key. With the standard header and valid rows
/// this is exactly `encode_game_db_csv` of all the rows. An error when the file has no key column (it is left as
/// it is).
pub fn merge_shard(text: Option<&str>, rows: &[GameDbRow]) -> Result<MergedShard, GitHubError> {
    let mut records = text.map(parse_csv_records).unwrap_or_default();
    let header: Vec<String> = if records.is_empty() {
        GAME_DB_COLUMNS.iter().map(|c| (*c).to_owned()).collect()
    } else {
        records.remove(0)
    };
    let Some(key_at) = header.iter().position(|name| js::trim(name) == "key") else {
        return Err(GitHubError::new("a database shard has no key column", 502));
    };
    let key_of = |cells: &[String]| cells.get(key_at).cloned().unwrap_or_default();
    let mut known: HashSet<String> = records.iter().map(|r| key_of(r)).collect();
    let mut added: Vec<String> = Vec::new();
    let mut present: Vec<String> = Vec::new();
    let mut lines: Vec<(String, Vec<String>)> = records
        .into_iter()
        .map(|cells| (key_of(&cells), cells))
        .collect();
    let columns: Vec<&str> = header.iter().map(|name| js::trim(name)).collect();
    for row in rows {
        if known.contains(&row.key) {
            present.push(row.key.clone());
            continue;
        }
        known.insert(row.key.clone());
        added.push(row.key.clone());
        lines.push((
            row.key.clone(),
            columns
                .iter()
                .map(|name| {
                    GameDbColumn::from_str(name)
                        .map(|c| game_db_cell_of(row, c))
                        .unwrap_or_default()
                })
                .collect(),
        ));
    }
    if let (true, Some(text)) = (added.is_empty(), text) {
        return Ok(MergedShard {
            text: text.to_owned(),
            added,
            present,
        });
    }
    // A stable sort: records with the same key (never written by the relay) keep their order.
    lines.sort_by(|a, b| compare_keys(&a.0, &b.0));
    let out: Vec<String> = std::iter::once(&header)
        .chain(lines.iter().map(|(_, cells)| cells))
        .map(|cells| {
            cells
                .iter()
                .map(|c| csv_cell(c))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    Ok(MergedShard {
        text: out.join("\n") + "\n",
        added,
        present,
    })
}

/// The commit message of an append: plain text, nothing a suggester chose.
pub fn append_message(count: usize) -> String {
    plain_text(
        &format!(
            "Add {count} game{} from PlayOut",
            if count == 1 { "" } else { "s" }
        ),
        None,
    )
}

/// Called before each write, with the keys about to be added.
pub type BeforeWrite<'a> = Box<dyn Fn(&[String]) -> LocalBoxFuture<'a, anyhow::Result<()>> + 'a>;

#[derive(Default)]
pub struct AppendOptions<'a> {
    /// Called before each write (with the rows about to be added); an error stops the append and is passed on.
    /// The relay counts a contribution against its rate limits here, once, so a request that adds nothing costs
    /// none.
    pub before_write: Option<BeforeWrite<'a>>,
}

/// The keys an append added and the keys the shard held already.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppendResult {
    pub added: Vec<String>,
    pub present: Vec<String>,
}

/// Appends the rows whose keys the shard lacks, on the database branch, and says which were added and which it
/// had already. Rows must have been checked (`game_db_row_problem`) and belong to this shard. A write that lost a
/// race with another commit (GitHub's 409, or 422 for a stale or missing sha) reads the shard again and tries
/// again, up to DB_WRITE_RETRIES times, after a short jittered wait.
pub async fn append_rows(
    r: &DbRepoRef,
    shard_path: &str,
    rows: &[GameDbRow],
    opts: AppendOptions<'_>,
) -> anyhow::Result<AppendResult> {
    assert_db_repo(r)?;
    assert_shard_path(shard_path)?;
    let mut attempt: u32 = 0;
    loop {
        let current = read_shard(r, shard_path).await?;
        let merged = merge_shard(current.as_ref().map(|c| c.text.as_str()), rows)?;
        if merged.added.is_empty() {
            return Ok(AppendResult {
                added: Vec::new(),
                present: merged.present,
            });
        }
        if let Some(before_write) = &opts.before_write {
            before_write(&merged.added).await?;
        }
        let mut body = Map::new();
        body.insert(
            "message".to_owned(),
            Value::String(append_message(merged.added.len())),
        );
        body.insert("content".to_owned(), Value::String(to_base64(&merged.text)));
        // Always named: the contents API writes the default branch when it is missing.
        body.insert("branch".to_owned(), Value::String(r.branch.clone()));
        if let Some(current) = &current {
            body.insert("sha".to_owned(), Value::String(current.sha.clone()));
        }
        match call(
            r,
            "PUT",
            &contents_path(shard_path),
            Some(&Value::Object(body)),
            None,
        )
        .await
        {
            Ok(_) => {
                return Ok(AppendResult {
                    added: merged.added,
                    present: merged.present,
                })
            }
            Err(e) => {
                let stale = matches!(github_status(&e), 409 | 422);
                if !stale || attempt >= DB_WRITE_RETRIES {
                    return Err(e);
                }
                let random = r
                    .random
                    .as_ref()
                    .map_or_else(crate::platform::random, |f| f());
                let wait = js::math_round(150.0 * f64::from(2u32.pow(attempt)) * (0.5 + random));
                match &r.sleep {
                    Some(sleep) => sleep(wait as u64).await,
                    None => crate::platform::sleep(wait as u64).await,
                }
            }
        }
        attempt += 1;
    }
}

/// Rows ready for the database, grouped by the shard each key lives in (shards in path order).
pub fn group_by_shard(
    rows: &[GameDbRow],
    shard_of: impl Fn(&str) -> String,
) -> Vec<(String, Vec<GameDbRow>)> {
    let mut groups: IndexMap<String, Vec<GameDbRow>> = IndexMap::new();
    for row in rows {
        groups
            .entry(shard_of(&row.key))
            .or_default()
            .push(row.clone());
    }
    let mut out: Vec<(String, Vec<GameDbRow>)> = groups.into_iter().collect();
    out.sort_by(|a, b| compare_keys(&a.0, &b.0));
    out
}
