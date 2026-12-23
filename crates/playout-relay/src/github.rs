//! The few GitHub REST calls the relay makes, with the GitHub App's installation token (appauth.rs).
//!
//! Every write (create / move / delete a branch, commit a file) is confined to branches under `suggest/`: the
//! relay never writes `main` or any other ref, whatever its caller passes, and it changes, comments on or closes
//! only pull requests whose head is a suggest/ branch. The repository's rulesets enforce the same on GitHub's
//! side (SETUP.md), so a bug here or a leaked token still cannot reach `main`. (`commit_file_on` creates a commit
//! object on no branch; only `fast_forward_suggest_branch` puts it on one.)

use std::sync::LazyLock;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::http::{fetch_or_default, FetchRef, HttpRequest, HttpResponse};
use crate::js;

#[derive(Clone)]
pub struct RepoRef {
    pub owner: String,
    pub repo: String,
    pub token: String,
    /// Injected in tests; the runtime's fetch otherwise.
    pub fetch: Option<FetchRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct GitHubError {
    pub message: String,
    pub status: u16,
}

impl GitHubError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self {
            message: message.into(),
            status,
        }
    }
}

/// The status of a GitHubError, 0 for any other error (`e instanceof GitHubError ? e.status : 0`).
pub fn github_status(e: &anyhow::Error) -> u16 {
    e.downcast_ref::<GitHubError>().map_or(0, |e| e.status)
}

pub(crate) const API: &str = "https://api.github.com";

/// A call to GitHub's API as the relay makes every one: the token, the API version, a JSON body when there is
/// one.
pub(crate) fn api_request(
    url: &str,
    method: &str,
    token: &str,
    accept: Option<&str>,
    body: Option<&Value>,
) -> HttpRequest {
    let mut request = HttpRequest::new(method, url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", accept.unwrap_or("application/vnd.github+json"))
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "PlayOut-metadata-relay");
    if let Some(body) = body {
        request = request
            .header("Content-Type", "application/json")
            .body(js::json_stringify(body));
    }
    request
}

/// The `message` of GitHub's error body ('' without one, or without a JSON body).
pub(crate) fn error_detail(res: &HttpResponse) -> String {
    match res.json() {
        Ok(Value::Object(body)) => match body.get("message") {
            None | Some(Value::Null) => String::new(),
            Some(message) => js::string_of(message),
        },
        _ => String::new(),
    }
}

/// The error of a call GitHub refused: "<what> <method> <path>: <status> <detail>".
pub(crate) fn refused(what: &str, method: &str, path: &str, res: &HttpResponse) -> GitHubError {
    let message = format!(
        "{what} {method} {path}: {} {}",
        res.status,
        error_detail(res)
    );
    GitHubError::new(js::trim(&message), res.status)
}

/// One call on the repository; the answer's JSON (null for 204, which has none).
async fn gh(r: &RepoRef, method: &str, path: &str, body: Option<Value>) -> anyhow::Result<Value> {
    let do_fetch = fetch_or_default(r.fetch.as_ref());
    let url = format!("{API}/repos/{}/{}{path}", r.owner, r.repo);
    let res = do_fetch
        .fetch(api_request(&url, method, &r.token, None, body.as_ref()))
        .await?;
    if !res.ok() {
        return Err(refused("GitHub", method, path, &res).into());
    }
    if res.status == 204 {
        return Ok(Value::Null);
    }
    res.json()
}

/// UTF-8 text to base64 (GitHub's contents API carries bytes as base64).
pub fn to_base64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

/// Base64 (white space ignored) back to text. An error where it is not base64.
pub fn from_base64(b64: &str) -> anyhow::Result<String> {
    let compact: String = b64.chars().filter(|c| !js::is_whitespace(*c)).collect();
    let bytes = js::atob(&compact)
        .ok_or_else(|| anyhow::anyhow!("The string to be decoded is not correctly encoded."))?;
    Ok(js::utf8_decode(&bytes))
}

