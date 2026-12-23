//! The few GitHub REST calls the owner's PlayOut makes on jeremybris/PlayOut-metadata with the fine-grained token
//! (Settings › Metadata › Cloud metadata): check the token, read and write games/<key>.json, list the open suggestions
//! and merge or close them. The token only ever travels in the Authorization header: never in a URL, never in a log
//! line or an error message.
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::{alphabet, Engine};
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream};
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use playout_shared::metadata_cloud::METADATA_REPO;
use playout_shared::translate_vars;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::i18n::t_main;

const API: &str = "https://api.github.com";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct GitHubError {
    pub message: String,
    /// The HTTP status GitHub answered with; 0 when GitHub could not be reached.
    pub status: u16,
}

impl GitHubError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        GitHubError {
            message: message.into(),
            status,
        }
    }
}

/// What a [`Fetch`] is asked for (`fetch(url, { method, headers, body })`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: String,
    /// "GET", "PUT", "POST", "PATCH" or "DELETE".
    pub method: String,
    /// Header names as written ('Authorization', 'Accept').
    pub headers: IndexMap<String, String>,
    pub body: Option<String>,
}

/// The answer to a [`FetchRequest`] (the parts of a Fetch `Response` the metadata cloud reads).
pub struct FetchResponse {
    pub status: u16,
    /// Header names in lower case.
    pub headers: IndexMap<String, String>,
    /// `response.body`; None when there is none.
    pub body: Option<BoxStream<'static, anyhow::Result<Bytes>>>,
}

impl FetchResponse {
    /// An answer whose whole body is at hand (tests).
    pub fn new(status: u16, body: impl Into<Bytes>) -> Self {
        let body: Bytes = body.into();
        FetchResponse {
            status,
            headers: IndexMap::new(),
            body: Some(stream::once(async move { Ok(body) }).boxed()),
        }
    }

    /// An answer without a body (a 204, a 304).
    pub fn empty(status: u16) -> Self {
        FetchResponse {
            status,
            headers: IndexMap::new(),
            body: None,
        }
    }

    /// `new Response(JSON.stringify(body), { status })` (tests).
    pub fn json(status: u16, body: &Value) -> Self {
        FetchResponse::new(status, body.to_string()).with_header("Content-Type", "application/json")
    }

    /// The same answer with one more header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers
            .insert(name.to_ascii_lowercase(), value.to_string());
        self
    }

    /// `response.ok`.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// `response.headers.get(name)`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// The whole body (`response.arrayBuffer()`).
    pub async fn bytes(&mut self) -> anyhow::Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        if let Some(mut body) = self.body.take() {
            while let Some(chunk) = body.next().await {
                out.extend_from_slice(&chunk?);
            }
        }
        Ok(out)
    }

    /// `response.json()`: an error when the body is not JSON.
    pub async fn json_body(&mut self) -> anyhow::Result<Value> {
        let bytes = self.bytes().await?;
        let text = String::from_utf8_lossy(&bytes);
        // As the Fetch API's text decoding: a byte order mark is not part of the text.
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        Ok(serde_json::from_str(text)?)
    }
}

/// The HTTP seam (`typeof fetch`). A call is cancelled by dropping its future.
pub type Fetch =
    Arc<dyn Fn(FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>> + Send + Sync>;

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        // As fetch: up to 20 redirects are followed.
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()
        .unwrap_or_default()
});

/// The real thing: one request through `reqwest`.
pub fn default_fetch() -> Fetch {
    Arc::new(|request: FetchRequest| {
        async move {
            let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
            let mut builder = CLIENT.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            let response = builder.send().await?;
            let status = response.status().as_u16();
            let mut headers: IndexMap<String, String> = IndexMap::new();
            for (name, value) in response.headers() {
                let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
                // A header sent twice reads as its values joined, as in the Fetch API.
                match headers.get_mut(name.as_str()) {
                    Some(existing) => {
                        existing.push_str(", ");
                        existing.push_str(&value);
                    }
                    None => {
                        headers.insert(name.as_str().to_string(), value);
                    }
                }
            }
            let body = response
                .bytes_stream()
                .map(|chunk| chunk.map_err(anyhow::Error::from))
                .boxed();
            Ok(FetchResponse {
                status,
                headers,
                body: Some(body),
            })
        }
        .boxed()
    })
}

