use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use regex::Regex;
use serde_json::{json, Value};

use super::fakes::{
    public_repo, Branch, Call, FakeDbLimits, FakeGitHub, FakeKV, OtherCall, OtherRepo, Pull,
};
use crate::github::assert_suggest_branch;
use crate::http::{HttpRequest, HttpResponse};
use crate::index::{handle, recomp_file_key, Deps, Env, DEFAULT_MAX_OPEN_RECOMP_SUGGESTIONS};
use crate::js;
use crate::ratelimit::{
    recomp_rate_limit_config, RateLimitConfig, RecompRateLimitEnv, DEFAULT_RECOMP_RATE_LIMITS,
};
use crate::recomp_consoles::RECOMP_CONSOLE_IDS;
use crate::validate::{parse_recomp_url, validate_recomp_suggestion, RecompRepo};

/// Date.UTC(2026, 10, 27, 12, 30)
const NOW: i64 = 1_795_782_600_000;
const ZWJ: &str = "\u{200d}";

#[derive(Default, Clone, Copy)]
struct SendOpts<'a> {
    ip: Option<&'a str>,
    r#type: Option<&'a str>,
}

struct Setup {
    gh: Rc<FakeGitHub>,
    limits: FakeDbLimits,
    env: Env,
    n: Rc<Cell<u32>>,
}