/// The only branches the relay may write: suggest/<key>-<id> (a game's suggestion) and suggest/recomp/<file>-<id>
/// (a recompilation's: <file> is <owner>__<repo>). No '..', no ref tricks. A game key has no '/', so the two
/// kinds never meet.
static SUGGEST_BRANCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^suggest/(?:[a-z0-9_][a-z0-9._-]{0,299}|recomp/[a-z0-9][a-z0-9._-]{0,250})$")
        .expect("regex")
});

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RefNotAllowedError(pub String);

/// An error unless `branch` is a suggest/ branch the relay may write.
pub fn assert_suggest_branch(branch: &str) -> Result<(), RefNotAllowedError> {
    if !SUGGEST_BRANCH_RE.is_match(branch)
        || branch.contains("..")
        || branch.ends_with('.')
        || branch.ends_with(".lock")
    {
        return Err(RefNotAllowedError(format!(
            "the relay only writes branches under suggest/ (refused: {branch})"
        )));
    }
    Ok(())
}

fn encode_path(path: &str) -> String {
    path.split('/')
        .map(js::encode_uri_component)
        .collect::<Vec<_>>()
        .join("/")
}

/// A text GitHub's answer must hold at `path` (object keys).
///
/// PORT-NOTE: where the TypeScript read a missing value as `undefined` and went on with it (or threw a
/// TypeError), the relay stops here with a 502 GitHubError; the caller answers 502 either way.
fn text_at(value: &Value, path: &[&str], what: &str) -> Result<String, GitHubError> {
    let mut at = value;
    for key in path {
        at = at.get(key).unwrap_or(&Value::Null);
    }
    at.as_str().map(str::to_owned).ok_or_else(|| {
        GitHubError::new(format!("GitHub returned {what} in an unexpected form"), 502)
    })
}

pub async fn branch_sha(r: &RepoRef, branch: &str) -> anyhow::Result<String> {
    let res = gh(
        r,
        "GET",
        &format!("/git/ref/heads/{}", encode_path(branch)),
        None,
    )
    .await?;
    Ok(text_at(&res, &["object", "sha"], "a branch")?)
}

/// A file's text and blob sha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoFile {
    pub text: String,
    pub sha: String,
}

/// A file's text and blob sha on a branch; None when it does not exist.
pub async fn read_file(r: &RepoRef, path: &str, branch: &str) -> anyhow::Result<Option<RepoFile>> {
    let at = format!(
        "/contents/{}?ref={}",
        encode_path(path),
        js::encode_uri_component(branch)
    );
    let res = match gh(r, "GET", &at, None).await {
        Ok(res) => res,
        Err(e) if github_status(&e) == 404 => return Ok(None),
        Err(e) => return Err(e),
    };
    let content = match (
        res.get("encoding").and_then(Value::as_str),
        res.get("content"),
    ) {
        (Some("base64"), Some(Value::String(content))) => content,
        _ => {
            return Err(GitHubError::new(
                format!("GitHub returned {path} in an unexpected form"),
                502,
            )
            .into())
        }
    };
    Ok(Some(RepoFile {
        text: from_base64(content)?,
        sha: text_at(&res, &["sha"], path)?,
    }))
}

pub async fn create_branch(r: &RepoRef, branch: &str, sha: &str) -> anyhow::Result<()> {
    assert_suggest_branch(branch)?;
    gh(
        r,
        "POST",
        "/git/refs",
        Some(json!({ "ref": format!("refs/heads/{branch}"), "sha": sha })),
    )
    .await?;
    Ok(())
}

