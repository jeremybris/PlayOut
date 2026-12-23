use std::cell::{Cell, RefCell};
use std::rc::Rc;

use indexmap::IndexMap;
use serde_json::{json, Value};

use super::fakes::{Failure, FakeGitHub, FakeKV, Pull};
use crate::http::{HttpRequest, HttpResponse};
use crate::index::{handle, Deps, Env, DEFAULT_MAX_OPEN_SUGGESTIONS};
use crate::js;
use crate::ratelimit::{rate_limit_config, RateLimitConfig, RateLimitEnv};

/// Date.UTC(2026, 10, 16, 12, 30)
const NOW: i64 = 1_794_832_200_000;

#[derive(Default, Clone, Copy)]
struct SendOpts<'a> {
    ip: Option<&'a str>,
    r#type: Option<&'a str>,
    method: Option<&'a str>,
    path: Option<&'a str>,
}

struct Setup {
    gh: Rc<FakeGitHub>,
    kv: Rc<FakeKV>,
    env: RefCell<Env>,
    n: Rc<Cell<u32>>,
}

impl Setup {
    /// Sends `body` (a text as it is, anything else as JSON; nothing with GET).
    async fn send_with(&self, body: Value, opts: SendOpts<'_>) -> HttpResponse {
        let mut request = HttpRequest::new(
            opts.method.unwrap_or("POST"),
            &format!(
                "https://relay.example.workers.dev{}",
                opts.path.unwrap_or("/suggest")
            ),
        )
        .header("Content-Type", opts.r#type.unwrap_or("application/json"))
        .header("CF-Connecting-IP", opts.ip.unwrap_or("203.0.113.7"));
        if opts.method != Some("GET") {
            request = request.body(match &body {
                Value::String(text) => text.clone(),
                other => js::json_stringify(other),
            });
        }
        let n = Rc::clone(&self.n);
        let deps = Deps {
            fetch: Some(self.gh.as_fetch()),
            now: Some(Rc::new(|| NOW)),
            id: Some(Rc::new(move || {
                n.set(n.get() + 1);
                format!("id{}", n.get())
            })),
            sleep: None,
        };
        let env = self.env.borrow().clone();
        handle(&request, &env, Some(&deps))
            .await
            .expect("the relay answers")
    }

    async fn send(&self, body: Value) -> HttpResponse {
        self.send_with(body, SendOpts::default()).await
    }
}

fn setup(files: &[(&str, &str)]) -> Setup {
    let gh = FakeGitHub::new(files);
    let kv = FakeKV::new();
    let env = Env {
        github_token: Some("test-token".to_owned()),
        rate_limit: Some(kv.as_kv()),
        repo_owner: Some("jeremybris".to_owned()),
        repo_name: Some("PlayOut-metadata".to_owned()),
        base_branch: Some("main".to_owned()),
        rate_ip_per_hour: Some("3".to_owned()),
        rate_client_per_hour: Some("2".to_owned()),
        rate_global_per_hour: Some("5".to_owned()),
        ..Env::default()
    };
    Setup {
        gh,
        kv,
        env: RefCell::new(env),
        n: Rc::new(Cell::new(0)),
    }
}

/// `{ key, title, fields, appVersion, clientId, ...extra }`.
fn suggestion_with(fields: Value, extra: Value) -> Value {
    let mut body = json!({
        "key": "steam-620",
        "title": "Portal 2",
        "fields": fields,
        "appVersion": "0.1.138",
        "clientId": "client-0001"
    });
    if let (Value::Object(body), Value::Object(extra)) = (&mut body, extra) {
        for (k, v) in extra {
            body.insert(k, v);
        }
    }
    body
}

fn suggestion(fields: Value) -> Value {
    suggestion_with(fields, json!({}))
}

fn existing() -> String {
    js::json_stringify(&json!({
        "key": "steam-620",
        "title": "Portal 2",
        "fields": { "genres": ["Action"], "hltb": { "main": 5, "extra": 9 } },
        "updatedAt": "2026-01-01T00:00:00.000Z"
    }))
}

fn json_of(res: &HttpResponse) -> Value {
    res.json().expect("the answer is JSON")
}

fn error_of(res: &HttpResponse) -> String {
    json_of(res)["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("the file is JSON")
}

fn suggestion_pull(number: i64, head: &str) -> Pull {
    Pull {
        number,
        title: "Suggestion".to_owned(),
        head: head.to_owned(),
        base: "main".to_owned(),
        body: String::new(),
        labels: vec!["suggestion".to_owned()],
        ..Pull::default()
    }
}

// describe('GET /health')

#[tokio::test]
async fn answers_ok() {
    let s = setup(&[]);
    let res = s
        .send_with(
            Value::Null,
            SendOpts {
                method: Some("GET"),
                path: Some("/health"),
                ..SendOpts::default()
            },
        )
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(json_of(&res), json!({ "ok": true }));
}

#[tokio::test]
async fn it_404s_other_paths_and_405s_wrong_methods() {
    let s = setup(&[]);
    let get = |path: &'static str| SendOpts {
        method: Some("GET"),
        path: Some(path),
        ..SendOpts::default()
    };
    assert_eq!(s.send_with(Value::Null, get("/nope")).await.status, 404);
    assert_eq!(s.send_with(Value::Null, get("/suggest")).await.status, 405);
}

// describe('POST /suggest')

#[tokio::test]
async fn opens_a_labelled_pr_that_merges_the_suggestion_onto_the_cloud_file() {
    let existing = existing();
    let s = setup(&[("games/steam-620.json", &existing)]);
    let res = s
        .send(suggestion(
            json!({ "genres": ["Puzzle"], "hltb": { "main": 8.5 } }),
        ))
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        json_of(&res),
        json!({
            "ok": true,
            "pr": { "number": 1, "url": "https://github.com/jeremybris/PlayOut-metadata/pull/1" }
        })
    );

