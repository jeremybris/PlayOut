// Port of src/main/scrapers/http.test.ts.
//
// The TS stubbed the global `fetch`; here the transport seam of http.rs is stubbed (`set_fetch_for_tests`). The waits
// the TS measured with the real clock are measured on tokio's paused clock, so they are exact.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Value};
use tokio::time::Instant;

use super::http::{
    build_url, http_json, http_text, redact_url, set_fetch_for_tests, FetchError, FetchRequest,
    FetchResponse, HttpAttempt, HttpError, HttpOptions, Limiter, QueryValue, RateLimiter,
    RequestInit,
};
use crate::logger::create_logger;

fn response(status: u16, body: &str, headers: &[(&str, &str)]) -> FetchResponse {
    FetchResponse {
        status,
        status_text: None,
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        body: body.as_bytes().to_vec(),
    }
}

fn with_status_text(mut res: FetchResponse, status_text: &str) -> FetchResponse {
    res.status_text = Some(status_text.to_string());
    res
}

/// The installed stub: the requests it saw. Dropping it removes the stub (`vi.unstubAllGlobals()`).
struct FetchMock {
    calls: Arc<Mutex<Vec<FetchRequest>>>,
}

impl FetchMock {
    fn calls(&self) -> Vec<FetchRequest> {
        self.calls.lock().clone()
    }
}

impl Drop for FetchMock {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

/// `mockResolvedValueOnce` / `mockRejectedValueOnce` for each answer, in order.
fn stub_fetch(responses: Vec<Result<FetchResponse, FetchError>>) -> FetchMock {
    let calls: Arc<Mutex<Vec<FetchRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        recorded.lock().push(request);
        let next = queue.lock().pop_front();
        async move {
            match next {
                Some(Ok(res)) => Ok(res),
                Some(Err(err)) => Err(anyhow::Error::new(err)),
                None => Err(anyhow::anyhow!("no answer left for this request")),
            }
        }
        .boxed()
    })));
    FetchMock { calls }
}

fn http_error(err: &anyhow::Error) -> &HttpError {
    err.downcast_ref::<HttpError>().expect("an HttpError")
}

fn options() -> HttpOptions {
    HttpOptions::default()
}

// --- redactUrl / buildUrl ---

#[test]
fn masks_credential_query_parameters_and_keeps_the_rest() {
    let url = "https://api.screenscraper.fr/api2/jeuInfos.php?devid=dev&devpassword=s3cret&softname=PlayOut&ssid=me&sspassword=pw&romnom=a%20b.nes";
    let redacted = redact_url(url);
    assert!(!redacted.contains("s3cret"));
    assert!(!redacted.contains("=pw"));
    assert!(redacted.contains("softname=PlayOut"));
    assert!(redacted.contains("romnom=a+b.nes"));
    assert_eq!(
        redact_url("not a url?apikey=abc&x=1"),
        "not a url?apikey=***&x=1"
    );
    assert_eq!(
        redact_url("https://example.com/path"),
        "https://example.com/path"
    );
    // Store-account secrets: OAuth codes and refresh tokens never reach a log line either.
    let oauth = redact_url(
        "https://auth.gog.com/token?client_id=1&client_secret=2&grant_type=refresh_token&refresh_token=SECRET_REFRESH&code=C0DE&webapi_token=W",
    );
    assert!(!oauth.contains("SECRET_REFRESH"));
    assert!(!oauth.contains("C0DE"));
    assert!(!oauth.contains("webapi_token=W"));
    assert!(oauth.contains("grant_type=refresh_token"));
}

#[test]
fn builds_urls_and_skips_undefined_values() {
    let url = build_url(
        "https://api.thegamesdb.net/v1/Games/ByGameName",
        &[
            ("apikey", "k".into()),
            ("name", "Super Mario Bros. 3".into()),
            ("filter[platform]", 7.into()),
            ("page", QueryValue::Null),
            ("include", None::<&str>.into()),
        ],
    )
    .expect("a valid URL");
    assert_eq!(
        url,
        "https://api.thegamesdb.net/v1/Games/ByGameName?apikey=k&name=Super+Mario+Bros.+3&filter%5Bplatform%5D=7"
    );
}