/// POSTs `body` (a text as it is, anything else as JSON) to `path`.
async fn post(
    gh: &Rc<FakeGitHub>,
    env: &Env,
    n: &Rc<Cell<u32>>,
    id_prefix: &'static str,
    path: &str,
    body: &Value,
    opts: SendOpts<'_>,
) -> HttpResponse {
    let request = HttpRequest::new("POST", &format!("https://relay.example.workers.dev{path}"))
        .header("Content-Type", opts.r#type.unwrap_or("application/json"))
        .header("CF-Connecting-IP", opts.ip.unwrap_or("203.0.113.7"))
        .body(match body {
            Value::String(text) => text.clone(),
            other => js::json_stringify(other),
        });
    let n = Rc::clone(n);
    let deps = Deps {
        fetch: Some(gh.as_fetch()),
        now: Some(Rc::new(|| NOW)),
        // `${prefix}${n++}`
        id: Some(Rc::new(move || {
            let id = format!("{id_prefix}{}", n.get());
            n.set(n.get() + 1);
            id
        })),
        sleep: None,
    };
    handle(&request, env, Some(&deps))
        .await
        .expect("the relay answers")
}

impl Setup {
    async fn send_with(&self, body: Value, opts: SendOpts<'_>) -> HttpResponse {
        post(
            &self.gh,
            &self.env,
            &self.n,
            "abc",
            "/suggest-recomp",
            &body,
            opts,
        )
        .await
    }

    async fn send(&self, body: Value) -> HttpResponse {
        self.send_with(body, SendOpts::default()).await
    }

    fn add_repo(&self, name: &str, repo: OtherRepo) {
        self.gh
            .other_repos
            .borrow_mut()
            .insert(name.to_owned(), repo);
    }
}

/// `patch`: what the test changes in the relay's variables.
fn setup_with(patch: impl FnOnce(&mut Env)) -> Setup {
    let gh = FakeGitHub::new(&[]);
    gh.other_repos.borrow_mut().insert(
        "zeldaret/mm".to_owned(),
        public_repo("ZeldaRET/mm", None, None),
    );
    let limits = FakeDbLimits::new();
    let mut env = Env {
        github_token: Some("test-token".to_owned()),
        rate_limit: Some(FakeKV::new().as_kv()),
        db_limits: Some(limits.as_namespace()),
        rate_recomp_client_per_hour: Some("2".to_owned()),
        rate_recomp_ip_per_hour: Some("3".to_owned()),
        rate_recomp_global_per_hour: Some("5".to_owned()),
        ..Env::default()
    };
    patch(&mut env);
    Setup {
        gh,
        limits,
        env,
        n: Rc::new(Cell::new(0)),
    }
}

fn setup() -> Setup {
    setup_with(|_| {})
}

/// The request for ZeldaRET/mm, with `extra` over it.
fn request_with(extra: Value) -> Value {
    let mut body = json!({
        "url": "https://github.com/zeldaret/mm",
        "game": "The Legend of Zelda: Majora's Mask",
        "systemId": "n64",
        "blurb": "A native PC port.",
        "appVersion": "0.9.92",
        "clientId": "client-0001"
    });
    if let (Value::Object(body), Value::Object(extra)) = (&mut body, extra) {
        for (k, v) in extra {
            body.insert(k, v);
        }
    }
    body
}

fn request() -> Value {
    request_with(json!({}))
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

// describe('POST /suggest-recomp')

#[tokio::test]
async fn opens_a_pull_request_with_the_record_under_the_name_github_spells_the_repository_with() {
    let s = setup();
    let main_before = s.gh.branch("main").expect("main").files;
    let res = s.send(request()).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        json_of(&res),
        json!({
            "ok": true,
            "pr": { "number": 1, "url": "https://github.com/jeremybris/PlayOut-metadata/pull/1" }
        })
    );
    let branch = "suggest/recomp/zeldaret__mm-abc0";
    assert_eq!(s.gh.suggest_branches(), vec![branch]);
    let record: Value = serde_json::from_str(
        &s.gh
            .file(branch, "recomps/zeldaret__mm.json")
            .expect("the record is written"),
    )
    .expect("the record is JSON");
    let at = js::to_iso_string(NOW).expect("a date");
    assert_eq!(
        record,
        json!({
            "id": "github:zeldaret/mm",
            "repo": "ZeldaRET/mm",
            "repoUrl": "https://github.com/ZeldaRET/mm",
            "game": "The Legend of Zelda: Majora's Mask",
            "systemId": "n64",
            "blurb": "A native PC port.",
            "addedAt": at,
            "updatedAt": at
        })
    );
    let pull = s.gh.pulls.borrow()[0].clone();
    assert_eq!(pull.labels, vec!["recomp-suggestion"]);
    assert_eq!(pull.head, branch);
    assert_eq!(
        pull.title,
        "Recompilation: The Legend of Zelda: Majora's Mask (ZeldaRET/mm)"
    );
    // main is untouched; nothing outside suggest/ was written.
    assert_eq!(s.gh.branch("main").expect("main").files, main_before);
    assert!(s.gh.writes().iter().all(|c| c
        .branch
        .as_deref()
        .is_none_or(|b| b.is_empty() || b.starts_with("suggest/recomp/"))));
    // The rate limits: read first, one taken right before the branch.
    assert_eq!(s.limits.ops(), vec!["peek", "take"]);
    let paths: Vec<String> =
        s.gh.other_calls
            .borrow()
            .iter()
            .map(|c| c.path.clone())
            .collect();
    assert_eq!(
        paths,
        vec![
            "/repos/zeldaret/mm",
            "/repos/zeldaret/mm/releases?per_page=10"
        ]
    );
}

#[tokio::test]
async fn refuses_requests_it_cannot_take_before_asking_github_anything() {
    let s = setup();
    for body in [
        request_with(json!({ "url": "https://github.com/zeldaret/mm.git" })),
        request_with(json!({ "url": "https://github.com/zeldaret/mm?tab=readme" })),
        request_with(json!({ "url": "https://github.com/zeldaret/mm#readme" })),
        request_with(json!({ "url": "https://github.com/zeldaret/mm/releases" })),
        request_with(json!({ "url": "https://gitlab.com/zeldaret/mm" })),
        request_with(json!({ "url": "http://github.com/zeldaret/mm" })),
        request_with(json!({ "url": "https://github.com/zeldaret/.." })),
        request_with(json!({ "url": "https://github.com/-bad/mm" })),
        request_with(json!({ "systemId": "dreamcast9" })),
        request_with(json!({ "game": "<b>Majora</b>" })),
        request_with(json!({ "game": "Two\nlines" })),
        request_with(json!({ "game": "x".repeat(201) })),
        request_with(json!({ "blurb": "javascript:alert(1)" })),
        request_with(json!({ "clientId": "x" })),
        request_with(json!({ "extra": true })),
        json!("not json"),
    ] {
        let shown = js::json_stringify(&body);
        let res = s.send(body).await;
        assert_eq!(res.status, 400, "{}", js::utf16_prefix(&shown, 200));
    }
    assert_eq!(
        s.send_with(
            request(),
            SendOpts {
                r#type: Some("text/plain"),
                ..SendOpts::default()
            }
        )
        .await
        .status,
        415
    );
    let large = js::json_stringify(&request_with(json!({ "blurb": "x".repeat(70_000) })));
    assert_eq!(s.send(json!(large)).await.status, 413);
    assert_eq!(s.gh.all_calls(), Vec::<Call>::new());
    assert_eq!(*s.gh.other_calls.borrow(), Vec::<OtherCall>::new());
    assert_eq!(s.limits.ops(), Vec::<String>::new());
}

#[tokio::test]
async fn answers_503_without_the_db_limits_durable_object() {
    let s = setup_with(|env| env.db_limits = None);
    let res = s.send(request()).await;
    assert_eq!(res.status, 503);
    assert_eq!(*s.gh.other_calls.borrow(), Vec::<OtherCall>::new());
}

#[tokio::test]
async fn turns_away_a_repository_that_is_missing_private_disabled_or_has_no_release_with_a_download(
) {
    let cases: Vec<(&str, Option<OtherRepo>)> = vec![
        ("nobody/missing", None),
        (
            "someone/private",
            Some(public_repo(
                "someone/private",
                Some(json!({ "private": true, "visibility": "private" })),
                None,
            )),
        ),
        (
            "someone/disabled",
            Some(public_repo(
                "someone/disabled",
                Some(json!({ "disabled": true })),
                None,
            )),
        ),
        (
            "someone/norel",
            Some(public_repo("someone/norel", None, Some(vec![]))),
        ),
        (
            "someone/drafts",
            Some(public_repo(
                "someone/drafts",
                None,
                Some(vec![
                    json!({ "tag_name": "v1", "draft": true, "assets": [{ "name": "a.zip" }] }),
                ]),
            )),
        ),
        (
            "someone/noassets",
            Some(public_repo(
                "someone/noassets",
                None,
                Some(vec![json!({ "tag_name": "v1", "assets": [] })]),
            )),
        ),
    ];
    for (name, repo) in cases {
        let s = setup();
        if let Some(repo) = repo {
            s.add_repo(name, repo);
        }
        let res = s
            .send(request_with(
                json!({ "url": format!("https://github.com/{name}") }),
            ))
            .await;
        assert_eq!(res.status, 400, "{name}");
        assert_eq!(s.gh.writes(), Vec::<Call>::new(), "{name}");
        assert_eq!(s.limits.ops(), vec!["peek", "turned-away"], "{name}");
    }
}

#[tokio::test]
async fn accepts_archived_repositories_and_forks_and_says_so_in_the_pull_request() {
    let s = setup();
    s.add_repo(
        "someone/fork",
        public_repo(
            "someone/fork",
            Some(json!({ "archived": true, "fork": true })),
            None,
        ),
    );
    let res = s
        .send(request_with(
            json!({ "url": "https://github.com/someone/fork" }),
        ))
        .await;
    assert_eq!(res.status, 200);
    let body = s.gh.pulls.borrow()[0].body.clone();
    assert!(body.contains("**Archived:**"));
    assert!(body.contains("**Fork:**"));
}

#[tokio::test]
async fn answers_409_when_playout_lists_the_recompilation_already() {
    let s = setup();
    s.gh.commit_to("main", "recomps/zeldaret__mm.json", "{}");
    let res = s.send(request()).await;
    assert_eq!(res.status, 409);
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
    assert_eq!(s.limits.ops(), vec!["peek", "turned-away-address"]);
}

#[tokio::test]
async fn answers_with_the_open_pull_request_for_the_same_repository_instead_of_opening_another() {
    let s = setup();
    assert_eq!(s.send(request()).await.status, 200);
    let again = s
        .send(request_with(
            json!({ "clientId": "client-0002", "game": "Majora" }),
        ))
        .await;
    assert_eq!(again.status, 200);
    assert_eq!(
        json_of(&again),
        json!({
            "ok": true,
            "pr": { "number": 1, "url": "https://github.com/jeremybris/PlayOut-metadata/pull/1" },
            "updated": false
        })
    );
    assert_eq!(s.gh.pulls.borrow().len(), 1);
    assert_eq!(s.gh.suggest_branches().len(), 1);
    assert_eq!(
        s.limits.ops(),
        vec!["peek", "take", "peek", "turned-away-address"]
    );
}

#[tokio::test]
async fn rate_limits_per_playout_install_and_the_limit_is_read_before_github_is_asked() {
    let s = setup();
    for name in ["a/one", "a/two", "a/three"] {
        s.add_repo(name, public_repo(name, None, None));
    }
    assert_eq!(
        s.send(request_with(json!({ "url": "https://github.com/a/one" })))
            .await
            .status,
        200
    );
    assert_eq!(
        s.send(request_with(json!({ "url": "https://github.com/a/two" })))
            .await
            .status,
        200
    );
    let reads = s.gh.other_calls.borrow().len();
    let res = s
        .send(request_with(json!({ "url": "https://github.com/a/three" })))
        .await;
    assert_eq!(res.status, 429);
    assert!(res
        .headers
        .get("Retry-After")
        .is_some_and(|v| !v.is_empty()));
    assert_eq!(s.gh.other_calls.borrow().len(), reads);
}

#[tokio::test]
async fn fails_with_502_when_the_token_cannot_read_the_repository_without_writing() {
    let s = setup();
    s.gh.other_repos_status.set(Some(403));
    let res = s.send(request()).await;
    assert_eq!(res.status, 502);
    assert_eq!(s.gh.writes(), Vec::<Call>::new());
}

#[tokio::test]
async fn keeps_everything_the_user_wrote_inert_in_the_pull_request() {
    let s = setup();
    let res = s
        .send(request_with(json!({
            "game": "@torvalds fixes #1 www.evil.example",
            "blurb": "`x` | [y](https://evil.example)"
        })))
        .await;
    assert_eq!(res.status, 200);
    let pull = s.gh.pulls.borrow()[0].clone();
    assert!(pull.title.contains(&format!("@{ZWJ}torvalds")));
    let spans = Regex::new("`[^`\n]*`").expect("regex");
    let outside = spans.replace_all(&pull.body, "");
    let live = Regex::new(r"@torvalds|#1|https://evil|www\.evil").expect("regex");
    assert!(!live.is_match(&outside));
}

#[tokio::test]
async fn stops_opening_pull_requests_while_too_many_recompilation_suggestions_wait_for_review() {
    let s = setup_with(|env| env.max_open_recomp_suggestions = Some("1".to_owned()));
    s.gh.pulls.borrow_mut().push(Pull {
        number: 7,
        title: "x".to_owned(),
        head: "suggest/recomp/a__b-aa".to_owned(),
        base: "main".to_owned(),
        body: String::new(),
        labels: vec!["recomp-suggestion".to_owned()],
        ..Pull::default()
    });
    let main_sha = s.gh.branch("main").expect("main").sha;
    s.gh.branches.borrow_mut().insert(
        "suggest/recomp/a__b-aa".to_owned(),
        Branch {
            sha: main_sha,
            files: Default::default(),
        },
    );
    let res = s.send(request()).await;
    assert_eq!(res.status, 429);
    assert_eq!(s.gh.suggest_branches(), vec!["suggest/recomp/a__b-aa"]);
}

#[tokio::test]
async fn keeps_the_two_backlogs_apart_game_suggestions_never_block_recompilations_and_the_other_way_round(
) {
    // A full game backlog: a recompilation still goes.
    let one = setup_with(|env| env.max_open_suggestions = Some("1".to_owned()));
    one.gh.pulls.borrow_mut().push(Pull {
        number: 7,
        title: "x".to_owned(),
        head: "suggest/steam-1-aa".to_owned(),
        base: "main".to_owned(),
        body: String::new(),
        labels: vec!["suggestion".to_owned()],
        ..Pull::default()
    });
    assert_eq!(one.send(request()).await.status, 200);

    // Recompilation spam up to its own cap: an honest game suggestion still goes.
    let gh = FakeGitHub::new(&[]);
    for i in 0..4 {
        let name = format!("any/repo{i}");
        gh.other_repos
            .borrow_mut()
            .insert(name.clone(), public_repo(&name, None, None));
    }
    let env = Env {
        github_token: Some("test-token".to_owned()),
        rate_limit: Some(FakeKV::new().as_kv()),
        db_limits: Some(FakeDbLimits::new().as_namespace()),
        max_open_suggestions: Some("3".to_owned()),
        max_open_recomp_suggestions: Some("3".to_owned()),
        ..Env::default()
    };
    let n = Rc::new(Cell::new(0));
    let from = |ip: &'static str| SendOpts {
        ip: Some(ip),
        ..SendOpts::default()
    };
    for (i, ip) in ["198.51.100.0", "198.51.100.1", "198.51.100.2"]
        .into_iter()
        .enumerate()
    {
        let body = request_with(json!({
            "url": format!("https://github.com/any/repo{i}"),
            "clientId": format!("spammer-client-{i}")
        }));
        let r = post(&gh, &env, &n, "id", "/suggest-recomp", &body, from(ip)).await;
        assert_eq!(r.status, 200);
    }
    let full = post(
        &gh,
        &env,
        &n,
        "id",
        "/suggest-recomp",
        &request_with(
            json!({ "url": "https://github.com/any/repo3", "clientId": "spammer-client-9" }),
        ),
        from("198.51.100.9"),
    )
    .await;
    assert_eq!(full.status, 429);
    let game = post(
        &gh,
        &env,
        &n,
        "id",
        "/suggest",
        &json!({
            "key": "steam-620",
            "title": "Portal 2",
            "fields": { "localPlayers": 2 },
            "appVersion": "0.9.92",
            "clientId": "honest-client-1"
        }),
        from("203.0.113.77"),
    )
    .await;
    assert_eq!(game.status, 200);
}