pub async fn delete_branch(r: &RepoRef, branch: &str) -> anyhow::Result<()> {
    assert_suggest_branch(branch)?;
    gh(
        r,
        "DELETE",
        &format!("/git/refs/heads/{}", encode_path(branch)),
        None,
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteFileOptions {
    pub path: String,
    pub branch: String,
    pub text: String,
    pub message: String,
    pub sha: Option<String>,
}

pub async fn write_file(r: &RepoRef, opts: &WriteFileOptions) -> anyhow::Result<()> {
    // The contents API writes the default branch (main) when `branch` is missing: always name a suggest/ branch.
    assert_suggest_branch(&opts.branch)?;
    let mut body = Map::new();
    body.insert("message".to_owned(), Value::String(opts.message.clone()));
    body.insert("content".to_owned(), Value::String(to_base64(&opts.text)));
    body.insert("branch".to_owned(), Value::String(opts.branch.clone()));
    if let Some(sha) = opts.sha.as_deref().filter(|sha| !sha.is_empty()) {
        body.insert("sha".to_owned(), Value::String(sha.to_owned()));
    }
    gh(
        r,
        "PUT",
        &format!("/contents/{}", encode_path(&opts.path)),
        Some(Value::Object(body)),
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenPullRequestOptions {
    pub title: String,
    pub head: String,
    pub base: String,
    pub body: String,
}

/// A pull request the relay just opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedPullRequest {
    pub number: i64,
    pub url: String,
    /// The login the relay signs in as (the app's bot, or the GITHUB_TOKEN's user).
    pub author: String,
}

pub async fn open_pull_request(
    r: &RepoRef,
    opts: &OpenPullRequestOptions,
) -> anyhow::Result<OpenedPullRequest> {
    assert_suggest_branch(&opts.head)?;
    let res = gh(
        r,
        "POST",
        "/pulls",
        Some(
            json!({ "title": opts.title, "head": opts.head, "base": opts.base, "body": opts.body }),
        ),
    )
    .await?;
    Ok(OpenedPullRequest {
        number: number_at(&res, "number"),
        url: str_at(&res, &["html_url"]),
        author: str_at(&res, &["user", "login"]),
    })
}

/// Adds labels to an issue / pull request (GitHub creates a label that does not exist yet).
pub async fn add_labels(r: &RepoRef, issue: i64, labels: &[String]) -> anyhow::Result<()> {
    gh(
        r,
        "POST",
        &format!("/issues/{issue}/labels"),
        Some(json!({ "labels": labels })),
    )
    .await?;
    Ok(())
}

/// An open pull request as the list call answers it, reduced to what the relay looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPull {
    pub number: i64,
    pub url: String,
    pub body: String,
    pub labels: Vec<String>,
    /// 'Bot' for a GitHub App's pull requests (the relay's own, when it signs in as its app).
    pub user_type: String,
    /// Who opened it.
    pub user_login: String,
    pub head_ref: String,
    pub head_sha: String,
    /// owner/repo the head branch lives in ('' when its fork is gone).
    pub head_repo: String,
    pub base_ref: String,
}

/// A text of GitHub's answer at `path`, '' when it is missing (`p.head?.ref ?? ''`).
fn str_at(value: &Value, path: &[&str]) -> String {
    let mut at = value;
    for key in path {
        at = at.get(key).unwrap_or(&Value::Null);
    }
    at.as_str().unwrap_or("").to_owned()
}

fn number_at(value: &Value, key: &str) -> i64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .map_or(0, |n| n as i64)
}

fn open_pull_of(p: &Value) -> OpenPull {
    OpenPull {
        number: number_at(p, "number"),
        url: str_at(p, &["html_url"]),
        body: str_at(p, &["body"]),
        labels: p
            .get("labels")
            .and_then(Value::as_array)
            .map(|labels| labels.iter().map(|l| str_at(l, &["name"])).collect())
            .unwrap_or_default(),
        user_type: str_at(p, &["user", "type"]),
        user_login: str_at(p, &["user", "login"]),
        head_ref: str_at(p, &["head", "ref"]),
        head_sha: str_at(p, &["head", "sha"]),
        head_repo: str_at(p, &["head", "repo", "full_name"]),
        base_ref: str_at(p, &["base", "ref"]),
    }
}

/// At most this many pages of open pull requests per request (100 each). At the default cap of 300 the count
/// stops by page 4 at the latest; the bound keeps a /suggest request far inside Workers' 50 subrequests whatever
/// the cap or the number of other open pull requests.
pub const MAX_PULL_PAGES: usize = 5;

/// A game suggestion's head branch (suggest/<key>-<id>): every suggest/ branch but the recompilations'.
pub fn is_game_suggestion(p: &OpenPull) -> bool {
    p.head_ref.starts_with("suggest/") && !p.head_ref.starts_with("suggest/recomp/")
}

/// A recompilation suggestion's head branch (suggest/recomp/<file>-<id>).
pub fn is_recomp_suggestion(p: &OpenPull) -> bool {
    p.head_ref.starts_with("suggest/recomp/")
}

/// The open pull requests and how many of them count toward the cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenSuggestions {
    pub count: i64,
    pub pulls: Vec<OpenPull>,
}