/// `AbortSignal.timeout(ms)` over one step of a request: the step's result, or the timeout's error at `deadline`.
async fn within<T>(
    deadline: Instant,
    work: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout_at(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("The operation was aborted due to timeout")),
    }
}

#[derive(Clone, Default)]
pub struct GitHubClientOptions {
    pub token: String,
    /// Default: `reqwest`.
    pub fetch: Option<Fetch>,
    pub owner: Option<String>,
    pub repo: Option<String>,
    /// Per-request time limit (default 20 s).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestInfo {
    pub number: i64,
    pub url: String,
    pub title: String,
    pub created_at: String,
    pub labels: Vec<String>,
    pub head_sha: String,
    /// The base branch commit the pull request was last compared with.
    pub base_sha: String,
    pub head_ref: String,
    /// The head branch lives in the metadata repository itself (the relay's suggest/... branches).
    pub head_in_repo: bool,
}

/// What `check_access` answers: the token's account and whether it may write to the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubAccess {
    pub login: String,
    pub can_write: bool,
}

/// What `read_file` answers: a file's text and its blob sha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubFile {
    pub text: String,
    pub sha: String,
}

/// What `write_file` is given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteFileOptions {
    pub path: String,
    pub branch: String,
    pub text: String,
    pub message: String,
    /// The blob being replaced; None (or empty) for a new file.
    pub sha: Option<String>,
}

/// What `encodeURIComponent` leaves as it is, besides letters and digits: `- _ . ! ~ * ' ( )`.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// JS `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    utf8_percent_encode(text, URI_COMPONENT).to_string()
}

fn encode_path(path: &str) -> String {
    path.split('/')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/")
}

pub fn to_base64(text: &str) -> String {
    STANDARD.encode(text.as_bytes())
}

