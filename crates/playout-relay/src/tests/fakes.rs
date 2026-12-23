//! In-memory stand-ins for Workers KV, a Durable Object namespace and the GitHub REST API. No network access.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::LazyLock;

use async_trait::async_trait;
use futures::future::LocalBoxFuture;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::db_limiter::{DbRateLimiter, DurableObjectNamespace, DurableObjectStorage};
use crate::github::{from_base64, to_base64};
use crate::http::{Fetch, FetchRef, HttpRequest, HttpResponse};
use crate::js;
use crate::ratelimit::{CounterStore, PutOptions};

/// The GitHub App's token cache (appauth.rs) is the process's, and cargo runs tests side by side: a test that
/// signs in as the app holds this for as long as it runs (vitest gives every test file a cache of its own).
pub fn app_token_cache_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One turn of the event loop (`await Promise.resolve()`): lets whatever else is running go on first.
pub async fn tick() {
    tokio::task::yield_now().await;
}

/// The in-memory storage of the fake Durable Object. Every call yields first, as a real one does, so
/// unserialised requests would interleave.
struct FakeStorage {
    data: Rc<RefCell<IndexMap<String, Value>>>,
}

#[async_trait(?Send)]
impl DurableObjectStorage for FakeStorage {
    async fn get(&self, key: &str) -> anyhow::Result<Option<Value>> {
        tick().await;
        Ok(self.data.borrow().get(key).cloned())
    }

    async fn put(&self, key: &str, value: Value) -> anyhow::Result<()> {
        tick().await;
        self.data.borrow_mut().insert(key.to_owned(), value);
        Ok(())
    }

    async fn delete_all(&self) -> anyhow::Result<()> {
        tick().await;
        self.data.borrow_mut().clear();
        Ok(())
    }
}

struct DbLimitsState {
    data: Rc<RefCell<IndexMap<String, Value>>>,
    ops: RefCell<Vec<String>>,
    fail_with: Cell<Option<u16>>,
    object: DbRateLimiter,
    /// The queue: the number the next request takes, and the number whose turn it is.
    next_turn: Cell<u64>,
    serving: Cell<u64>,
}

/// A request's turn in the queue; the next one's begins when it is dropped (answered or failed).
struct Turn<'a>(&'a Cell<u64>);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[async_trait(?Send)]
impl Fetch for DbLimitsState {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        // One request at a time, in the order they were made: each waits for the one before it.
        let mine = self.next_turn.get();
        self.next_turn.set(mine + 1);
        while self.serving.get() != mine {
            tick().await;
        }
        let _turn = Turn(&self.serving);
        let op = request
            .json()?
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.ops.borrow_mut().push(op);
        if let Some(status) = self.fail_with.get() {
            return Ok(HttpResponse::new(status, "failed"));
        }
        self.object.fetch(&request).await
    }
}

/// The DB_LIMITS namespace: one DbRateLimiter per name over an in-memory storage. Like a real Durable Object, it
/// handles one request at a time (each waits for the one before it), however many arrive at once.
#[derive(Clone)]
pub struct FakeDbLimits {
    state: Rc<DbLimitsState>,
}

impl FakeDbLimits {
    pub fn new() -> Self {
        let data: Rc<RefCell<IndexMap<String, Value>>> = Rc::default();
        let object = DbRateLimiter::new(Rc::new(FakeStorage {
            data: Rc::clone(&data),
        }));
        Self {
            state: Rc::new(DbLimitsState {
                data,
                ops: RefCell::default(),
                fail_with: Cell::new(None),
                object,
                next_turn: Cell::new(0),
                serving: Cell::new(0),
            }),
        }
    }

    pub fn as_namespace(&self) -> Rc<dyn DurableObjectNamespace> {
        Rc::new(self.clone())
    }

    /// The storage of the one object the relay uses (key -> value). No test reads it whole (they `set` and list
    /// `keys`); it is the fake's `data` all the same.
    #[allow(dead_code)]
    pub fn data(&self) -> IndexMap<String, Value> {
        self.state.data.borrow().clone()
    }

    /// Stores a value, as the object would.
    pub fn set(&self, key: &str, value: Value) {
        self.state.data.borrow_mut().insert(key.to_owned(), value);
    }

    /// Every request's op, in order.
    pub fn ops(&self) -> Vec<String> {
        self.state.ops.borrow().clone()
    }

    /// Make every request fail with this status.
    pub fn fail_with(&self, status: Option<u16>) {
        self.state.fail_with.set(status);
    }

    /// The counter keys stored now.
    pub fn keys(&self) -> Vec<String> {
        self.state.data.borrow().keys().cloned().collect()
    }
}

impl DurableObjectNamespace for FakeDbLimits {
    fn stub_for_name(&self, _name: &str) -> anyhow::Result<FetchRef> {
        let stub: FetchRef = self.state.clone();
        Ok(stub)
    }
}