#[tokio::test]
async fn a_few_addresses_sending_links_that_fail_the_checks_do_not_block_honest_suggestions_for_the_hour(
) {
    let s = setup_with(|env| {
        env.rate_recomp_ip_per_hour = Some("10".to_owned());
        env.rate_recomp_client_per_hour = Some("5".to_owned());
    });
    for i in 0..3 {
        for j in 0..10 {
            let ip = format!("198.51.100.{i}");
            let r = s
                .send_with(
                    request_with(json!({
                        "url": format!("https://github.com/nobody/missing{j}"),
                        "clientId": format!("attacker-{i}-{j}")
                    })),
                    SendOpts {
                        ip: Some(&ip),
                        ..SendOpts::default()
                    },
                )
                .await;
            assert_eq!(r.status, 400);
        }
    }
    // Each of those addresses is full now...
    let again = s
        .send_with(
            request_with(json!({ "clientId": "attacker-0-x" })),
            SendOpts {
                ip: Some("198.51.100.0"),
                ..SendOpts::default()
            },
        )
        .await;
    assert_eq!(again.status, 429);
    // ...but an honest sender elsewhere is not.
    let honest = s
        .send_with(
            request_with(json!({ "clientId": "honest-client-1" })),
            SendOpts {
                ip: Some("203.0.113.50"),
                ..SendOpts::default()
            },
        )
        .await;
    assert_eq!(honest.status, 200);
}

