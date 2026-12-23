// At most one open suggestion pull request per game: a later suggestion updates it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use async_trait::async_trait;
use futures::future::LocalBoxFuture;
use regex::Regex;
use serde_json::{json, Value};

use super::fakes::{Branch, Call, Failure, FakeGitHub, FakeKV, Pull, PullUser};
use crate::github::MAX_PULL_PAGES;
use crate::http::{Fetch, HttpRequest, HttpResponse};
use crate::index::{handle, Deps, Env};
use crate::js;

/// Date.UTC(2026, 10, 25, 9, 15)
const NOW: i64 = 1_795_598_100_000;
const KEY: &str = "steam-253750";
const PATH: &str = "games/steam-253750.json";
/// Workers' free plan: 50 subrequests per request; the GitHub App's sign-in may take 2 of them.
const GITHUB_CALL_BUDGET: u32 = 48;

struct Setup {
    gh: Rc<FakeGitHub>,
    kv: Rc<FakeKV>,
    env: RefCell<Env>,
    n: Rc<Cell<u32>>,
    /// GitHub calls each request made, in the order the requests were sent.
    calls_per_request: Rc<RefCell<Vec<u32>>>,
}

/// `gh.fetch`, counting the calls of one request.
struct Counting {
    gh: Rc<FakeGitHub>,
    calls: Rc<RefCell<Vec<u32>>>,
    i: usize,
}

#[async_trait(?Send)]
impl Fetch for Counting {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        self.calls.borrow_mut()[self.i] += 1;
        self.gh.fetch(request).await
    }
}

impl Setup {
    /// Sends a suggestion of `fields` for the game; `extra` replaces or adds properties of the request.
    fn send_with(
        self: &Rc<Self>,
        fields: Value,
        extra: Value,
    ) -> LocalBoxFuture<'static, HttpResponse> {
        let i = {
            let mut calls = self.calls_per_request.borrow_mut();
            calls.push(0);
            calls.len() - 1
        };
        let s = Rc::clone(self);
        Box::pin(async move {
            let mut body = json!({
                "key": KEY,
                "title": "Ikaruga",
                "fields": fields,
                "appVersion": "0.9.71",
                "clientId": "client-0001"
            });
            if let (Value::Object(body), Value::Object(extra)) = (&mut body, extra) {
                for (k, v) in extra {
                    body.insert(k, v);
                }
            }
            let request = HttpRequest::new("POST", "https://relay.example/suggest")
                .header("Content-Type", "application/json")
                .header("CF-Connecting-IP", "203.0.113.7")
                .body(js::json_stringify(&body));
            let n = Rc::clone(&s.n);
            let deps = Deps {
                fetch: Some(Rc::new(Counting {
                    gh: Rc::clone(&s.gh),
                    calls: Rc::clone(&s.calls_per_request),
                    i,
                })),
                now: Some(Rc::new(|| NOW)),
                id: Some(Rc::new(move || {
                    n.set(n.get() + 1);
                    format!("id{}", n.get())
                })),
                sleep: None,
            };
            let env = s.env.borrow().clone();
            handle(&request, &env, Some(&deps))
                .await
                .expect("the relay answers")
        })
    }

    fn send(self: &Rc<Self>, fields: Value) -> LocalBoxFuture<'static, HttpResponse> {
        self.send_with(fields, json!({}))
    }

    fn calls_of(&self, request: usize) -> u32 {
        self.calls_per_request.borrow()[request]
    }

    /// While this request runs, another one (`fields`, from client-0002) runs to its end at the first call
    /// `when` accepts. The other request's answer, once it has run.
    fn race(
        self: &Rc<Self>,
        when: fn(&str, &str) -> bool,
        fields: Value,
    ) -> Rc<RefCell<Option<HttpResponse>>> {
        let other: Rc<RefCell<Option<HttpResponse>>> = Rc::default();
        let started = Rc::new(Cell::new(false));
        let (s, slot) = (Rc::clone(self), Rc::clone(&other));
        *self.gh.on_call.borrow_mut() = Some(Rc::new(move |method: String, path: String| {
            let (s, slot, started, fields) = (
                Rc::clone(&s),
                Rc::clone(&slot),
                Rc::clone(&started),
                fields.clone(),
            );
            Box::pin(async move {
                if when(&method, &path) && !started.replace(true) {
                    let res = s
                        .send_with(fields, json!({ "clientId": "client-0002" }))
                        .await;
                    *slot.borrow_mut() = Some(res);
                }
            })
        }));
        other
    }

    /// `gh.onCall = null`.
    fn end_race(&self) {
        *self.gh.on_call.borrow_mut() = None;
    }
}