/// The open pull requests, newest first (GitHub's order), and how many of them come from the relay's suggest/
/// branches, counting up to `cap + 1` at most (pages of 100, so a backlog costs one or two calls; never more
/// than MAX_PULL_PAGES, or `pages` when given). A list cut short by that bound counts as `cap + 1`: more pull
/// requests are open than the relay may page through, so it takes no new one (MAX_OPEN_SUGGESTIONS works up to
/// 499). With `wanted`, paging goes on past the cap (within the same page bound) until a pull request it accepts
/// is seen: an older open suggestion for the game being suggested may sit behind the newest ones.
///
/// `counts`: which open pull requests count toward `cap`: the game suggestions when None. The recompilation
/// suggestions (suggest/recomp/) have a backlog of their own, so a pile of them never stops the game
/// suggestions.
pub async fn list_open_suggestions(
    r: &RepoRef,
    cap: i64,
    pages: Option<usize>,
    wanted: Option<&dyn Fn(&OpenPull) -> bool>,
    counts: Option<&dyn Fn(&OpenPull) -> bool>,
) -> anyhow::Result<OpenSuggestions> {
    let pages = pages.unwrap_or(MAX_PULL_PAGES);
    let mut count: i64 = 0;
    let mut found = wanted.is_none();
    let mut all: Vec<OpenPull> = Vec::new();
    let mut page = 1;
    loop {
        let raw = gh(
            r,
            "GET",
            &format!("/pulls?state=open&per_page=100&page={page}"),
            None,
        )
        .await?;
        let Value::Array(raw) = raw else {
            return Err(GitHubError::new("GitHub returned no pull request list", 502).into());
        };
        let pulls: Vec<OpenPull> = raw.iter().map(open_pull_of).collect();
        count += pulls
            .iter()
            .filter(|p| counts.map_or_else(|| is_game_suggestion(p), |f| f(p)))
            .count() as i64;
        if let Some(wanted) = wanted {
            if !found {
                found = pulls.iter().any(wanted);
            }
        }
        all.extend(pulls);
        if (count > cap && found) || raw.len() < 100 {
            break;
        }
        if page >= pages {
            count = count.max(cap.saturating_add(1));
            break;
        }
        page += 1;
    }
    Ok(OpenSuggestions { count, pulls: all })
}

/// One pull request, and whether it is still open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPull {
    pub pull: OpenPull,
    /// False once it is closed or merged.
    pub open: bool,
}

/// One pull request, or None when there is none of that number; `open` is false once it is closed or merged.
pub async fn get_pull(r: &RepoRef, number: i64) -> anyhow::Result<Option<FetchedPull>> {
    match gh(r, "GET", &format!("/pulls/{number}"), None).await {
        Ok(p) => Ok(Some(FetchedPull {
            pull: open_pull_of(&p),
            open: p.get("state").and_then(Value::as_str) == Some("open"),
        })),
        Err(e) if github_status(&e) == 404 => Ok(None),
        Err(e) => Err(e),
    }
}

/// The id part of suggest/<key>-<id>: index.rs `short_id` (hex), or any run of a-z 0-9 without '-'.
static SUGGEST_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]{1,32}$").expect("regex"));
static HEAD_SHA_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").expect("regex"));

/// Where the relay's pull requests live: the repository, the branch they go into and, when known, the login the
/// relay signs in as.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullWhere {
    pub owner: String,
    pub repo: String,
    pub base: String,
    pub author: Option<String>,
}