#[tokio::test]
async fn counts_listed_already_and_suggested_already_against_the_sender_only_not_the_global_refusals(
) {
    let s = setup_with(|env| env.rate_recomp_turned_away_global_per_hour = Some("2".to_owned()));
    s.gh.commit_to("main", "recomps/zeldaret__mm.json", "{}");
    for i in 0..3 {
        let ip = format!("203.0.113.{i}");
        let res = s
            .send_with(
                request_with(json!({ "clientId": format!("client-000{i}") })),
                SendOpts {
                    ip: Some(&ip),
                    ..SendOpts::default()
                },
            )
            .await;
        assert_eq!(res.status, 409);
    }
    assert_eq!(
        s.limits
            .ops()
            .iter()
            .filter(|o| *o == "turned-away-address")
            .count(),
        3
    );
    assert!(!s.limits.ops().contains(&"turned-away".to_owned()));
    // The global counter of refusals is still empty: a refusal that counts there goes on working.
    s.add_repo("a/one", public_repo("a/one", None, None));
    let res = s
        .send_with(
            request_with(json!({ "url": "https://github.com/a/one", "clientId": "client-0009" })),
            SendOpts {
                ip: Some("203.0.113.9"),
                ..SendOpts::default()
            },
        )
        .await;
    assert_eq!(res.status, 200);
}