// --- httpJson ---

#[tokio::test(start_paused = true)]
async fn parses_json_and_sends_a_user_agent() {
    let mock = stub_fetch(vec![Ok(response(200, r#"{"ok":true}"#, &[]))]);
    let data = http_json::<Value>(
        "https://example.com/x",
        RequestInit {
            headers: [("Authorization".to_string(), "Bearer k".to_string())]
                .into_iter()
                .collect(),
            ..RequestInit::default()
        },
        None,
    )
    .await
    .expect("the JSON body");
    assert_eq!(data, json!({ "ok": true }));
    let calls = mock.calls();
    assert_eq!(calls[0].url, "https://example.com/x");
    assert!(calls[0]
        .header("user-agent")
        .is_some_and(|agent| agent.starts_with("PlayOut/")));
    assert_eq!(calls[0].header("authorization"), Some("Bearer k"));
    // `init.signal` (the timeout's AbortSignal): the timeout is the transport's caller's here, see
    // times_out_slow_responses.
}

#[tokio::test(start_paused = true)]
async fn retries_429_and_5xx_with_backoff_honouring_retry_after_then_succeeds() {
    let mock = stub_fetch(vec![
        Ok(response(429, "slow down", &[("retry-after", "0")])),
        Ok(response(503, "down", &[])),
        Ok(response(200, "[1]", &[])),
    ]);
    let start = Instant::now();
    let data = http_json::<Vec<i64>>(
        "https://example.com/r",
        None,
        HttpOptions {
            backoff_base_ms: Some(5),
            ..options()
        },
    )
    .await
    .expect("the third answer");
    assert_eq!(data, vec![1]);
    assert_eq!(mock.calls().len(), 3);
    assert!(start.elapsed().as_millis() >= 5 + 10 - 2);
}

/// Collects the lines logged on this thread while it lives (the TS passed a `log` with its own `debug`).
struct LogCapture(Arc<Mutex<Vec<String>>>);

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.push_str(&format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for LogCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0.lock().push(visitor.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test(start_paused = true)]
async fn waits_the_fixed_delays_ms_between_retries_and_reports_every_attempt() {
    let _mock = stub_fetch(vec![
        Ok(with_status_text(response(502, "bad", &[]), "Bad Gateway")),
        Ok(with_status_text(
            response(502, "bad", &[("retry-after", "0")]),
            "Bad Gateway",
        )),
        Ok(response(200, "[1]", &[])),
    ]);
    let attempts: Arc<Mutex<Vec<HttpAttempt>>> = Arc::new(Mutex::new(Vec::new()));
    let retry_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = create_logger("scrapers:http-test");
    let _capture = tracing::subscriber::set_default(LogCapture(retry_lines.clone()));
    let seen = attempts.clone();
    let start = Instant::now();
    let data = http_json::<Vec<i64>>(
        "https://example.com/r?key=SECRET",
        None,
        HttpOptions {
            retries: Some(3),
            delays_ms: Some(vec![20, 40]),
            on_attempt: Some(Arc::new(move |a: &HttpAttempt| seen.lock().push(a.clone()))),
            log: Some(log),
            ..options()
        },
    )
    .await
    .expect("the third answer");
    assert_eq!(data, vec![1]);
    assert!(start.elapsed().as_millis() >= 20 + 40 - 4);
    let attempts = attempts.lock().clone();
    assert_eq!(
        attempts
            .iter()
            .map(|a| (a.attempt, a.attempts, a.status, a.retry_in_ms))
            .collect::<Vec<_>>(),
        vec![
            (1, 4, 502, Some(20)),
            (2, 4, 502, Some(40)),
            (3, 4, 200, None)
        ]
    );
    assert_eq!(attempts[0].status_text.as_deref(), Some("Bad Gateway"));
    assert_eq!(attempts[0].bytes, Some(3));
    assert_eq!(attempts[0].body.as_deref(), Some("bad"));
    assert_eq!(attempts[1].retry_after.as_deref(), Some("0"));
    assert_eq!(attempts[2].body, None);
    assert!(attempts.iter().all(|a| !a.url.contains("SECRET")));
    let retry_lines = retry_lines.lock().clone();
    let expected = Regex::new(r"HTTP 502 .*retry 1/3 in 20 ms").expect("a regex");
    assert!(
        retry_lines
            .first()
            .is_some_and(|line| expected.is_match(line)),
        "retry lines: {retry_lines:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn keeps_the_reason_phrase_on_the_http_error() {
    let _mock = stub_fetch(vec![Ok(with_status_text(
        response(502, "x", &[]),
        "Bad Gateway",
    ))]);
    let err = http_json::<Value>(
        "https://example.com/r",
        None,
        HttpOptions {
            retries: Some(0),
            ..options()
        },
    )
    .await
    .expect_err("a failed request");
    let err = http_error(&err);
    assert_eq!(err.status, 502);
    assert_eq!(err.status_text.as_deref(), Some("Bad Gateway"));
    assert_eq!(
        err.message,
        "HTTP 502 Bad Gateway for https://example.com/r"
    );
    assert_eq!(
        err.to_string(),
        "HTTP 502 Bad Gateway for https://example.com/r"
    );
}

#[tokio::test(start_paused = true)]
async fn gives_up_after_the_configured_retries_and_reports_the_status_url_and_body() {
    let mock = stub_fetch(vec![
        Ok(response(500, "boom", &[])),
        Ok(response(500, "boom", &[])),
    ]);
    let err = http_json::<Value>(
        "https://example.com/f?apikey=zzz",
        None,
        HttpOptions {
            retries: Some(1),
            backoff_base_ms: Some(1),
            ..options()
        },
    )
    .await
    .expect_err("a failed request");
    let err = http_error(&err);
    assert_eq!(err.status, 500);
    assert_eq!(err.url, "https://example.com/f?apikey=***");
    assert!(!err.message.contains("zzz"));
    assert_eq!(err.body.as_deref(), Some("boom"));
    assert_eq!(mock.calls().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn does_not_retry_other_4xx_responses() {
    let mock = stub_fetch(vec![Ok(response(
        401,
        r#"{"success":false,"errors":["Unauthorized"]}"#,
        &[],
    ))]);
    let err = http_json::<Value>(
        "https://example.com/a",
        None,
        HttpOptions {
            backoff_base_ms: Some(1),
            ..options()
        },
    )
    .await
    .expect_err("a failed request");
    assert_eq!(http_error(&err).status, 401);
    assert_eq!(mock.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn retries_network_failures_and_wraps_the_final_one_as_http_error_status_0() {
    let failure = FetchError {
        message: "fetch failed".to_string(),
        cause_code: Some("ECONNREFUSED".to_string()),
        cause_message: None,
    };
    let mock = stub_fetch(vec![Err(failure.clone()), Err(failure)]);
    let err = http_text(
        "https://example.com/n",
        None,
        HttpOptions {
            retries: Some(1),
            backoff_base_ms: Some(1),
            ..options()
        },
    )
    .await
    .expect_err("a failed request");
    let err = http_error(&err);
    assert_eq!(err.status, 0);
    assert!(err.message.contains("ECONNREFUSED"));
    assert_eq!(mock.calls().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn times_out_slow_responses() {
    // An answer that never comes: only the timeout ends the request.
    set_fetch_for_tests(Some(Arc::new(|_request: FetchRequest| {
        futures::future::pending::<anyhow::Result<FetchResponse>>().boxed()
    })));
    let err = http_text(
        "https://example.com/slow",
        None,
        HttpOptions {
            timeout_ms: Some(20),
            retries: Some(0),
            ..options()
        },
    )
    .await
    .expect_err("a timeout");
    set_fetch_for_tests(None);
    assert!(http_error(&err).message.contains("timed out"));
}

#[tokio::test(start_paused = true)]
async fn reports_non_json_bodies_with_the_status_and_an_excerpt() {
    let _mock = stub_fetch(vec![Ok(response(
        200,
        "Erreur de login : Verifier vos identifiants developpeur !",
        &[],
    ))]);
    let err = http_json::<Value>(
        "https://example.com/j",
        None,
        HttpOptions {
            retries: Some(0),
            ..options()
        },
    )
    .await
    .expect_err("no JSON");
    let err = http_error(&err);
    assert_eq!(err.status, 200);
    assert!(err
        .body
        .as_deref()
        .is_some_and(|body| body.contains("Erreur de login")));
}

/// `vi.spyOn(limiter, 'take')`.
struct SpiedLimiter {
    limiter: RateLimiter,
    takes: AtomicUsize,
}

#[async_trait]
impl Limiter for SpiedLimiter {
    async fn take(&self) {
        self.takes.fetch_add(1, Ordering::SeqCst);
        self.limiter.take().await;
    }
}

#[tokio::test(start_paused = true)]
async fn waits_on_the_limiter_before_every_attempt() {
    let limiter = Arc::new(SpiedLimiter {
        limiter: RateLimiter::new(1000.0, 1.0),
        takes: AtomicUsize::new(0),
    });
    let _mock = stub_fetch(vec![
        Ok(response(502, "x", &[])),
        Ok(response(200, "{}", &[])),
    ]);
    http_json::<Value>(
        "https://example.com/l",
        None,
        HttpOptions {
            limiter: Some(limiter.clone() as Arc<dyn Limiter>),
            backoff_base_ms: Some(1),
            ..options()
        },
    )
    .await
    .expect("the second answer");
    assert_eq!(limiter.takes.load(Ordering::SeqCst), 2);
}

// --- RateLimiter ---

#[tokio::test(start_paused = true)]
async fn lets_a_burst_through_immediately_and_spaces_the_rest() {
    let limiter = RateLimiter::new(20.0, 2.0);
    let start = Instant::now();
    limiter.take().await;
    limiter.take().await;
    assert!(start.elapsed().as_millis() < 40);
    let order: Arc<Mutex<Vec<i32>>> = Arc::new(Mutex::new(Vec::new()));
    futures::future::join_all([1, 2, 3, 4].map(|n| {
        let take = limiter.take();
        let order = order.clone();
        async move {
            take.await;
            order.lock().push(n);
        }
    }))
    .await;
    let elapsed = start.elapsed().as_millis();
    // four queued calls at 20/s: slots at 50, 100, 150 and 200 ms after the burst
    assert!(elapsed >= 190, "elapsed {elapsed} ms");
    assert!(elapsed < 600, "elapsed {elapsed} ms");
    assert_eq!(*order.lock(), vec![1, 2, 3, 4]);
}

#[tokio::test(start_paused = true)]
async fn refills_over_time() {
    let limiter = RateLimiter::new(50.0, 1.0);
    limiter.take().await;
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    let start = Instant::now();
    limiter.take().await;
    assert!(start.elapsed().as_millis() < 15);
}

#[test]
fn rejects_a_non_positive_rate() {
    assert!(RateLimiter::try_new(0.0, None).is_err());
    assert!(std::panic::catch_unwind(|| RateLimiter::new(0.0, None)).is_err());
}

// --- Rust only: what `fetch` and `JSON.parse` did for the TS ---

/// The wait an error reports for this Retry-After header.
async fn asked_wait(header: &str) -> Option<i64> {
    let _mock = stub_fetch(vec![Ok(response(429, "x", &[("retry-after", header)]))]);
    let err = http_json::<Value>(
        "https://example.com/w",
        None,
        HttpOptions {
            retries: Some(0),
            ..options()
        },
    )
    .await
    .expect_err("a failed request");
    http_error(&err).retry_after_ms
}

#[tokio::test(start_paused = true)]
async fn reads_a_retry_after_as_a_number_or_any_date_javascript_reads() {
    assert_eq!(asked_wait("1.5").await, Some(1500));
    assert_eq!(asked_wait("-5").await, Some(0));
    // Number('0x10') is 16.
    assert_eq!(asked_wait("0x10").await, Some(16_000));
    assert_eq!(asked_wait("Wed, 21 Oct 2015 07:28:00 GMT").await, Some(0));
    // Date.parse does not mind a wrong day of the week.
    assert_eq!(asked_wait("Mon, 21 Oct 2015 07:28:00 GMT").await, Some(0));
    assert_eq!(asked_wait("soon").await, None);
}

#[tokio::test(start_paused = true)]
async fn an_escaped_lone_surrogate_does_not_lose_the_answer() {
    let body = r#"{"cut":"a\ud83d","pair":"\ud83d\ude00","text":"\\ud83d"}"#;
    let _mock = stub_fetch(vec![Ok(response(200, body, &[]))]);
    let data = http_json::<Value>("https://example.com/s", None, None)
        .await
        .expect("the JSON body");
    assert_eq!(
        data,
        json!({ "cut": "a\u{FFFD}", "pair": "\u{1F600}", "text": "\\ud83d" })
    );
}

/// A server on this PC that gives each answer to one connection, and the requests it got.
async fn serve(answers: Vec<&'static str>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let origin = format!("http://{}", listener.local_addr().expect("an address"));
    let requests = tokio::spawn(async move {
        let mut requests = Vec::new();
        for answer in answers {
            let (mut socket, _) = listener.accept().await.expect("a connection");
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let read = socket.read(&mut chunk).await.expect("the request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            requests.push(String::from_utf8_lossy(&request).to_lowercase());
            socket
                .write_all(answer.as_bytes())
                .await
                .expect("the answer is sent");
            // The client may have closed its side already.
            let _ = socket.shutdown().await;
        }
        requests
    });
    (origin, requests)
}

fn no_retries() -> HttpOptions {
    HttpOptions {
        retries: Some(0),
        ..options()
    }
}

#[tokio::test]
async fn keeps_the_reason_phrase_the_server_sent() {
    let (origin, _requests) = serve(vec![
        "HTTP/1.1 430 Quota Reached\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    ])
    .await;
    let err = http_text(&format!("{origin}/q"), None, no_retries())
        .await
        .expect_err("a failed request");
    let err = http_error(&err);
    assert_eq!(err.status_text.as_deref(), Some("Quota Reached"));
    assert_eq!(
        err.message,
        format!("HTTP 430 Quota Reached for {origin}/q")
    );
}

#[tokio::test]
async fn a_redirect_does_not_name_the_url_it_came_from() {
    let (origin, requests) = serve(vec![
        "HTTP/1.1 302 Found\r\nlocation: /next\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
    ])
    .await;
    let text = http_text(&format!("{origin}/a?apikey=SECRET"), None, no_retries())
        .await
        .expect("the redirect's answer");
    assert_eq!(text, "ok");
    let requests = requests.await.expect("the requests");
    assert!(requests[1].starts_with("get /next "));
    assert!(!requests[1].contains("referer"));
    assert!(!requests[1].contains("secret"));
}

#[tokio::test]
async fn names_a_network_failure_by_nodes_error_code() {
    // A port nothing listens on any more.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let origin = format!("http://{}", listener.local_addr().expect("an address"));
    drop(listener);
    let err = http_text(&origin, None, no_retries())
        .await
        .expect_err("a refused connection");
    let err = http_error(&err);
    assert_eq!(err.status, 0);
    assert!(
        err.message.starts_with("network error: ECONNREFUSED ("),
        "{}",
        err.message
    );
    // The server closes the connection without an answer.
    let (origin, _requests) = serve(vec![""]).await;
    let err = http_text(&origin, None, no_retries())
        .await
        .expect_err("no answer");
    let message = &http_error(&err).message;
    assert!(
        message.starts_with("network error: UND_ERR_SOCKET ("),
        "{message}"
    );
}