    let written = parse(
        &s.gh
            .file("suggest/steam-620-id1", "games/steam-620.json")
            .expect("the file is there"),
    );
    assert_eq!(
        written,
        json!({
            "key": "steam-620",
            "title": "Portal 2",
            "fields": { "genres": ["Puzzle"], "hltb": { "main": 8.5 } },
            "updatedAt": js::to_iso_string(NOW).expect("a date")
        })
    );
    // main is untouched until the owner merges.
    assert_eq!(
        s.gh.file("main", "games/steam-620.json"),
        Some(existing.clone())
    );

    let pr = s.gh.pulls.borrow()[0].clone();
    assert_eq!(pr.title, "Suggestion: Portal 2");
    assert_eq!(pr.head, "suggest/steam-620-id1");
    assert_eq!(pr.base, "main");
    assert_eq!(pr.labels, vec!["suggestion"]);
    assert!(pr.body.contains("| Genres | `Action` | `Puzzle` |"));
    assert!(pr
        .body
        .contains("| HowLongToBeat (hours) | `main: 5, extra: 9` | `main: 8.5` |"));
    assert!(s
        .gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.auth.as_deref() == Some("Bearer test-token")));
}

#[tokio::test]
async fn creates_the_file_for_a_game_the_cloud_does_not_have_yet() {
    let s = setup(&[]);
    let res = s.send(suggestion(json!({ "developers": ["Valve"] }))).await;
    assert_eq!(res.status, 200);
    let written = parse(
        &s.gh
            .file("suggest/steam-620-id1", "games/steam-620.json")
            .expect("the file is there"),
    );
    assert_eq!(written["fields"], json!({ "developers": ["Valve"] }));
    let body = s.gh.pulls.borrow()[0].body.clone();
    assert!(body.contains("new file"));
    assert!(body.contains("| Developers | _(none)_ | `Valve` |"));
}

#[tokio::test]
async fn refuses_a_suggestion_that_changes_nothing_without_a_branch() {
    let existing = existing();
    let s = setup(&[("games/steam-620.json", &existing)]);
    let res = s.send(suggestion(json!({ "genres": ["Action"] }))).await;
    assert_eq!(res.status, 409);
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
    assert_eq!(s.gh.pulls.borrow().len(), 0);
}