#[tokio::test]
async fn answers_400_never_502_which_playout_retries_for_a_repository_name_the_relay_cannot_store()
{
    let s = setup();
    s.add_repo("evil/a..b", public_repo("evil/a..b", None, None));
    s.add_repo("evil/a.", public_repo("evil/a.", None, None));
    for url in ["https://github.com/evil/a..b", "https://github.com/evil/a."] {
        let res = s.send(request_with(json!({ "url": url }))).await;
        assert_eq!(res.status, 400, "{url}");
        assert!(error_of(&res).contains("cannot be stored"));
    }
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
}

#[tokio::test]
async fn refuses_a_console_playout_does_not_keep_recompilations_for_and_tabs_in_the_text() {
    let s = setup();
    for body in [
        request_with(json!({ "systemId": "emulators" })),
        request_with(json!({ "systemId": "n46" })),
        request_with(json!({ "game": "Zel\tda" })),
        request_with(json!({ "blurb": "a\tb" })),
    ] {
        let shown = js::json_stringify(&body);
        let res = s.send(body).await;
        assert_eq!(res.status, 400, "{shown}");
    }
    assert_eq!(*s.gh.other_calls.borrow(), Vec::<OtherCall>::new());
    assert_eq!(s.limits.ops(), Vec::<String>::new());
}