/// Node's base64 decoding is forgiving: with or without padding, and the last character's spare bits may be set.
const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// `Buffer.from(b64.replace(/\s+/g, ''), 'base64').toString('utf8')`: as Node reads base64, characters that are not
/// base64 are skipped (the URL-safe `-` and `_` count as `+` and `/`), the text ends at the first `=`, and bytes
/// that are not UTF-8 become U+FFFD.
pub fn from_base64(b64: &str) -> String {
    let mut clean: Vec<u8> = Vec::with_capacity(b64.len());
    for byte in b64.bytes() {
        match byte {
            b'=' => break,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => clean.push(byte),
            b'-' => clean.push(b'+'),
            b'_' => clean.push(b'/'),
            _ => {}
        }
    }
    // One character alone carries less than a byte: Node drops it.
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    let bytes = LENIENT_BASE64.decode(&clean).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `text.slice(0, max)`, counted in UTF-16 units as JS does.
fn utf16_prefix(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// A JSON value's text field (`value.name` when it is a string).
fn text_of(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// A pull request as the API returns it (RawPull) into a PullRequestInfo. `full`: "<owner>/<repo>" in lower case.
///
/// PORT-NOTE: the TS trusted GitHub's shape (a pull request without `head` threw a TypeError, a missing text field
/// stayed undefined). Here a pull request without `head` is an error with a message, and a missing number or text
/// is 0 or ''.
fn pull_info(p: &Value, full: &str) -> anyhow::Result<PullRequestInfo> {
    let head = p
        .get("head")
        .filter(|head| head.is_object())
        .ok_or_else(|| {
            GitHubError::new("GitHub returned a pull request in an unexpected form", 502)
        })?;
    let labels = p
        .get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .map(|label| text_of(label.get("name")).unwrap_or(""))
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let head_repo = head
        .get("repo")
        .and_then(|repo| text_of(repo.get("full_name")))
        .unwrap_or("");
    Ok(PullRequestInfo {
        number: p.get("number").and_then(Value::as_i64).unwrap_or(0),
        url: text_of(p.get("html_url")).unwrap_or("").to_string(),
        title: text_of(p.get("title")).unwrap_or("").to_string(),
        created_at: text_of(p.get("created_at")).unwrap_or("").to_string(),
        labels,
        head_sha: text_of(head.get("sha")).unwrap_or("").to_string(),
        base_sha: p
            .get("base")
            .and_then(|base| text_of(base.get("sha")))
            .unwrap_or("")
            .to_string(),
        head_ref: text_of(head.get("ref")).unwrap_or("").to_string(),
        head_in_repo: head_repo.to_lowercase() == full,
    })
}

pub struct GitHubClient {
    token: String,
    do_fetch: Fetch,
    pub owner: String,
    pub repo: String,
    timeout_ms: u64,
}

impl GitHubClient {
    pub fn new(options: GitHubClientOptions) -> Self {
        GitHubClient {
            token: options.token,
            do_fetch: options.fetch.unwrap_or_else(default_fetch),
            owner: options
                .owner
                .unwrap_or_else(|| METADATA_REPO.owner.to_string()),
            repo: options
                .repo
                .unwrap_or_else(|| METADATA_REPO.repo.to_string()),
            timeout_ms: options.timeout_ms.unwrap_or(20_000),
        }
    }

    /// One call of the API: the JSON it answers (`Value::Null` for a 204). A refusal or an unreachable GitHub is a
    /// [`GitHubError`].
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> anyhow::Result<Value> {
        let mut headers: IndexMap<String, String> = IndexMap::new();
        headers.insert(
            "Authorization".to_string(),
            format!("Bearer {}", self.token),
        );
        headers.insert(
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        );
        headers.insert("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string());
        headers.insert("User-Agent".to_string(), "PlayOut".to_string());
        if body.is_some() {
            headers.insert("Content-Type".to_string(), "application/json".to_string());
        }
        let request = FetchRequest {
            url: format!("{API}{path}"),
            method: method.to_string(),
            headers,
            body: body.map(|body| body.to_string()),
        };
        // AbortSignal.timeout: the limit covers the request and the reading of its answer.
        let deadline = Instant::now() + Duration::from_millis(self.timeout_ms);
        let mut res = match within(deadline, (self.do_fetch)(request)).await {
            Ok(res) => res,
            Err(err) => {
                return Err(GitHubError::new(
                    t_main(
                        "mainMetadataCloud.githubUnreachable",
                        Some(&translate_vars! { "error" => err.to_string() }),
                    ),
                    0,
                )
                .into());
            }
        };
        if !res.ok() {
            // No JSON body (or none in time): the status alone.
            let detail = match within(deadline, res.json_body()).await {
                Ok(answer) => text_of(answer.get("message")).unwrap_or("").to_string(),
                Err(_) => String::new(),
            };
            let message = if detail.is_empty() {
                format!("GitHub answered {}", res.status)
            } else {
                format!(
                    "GitHub answered {}: {}",
                    res.status,
                    utf16_prefix(&detail, 200)
                )
            };
            return Err(GitHubError::new(message, res.status).into());
        }
        if res.status == 204 {
            return Ok(Value::Null);
        }
        within(deadline, res.json_body()).await
    }

    fn repo_path(&self, path: &str) -> String {
        format!(
            "/repos/{}/{}{}",
            encode_uri_component(&self.owner),
            encode_uri_component(&self.repo),
            path
        )
    }

    /// `<owner>/<repo>` in lower case, as a pull request's `head.repo.full_name` is compared.
    fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo).to_lowercase()
    }

    /// The token's account and whether it may write to the repository.
    pub async fn check_access(&self) -> anyhow::Result<GitHubAccess> {
        let user = self.call("GET", "/user", None).await?;
        let repo = self.call("GET", &self.repo_path(""), None).await?;
        let permission = |name: &str| {
            repo.get("permissions").and_then(|p| p.get(name)) == Some(&Value::Bool(true))
        };
        Ok(GitHubAccess {
            login: text_of(user.get("login")).unwrap_or("").to_string(),
            can_write: permission("push") || permission("admin"),
        })
    }

    /// A file's text and blob sha on `ref`; None when it does not exist.
    pub async fn read_file(&self, path: &str, r#ref: &str) -> anyhow::Result<Option<GitHubFile>> {
        let answer = self
            .call(
                "GET",
                &self.repo_path(&format!(
                    "/contents/{}?ref={}",
                    encode_path(path),
                    encode_uri_component(r#ref)
                )),
                None,
            )
            .await;
        let r = match answer {
            Ok(r) => r,
            Err(err) => {
                if err
                    .downcast_ref::<GitHubError>()
                    .is_some_and(|e| e.status == 404)
                {
                    return Ok(None);
                }
                return Err(err);
            }
        };
        let content = match (text_of(r.get("encoding")), text_of(r.get("content"))) {
            (Some("base64"), Some(content)) => content,
            _ => {
                return Err(GitHubError::new(
                    format!("GitHub returned {path} in an unexpected form"),
                    502,
                )
                .into());
            }
        };
        Ok(Some(GitHubFile {
            text: from_base64(content),
            sha: text_of(r.get("sha")).unwrap_or("").to_string(),
        }))
    }

    /// Create or update a file on `branch` (sha = the blob being replaced).
    pub async fn write_file(&self, opts: WriteFileOptions) -> anyhow::Result<()> {
        let mut body = json!({
            "message": opts.message,
            "content": to_base64(&opts.text),
            "branch": opts.branch,
        });
        if let Some(sha) = opts.sha.filter(|sha| !sha.is_empty()) {
            body["sha"] = Value::String(sha);
        }
        self.call(
            "PUT",
            &self.repo_path(&format!("/contents/{}", encode_path(&opts.path))),
            Some(body),
        )
        .await?;
        Ok(())
    }

    /// Open pull requests carrying `label`, newest first (at most 100).
    pub async fn open_pull_requests(&self, label: &str) -> anyhow::Result<Vec<PullRequestInfo>> {
        let pulls = self
            .call(
                "GET",
                &self.repo_path("/pulls?state=open&per_page=100&sort=created&direction=desc"),
                None,
            )
            .await?;
        let pulls = pulls.as_array().ok_or_else(|| {
            GitHubError::new(
                "GitHub returned the pull requests in an unexpected form",
                502,
            )
        })?;
        let full = self.full_name();
        let mut out: Vec<PullRequestInfo> = Vec::new();
        for p in pulls {
            let info = pull_info(p, &full)?;
            if info.labels.iter().any(|l| l == label) {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// The paths a pull request changes (at most 100).
    pub async fn pull_request_files(&self, number: i64) -> anyhow::Result<Vec<String>> {
        let files = self
            .call(
                "GET",
                &self.repo_path(&format!("/pulls/{number}/files?per_page=100")),
                None,
            )
            .await?;
        let files = files.as_array().ok_or_else(|| {
            GitHubError::new(
                "GitHub returned the pull request's files in an unexpected form",
                502,
            )
        })?;
        Ok(files
            .iter()
            .map(|f| text_of(f.get("filename")).unwrap_or("").to_string())
            .collect())
    }

    pub async fn pull_request(&self, number: i64) -> anyhow::Result<PullRequestInfo> {
        let p = self
            .call("GET", &self.repo_path(&format!("/pulls/{number}")), None)
            .await?;
        pull_info(&p, &self.full_name())
    }

    /// Merge (squash) a pull request; `sha` = the head the owner reviewed.
    pub async fn merge_pull_request(
        &self,
        number: i64,
        sha: &str,
        title: &str,
    ) -> anyhow::Result<()> {
        self.call(
            "PUT",
            &self.repo_path(&format!("/pulls/{number}/merge")),
            Some(json!({ "merge_method": "squash", "sha": sha, "commit_title": title })),
        )
        .await?;
        Ok(())
    }

    /// Add a comment to a pull request (its issue thread).
    pub async fn comment_on_pull_request(&self, number: i64, body: &str) -> anyhow::Result<()> {
        self.call(
            "POST",
            &self.repo_path(&format!("/issues/{number}/comments")),
            Some(json!({ "body": body })),
        )
        .await?;
        Ok(())
    }

    pub async fn close_pull_request(&self, number: i64) -> anyhow::Result<()> {
        self.call(
            "PATCH",
            &self.repo_path(&format!("/pulls/{number}")),
            Some(json!({ "state": "closed" })),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_branch(&self, branch: &str) -> anyhow::Result<()> {
        self.call(
            "DELETE",
            &self.repo_path(&format!("/git/refs/heads/{}", encode_path(branch))),
            None,
        )
        .await?;
        Ok(())
    }
}