fn setup(files: &[(&str, &str)]) -> Rc<Setup> {
    let gh = FakeGitHub::new(files);
    let kv = FakeKV::new();
    let env = Env {
        github_token: Some("test-token".to_owned()),
        rate_limit: Some(kv.as_kv()),
        rate_ip_per_hour: Some("50".to_owned()),
        rate_client_per_hour: Some("50".to_owned()),
        rate_global_per_hour: Some("100".to_owned()),
        ..Env::default()
    };
    Rc::new(Setup {
        gh,
        kv,
        env: RefCell::new(env),
        n: Rc::new(Cell::new(0)),
        calls_per_request: Rc::default(),
    })
}

/// The record a branch holds for the game.
fn file_on(gh: &FakeGitHub, branch: &str) -> Value {
    serde_json::from_str(
        &gh.file(branch, PATH)
            .expect("the branch has the game's file"),
    )
    .expect("it is JSON")
}

fn record(fields: Value) -> String {
    js::json_stringify(&json!({
        "key": KEY,
        "title": "Ikaruga",
        "fields": fields,
        "updatedAt": "2026-01-01T00:00:00.000Z"
    }))
}

/// Calls that changed anything on GitHub (everything but reads).
fn writes(calls: &[Call]) -> Vec<Call> {
    calls
        .iter()
        .filter(|c| c.method != "GET")
        .cloned()
        .collect()
}

/// Open pull requests from the relay's suggest/ branches.
fn open_suggestions(gh: &FakeGitHub) -> Vec<Pull> {
    gh.open_pulls()
        .into_iter()
        .filter(|p| p.head.starts_with("suggest/"))
        .collect()
}