#[tokio::test]
async fn rejects_invalid_input_before_touching_github_or_kv() {
    let s = setup(&[]);
    let res = s.send(suggestion(json!({ "cover": "http://x" }))).await;
    assert_eq!(res.status, 400);
    assert_eq!(
        json_of(&res),
        json!({ "ok": false, "error": "cover is not an editable field" })
    );
    assert_eq!(s.send(json!("not json")).await.status, 400);
    assert_eq!(
        s.send_with(
            suggestion(json!({ "localPlayers": 1 })),
            SendOpts {
                r#type: Some("text/plain"),
                ..SendOpts::default()
            }
        )
        .await
        .status,
        415
    );
    assert_eq!(s.send(json!("x".repeat(70_000))).await.status, 413);
    assert_eq!(s.gh.calls.borrow().len(), 0);
    assert_eq!(s.kv.puts.borrow().len(), 0);
}

#[tokio::test]
async fn rate_limits_per_client_id_per_ip_and_globally() {
    let s = setup(&[]);
    let client = |id: &str| json!({ "clientId": id });
    let from = |ip: &'static str| SendOpts {
        ip: Some(ip),
        ..SendOpts::default()
    };
    // per clientId: 2 an hour
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 1 })))
            .await
            .status,
        200
    );
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 2 })))
            .await
            .status,
        200
    );
    let limited = s.send(suggestion(json!({ "localPlayers": 3 }))).await;
    assert_eq!(limited.status, 429);
    assert_eq!(limited.headers.get("Retry-After").as_deref(), Some("1800"));
    assert!(error_of(&limited).contains("client"));
    // per IP: 3 an hour
    assert_eq!(
        s.send(suggestion_with(
            json!({ "localPlayers": 4 }),
            client("client-0002")
        ))
        .await
        .status,
        200
    );
    let ip_limited = s
        .send(suggestion_with(
            json!({ "localPlayers": 5 }),
            client("client-0003"),
        ))
        .await;
    assert_eq!(ip_limited.status, 429);
    assert!(error_of(&ip_limited).contains("ip"));
    // global: 5 an hour
    assert_eq!(
        s.send_with(
            suggestion_with(json!({ "localPlayers": 6 }), client("client-0004")),
            from("198.51.100.1")
        )
        .await
        .status,
        200
    );
    assert_eq!(
        s.send_with(
            suggestion_with(json!({ "localPlayers": 7 }), client("client-0005")),
            from("198.51.100.2")
        )
        .await
        .status,
        200
    );
    let global_limited = s
        .send_with(
            suggestion_with(json!({ "localPlayers": 8 }), client("client-0006")),
            from("198.51.100.3"),
        )
        .await;
    assert_eq!(global_limited.status, 429);
    assert!(error_of(&global_limited).contains("global"));
}

#[tokio::test]
async fn a_suggestion_that_changes_nothing_takes_none_of_the_hours_suggestions() {
    let existing = existing();
    let s = setup(&[("games/steam-620.json", &existing)]);
    s.env.borrow_mut().rate_ip_per_hour = Some("5".to_owned());
    // per clientId: 2 an hour, and three that change nothing come first
    for _ in 0..3 {
        assert_eq!(
            s.send(suggestion(json!({ "genres": ["Action"] })))
                .await
                .status,
            409
        );
    }
    let client_keys: Vec<String> =
        s.kv.keys()
            .into_iter()
            .filter(|k| k.starts_with("rl:client:"))
            .collect();
    assert_eq!(client_keys, Vec::<String>::new());
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 1 })))
            .await
            .status,
        200
    );
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 2 })))
            .await
            .status,
        200
    );
    let limited = s.send(suggestion(json!({ "localPlayers": 3 }))).await;
    assert_eq!(limited.status, 429);
    assert!(error_of(&limited).contains("client"));
}