/// One `put` of the fake KV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvPut {
    pub key: String,
    pub ttl: Option<u64>,
}

#[derive(Default)]
pub struct FakeKV {
    pub data: RefCell<IndexMap<String, String>>,
    pub puts: RefCell<Vec<KvPut>>,
}

impl FakeKV {
    pub fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    pub fn as_kv(self: &Rc<Self>) -> Rc<dyn CounterStore> {
        self.clone()
    }

    /// A stored value.
    pub fn value(&self, key: &str) -> Option<String> {
        self.data.borrow().get(key).cloned()
    }

    /// The keys stored now.
    pub fn keys(&self) -> Vec<String> {
        self.data.borrow().keys().cloned().collect()
    }
}

#[async_trait(?Send)]
impl CounterStore for FakeKV {
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.data.borrow().get(key).cloned())
    }

    async fn put(&self, key: &str, value: &str, options: Option<PutOptions>) -> anyhow::Result<()> {
        self.data
            .borrow_mut()
            .insert(key.to_owned(), value.to_owned());
        self.puts.borrow_mut().push(KvPut {
            key: key.to_owned(),
            ttl: options.and_then(|o| o.expiration_ttl),
        });
        Ok(())
    }
}

/// Where the metadata repository's API lives: the only repository this GitHub has.
const PREFIX: &str = "/repos/jeremybris/PlayOut-metadata";

/// The branch the PlayOut database lives on, in the metadata repository.
pub const DB_BRANCH: &str = "database";

/// Who opened a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullUser {
    pub login: String,
    pub r#type: String,
}