fn numbers(pulls: &[Pull]) -> Vec<i64> {
    pulls.iter().map(|p| p.number).collect()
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

fn pull(number: i64, head: &str, body: &str, labels: &[&str]) -> Pull {
    Pull {
        number,
        title: "x".to_owned(),
        head: head.to_owned(),
        base: "main".to_owned(),
        body: body.to_owned(),
        labels: labels.iter().map(|l| (*l).to_owned()).collect(),
        ..Pull::default()
    }
}

fn opens_a_pull(method: &str, path: &str) -> bool {
    method == "POST" && path == "/pulls"
}

fn moves_a_branch(method: &str, path: &str) -> bool {
    method == "PATCH" && path.starts_with("/git/refs/")
}

/// The answer of the request a race ran.
fn answer_of(other: &Rc<RefCell<Option<HttpResponse>>>) -> HttpResponse {
    other.borrow().clone().expect("the other request ran")
}

// describe('one open suggestion per game')

#[tokio::test]
async fn updates_the_open_pull_request_with_a_second_suggestion_for_the_same_game() {
    let s = setup(&[]);
    let gh = &s.gh;
    let first = s.send(json!({ "difficulty": "hard" })).await;
    assert_eq!(first.status, 200);
    assert_eq!(
        json_of(&first),
        json!({
            "ok": true,
            "pr": { "number": 1, "url": "https://github.com/jeremybris/PlayOut-metadata/pull/1" }
        })
    );
    let first_body = gh.pulls.borrow()[0].body.clone();
    let first_head = gh
        .branch("suggest/steam-253750-id1")
        .expect("the branch")
        .sha;

    // The owner merges something else meanwhile: main moves on.
    gh.commit_to(
        "main",
        "games/steam-620.json",
        &record(json!({ "genres": ["Puzzle"] })),
    );
    let main_sha = gh.branch("main").expect("main").sha;
    let calls_before = gh.calls.borrow().len();

    let second = s
        .send_with(
            json!({ "difficulty": "impossible", "localPlayers": 2 }),
            json!({ "clientId": "client-0002" }),
        )
        .await;
    assert_eq!(second.status, 200);
    assert_eq!(
        json_of(&second),
        json!({
            "ok": true,
            "pr": { "number": 1, "url": "https://github.com/jeremybris/PlayOut-metadata/pull/1" },
            "updated": true
        })
    );

    // No new branch or pull request.
    assert_eq!(gh.pulls.borrow().len(), 1);
    assert_eq!(gh.suggest_branches(), vec!["suggest/steam-253750-id1"]);
    let later: Vec<Call> = gh.all_calls()[calls_before..].to_vec();
    assert!(!later
        .iter()
        .any(|c| c.method == "POST" && c.path == "/pulls"));
    assert!(!later
        .iter()
        .any(|c| c.method == "POST" && c.path == "/git/refs"));

    // Both suggestions combined, newest wins per field.
    assert_eq!(
        file_on(gh, "suggest/steam-253750-id1"),
        json!({
            "key": KEY,
            "title": "Ikaruga",
            "fields": { "difficulty": "impossible", "localPlayers": 2 },
            "updatedAt": js::to_iso_string(NOW).expect("a date")
        })
    );
    // Rebuilt on main's current head: one commit with main's tree (its newer file included) on top of the
    // branch's head and main's head, so the branch only moves forward and its merge base with main is main's
    // head.
    let commit = later
        .iter()
        .find(|c| c.method == "POST" && c.path == "/git/commits")
        .expect("a commit");
    assert_eq!(
        commit.body.as_ref().expect("a body")["parents"],
        json!([first_head, main_sha])
    );
    assert_eq!(
        gh.file("suggest/steam-253750-id1", "games/steam-620.json"),
        Some(record(json!({ "genres": ["Puzzle"] })))
    );
    let moved = later
        .iter()
        .find(|c| c.method == "PATCH" && c.path.starts_with("/git/refs/"))
        .expect("a move");
    assert_eq!(moved.branch.as_deref(), Some("suggest/steam-253750-id1"));
    assert_eq!(moved.body.as_ref().expect("a body")["force"], json!(false));

    // Body: the table for the combined change, the log of both suggestions; the title stays.
    let pr = gh.pulls.borrow()[0].clone();
    assert_eq!(pr.title, "Suggestion: Ikaruga");
    assert!(pr.is_open());
    assert_ne!(pr.body, first_body);
    assert!(pr.body.contains("| Difficulty | _(none)_ | `impossible` |"));
    assert!(pr.body.contains("| Local players | _(none)_ | `2` |"));
    assert!(pr.body.contains("new file"));
    assert!(pr.body.contains("Suggestions as sent (2, oldest first)"));
    let hard = pr
        .body
        .find("\"difficulty\": \"hard\"")
        .expect("the first suggestion is in the log");
    assert!(hard > 0);
    assert!(
        hard < pr
            .body
            .find("\"difficulty\": \"impossible\"")
            .expect("the second suggestion is in the log")
    );
    assert!(pr.body.contains("`2026-11-25 09:15 UTC`"));
    // main is untouched.
    assert_eq!(gh.file("main", PATH), None);
    assert_eq!(gh.branch("main").expect("main").sha, main_sha);
}

#[tokio::test]
async fn keeps_what_main_gained_since_the_pull_request_was_opened() {
    let s = setup(&[(
        PATH,
        &record(json!({ "genres": ["Action"], "difficulty": "medium" })),
    )]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    // The owner corrects the genres on main directly.
    s.gh.commit_to(
        "main",
        PATH,
        &record(json!({ "genres": ["Shooter"], "difficulty": "medium" })),
    );
    assert_eq!(s.send(json!({ "localPlayers": 2 })).await.status, 200);
    assert_eq!(
        file_on(&s.gh, "suggest/steam-253750-id1")["fields"],
        json!({ "genres": ["Shooter"], "difficulty": "hard", "localPlayers": 2 })
    );
    let body = s.gh.pulls.borrow()[0].body.clone();
    assert!(!body.contains("| Genres |"));
    assert!(body.contains("| Difficulty | `medium` | `hard` |"));
    assert!(!body.contains("new file"));
}

#[tokio::test]
async fn closes_the_pull_request_when_the_newest_suggestion_takes_everything_back_to_the_cloud_value(
) {
    let s = setup(&[(PATH, &record(json!({ "difficulty": "medium" })))]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    let res = s.send(json!({ "difficulty": "medium" })).await;
    assert_eq!(res.status, 409);
    assert_eq!(
        json_of(&res),
        json!({ "ok": false, "error": "the suggestion matches the cloud record already" })
    );
    let pr = s.gh.pulls.borrow()[0].clone();
    assert_eq!(pr.state.as_deref(), Some("closed"));
    let comments = pr.comments.expect("a comment");
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("current cloud value"));
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
    assert_eq!(s.gh.pulls.borrow().len(), 1);
    // Only the real change took one of the hour's suggestions; the withdrawal was counted as turned away.
    let hour = NOW.div_euclid(3_600_000);
    assert_eq!(
        s.kv.value(&format!("rl:client:client-0001:{hour}"))
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        s.kv.value(&format!("rl:no:global:{hour}")).as_deref(),
        Some("1")
    );
    // A later suggestion opens a fresh pull request.
    assert_eq!(s.send(json!({ "difficulty": "easy" })).await.status, 200);
    assert_eq!(numbers(&open_suggestions(&s.gh)), vec![2]);
}

#[tokio::test]
async fn writes_nothing_when_the_pull_request_suggests_exactly_this_already() {
    let s = setup(&[]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    let before = s.gh.calls.borrow().len();
    let again = s.send(json!({ "difficulty": "hard" })).await;
    assert_eq!(again.status, 200);
    assert_eq!(json_of(&again)["updated"], json!(true));
    assert_eq!(writes(&s.gh.all_calls()[before..]), Vec::<Call>::new());
    let hour = NOW.div_euclid(3_600_000);
    assert_eq!(
        s.kv.value(&format!("rl:client:client-0001:{hour}"))
            .as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn never_touches_a_pull_request_for_another_game_a_fork_or_another_branch() {
    let s = setup(&[]);
    let gh = &s.gh;
    let others: Vec<Pull> = vec![
        // another game whose key starts the same
        pull(1, "suggest/steam-2537500-aa11", "a", &["suggestion"]),
        // another game whose key is this one plus '-...'
        pull(
            2,
            &format!("suggest/{KEY}-extra-bb22"),
            "b",
            &["suggestion"],
        ),
        // not a suggest/ branch
        pull(3, &format!("docs/{KEY}-cc33"), "c", &["suggestion"]),
        // a fork's branch of the same name
        Pull {
            fork: true,
            ..pull(4, &format!("suggest/{KEY}-dd44"), "d", &["suggestion"])
        },
        // someone's own pull request: no label, not the app
        Pull {
            user: Some(PullUser::new("someone", "User")),
            ..pull(5, &format!("suggest/{KEY}-ee55"), "e", &[])
        },
        // into another branch
        Pull {
            base: "dev".to_owned(),
            ..pull(6, &format!("suggest/{KEY}-ff66"), "f", &["suggestion"])
        },
    ];
    gh.pulls.borrow_mut().extend(others.iter().cloned());
    // Their branches exist here (the fork's aside), so a stray update would show.
    let main = gh.branch("main").expect("main");
    for p in others.iter().filter(|o| !o.fork) {
        gh.branches.borrow_mut().insert(
            p.head.clone(),
            Branch {
                sha: main.sha.clone(),
                files: main.files.clone(),
            },
        );
    }
    let res = s.send(json!({ "difficulty": "hard" })).await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert_eq!(body.get("updated"), None);
    assert_eq!(body["pr"]["number"], json!(7));
    assert_eq!(gh.pulls.borrow()[..6], others[..]);
    let other_numbers = numbers(&others);
    let numbered = Regex::new(r"^/(?:pulls|issues)/([0-9]+)").expect("regex");
    for c in writes(&gh.all_calls()) {
        if let Some(m) = numbered.captures(&c.path) {
            let n: i64 = m[1].parse().expect("a number");
            assert!(!other_numbers.contains(&n), "{} {}", c.method, c.path);
        }
        if let Some(branch) = &c.branch {
            assert_eq!(branch, &format!("suggest/{KEY}-id1"));
        }
    }
}

#[tokio::test]
async fn folds_a_suggestion_into_the_earlier_pull_request_when_two_arrive_at_the_same_moment() {
    let s = setup(&[]);
    // Another request for the same game runs to its end just as this one is about to open its pull request.
    let other = s.race(opens_a_pull, json!({ "localPlayers": 2 }));
    let res = s.send(json!({ "difficulty": "hard" })).await;
    s.end_race();
    let other = answer_of(&other);
    assert_eq!(other.status, 200);
    assert_eq!(json_of(&other)["pr"]["number"], json!(1));

    assert_eq!(res.status, 200);
    assert_eq!(
        json_of(&res),
        json!({
            "ok": true,
            "pr": { "number": 1, "url": "https://github.com/jeremybris/PlayOut-metadata/pull/1" },
            "updated": true
        })
    );
    // One open pull request with both; the later one closed, its branch gone.
    assert_eq!(numbers(&open_suggestions(&s.gh)), vec![1]);
    let closed = s.gh.pull(2).expect("the second pull request");
    assert_eq!(closed.state.as_deref(), Some("closed"));
    assert_eq!(
        closed.comments,
        Some(vec![
            "Combined into #1, the open suggestion for the same game.".to_owned()
        ])
    );
    assert_eq!(s.gh.suggest_branches(), vec!["suggest/steam-253750-id2"]);
    assert_eq!(
        file_on(&s.gh, "suggest/steam-253750-id2")["fields"],
        json!({ "localPlayers": 2, "difficulty": "hard" })
    );
    assert!(s.gh.pulls.borrow()[0]
        .body
        .contains("Suggestions as sent (2, oldest first)"));
    for n in s.calls_per_request.borrow().iter() {
        assert!(*n <= GITHUB_CALL_BUDGET);
    }
}

#[tokio::test]
async fn ends_with_one_pull_request_when_two_requests_run_interleaved() {
    let s = setup(&[]);
    let (a, b) = futures::future::join(
        s.send(json!({ "difficulty": "hard" })),
        s.send_with(
            json!({ "localPlayers": 2 }),
            json!({ "clientId": "client-0002" }),
        ),
    )
    .await;
    assert_eq!([a.status, b.status], [200, 200]);
    let open = open_suggestions(&s.gh);
    assert_eq!(open.len(), 1);
    assert_eq!(
        file_on(&s.gh, &open[0].head)["fields"],
        json!({ "difficulty": "hard", "localPlayers": 2 })
    );
    assert_eq!(s.gh.suggest_branches(), vec![open[0].head.clone()]);
}

#[tokio::test]
async fn leaves_the_pull_request_as_it_was_when_github_refuses_the_update() {
    let s = setup(&[]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    let branch = s.gh.branch("suggest/steam-253750-id1").expect("the branch");
    let sha = branch.sha.clone();
    let text = branch.files.get(PATH).cloned();
    let body = s.gh.pulls.borrow()[0].body.clone();
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("PATCH", "/git/refs/", 500));
    let res = s.send(json!({ "difficulty": "impossible" })).await;
    assert_eq!(res.status, 502);
    assert_eq!(
        error_of(&res),
        "GitHub did not accept the suggestion; try again later"
    );
    assert_eq!(
        s.gh.branch("suggest/steam-253750-id1")
            .expect("the branch")
            .sha,
        sha
    );
    assert_eq!(s.gh.file("suggest/steam-253750-id1", PATH), text);
    assert_eq!(s.gh.pulls.borrow()[0].body, body);
    assert!(s.gh.pulls.borrow()[0].is_open());
    assert_eq!(s.gh.pulls.borrow().len(), 1);
}

#[tokio::test]
async fn loses_neither_of_two_updates_to_the_same_pull_request_that_race() {
    let s = setup(&[]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    // Another update for the game runs to its end just as this one moves the branch.
    let other = s.race(moves_a_branch, json!({ "localPlayers": 2 }));
    let res = s.send(json!({ "difficulty": "impossible" })).await;
    s.end_race();
    assert_eq!(answer_of(&other).status, 200);
    assert_eq!(res.status, 200);
    assert_eq!(json_of(&res)["updated"], json!(true));
    // This request's move was refused (not a fast-forward any more), then redone on the new head.
    let forced: Vec<Value> =
        s.gh.all_calls()
            .iter()
            .filter(|c| c.method == "PATCH" && c.path.starts_with("/git/refs/"))
            .map(|c| c.body.as_ref().expect("a body")["force"].clone())
            .collect();
    assert_eq!(forced, vec![json!(false), json!(false), json!(false)]);
    assert_eq!(
        file_on(&s.gh, "suggest/steam-253750-id1")["fields"],
        json!({ "difficulty": "impossible", "localPlayers": 2 })
    );
    assert_eq!(s.gh.pulls.borrow().len(), 1);
    let body = s.gh.pulls.borrow()[0].body.clone();
    assert!(body.contains("Suggestions as sent (3, oldest first)"));
    assert!(body.contains("| Difficulty | _(none)_ | `impossible` |"));
    assert!(body.contains("| Local players | _(none)_ | `2` |"));
}

#[tokio::test]
async fn answers_502_and_overwrites_nothing_when_the_pull_request_was_closed_during_the_update() {
    let s = setup(&[(PATH, &record(json!({ "difficulty": "medium" })))]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    // Meanwhile another request takes the suggestion back: the pull request is closed, its branch deleted.
    let other = s.race(moves_a_branch, json!({ "difficulty": "medium" }));
    let res = s.send(json!({ "localPlayers": 2 })).await;
    s.end_race();
    assert_eq!(answer_of(&other).status, 409);
    assert_eq!(res.status, 502);
    assert_eq!(s.gh.pulls.borrow()[0].state.as_deref(), Some("closed"));
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
    assert_eq!(s.gh.pulls.borrow().len(), 1);
}

#[tokio::test]
async fn leaves_the_pull_request_as_it_was_when_github_refuses_to_close_it() {
    let s = setup(&[(PATH, &record(json!({ "difficulty": "medium" })))]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    let sha =
        s.gh.branch("suggest/steam-253750-id1")
            .expect("the branch")
            .sha;
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("PATCH", "/pulls/", 500));
    let res = s.send(json!({ "difficulty": "medium" })).await;
    assert_eq!(res.status, 502);
    assert_eq!(
        error_of(&res),
        "GitHub did not accept the suggestion; try again later"
    );
    // Still open, no note claiming it was closed, the branch and its suggestion untouched.
    assert!(s.gh.pulls.borrow()[0].is_open());
    assert_eq!(
        s.gh.pulls.borrow()[0].comments.clone().unwrap_or_default(),
        Vec::<String>::new()
    );
    assert_eq!(
        s.gh.branch("suggest/steam-253750-id1")
            .expect("the branch")
            .sha,
        sha
    );
    assert_eq!(
        file_on(&s.gh, "suggest/steam-253750-id1")["fields"],
        json!({ "difficulty": "hard" })
    );
}

#[tokio::test]
async fn folds_a_race_into_the_earlier_pull_request_on_github_token_before_its_label_is_on() {
    let s = setup(&[]);
    // Signed in with a token: the pull requests are a user's, and no label lands (as if added too late).
    *s.gh.author.borrow_mut() = Some(PullUser::new("jeremybris", "User"));
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("POST", "/issues/1/labels", 500));
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("POST", "/issues/2/labels", 500));
    let other = s.race(opens_a_pull, json!({ "localPlayers": 2 }));
    let res = s.send(json!({ "difficulty": "hard" })).await;
    s.end_race();
    assert_eq!(answer_of(&other).status, 200);
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert_eq!(body["pr"]["number"], json!(1));
    assert_eq!(body["updated"], json!(true));
    assert_eq!(numbers(&open_suggestions(&s.gh)), vec![1]);
    assert_eq!(s.gh.pulls.borrow()[0].labels, Vec::<String>::new());
    assert_eq!(
        file_on(&s.gh, "suggest/steam-253750-id2")["fields"],
        json!({ "localPlayers": 2, "difficulty": "hard" })
    );
}

#[tokio::test]
async fn does_not_fold_into_another_users_unlabelled_pull_request_on_github_token() {
    let s = setup(&[]);
    *s.gh.author.borrow_mut() = Some(PullUser::new("jeremybris", "User"));
    s.gh.pulls.borrow_mut().push(Pull {
        user: Some(PullUser::new("someone", "User")),
        ..pull(1, &format!("suggest/{KEY}-ee55"), "e", &[])
    });
    let main = s.gh.branch("main").expect("main");
    s.gh.branches.borrow_mut().insert(
        format!("suggest/{KEY}-ee55"),
        Branch {
            sha: main.sha.clone(),
            files: main.files.clone(),
        },
    );
    let res = s.send(json!({ "difficulty": "hard" })).await;
    assert_eq!(res.status, 200);
    assert_eq!(json_of(&res)["pr"]["number"], json!(2));
    assert!(s.gh.pulls.borrow()[0].is_open());
    assert_eq!(numbers(&open_suggestions(&s.gh)), vec![1, 2]);
}

#[tokio::test]
async fn still_updates_the_branch_when_only_the_description_cannot_be_changed() {
    let s = setup(&[]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    s.gh.failures
        .borrow_mut()
        .push(Failure::new("PATCH", "/pulls/", 500));
    let res = s.send(json!({ "difficulty": "impossible" })).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        file_on(&s.gh, "suggest/steam-253750-id1")["fields"],
        json!({ "difficulty": "impossible" })
    );
}

#[tokio::test]
async fn carries_on_the_log_of_a_pull_request_opened_before_the_log_existed() {
    let s = setup(&[]);
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    s.gh.pulls.borrow_mut()[0].body = [
        "Suggested metadata change for `Ikaruga` (`games/steam-253750.json`, new file).",
        "",
        "<details><summary>Suggestion as sent</summary>",
        "",
        "```json",
        "{\n  \"difficulty\": \"hard\"\n}",
        "```",
        "",
        "</details>",
        "",
        "Sent from PlayOut `0.9.70` through the metadata relay. Merge to approve, close to reject.",
    ]
    .join("\n");
    assert_eq!(s.send(json!({ "localPlayers": 2 })).await.status, 200);
    let body = s.gh.pulls.borrow()[0].body.clone();
    assert!(body.contains("Suggestions as sent (2, oldest first)"));
    assert!(body.contains("From PlayOut `0.9.70`:"));
    assert!(body.contains("\"localPlayers\": 2"));
}

#[tokio::test]
async fn keeps_the_body_well_under_githubs_limit_however_many_suggestions_arrive() {
    let s = setup(&[]);
    for i in 0..12 {
        let res = s
            .send(json!({ "description": format!("{}{i}", "Long text. ".repeat(1800)) }))
            .await;
        assert_eq!(res.status, 200);
    }
    assert_eq!(s.gh.pulls.borrow().len(), 1);
    let body = s.gh.pulls.borrow()[0].body.clone();
    assert!(js::utf16_len(&body) < 40_000);
    assert!(body.contains("Older suggestions are left out."));
    assert!(body.contains("... (cut)"));
}

// describe('GitHub calls per /suggest request')

/// `count` open suggestion pull requests for other games.
fn backlog(gh: &FakeGitHub, count: i64) {
    let from = 100;
    for i in 0..count {
        gh.pulls.borrow_mut().push(Pull {
            title: "Suggestion".to_owned(),
            ..pull(
                from + i,
                &format!("suggest/steam-{}-x", from + i),
                "",
                &["suggestion"],
            )
        });
    }
}

#[tokio::test]
async fn updates_within_the_budget_with_the_backlog_at_its_cap() {
    let s = setup(&[(PATH, &record(json!({ "difficulty": "medium" })))]);
    s.env.borrow_mut().max_open_suggestions = Some("300".to_owned());
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    backlog(&s.gh, 299);
    // main moved on, so the merge base is read too: the longest update.
    s.gh.commit_to("main", "games/steam-620.json", "{}");
    let res = s.send(json!({ "difficulty": "impossible" })).await;
    assert_eq!(res.status, 200);
    assert_eq!(json_of(&res)["updated"], json!(true));
    assert!(s.calls_of(1) <= GITHUB_CALL_BUDGET);
    // 4 pages of pull requests (300 on the first 3, the 4th is empty), then main's head and file (2), the pull
    // request's file, merge base and base file (3), the new commit (3), the branch move and the body (2).
    assert_eq!(s.calls_of(1), 14);
    // A new game at the cap is still refused.
    let full = s
        .send_with(
            json!({ "difficulty": "hard" }),
            json!({ "key": "steam-999" }),
        )
        .await;
    assert_eq!(full.status, 429);
}

#[tokio::test]
async fn finds_an_older_pull_request_for_the_game_past_the_cap_and_updates_it() {
    let s = setup(&[]);
    s.env.borrow_mut().max_open_suggestions = Some("300".to_owned());
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    // 450 newer suggestions for other games: this game's pull request (#1) is on the 5th page.
    backlog(&s.gh, 450);
    let res = s.send(json!({ "difficulty": "impossible" })).await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert_eq!(body["pr"]["number"], json!(1));
    assert_eq!(body["updated"], json!(true));
    assert_eq!(
        file_on(&s.gh, "suggest/steam-253750-id1")["fields"],
        json!({ "difficulty": "impossible" })
    );
    assert!(s.calls_of(1) <= GITHUB_CALL_BUDGET);
    let listed =
        s.gh.calls
            .borrow()
            .iter()
            .filter(|c| c.method == "GET" && c.path == "/pulls")
            .count();
    assert!(listed <= 1 + MAX_PULL_PAGES + 1);
    // A new game over the cap is still refused.
    assert_eq!(
        s.send_with(
            json!({ "difficulty": "hard" }),
            json!({ "key": "steam-999" })
        )
        .await
        .status,
        429
    );
}

#[tokio::test]
async fn stays_within_the_budget_when_a_racing_update_makes_it_redo_the_rebuild() {
    let s = setup(&[(PATH, &record(json!({ "difficulty": "medium" })))]);
    s.env.borrow_mut().max_open_suggestions = Some("499".to_owned());
    assert_eq!(s.send(json!({ "difficulty": "hard" })).await.status, 200);
    backlog(&s.gh, 450);
    s.gh.commit_to("main", "games/steam-620.json", "{}");
    let _other = s.race(moves_a_branch, json!({ "localPlayers": 2 }));
    let res = s.send(json!({ "difficulty": "impossible" })).await;
    s.end_race();
    assert_eq!(res.status, 200);
    // 5 pages, main (2), plan (3), tree (1), commit (2), refused move (1), the pull request again (1), plan (2:
    // its new head is on main already), commit (2), move (1), body (1).
    assert_eq!(s.calls_of(1), MAX_PULL_PAGES as u32 + 16);
    assert!(s.calls_of(1) <= GITHUB_CALL_BUDGET);
}

#[tokio::test]
async fn opens_and_folds_within_the_budget() {
    let s = setup(&[]);
    s.env.borrow_mut().max_open_suggestions = Some("499".to_owned());
    backlog(&s.gh, 400);
    let _other = s.race(opens_a_pull, json!({ "localPlayers": 2 }));
    let res = s.send(json!({ "difficulty": "hard" })).await;
    s.end_race();
    assert_eq!(json_of(&res)["updated"], json!(true));
    // the plain new pull request, then the one that folded itself into it
    assert_eq!(s.calls_of(1), MAX_PULL_PAGES as u32 + 7);
    assert!(s.calls_of(0) <= GITHUB_CALL_BUDGET);
    assert_eq!(s.calls_of(0), MAX_PULL_PAGES as u32 + 7 + 10);
}

#[tokio::test]
async fn pages_through_no_more_than_max_pull_pages_of_open_pull_requests() {
    let s = setup(&[]);
    for i in 0..700 {
        s.gh.pulls
            .borrow_mut()
            .push(pull(i + 1, &format!("feature-{i}"), "", &[]));
    }
    let res = s.send(json!({ "difficulty": "hard" })).await;
    assert_eq!(res.status, 429);
    assert_eq!(s.calls_of(0), MAX_PULL_PAGES as u32);
}