#[tokio::test]
async fn still_bounds_requests_that_change_nothing_and_asks_github_nothing_past_the_bound() {
    let existing = existing();
    let s = setup(&[("games/steam-620.json", &existing)]);
    // per IP: 3 an hour, whatever clientId each request names
    for i in 1..=3 {
        let res = s
            .send(suggestion_with(
                json!({ "genres": ["Action"] }),
                json!({ "clientId": format!("client-000{i}") }),
            ))
            .await;
        assert_eq!(res.status, 409);
    }
    let calls = s.gh.calls.borrow().len();
    let limited = s
        .send(suggestion_with(
            json!({ "genres": ["Action"] }),
            json!({ "clientId": "client-0004" }),
        ))
        .await;
    assert_eq!(limited.status, 429);
    assert_eq!(limited.headers.get("Retry-After").as_deref(), Some("1800"));
    assert!(error_of(&limited).contains("(ip)"));
    assert_eq!(s.gh.calls.borrow().len(), calls);
    // a real suggestion from that address waits too: every request there costs GitHub calls
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 1 })))
            .await
            .status,
        429
    );
    assert_eq!(s.gh.calls.borrow().len(), calls);
    // another address is not held back by it
    assert_eq!(
        s.send_with(
            suggestion(json!({ "localPlayers": 1 })),
            SendOpts {
                ip: Some("198.51.100.1"),
                ..SendOpts::default()
            }
        )
        .await
        .status,
        200
    );
}

#[tokio::test]
async fn a_suggestion_refused_for_the_backlog_takes_none_of_the_hours_suggestions() {
    let s = setup(&[]);
    s.env.borrow_mut().max_open_suggestions = Some("1".to_owned());
    s.env.borrow_mut().rate_ip_per_hour = Some("5".to_owned());
    s.gh.pulls
        .borrow_mut()
        .push(suggestion_pull(1, "suggest/steam-1-x"));
    for _ in 0..2 {
        assert_eq!(
            s.send(suggestion(json!({ "localPlayers": 1 })))
                .await
                .status,
            429
        );
    }
    let client_keys: Vec<String> =
        s.kv.keys()
            .into_iter()
            .filter(|k| k.starts_with("rl:client:"))
            .collect();
    assert_eq!(client_keys, Vec::<String>::new());
    // the owner went through the open ones: both of this client's suggestions for the hour are still there
    s.env.borrow_mut().max_open_suggestions = Some("50".to_owned());
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 1 })))
            .await
            .status,
        200
    );
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 2 })))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn counts_a_request_github_failed_on_before_any_branch_as_turned_away_once() {
    let s = setup(&[]);
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("GET", "/pulls", 500));
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 1 })))
            .await
            .status,
        502
    );
    let hour = NOW.div_euclid(3_600_000);
    let expected: IndexMap<String, String> = IndexMap::from([
        (format!("rl:no:ip:v4:203.0.113.7:{hour}"), "1".to_owned()),
        (format!("rl:no:global:{hour}"), "1".to_owned()),
    ]);
    assert_eq!(*s.kv.data.borrow(), expected);
}

#[test]
fn runs_with_the_deployed_limits_when_the_variables_are_missing() {
    // wrangler.toml's values (src/main/metadata-cloud/relay-limits.test.ts reads the file and compares).
    assert_eq!(
        rate_limit_config(&RateLimitEnv::default(), None),
        RateLimitConfig {
            ip_per_hour: 40.0,
            ip48_per_hour: 60.0,
            client_per_hour: 30.0,
            global_per_hour: 120.0,
            turned_away_global_per_hour: None,
        }
    );
    let env = RateLimitEnv {
        rate_client_per_hour: Some("many".to_owned()),
        ..RateLimitEnv::default()
    };
    assert_eq!(rate_limit_config(&env, None).client_per_hour, 30.0);
    assert_eq!(DEFAULT_MAX_OPEN_SUGGESTIONS, 300);
}

#[tokio::test]
async fn deletes_the_branch_and_reports_an_error_when_github_refuses_the_pr() {
    let s = setup(&[]);
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("POST", "/pulls", 422));
    let res = s.send(suggestion(json!({ "localPlayers": 4 }))).await;
    assert_eq!(res.status, 502);
    assert_eq!(json_of(&res)["ok"], json!(false));
    assert!(!s.gh.branches.borrow().contains_key("suggest/steam-620-id1"));
}