// describe('recompilation suggestion rules')

fn repo(owner: &str, name: &str) -> Option<RecompRepo> {
    Some(RecompRepo {
        owner: owner.to_owned(),
        repo: name.to_owned(),
    })
}

#[test]
fn parses_only_https_github_com_owner_repo() {
    assert_eq!(
        parse_recomp_url("https://github.com/ZeldaRET/mm"),
        repo("ZeldaRET", "mm")
    );
    assert_eq!(
        parse_recomp_url("https://github.com/ZeldaRET/mm/"),
        repo("ZeldaRET", "mm")
    );
    assert_eq!(
        parse_recomp_url("https://github.com/a/b.c_d-e"),
        repo("a", "b.c_d-e")
    );
    let long_owner = format!("https://github.com/{}/b", "a".repeat(40));
    for bad in [
        "https://github.com/a",
        "https://github.com/a/b/c",
        "https://github.com/a/.",
        "https://github.com/-a/b",
        "https://www.github.com/a/b",
        "https://github.com/a/b.git",
        long_owner.as_str(),
    ] {
        assert_eq!(parse_recomp_url(bad), None, "{bad}");
    }
}

#[test]
fn names_the_file_after_the_repository_and_writes_only_suggest_recomp_branches() {
    assert_eq!(recomp_file_key("ZeldaRET/mm"), "zeldaret__mm");
    for ok in [
        "suggest/recomp/zeldaret__mm-abc0",
        "suggest/recomp/a__b.c-1",
        "suggest/steam-620-ab",
    ] {
        assert!(assert_suggest_branch(ok).is_ok(), "{ok}");
    }
    for bad in [
        "suggest/recomp/../main-1",
        "suggest/recomp/Zelda__mm-1",
        "suggest/recomp/a__b.lock",
        "suggest/recomp/",
        "suggest/recomp/a/b-1",
        "main",
    ] {
        assert!(assert_suggest_branch(bad).is_err(), "{bad}");
    }
}