/// The open pull requests the relay itself opened for one game, lowest number first: head branch
/// suggest/<key>-<id> in this repository (never a fork's), into `base`, labelled 'suggestion' or opened by a bot
/// (the app; its label may have failed), or opened by `where_.author` when given (the login the relay signs in
/// as: with a GITHUB_TOKEN its pull requests are a user's, and one opened a moment ago may not have its label
/// yet). Nothing else is ever updated or closed by the relay.
pub fn suggestion_pulls_for(pulls: &[OpenPull], key: &str, where_: &PullWhere) -> Vec<OpenPull> {
    let prefix = format!("suggest/{key}-");
    let repo = format!("{}/{}", where_.owner, where_.repo).to_lowercase();
    let author = where_.author.as_deref().filter(|a| !a.is_empty());
    let mut out: Vec<OpenPull> = pulls
        .iter()
        .filter(|p| {
            let Some(id) = p.head_ref.strip_prefix(&prefix) else {
                return false;
            };
            if !SUGGEST_ID_RE.is_match(id) || assert_suggest_branch(&p.head_ref).is_err() {
                return false;
            }
            p.head_repo.to_lowercase() == repo
                && p.base_ref == where_.base
                && HEAD_SHA_RE.is_match(&p.head_sha)
                && (p.labels.iter().any(|l| l == "suggestion")
                    || p.user_type == "Bot"
                    || author.is_some_and(|a| p.user_login == a))
        })
        .cloned()
        .collect();
    out.sort_by_key(|p| p.number);
    out
}

/// The merge base of two commits (or branches).
pub async fn merge_base(r: &RepoRef, base: &str, head: &str) -> anyhow::Result<String> {
    let res = gh(
        r,
        "GET",
        &format!(
            "/compare/{}...{}",
            js::encode_uri_component(base),
            js::encode_uri_component(head)
        ),
        None,
    )
    .await?;
    match res
        .get("merge_base_commit")
        .and_then(|c| c.get("sha"))
        .and_then(Value::as_str)
    {
        Some(sha) if !sha.is_empty() => Ok(sha.to_owned()),
        _ => Err(GitHubError::new("GitHub returned no merge base", 502).into()),
    }
}

/// The tree of a commit.
pub async fn tree_of(r: &RepoRef, commit: &str) -> anyhow::Result<String> {
    let c = gh(
        r,
        "GET",
        &format!("/git/commits/{}", js::encode_uri_component(commit)),
        None,
    )
    .await?;
    Ok(text_at(&c, &["tree", "sha"], "a commit")?)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitFileOnOptions {
    pub base_tree: String,
    pub parents: Vec<String>,
    pub path: String,
    pub text: String,
    pub message: String,
}

/// A new commit, not on any branch yet: `base_tree` with one file set to `text`, on `parents`. Moving a suggest/
/// branch onto it (`fast_forward_suggest_branch`) is then one atomic step.
pub async fn commit_file_on(r: &RepoRef, opts: &CommitFileOnOptions) -> anyhow::Result<String> {
    let tree = gh(
        r,
        "POST",
        "/git/trees",
        Some(json!({
            "base_tree": opts.base_tree,
            "tree": [{ "path": opts.path, "mode": "100644", "type": "blob", "content": opts.text }]
        })),
    )
    .await?;
    let commit = gh(
        r,
        "POST",
        "/git/commits",
        Some(json!({
            "message": opts.message,
            "tree": text_at(&tree, &["sha"], "a tree")?,
            "parents": opts.parents
        })),
    )
    .await?;
    Ok(text_at(&commit, &["sha"], "a commit")?)
}

/// Moves a suggest/ branch forward to `sha` (never main or any other ref). Not forced: GitHub refuses it (422)
/// unless `sha` descends from the branch's current head, so a branch another request moved meanwhile is never
/// overwritten.
pub async fn fast_forward_suggest_branch(
    r: &RepoRef,
    branch: &str,
    sha: &str,
) -> anyhow::Result<()> {
    assert_suggest_branch(branch)?;
    gh(
        r,
        "PATCH",
        &format!("/git/refs/heads/{}", encode_path(branch)),
        Some(json!({ "sha": sha, "force": false })),
    )
    .await?;
    Ok(())
}

/// A pull request as the relay names one it changes: its number and its head branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRef {
    pub number: i64,
    pub head_ref: String,
}