#[tokio::test]
async fn says_so_when_the_token_is_refused() {
    let s = setup(&[]);
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("GET", "/git/ref", 401));
    let res = s.send(suggestion(json!({ "localPlayers": 4 }))).await;
    assert_eq!(res.status, 502);
    assert!(error_of(&res).contains("token"));
}

#[tokio::test]
async fn keeps_the_pr_when_only_the_label_fails() {
    let s = setup(&[]);
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("POST", "/issues/", 403));
    let res = s.send(suggestion(json!({ "localPlayers": 4 }))).await;
    assert_eq!(res.status, 200);
    assert_eq!(s.gh.pulls.borrow().len(), 1);
}

#[tokio::test]
async fn refuses_new_suggestions_while_too_many_wait_for_review() {
    let s = setup(&[]);
    s.env.borrow_mut().max_open_suggestions = Some("2".to_owned());
    s.env.borrow_mut().rate_client_per_hour = Some("50".to_owned());
    // an open pull request from another branch does not count
    s.gh.pulls.borrow_mut().push(Pull {
        number: 99,
        title: "Docs".to_owned(),
        head: "docs".to_owned(),
        base: "main".to_owned(),
        ..Pull::default()
    });
    let key = |k: &str| json!({ "key": k });
    let suggest_pulls = || {
        s.gh.pulls
            .borrow()
            .iter()
            .filter(|p| p.head.starts_with("suggest/"))
            .count()
    };
    assert_eq!(
        s.send(suggestion_with(
            json!({ "localPlayers": 1 }),
            key("steam-1")
        ))
        .await
        .status,
        200
    );
    assert_eq!(
        s.send(suggestion_with(
            json!({ "localPlayers": 2 }),
            key("steam-2")
        ))
        .await
        .status,
        200
    );
    let full = s
        .send(suggestion_with(
            json!({ "localPlayers": 3 }),
            key("steam-3"),
        ))
        .await;
    assert_eq!(full.status, 429);
    assert_eq!(full.headers.get("Retry-After").as_deref(), Some("3600"));
    assert!(error_of(&full).contains("wait for review"));
    // no branch was made for it
    assert_eq!(s.gh.suggest_branches().len(), 2);
    assert_eq!(suggest_pulls(), 2);
    // a game that has an open suggestion still takes a later one: it updates that pull request, adding none
    let update = s
        .send(suggestion_with(
            json!({ "localPlayers": 4 }),
            key("steam-2"),
        ))
        .await;
    assert_eq!(update.status, 200);
    assert_eq!(json_of(&update)["updated"], json!(true));
    assert_eq!(suggest_pulls(), 2);
}

#[tokio::test]
async fn counts_open_suggestions_across_pages() {
    let s = setup(&[]);
    s.env.borrow_mut().max_open_suggestions = Some("150".to_owned());
    for i in 1..=150 {
        s.gh.pulls
            .borrow_mut()
            .push(suggestion_pull(i, &format!("suggest/steam-{i}-x")));
    }
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 1 })))
            .await
            .status,
        429
    );
    let listed =
        s.gh.calls
            .borrow()
            .iter()
            .filter(|c| c.method == "GET" && c.path == "/pulls")
            .count();
    assert_eq!(listed, 2);
}

// The other tests here sign in with the fallback GITHUB_TOKEN; appauth_tests.rs covers the GitHub App.
#[tokio::test]
async fn answers_503_when_the_secret_is_missing() {
    let s = setup(&[]);
    s.env.borrow_mut().github_token = Some(String::new());
    assert_eq!(
        s.send(suggestion(json!({ "localPlayers": 1 })))
            .await
            .status,
        503
    );
}

#[tokio::test]
async fn round_trips_non_ascii_text() {
    let s = setup(&[]);
    s.send(suggestion_with(
        json!({ "title": "Pokémon – 日本語" }),
        json!({ "key": "gba-pokemon-emerald", "title": "Pokémon" }),
    ))
    .await;
    let text =
        s.gh.file(
            "suggest/gba-pokemon-emerald-id1",
            "games/gba-pokemon-emerald.json",
        )
        .expect("the file is there");
    assert_eq!(parse(&text)["title"], json!("Pokémon – 日本語"));
}