impl PullUser {
    pub fn new(login: &str, r#type: &str) -> Self {
        Self {
            login: login.to_owned(),
            r#type: r#type.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pull {
    pub number: i64,
    pub title: String,
    pub head: String,
    pub base: String,
    pub body: String,
    pub labels: Vec<String>,
    /// 'open' when missing.
    pub state: Option<String>,
    /// The head branch lives in someone's fork (`head` is then that fork's branch, not one here).
    pub fork: bool,
    /// Who opened it; the relay's app (a bot) when missing.
    pub user: Option<PullUser>,
    /// Comments posted on it, in order.
    pub comments: Option<Vec<String>>,
}

impl Pull {
    pub fn is_open(&self) -> bool {
        self.state.as_deref().unwrap_or("open") == "open"
    }
}

/// A commit: its files, and its parents (none for a branch's first commit; two for a merge).
struct Commit {
    files: IndexMap<String, String>,
    parents: Vec<String>,
}

/// A branch: the commit it points at and its live files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub sha: String,
    pub files: IndexMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub method: String,
    pub path: String,
    pub body: Option<Value>,
    pub auth: Option<String>,
    /// The branch the call reads or writes: a contents read's ref (GitHub's default, main, when none is named),
    /// a contents write's branch (main when none is named, as GitHub does), the branch a ref call names, a pull
    /// request's head; None for calls about no branch (listing pull requests, labels).
    pub branch: Option<String>,
}

impl Call {
    /// A text of the call's body ('' when it has none).
    pub fn body_text(&self, key: &str) -> String {
        self.body
            .as_ref()
            .and_then(|b| b.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrayCall {
    pub method: String,
    pub url: String,
}

/// Make a request fail: method + path prefix -> status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub method: String,
    pub path: String,
    pub status: u16,
}

impl Failure {
    pub fn new(method: &str, path: &str, status: u16) -> Self {
        Self {
            method: method.to_owned(),
            path: path.to_owned(),
            status,
        }
    }
}

/// Another repository on this GitHub: what GET /repos/{owner}/{repo} and its /releases answer.
#[derive(Debug, Clone, PartialEq)]
pub struct OtherRepo {
    pub info: Map<String, Value>,
    pub releases: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherCall {
    pub method: String,
    pub path: String,
    pub auth: Option<String>,
}

/// Another commit that lands between the relay's read and its write.
pub type Race = Box<dyn FnOnce(&mut IndexMap<String, String>)>;
/// Runs before each call is answered (method, path).
pub type OnCall = Rc<dyn Fn(String, String) -> LocalBoxFuture<'static, ()>>;

/// A tiny GitHub with one repository, jeremybris/PlayOut-metadata, as the relay sees it: its branches -> files
/// (main, the `database` branch the PlayOut database lives on, and any suggest/... branch the relay creates),
/// pull requests and labels. Every call to it is logged in `calls`, with the branch it touches; a call to any
/// other repository is answered 404 and logged in `stray_calls`.
pub struct FakeGitHub {
    pub branches: RefCell<IndexMap<String, Branch>>,
    pub pulls: RefCell<Vec<Pull>>,
    pub calls: RefCell<Vec<Call>>,
    /// Calls to any repository other than PlayOut-metadata (the relay should never make one).
    pub stray_calls: RefCell<Vec<StrayCall>>,
    /// Make a request fail: method + path prefix -> status.
    pub failures: RefCell<Vec<Failure>>,
    /// Other commits that land between the relay's read and its write: before each contents write, the first one
    /// left is taken out and run on the target branch's files (so the relay's sha is stale and GitHub refuses
    /// the write).
    pub races: RefCell<VecDeque<Race>>,
    /// What GitHub answers a write with a stale sha: by default 409 for a sha that does not match and 422 for a
    /// sha sent for a missing file; set it to answer both with one status.
    pub stale_status: Cell<Option<u16>>,
    /// Answer reads as GitHub does for files over 1 MB: no inline content, only the raw media type has it.
    pub large_files: Cell<bool>,
    /// Runs before each call is answered (after it is logged): a test's way to let something else happen on
    /// GitHub at that moment, such as another request's pull request.
    pub on_call: RefCell<Option<OnCall>>,
    /// Who the relay is signed in as: the pull requests it opens are this user's. Unset, the app's bot (as with
    /// a GitHub App); set it to a user for a relay running on GITHUB_TOKEN.
    pub author: RefCell<Option<PullUser>>,
    /// Other repositories on this GitHub (a recompilation's), read only: lowercase "owner/repo" -> what GET
    /// /repos/{owner}/{repo} and its /releases answer. Their reads are logged in `other_calls`, never in
    /// `calls`.
    pub other_repos: RefCell<HashMap<String, OtherRepo>>,
    pub other_calls: RefCell<Vec<OtherCall>>,
    /// Answer every read of another repository with this status (a token that may not read them).
    pub other_repos_status: Cell<Option<u16>>,
    /// Every commit by sha (a branch's live files win for its current sha: tests change them in place).
    commits: RefCell<HashMap<String, Commit>>,
    trees: RefCell<HashMap<String, IndexMap<String, String>>>,
    next_sha: Cell<u64>,
}

static REF_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/git/refs?/heads/(.+)$").expect("regex"));
static GET_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/git/ref/heads/(.+)$").expect("regex"));
static REFS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/git/refs/heads/(.+)$").expect("regex"));
static CONTENTS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/contents/(.+)$").expect("regex"));
static COMMIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/git/commits/([0-9a-f]{40})$").expect("regex"));
static COMPARE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/compare/(.+)\.\.\.(.+)$").expect("regex"));
static PULL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/pulls/([0-9]+)$").expect("regex"));
static COMMENTS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/issues/([0-9]+)/comments$").expect("regex"));
static LABELS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/issues/([0-9]+)/labels$").expect("regex"));
static OTHER_REPO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/repos/([^/]+)/([^/]+)(/releases)?$").expect("regex"));

/// `decodeURIComponent`.
fn decode_uri_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && at + 2 < bytes.len()
            && text.is_char_boundary(at + 1)
            && text.is_char_boundary(at + 3)
        {
            if let Ok(byte) = u8::from_str_radix(&text[at + 1..at + 3], 16) {
                out.push(byte);
                at += 3;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The first capture of `re` in `text`.
fn capture(re: &Regex, text: &str) -> Option<String> {
    re.captures(text)
        .and_then(|m| m.get(1))
        .map(|m| m.as_str().to_owned())
}

/// `String(body?.<key>)` of a call's body: the text there, 'undefined' without one.
fn body_string(body: Option<&Value>, key: &str) -> String {
    match body.and_then(|b| b.get(key)) {
        None => "undefined".to_owned(),
        Some(value) => js::string_of(value),
    }
}

/// `body?.<key>` when it is text.
fn body_text(body: Option<&Value>, key: &str) -> Option<String> {
    body.and_then(|b| b.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

impl FakeGitHub {
    /// `files` are main's; the database branch starts empty (created from database-repo/, no data yet).
    pub fn new(files: &[(&str, &str)]) -> Rc<Self> {
        let gh = Self {
            branches: RefCell::default(),
            pulls: RefCell::default(),
            calls: RefCell::default(),
            stray_calls: RefCell::default(),
            failures: RefCell::default(),
            races: RefCell::default(),
            stale_status: Cell::new(None),
            large_files: Cell::new(false),
            on_call: RefCell::new(None),
            author: RefCell::new(None),
            other_repos: RefCell::default(),
            other_calls: RefCell::default(),
            other_repos_status: Cell::new(None),
            commits: RefCell::default(),
            trees: RefCell::default(),
            next_sha: Cell::new(1),
        };
        let files: IndexMap<String, String> = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        let main = gh.commit(files, None);
        gh.branches.borrow_mut().insert("main".to_owned(), main);
        let database = gh.commit(IndexMap::new(), None);
        gh.branches
            .borrow_mut()
            .insert(DB_BRANCH.to_owned(), database);
        Rc::new(gh)
    }

    /// The fake as the relay's `fetch`.
    pub fn as_fetch(self: &Rc<Self>) -> FetchRef {
        self.clone()
    }

    /// A new commit with these files; the branch entry for it.
    fn commit(&self, files: IndexMap<String, String>, parent: Option<&str>) -> Branch {
        let sha = self.sha();
        self.commits.borrow_mut().insert(
            sha.clone(),
            Commit {
                files: files.clone(),
                parents: parent.map(str::to_owned).into_iter().collect(),
            },
        );
        Branch { sha, files }
    }

    /// The files of a commit or branch (by name or sha), or None.
    fn files_at(&self, r#ref: &str) -> Option<IndexMap<String, String>> {
        let branches = self.branches.borrow();
        if let Some(named) = branches.get(r#ref) {
            return Some(named.files.clone());
        }
        if let Some(b) = branches.values().find(|b| b.sha == r#ref) {
            return Some(b.files.clone());
        }
        self.commits.borrow().get(r#ref).map(|c| c.files.clone())
    }

    /// The sha a branch name or sha stands for.
    fn sha_of(&self, r#ref: &str) -> Option<String> {
        if let Some(b) = self.branches.borrow().get(r#ref) {
            return Some(b.sha.clone());
        }
        self.commits
            .borrow()
            .contains_key(r#ref)
            .then(|| r#ref.to_owned())
    }

    /// A commit's ancestors, itself first, nearest first (breadth first through every parent).
    fn ancestors(&self, sha: &str) -> Vec<String> {
        let commits = self.commits.borrow();
        let mut out: Vec<String> = Vec::new();
        let mut queue: VecDeque<String> = VecDeque::from([sha.to_owned()]);
        while let Some(s) = queue.pop_front() {
            if out.contains(&s) {
                continue;
            }
            queue.extend(
                commits
                    .get(&s)
                    .map(|c| c.parents.clone())
                    .unwrap_or_default(),
            );
            out.push(s);
        }
        out
    }

    /// The parents of the commit a branch points at. (No test of the relay's asks; test/fakes.ts has it.)
    #[allow(dead_code)]
    pub fn parents_of(&self, branch: &str) -> Vec<String> {
        let sha = self
            .branches
            .borrow()
            .get(branch)
            .expect("the branch exists")
            .sha
            .clone();
        self.commits
            .borrow()
            .get(&sha)
            .map(|c| c.parents.clone())
            .unwrap_or_default()
    }

    /// The open pull requests now.
    pub fn open_pulls(&self) -> Vec<Pull> {
        self.pulls
            .borrow()
            .iter()
            .filter(|p| p.is_open())
            .cloned()
            .collect()
    }

    /// A pull request by its number.
    pub fn pull(&self, number: i64) -> Option<Pull> {
        self.pulls
            .borrow()
            .iter()
            .find(|p| p.number == number)
            .cloned()
    }

    /// A pull request as GitHub's API answers it (the fields the relay reads).
    fn raw_pull(&self, p: &Pull) -> Value {
        let head_sha = if p.fork {
            None
        } else {
            self.branches.borrow().get(&p.head).map(|b| b.sha.clone())
        };
        let user = p
            .user
            .clone()
            .unwrap_or_else(|| PullUser::new("playout-metadata[bot]", "Bot"));
        json!({
            "number": p.number,
            "html_url": pull_url(p.number),
            "state": p.state.as_deref().unwrap_or("open"),
            "title": p.title,
            "body": p.body,
            "labels": p.labels.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
            "user": { "login": user.login, "type": user.r#type },
            "head": {
                "ref": p.head,
                "sha": head_sha.unwrap_or_else(|| "f".repeat(40)),
                "repo": {
                    "full_name": if p.fork { "someone/PlayOut-metadata" } else { "jeremybris/PlayOut-metadata" }
                }
            },
            "base": { "ref": p.base }
        })
    }

    /// Someone else's commit on a branch (the owner merging or editing on main, say): one file set to `text`.
    pub fn commit_to(&self, branch: &str, path: &str, text: &str) {
        let (files, parent) = {
            let mut branches = self.branches.borrow_mut();
            let b = branches.get_mut(branch).expect("the branch exists");
            b.files.insert(path.to_owned(), text.to_owned());
            (b.files.clone(), b.sha.clone())
        };
        let sha = self.commit(files, Some(&parent)).sha;
        self.branches
            .borrow_mut()
            .get_mut(branch)
            .expect("the branch exists")
            .sha = sha;
    }

    /// The branch of that name (None when there is none).
    pub fn branch(&self, name: &str) -> Option<Branch> {
        self.branches.borrow().get(name).cloned()
    }

    /// The text of a file on a branch (None when either does not exist).
    pub fn file(&self, branch: &str, path: &str) -> Option<String> {
        self.branches
            .borrow()
            .get(branch)
            .and_then(|b| b.files.get(path).cloned())
    }

    /// Sets a file of a branch in place, with no commit (`branches.get(name).files.set(path, text)`).
    pub fn set_file(&self, branch: &str, path: &str, text: &str) {
        self.branches
            .borrow_mut()
            .get_mut(branch)
            .expect("the branch exists")
            .files
            .insert(path.to_owned(), text.to_owned());
    }

    /// The files of the database branch.
    pub fn db_files(&self) -> IndexMap<String, String> {
        self.branch(DB_BRANCH)
            .expect("the database branch exists")
            .files
    }

    /// The text of a file on the database branch (None when it does not exist).
    pub fn db_file(&self, path: &str) -> Option<String> {
        self.file(DB_BRANCH, path)
    }

    /// Sets a file of the database branch in place (`dbFiles.set(path, text)`).
    pub fn set_db_file(&self, path: &str, text: &str) {
        self.set_file(DB_BRANCH, path, text);
    }

    /// Every call that read or wrote the database branch, in order.
    pub fn db_calls(&self) -> Vec<Call> {
        self.calls
            .borrow()
            .iter()
            .filter(|c| c.branch.as_deref() == Some(DB_BRANCH))
            .cloned()
            .collect()
    }

    /// Every call that was not a read (a commit, a ref created or deleted, a pull request, a label).
    pub fn writes(&self) -> Vec<Call> {
        self.calls
            .borrow()
            .iter()
            .filter(|c| c.method != "GET")
            .cloned()
            .collect()
    }

    /// Every call so far.
    pub fn all_calls(&self) -> Vec<Call> {
        self.calls.borrow().clone()
    }

    /// The suggest/... branches there are now.
    pub fn suggest_branches(&self) -> Vec<String> {
        self.branches
            .borrow()
            .keys()
            .filter(|b| b.starts_with("suggest/"))
            .cloned()
            .collect()
    }

    fn sha(&self) -> String {
        let n = self.next_sha.get();
        self.next_sha.set(n + 1);
        format!("{n:0>40x}")
    }

    fn blob_sha(&self, text: &str) -> String {
        let mut h: u32 = 0;
        for c in text.chars() {
            let mut units = [0u16; 2];
            let first = c.encode_utf16(&mut units)[0];
            h = h.wrapping_mul(31).wrapping_add(u32::from(first));
        }
        format!("{:b>40}", format!("{h:x}"))
    }

    /// The branch a call touches (see Call.branch).
    fn branch_of(
        &self,
        method: &str,
        path: &str,
        url: &url::Url,
        body: Option<&Value>,
    ) -> Option<String> {
        if let Some(r#ref) = capture(&REF_PATH_RE, path) {
            return Some(r#ref);
        }
        if method == "POST" && path == "/git/refs" {
            let r#ref = body_text(body, "ref").unwrap_or_default();
            return Some(
                r#ref
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&r#ref)
                    .to_owned(),
            );
        }
        if path.starts_with("/contents/") {
            return Some(if method == "GET" {
                query(url, "ref").unwrap_or_else(|| "main".to_owned())
            } else {
                body_text(body, "branch").unwrap_or_else(|| "main".to_owned())
            });
        }
        if method == "POST" && path == "/pulls" {
            return body_text(body, "head");
        }
        None
    }

    async fn answer(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        let url = url::Url::parse(&request.url)?;
        let method = request.method.clone();
        let headers = &request.headers;
        let body: Option<Value> = match &request.body {
            Some(bytes) if !bytes.is_empty() => Some(serde_json::from_slice(bytes)?),
            _ => None,
        };
        let body = body.as_ref();
        let origin = url.origin().ascii_serialization();
        let in_repo =
            origin == "https://api.github.com" && url.path().starts_with(&format!("{PREFIX}/"));
        let other = if origin == "https://api.github.com" && !in_repo {
            OTHER_REPO_RE.captures(url.path())
        } else {
            None
        };
        if let (Some(other), "GET") = (&other, method.as_str()) {
            let search = url.query().map(|q| format!("?{q}")).unwrap_or_default();
            self.other_calls.borrow_mut().push(OtherCall {
                method: method.clone(),
                path: format!("{}{search}", url.path()),
                auth: headers.get("Authorization"),
            });
            if let Some(status) = self.other_repos_status.get() {
                return Ok(reply(status, &json!({ "message": "forced" })));
            }
            let name = format!(
                "{}/{}",
                decode_uri_component(&other[1]),
                decode_uri_component(&other[2])
            )
            .to_lowercase();
            let repos = self.other_repos.borrow();
            let Some(repo) = repos.get(&name) else {
                return Ok(reply(404, &json!({ "message": "Not Found" })));
            };
            return Ok(if other.get(3).is_some() {
                reply(200, &Value::Array(repo.releases.clone()))
            } else {
                reply(200, &Value::Object(repo.info.clone()))
            });
        }
        if !in_repo {
            self.stray_calls.borrow_mut().push(StrayCall {
                method,
                url: url.to_string(),
            });
            return Ok(reply(404, &json!({ "message": "Not Found" })));
        }
        let path = decode_uri_component(&url.path()[PREFIX.len()..]);
        let path = path.as_str();
        self.calls.borrow_mut().push(Call {
            method: method.clone(),
            path: path.to_owned(),
            body: body.cloned(),
            auth: headers.get("Authorization"),
            branch: self.branch_of(&method, path, &url, body),
        });
        let on_call = self.on_call.borrow().clone();
        if let Some(on_call) = on_call {
            on_call(method.clone(), path.to_owned()).await;
        }
        let failure = self
            .failures
            .borrow()
            .iter()
            .find(|f| f.method == method && path.starts_with(&f.path))
            .cloned();
        if let Some(failure) = failure {
            return Ok(reply(
                failure.status,
                &json!({ "message": "forced failure" }),
            ));
        }
        let not_found = || reply(404, &json!({ "message": "Not Found" }));
        let method = method.as_str();

        if method == "GET" {
            if let Some(name) = capture(&GET_REF_RE, path) {
                return Ok(match self.branches.borrow().get(&name) {
                    Some(b) => reply(200, &json!({ "object": { "sha": b.sha } })),
                    None => not_found(),
                });
            }
            if let Some(file) = capture(&CONTENTS_RE, path) {
                let at = query(&url, "ref").unwrap_or_else(|| "main".to_owned());
                let Some(text) = self
                    .files_at(&at)
                    .and_then(|files| files.get(&file).cloned())
                else {
                    return Ok(not_found());
                };
                if headers.get("Accept").unwrap_or_default().contains("raw") {
                    return Ok(HttpResponse::new(200, text).header("Content-Type", "text/plain"));
                }
                let sha = self.blob_sha(&text);
                return Ok(if self.large_files.get() {
                    reply(
                        200,
                        &json!({ "type": "file", "content": "", "encoding": "none", "sha": sha }),
                    )
                } else {
                    reply(
                        200,
                        &json!({ "type": "file", "content": to_base64(&text), "encoding": "base64", "sha": sha }),
                    )
                });
            }
        }
        if method == "POST" && path == "/git/refs" {
            let r#ref = body_string(body, "ref");
            let name = r#ref
                .strip_prefix("refs/heads/")
                .unwrap_or(&r#ref)
                .to_owned();
            if self.branches.borrow().contains_key(&name) {
                return Ok(reply(
                    422,
                    &json!({ "message": "Reference already exists" }),
                ));
            }
            let sha = body_string(body, "sha");
            let Some(from) = self.files_at(&sha) else {
                return Ok(reply(422, &json!({ "message": "Object does not exist" })));
            };
            let branch = self.commit(from, Some(&sha));
            self.branches.borrow_mut().insert(name, branch);
            return Ok(reply(
                201,
                &json!({ "ref": body.and_then(|b| b.get("ref")) }),
            ));
        }
        if method == "PATCH" {
            if let Some(name) = capture(&REFS_RE, path) {
                let sha = body_string(body, "sha");
                let to = self.files_at(&sha);
                let current = self.branches.borrow().get(&name).map(|b| b.sha.clone());
                let (Some(current), Some(to)) = (current, to) else {
                    return Ok(reply(
                        422,
                        &json!({ "message": "Reference does not exist" }),
                    ));
                };
                let force = body
                    .and_then(|b| b.get("force"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !force && !self.ancestors(&sha).contains(&current) {
                    return Ok(reply(
                        422,
                        &json!({ "message": "Update is not a fast forward" }),
                    ));
                }
                let mut branches = self.branches.borrow_mut();
                let b = branches.get_mut(&name).expect("the branch exists");
                b.sha = sha;
                b.files = to;
                return Ok(reply(200, &json!({ "object": { "sha": b.sha } })));
            }
        }
        if method == "GET" {
            if let Some(sha) = capture(&COMMIT_RE, path) {
                let Some(files) = self.files_at(&sha) else {
                    return Ok(not_found());
                };
                let tree = self.sha();
                self.trees.borrow_mut().insert(tree.clone(), files);
                let parents = self
                    .commits
                    .borrow()
                    .get(&sha)
                    .map(|c| c.parents.clone())
                    .unwrap_or_default();
                return Ok(reply(
                    200,
                    &json!({
                        "sha": sha,
                        "tree": { "sha": tree },
                        "parents": parents.iter().map(|sha| json!({ "sha": sha })).collect::<Vec<_>>()
                    }),
                ));
            }
        }
        if method == "POST" && path == "/git/trees" {
            let from = self
                .trees
                .borrow()
                .get(&body_string(body, "base_tree"))
                .cloned();
            let entries = body.and_then(|b| b.get("tree")).and_then(Value::as_array);
            let (Some(mut files), Some(entries)) = (from, entries) else {
                return Ok(reply(422, &json!({ "message": "Invalid tree" })));
            };
            for e in entries {
                files.insert(
                    e.get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    e.get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            let sha = self.sha();
            self.trees.borrow_mut().insert(sha.clone(), files);
            return Ok(reply(201, &json!({ "sha": sha })));
        }
        if method == "POST" && path == "/git/commits" {
            let files = self.trees.borrow().get(&body_string(body, "tree")).cloned();
            let parents: Vec<String> = body
                .and_then(|b| b.get("parents"))
                .and_then(Value::as_array)
                .map(|parents| parents.iter().map(js::string_of).collect())
                .unwrap_or_default();
            let known = parents
                .iter()
                .all(|p| self.commits.borrow().contains_key(p));
            let Some(files) = files.filter(|_| !parents.is_empty() && known) else {
                return Ok(reply(422, &json!({ "message": "Invalid commit" })));
            };
            let sha = self.sha();
            self.commits
                .borrow_mut()
                .insert(sha.clone(), Commit { files, parents });
            return Ok(reply(201, &json!({ "sha": sha })));
        }
        if method == "GET" {
            if let Some(m) = COMPARE_RE.captures(path) {
                let (Some(a), Some(b)) = (self.sha_of(&m[1]), self.sha_of(&m[2])) else {
                    return Ok(not_found());
                };
                let from_a: HashSet<String> = self.ancestors(&a).into_iter().collect();
                let Some(base) = self.ancestors(&b).into_iter().find(|s| from_a.contains(s)) else {
                    return Ok(reply(404, &json!({ "message": "No common ancestor" })));
                };
                return Ok(reply(200, &json!({ "merge_base_commit": { "sha": base } })));
            }
        }
        if method == "DELETE" {
            if let Some(name) = capture(&REFS_RE, path) {
                return Ok(
                    if self.branches.borrow_mut().shift_remove(&name).is_some() {
                        HttpResponse::new(204, Vec::new())
                    } else {
                        reply(422, &json!({}))
                    },
                );
            }
        }
        if method == "PUT" {
            if let Some(file) = capture(&CONTENTS_RE, path) {
                // GitHub writes the default branch when none is named.
                let name = body_text(body, "branch").unwrap_or_else(|| "main".to_owned());
                if !self.branches.borrow().contains_key(&name) {
                    return Ok(reply(404, &json!({ "message": "Branch not found" })));
                }
                let race = self.races.borrow_mut().pop_front();
                if let Some(race) = race {
                    race(
                        &mut self
                            .branches
                            .borrow_mut()
                            .get_mut(&name)
                            .expect("the branch exists")
                            .files,
                    );
                }
                let existing = self.file(&name, &file);
                let sent_sha = body.and_then(|b| b.get("sha"));
                match &existing {
                    Some(existing) => {
                        if sent_sha.and_then(Value::as_str)
                            != Some(self.blob_sha(existing).as_str())
                        {
                            return Ok(reply(
                                self.stale_status.get().unwrap_or(409),
                                &json!({ "message": "sha does not match" }),
                            ));
                        }
                    }
                    None => {
                        let sent = match sent_sha {
                            None | Some(Value::Null) => false,
                            Some(Value::String(sha)) => !sha.is_empty(),
                            Some(_) => true,
                        };
                        if sent {
                            return Ok(reply(
                                self.stale_status.get().unwrap_or(422),
                                &json!({ "message": "sha for a missing file" }),
                            ));
                        }
                    }
                }
                let text = from_base64(&body_text(body, "content").unwrap_or_default())?;
                self.commit_to(&name, &file, &text);
                return Ok(reply(
                    if existing.is_none() { 201 } else { 200 },
                    &json!({ "content": { "path": file } }),
                ));
            }
        }
        if method == "GET" && path == "/pulls" {
            // The open ones (the relay asks for state=open), newest first as GitHub lists them; pages of
            // per_page.
            let number = |name: &str, default: usize| {
                query(&url, name)
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(default)
            };
            let per = number("per_page", 30);
            let page = number("page", 1);
            let mut open = self.open_pulls();
            open.sort_by(|a, b| b.number.cmp(&a.number));
            let listed: Vec<Value> = open
                .iter()
                .skip((page - 1) * per)
                .take(per)
                .map(|p| self.raw_pull(p))
                .collect();
            return Ok(reply(200, &Value::Array(listed)));
        }
        if method == "POST" && path == "/pulls" {
            let head = body_text(body, "head");
            if self
                .open_pulls()
                .iter()
                .any(|p| Some(&p.head) == head.as_ref() && !p.fork)
            {
                return Ok(reply(
                    422,
                    &json!({ "message": "A pull request already exists" }),
                ));
            }
            let number = self
                .pulls
                .borrow()
                .iter()
                .map(|p| p.number)
                .max()
                .unwrap_or(0)
                .max(0)
                + 1;
            let pull = Pull {
                number,
                title: body_text(body, "title").unwrap_or_default(),
                head: head.unwrap_or_default(),
                base: body_text(body, "base").unwrap_or_default(),
                body: body_text(body, "body").unwrap_or_default(),
                labels: Vec::new(),
                state: None,
                fork: false,
                user: self.author.borrow().clone(),
                comments: None,
            };
            self.pulls.borrow_mut().push(pull.clone());
            return Ok(reply(201, &self.raw_pull(&pull)));
        }
        if let Some(number) = capture(&PULL_RE, path).and_then(|n| n.parse::<i64>().ok()) {
            if method == "GET" {
                return Ok(match self.pull(number) {
                    Some(pull) => reply(200, &self.raw_pull(&pull)),
                    None => not_found(),
                });
            }
            if method == "PATCH" {
                let patched = {
                    let mut pulls = self.pulls.borrow_mut();
                    pulls.iter_mut().find(|p| p.number == number).map(|pull| {
                        if let Some(text) = body_text(body, "body") {
                            pull.body = text;
                        }
                        if let Some(title) = body_text(body, "title") {
                            pull.title = title;
                        }
                        if let Some(state) = body_text(body, "state") {
                            pull.state = Some(state);
                        }
                        pull.clone()
                    })
                };
                return Ok(match patched {
                    Some(pull) => reply(200, &self.raw_pull(&pull)),
                    None => not_found(),
                });
            }
        }
        if method == "POST" {
            if let Some(number) = capture(&COMMENTS_RE, path).and_then(|n| n.parse::<i64>().ok()) {
                let mut pulls = self.pulls.borrow_mut();
                let Some(pull) = pulls.iter_mut().find(|p| p.number == number) else {
                    return Ok(not_found());
                };
                let comments = pull.comments.get_or_insert_with(Vec::new);
                comments.push(body_text(body, "body").unwrap_or_default());
                return Ok(reply(201, &json!({ "id": comments.len() })));
            }
            if let Some(number) = capture(&LABELS_RE, path).and_then(|n| n.parse::<i64>().ok()) {
                let mut pulls = self.pulls.borrow_mut();
                let Some(pull) = pulls.iter_mut().find(|p| p.number == number) else {
                    return Ok(reply(404, &json!({})));
                };
                let labels: Vec<String> = body
                    .and_then(|b| b.get("labels"))
                    .and_then(Value::as_array)
                    .map(|labels| labels.iter().map(js::string_of).collect())
                    .unwrap_or_default();
                pull.labels.extend(labels.iter().cloned());
                return Ok(reply(
                    200,
                    &Value::Array(labels.iter().map(|name| json!({ "name": name })).collect()),
                ));
            }
        }
        Ok(not_found())
    }
}

#[async_trait(?Send)]
impl Fetch for FakeGitHub {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        // An answer is never there at once: whatever else is running goes on first.
        tick().await;
        self.answer(request).await
    }
}

/// A query parameter of a URL.
fn query(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// A public repository as GET /repos answers it, and its releases (one with a Windows zip when None).
pub fn public_repo(
    full_name: &str,
    patch: Option<Value>,
    releases: Option<Vec<Value>>,
) -> OtherRepo {
    let mut info = Map::new();
    info.insert("full_name".to_owned(), json!(full_name));
    info.insert("private".to_owned(), json!(false));
    info.insert("visibility".to_owned(), json!("public"));
    info.insert("disabled".to_owned(), json!(false));
    info.insert("archived".to_owned(), json!(false));
    info.insert("fork".to_owned(), json!(false));
    if let Some(Value::Object(patch)) = patch {
        for (k, v) in patch {
            info.insert(k, v);
        }
    }
    OtherRepo {
        info,
        releases: releases.unwrap_or_else(|| {
            vec![json!({
                "tag_name": "v1.0.0",
                "draft": false,
                "prerelease": false,
                "assets": [{ "name": "Game-win64.zip" }]
            })]
        }),
    }
}

fn pull_url(n: i64) -> String {
    format!("https://github.com/jeremybris/PlayOut-metadata/pull/{n}")
}

fn reply(status: u16, body: &Value) -> HttpResponse {
    HttpResponse::new(status, js::json_stringify(body)).header("Content-Type", "application/json")
}