impl From<&OpenPull> for PullRef {
    fn from(p: &OpenPull) -> Self {
        PullRef {
            number: p.number,
            head_ref: p.head_ref.clone(),
        }
    }
}

/// What `update_suggestion_pull` changes: the body, or the state (only ever to closed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullPatch {
    pub body: Option<String>,
    /// True: `state: 'closed'`.
    pub closed: bool,
}

/// Changes a suggestion pull request's body, or closes it; refused for one whose head is not a suggest/ branch.
pub async fn update_suggestion_pull(
    r: &RepoRef,
    pull: &PullRef,
    patch: &PullPatch,
) -> anyhow::Result<()> {
    assert_suggest_branch(&pull.head_ref)?;
    let mut body = Map::new();
    if let Some(text) = &patch.body {
        body.insert("body".to_owned(), Value::String(text.clone()));
    }
    if patch.closed {
        body.insert("state".to_owned(), Value::String("closed".to_owned()));
    }
    gh(
        r,
        "PATCH",
        &format!("/pulls/{}", pull.number),
        Some(Value::Object(body)),
    )
    .await?;
    Ok(())
}

/// A comment on a suggestion pull request; refused for one whose head is not a suggest/ branch.
pub async fn comment_on_suggestion_pull(
    r: &RepoRef,
    pull: &PullRef,
    body: &str,
) -> anyhow::Result<()> {
    assert_suggest_branch(&pull.head_ref)?;
    gh(
        r,
        "POST",
        &format!("/issues/{}/comments", pull.number),
        Some(json!({ "body": body })),
    )
    .await?;
    Ok(())
}

/// A repository as GET /repos/{owner}/{repo} answers it, reduced to what /suggest-recomp looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// "owner/repo" as GitHub spells it now (a renamed repository answers with its new name).
    pub full_name: String,
    pub private: bool,
    pub disabled: bool,
    pub archived: bool,
    pub fork: bool,
}

/// Another repository's facts (a recompilation's, read only: the relay never writes anywhere but the metadata
/// repository's suggest/ branches). `r` names that repository; None when GitHub has no such repository (404).
pub async fn get_repo_info(r: &RepoRef) -> anyhow::Result<Option<RepoInfo>> {
    let res = match gh(r, "GET", "", None).await {
        Ok(res) => res,
        Err(e) if github_status(&e) == 404 => return Ok(None),
        Err(e) => return Err(e),
    };
    let is_true = |key: &str| res.get(key) == Some(&Value::Bool(true));
    Ok(Some(RepoInfo {
        full_name: str_at(&res, &["full_name"]),
        // Private unless GitHub says otherwise: `private` must be false and `visibility`, when there, 'public'.
        private: res.get("private") != Some(&Value::Bool(false))
            || res
                .get("visibility")
                .is_some_and(|v| v.as_str() != Some("public")),
        disabled: is_true("disabled"),
        archived: is_true("archived"),
        fork: is_true("fork"),
    }))
}

/// A release, reduced to what /suggest-recomp looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub draft: bool,
    pub prerelease: bool,
    /// How many files it offers.
    pub assets: usize,
}

/// A repository's newest releases (one page of 10), reduced to what /suggest-recomp looks at.
pub async fn list_releases(r: &RepoRef) -> anyhow::Result<Vec<ReleaseInfo>> {
    let raw = gh(r, "GET", "/releases?per_page=10", None).await?;
    let Value::Array(raw) = raw else {
        return Err(GitHubError::new("GitHub returned no release list", 502).into());
    };
    Ok(raw
        .iter()
        .map(|release| ReleaseInfo {
            draft: release.get("draft") == Some(&Value::Bool(true)),
            prerelease: release.get("prerelease") == Some(&Value::Bool(true)),
            assets: release
                .get("assets")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        })
        .collect())
}