/// The metadata repository's recomp-schema.json: the port's copy, else the original.
fn recomp_schema() -> Value {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let text = [
        format!("{root}/crates/xtask/assets/metadata-repo/recomp-schema.json"),
        format!("{root}/upstream/metadata-repo/recomp-schema.json"),
    ]
    .iter()
    .find_map(|path| std::fs::read_to_string(path).ok())
    .expect("metadata-repo/recomp-schema.json is readable");
    serde_json::from_str(&text).expect("recomp-schema.json is JSON")
}

#[test]
fn takes_exactly_the_consoles_playout_keeps_and_the_metadata_repository_allows() {
    let schema = recomp_schema();
    let schema_ids: Vec<String> = schema["properties"]["systemId"]["enum"]
        .as_array()
        .expect("systemId has an enum")
        .iter()
        .map(|id| id.as_str().expect("an id is text").to_owned())
        .collect();
    let mut ours: Vec<String> = RECOMP_CONSOLE_IDS
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    ours.sort();
    let mut theirs = schema_ids;
    theirs.sort();
    assert_eq!(ours, theirs);
    let unique: BTreeSet<&str> = RECOMP_CONSOLE_IDS.iter().copied().collect();
    assert_eq!(unique.len(), RECOMP_CONSOLE_IDS.len());
    assert!(RECOMP_CONSOLE_IDS.contains(&"other"));
}

#[test]
fn has_code_defaults_equal_to_wrangler_toml() {
    assert_eq!(
        recomp_rate_limit_config(&RecompRateLimitEnv::default()),
        DEFAULT_RECOMP_RATE_LIMITS
    );
    assert_eq!(
        DEFAULT_RECOMP_RATE_LIMITS,
        RateLimitConfig {
            ip_per_hour: 10.0,
            ip48_per_hour: 15.0,
            client_per_hour: 5.0,
            global_per_hour: 30.0,
            turned_away_global_per_hour: Some(400.0),
        }
    );
    assert_eq!(DEFAULT_MAX_OPEN_RECOMP_SUGGESTIONS, 30);
    let toml = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/wrangler.toml"))
        .expect("wrangler.toml is readable");
    let line =
        |text: &str| Regex::new(&format!("(?m)^{}\r?$", regex::escape(text))).expect("regex");
    assert!(line("RATE_RECOMP_TURNED_AWAY_GLOBAL_PER_HOUR = \"400\"").is_match(&toml));
    assert!(line("MAX_OPEN_RECOMP_SUGGESTIONS = \"30\"").is_match(&toml));
    assert!(
        validate_recomp_suggestion(&js::json_stringify(&request_with(
            json!({ "systemId": "other" })
        )))
        .is_ok()
    );
}
