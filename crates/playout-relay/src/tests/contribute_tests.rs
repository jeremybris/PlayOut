use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::fakes::{Failure, FakeDbLimits, FakeGitHub, FakeKV};
use crate::database_format::{encode_game_db_csv, game_db_shard_path, GameDbRow};
use crate::http::{Fetch, FetchRef, HttpRequest, HttpResponse};
use crate::index::{handle, Deps, Env, DB_LATER_RETRY_AFTER, MAX_DB_GITHUB_CALLS};
use crate::js;
use crate::platforms::DB_PLATFORMS;
use crate::ratelimit::{db_rate_limit_config, DbRateLimitEnv, DEFAULT_DB_RATE_LIMITS};

/// Date.UTC(2026, 10, 24, 12, 30)
const NOW: i64 = 1_795_523_400_000;

fn row(key: &str) -> GameDbRow {
    GameDbRow {
        key: key.to_owned(),
        title: format!("Game {key}"),
        platform: "pc".to_owned(),
        release_date: "2020-01-02".to_owned(),
        genres: vec!["Action".to_owned()],
        tags: vec!["Indie".to_owned()],
        developers: vec!["Studio".to_owned()],
        publishers: vec!["Publisher".to_owned()],
        local_players: None,
        steam_app_id: key.strip_prefix("steam-").map(js::number_from_str),
    }
}

fn titled(key: &str, title: &str) -> GameDbRow {
    GameDbRow {
        title: title.to_owned(),
        ..row(key)
    }
}

/// A ROM's row: its platform, no Steam app.
fn on_platform(key: &str, platform: &str) -> GameDbRow {
    GameDbRow {
        platform: platform.to_owned(),
        steam_app_id: None,
        ..row(key)
    }
}

/// A row as PlayOut sends it (`JSON.stringify` of the row: a number that is none is null).
fn sent(row: &GameDbRow) -> Value {
    let number = |x: Option<f64>| match x {
        Some(x) if x.is_finite() => js::json_number(x),
        _ => Value::Null,
    };
    json!({
        "key": row.key,
        "title": row.title,
        "platform": row.platform,
        "releaseDate": row.release_date,
        "genres": row.genres,
        "tags": row.tags,
        "developers": row.developers,
        "publishers": row.publishers,
        "localPlayers": number(row.local_players),
        "steamAppId": number(row.steam_app_id)
    })
}

#[derive(Default, Clone, Copy)]
struct SendOpts<'a> {
    ip: Option<&'a str>,
    r#type: Option<&'a str>,
    method: Option<&'a str>,
}

struct Setup {
    gh: Rc<FakeGitHub>,
    kv: Rc<FakeKV>,
    limits: FakeDbLimits,
    env: Env,
    /// The fetch the relay is given (`gh.fetch`, which a test may wrap).
    fetch: RefCell<FetchRef>,
}

impl Setup {
    /// Sends `body` (a text as it is, anything else as JSON; nothing with GET).
    async fn send_with(&self, body: Value, opts: SendOpts<'_>) -> HttpResponse {
        let mut request = HttpRequest::new(
            opts.method.unwrap_or("POST"),
            "https://relay.example.workers.dev/contribute",
        )
        .header("Content-Type", opts.r#type.unwrap_or("application/json"))
        .header("CF-Connecting-IP", opts.ip.unwrap_or("203.0.113.7"));
        if opts.method != Some("GET") {
            request = request.body(match &body {
                Value::String(text) => text.clone(),
                other => js::json_stringify(other),
            });
        }
        let deps = Deps {
            fetch: Some(self.fetch.borrow().clone()),
            now: Some(Rc::new(|| NOW)),
            id: None,
            sleep: Some(Rc::new(|_ms| Box::pin(async {}))),
        };
        handle(&request, &self.env, Some(&deps))
            .await
            .expect("the relay answers")
    }

    async fn send(&self, body: Value) -> HttpResponse {
        self.send_with(body, SendOpts::default()).await
    }
}

/// `patch`: what the test changes in the relay's variables.
fn setup_with(patch: impl FnOnce(&mut Env)) -> Setup {
    let gh = FakeGitHub::new(&[]);
    let kv = FakeKV::new();
    let limits = FakeDbLimits::new();
    let mut env = Env {
        github_token: Some("test-token".to_owned()),
        rate_limit: Some(kv.as_kv()),
        db_limits: Some(limits.as_namespace()),
        db_repo_owner: Some("jeremybris".to_owned()),
        db_repo_name: Some("PlayOut-metadata".to_owned()),
        db_branch: Some("database".to_owned()),
        rate_db_client_per_hour: Some("2".to_owned()),
        rate_db_ip_per_hour: Some("3".to_owned()),
        rate_db_global_per_hour: Some("5".to_owned()),
        ..Env::default()
    };
    patch(&mut env);
    let fetch = RefCell::new(gh.as_fetch());
    Setup {
        gh,
        kv,
        limits,
        env,
        fetch,
    }
}

fn setup() -> Setup {
    setup_with(|_| {})
}

/// `{ clientId, appVersion, rows, ...extra }`.
fn request_with(rows: Vec<Value>, extra: Value) -> Value {
    let mut body = json!({ "clientId": "client-0001", "appVersion": "0.9.40", "rows": rows });
    if let (Value::Object(body), Value::Object(extra)) = (&mut body, extra) {
        for (k, v) in extra {
            body.insert(k, v);
        }
    }
    body
}

fn request(rows: &[GameDbRow]) -> Value {
    request_with(rows.iter().map(sent).collect(), json!({}))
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

/// A list of texts in the answer.
fn texts(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|v| v.as_str().expect("a text").to_owned())
        .collect()
}

fn retry_after(res: &HttpResponse) -> f64 {
    // Number(null) is 0.
    res.headers
        .get("Retry-After")
        .map_or(0.0, |v| js::number_from_str(&v))
}

// describe('POST /contribute')

#[tokio::test]
async fn appends_the_games_to_their_shards_on_the_database_branch_and_says_which_it_added() {
    let s = setup();
    let rows = [row("steam-620"), on_platform("ps2-slus20772", "ps2")];
    let main_before = s.gh.branch("main").expect("main").files;
    let res = s.send(request(&rows)).await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert_eq!(body["ok"], json!(true));
    let added = texts(&body["added"]);
    assert!(added.contains(&"steam-620".to_owned()) && added.contains(&"ps2-slus20772".to_owned()));
    assert_eq!(body["present"], json!([]));
    assert_eq!(body["refused"], json!([]));
    assert_eq!(body["later"], json!([]));
    assert_eq!(body.as_object().expect("an object").len(), 5);
    for r in &rows {
        assert_eq!(
            s.gh.db_file(&game_db_shard_path(&r.key)),
            Some(encode_game_db_csv(std::slice::from_ref(r)))
        );
    }
    assert!(s
        .gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.auth.as_deref() == Some("Bearer test-token")));
    // Every call was on the database branch: main and suggest/... are left as they were, no pull request.
    assert!(!s.gh.calls.borrow().is_empty());
    assert!(s
        .gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.branch.as_deref() == Some("database")));
    assert_eq!(s.gh.branch("main").expect("main").files, main_before);
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
    assert_eq!(s.gh.pulls.borrow().len(), 0);
    assert_eq!(s.gh.stray_calls.borrow().len(), 0);
    // Counted once, as a contribution, in the database's own counters (the Durable Object, never KV).
    assert_eq!(s.kv.puts.borrow().len(), 0);
    assert_eq!(s.limits.ops(), vec!["peek", "take"]);
    assert_eq!(
        s.limits
            .keys()
            .iter()
            .filter(|k| k.starts_with("db:rl:client:"))
            .count(),
        1
    );
    assert_eq!(res.headers.get("Retry-After"), None);
}

#[tokio::test]
async fn never_changes_a_game_the_database_has_and_counts_a_request_that_adds_nothing_as_turned_away(
) {
    let s = setup();
    let path = game_db_shard_path("steam-620");
    let theirs = encode_game_db_csv(&[titled("steam-620", "Portal 2")]);
    s.gh.set_db_file(&path, &theirs);
    let res = s.send(request(&[titled("steam-620", "Vandalised")])).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        json_of(&res),
        json!({ "ok": true, "added": [], "present": ["steam-620"], "refused": [], "later": [] })
    );
    assert_eq!(s.gh.db_file(&path), Some(theirs));
    let methods: Vec<String> = s.gh.db_calls().into_iter().map(|c| c.method).collect();
    assert_eq!(methods, vec!["GET"]);
    assert!(!s
        .limits
        .keys()
        .iter()
        .any(|k| k.starts_with("db:rl:client:")));
    assert!(s.limits.keys().iter().any(|k| k.starts_with("db:rl:no:")));
}

#[tokio::test]
async fn reports_refused_rows_and_adds_the_rest() {
    let s = setup();
    let res = s
        .send(request_with(
            vec![
                sent(&row("steam-620")),
                sent(&titled("steam-10", "=HYPERLINK(\"https://evil.example\")")),
                sent(&GameDbRow { platform: "ps2".to_owned(), ..row("gog-1") }),
                sent(&GameDbRow { platform: "snes".to_owned(), ..row("ps2-x") }),
                sent(&GameDbRow { steam_app_id: Some(31.0), ..row("steam-30") }),
                sent(&GameDbRow { steam_app_id: None, ..row("steam-abc") }),
                sent(&row("a_b-1")),
                sent(&row("manual-jeremy-private-backups-tool")),
                sent(&GameDbRow { platform: "zzz123".to_owned(), ..row("zzz123-x") }),
                sent(&GameDbRow {
                    developers: vec!["-HYPERLINK(\"https://evil.example\",\"Valve\")".to_owned()],
                    ..row("steam-60")
                }),
                json!({ "key": "steam-40", "title": "Extra", "platform": "pc", "releaseDate": "2001", "hltb": 3 }),
                json!({ "key": "steam-50", "title": "Wrong type", "platform": "pc", "genres": "Action" }),
                json!("not a row"),
                sent(&row("steam-620")),
            ],
            json!({}),
        ))
        .await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert_eq!(body["added"], json!(["steam-620"]));
    assert_eq!(
        body["refused"],
        json!([
            { "key": "steam-10", "error": "title starts like a spreadsheet formula" },
            { "key": "gog-1", "error": "platform of a gog game must be pc" },
            { "key": "ps2-x", "error": "key does not belong to the platform" },
            { "key": "steam-30", "error": "Steam app id does not match the key" },
            { "key": "steam-abc", "error": "key is not a valid game key" },
            { "key": "a_b-1", "error": "key cannot be stored in the database" },
            { "key": "manual-jeremy-private-backups-tool", "error": "added programs are not taken" },
            { "key": "zzz123-x", "error": "platform is not one PlayOut knows" },
            { "key": "steam-60", "error": "developers value starts like a spreadsheet formula" },
            { "key": "steam-40", "error": "row has unknown property hltb" },
            { "key": "steam-50", "error": "genres must be a list" },
            { "key": "", "error": "row must be an object" },
            { "key": "steam-620", "error": "is sent twice" }
        ])
    );
    let files: Vec<String> = s.gh.db_files().keys().cloned().collect();
    assert_eq!(files, vec![game_db_shard_path("steam-620")]);
}

#[tokio::test]
async fn answers_400_when_no_row_can_go_in_without_asking_github() {
    let s = setup();
    let res = s.send(request(&[titled("steam-1", "+1")])).await;
    assert_eq!(res.status, 400);
    assert_eq!(
        json_of(&res),
        json!({
            "ok": false,
            "error": "no game in the request can go in the database",
            "refused": [{ "key": "steam-1", "error": "title starts like a spreadsheet formula" }]
        })
    );
    assert_eq!(s.gh.calls.borrow().len(), 0);
    assert_eq!(s.limits.ops().len(), 0);
}

#[tokio::test]
async fn rejects_invalid_requests_before_touching_github_or_the_counters() {
    let s = setup();
    let one = || vec![sent(&row("steam-1"))];
    let many: Vec<GameDbRow> = (1..=26).map(|i| row(&format!("steam-{i}"))).collect();
    let bad: Vec<(Value, u16, &str)> = vec![
        (json!("{nope"), 400, "JSON"),
        (json!([]), 400, "object"),
        (request(&[]), 400, "at least one"),
        (request(&many), 400, "more than 25"),
        (
            request_with(one(), json!({ "clientId": "x" })),
            400,
            "clientId",
        ),
        (
            request_with(one(), json!({ "appVersion": "latest" })),
            400,
            "appVersion",
        ),
        (
            request_with(one(), json!({ "extra": 1 })),
            400,
            "unknown property extra",
        ),
        (
            json!({ "clientId": "client-0001", "appVersion": "0.9.40", "rows": "x" }),
            400,
            "rows",
        ),
        (
            json!(js::json_stringify(&request(&[titled(
                "steam-1",
                &"x".repeat(70_000)
            )]))),
            413,
            "64 KB",
        ),
    ];
    for (body, status, error) in bad {
        let res = s.send(body).await;
        assert_eq!(res.status, status, "{error}");
        assert!(
            error_of(&res).contains(error),
            "{error}: got {:?}",
            error_of(&res)
        );
    }
    assert_eq!(
        s.send_with(
            request(&[row("steam-1")]),
            SendOpts {
                r#type: Some("text/plain"),
                ..SendOpts::default()
            }
        )
        .await
        .status,
        415
    );
    assert_eq!(
        s.send_with(
            Value::Null,
            SendOpts {
                method: Some("GET"),
                ..SendOpts::default()
            }
        )
        .await
        .status,
        405
    );
    assert_eq!(s.gh.calls.borrow().len(), 0);
    assert_eq!(s.limits.ops().len(), 0);
}

#[tokio::test]
async fn rate_limits_per_client_per_ip_and_in_total_apart_from_the_suggestions() {
    let s = setup();
    let n = std::cell::Cell::new(0);
    let next_row = || {
        n.set(n.get() + 1);
        row(&format!("steam-{}", n.get()))
    };
    assert_eq!(s.send(request(&[next_row()])).await.status, 200);
    assert_eq!(s.send(request(&[next_row()])).await.status, 200);
    let limited = s.send(request(&[next_row()])).await;
    assert_eq!(limited.status, 429);
    assert_eq!(
        error_of(&limited),
        "too many contributions (client); try again later"
    );
    assert!(retry_after(&limited) > 0.0);
    // Another install on the same address: the per-IP limit (3).
    assert_eq!(s.send(request(&[next_row()])).await.status, 429);
    let other = |id: &'static str, ip: &'static str| {
        let body = request_with(vec![sent(&next_row())], json!({ "clientId": id }));
        s.send_with(
            body,
            SendOpts {
                ip: Some(ip),
                ..SendOpts::default()
            },
        )
    };
    assert_eq!(other("client-0002", "203.0.113.7").await.status, 200);
    let ip_limited = other("client-0003", "203.0.113.7").await;
    assert_eq!(ip_limited.status, 429);
    assert!(error_of(&ip_limited).contains("(ip)"));
    assert_eq!(other("client-0004", "198.51.100.1").await.status, 200);
    assert_eq!(other("client-0005", "198.51.100.2").await.status, 200);
    let global_limited = other("client-0006", "198.51.100.3").await;
    assert!(error_of(&global_limited).contains("(global)"));
    // Only the database's counters moved; the suggestions' (in KV) are untouched.
    assert_eq!(s.kv.data.borrow().len(), 0);
    assert!(s
        .limits
        .keys()
        .iter()
        .all(|k| k == "hour" || k.starts_with("db:rl:")));
    // GitHub saw the database branch only: no suggest/ branch, no pull request.
    assert!(s
        .gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.branch.as_deref() == Some("database")));
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
    assert_eq!(s.gh.pulls.borrow().len(), 0);
}

#[tokio::test]
async fn holds_its_limits_when_many_requests_arrive_at_the_same_moment() {
    let s = setup_with(|env| {
        env.rate_db_client_per_hour = Some("2".to_owned());
        env.rate_db_ip_per_hour = Some("50".to_owned());
    });
    // All of them read the counters before any is counted; the Durable Object counts one at a time.
    let answers =
        futures::future::join_all((1..=10).map(|i| s.send(request(&[row(&format!("steam-{i}"))]))))
            .await;
    assert_eq!(answers.iter().filter(|r| r.status == 200).count(), 2);
    assert_eq!(answers.iter().filter(|r| r.status == 429).count(), 8);
    assert_eq!(
        s.gh.db_calls().iter().filter(|c| c.method == "PUT").count(),
        2
    );
}

#[tokio::test]
async fn counts_nothing_in_a_new_hour_that_the_previous_hour_counted() {
    let s = setup();
    assert_eq!(s.send(request(&[row("steam-1")])).await.status, 200);
    assert_eq!(s.send(request(&[row("steam-2")])).await.status, 200);
    assert_eq!(s.send(request(&[row("steam-3")])).await.status, 429);
    s.limits.set("hour", json!(NOW.div_euclid(3_600_000) - 1));
    // The stored hour is behind the clock: everything is cleared, and the client may send again.
    assert_eq!(s.send(request(&[row("steam-3")])).await.status, 200);
}

#[tokio::test]
async fn answers_503_writing_nothing_when_the_counters_cannot_be_read() {
    let s = setup();
    s.limits.fail_with(Some(500));
    let res = s.send(request(&[row("steam-1")])).await;
    assert_eq!(res.status, 503);
    assert!(retry_after(&res) > 0.0);
    assert_eq!(s.gh.calls.borrow().len(), 0);
}

#[test]
fn runs_with_the_deployed_limits_when_the_variables_are_missing() {
    assert_eq!(
        db_rate_limit_config(&DbRateLimitEnv::default()),
        DEFAULT_DB_RATE_LIMITS
    );
    let env = DbRateLimitEnv {
        rate_db_client_per_hour: Some("7".to_owned()),
        ..DbRateLimitEnv::default()
    };
    assert_eq!(db_rate_limit_config(&env).client_per_hour, 7.0);
}

#[tokio::test]
async fn reads_again_and_retries_when_another_commit_landed_between_its_read_and_its_write() {
    let s = setup();
    let path = game_db_shard_path("steam-620");
    // Two more keys in the same shard as steam-620.
    let same_shard: Vec<String> = (1..=200)
        .map(|i| format!("steam-{i}"))
        .filter(|k| k != "steam-620" && game_db_shard_path(k) == path)
        .take(2)
        .collect();
    let (old, mine) = (same_shard[0].clone(), same_shard[1].clone());
    s.gh.set_db_file(&path, &encode_game_db_csv(&[row(&old)]));
    // steam-620 arrives from someone else between the relay's read and its write.
    let raced = encode_game_db_csv(&[row(&old), titled("steam-620", "X")]);
    let raced_path = path.clone();
    s.gh.races.borrow_mut().push_back(Box::new(move |files| {
        files.insert(raced_path, raced);
    }));
    let res = s.send(request(&[row("steam-620"), row(&mine)])).await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert_eq!(body["added"], json!([mine]));
    assert_eq!(body["present"], json!(["steam-620"]));
    assert_eq!(body["later"], json!([]));
    assert_eq!(
        s.gh.db_file(&path),
        Some(encode_game_db_csv(&[
            row(&old),
            row(&mine),
            titled("steam-620", "X")
        ]))
    );
    let methods: Vec<String> = s.gh.db_calls().into_iter().map(|c| c.method).collect();
    assert_eq!(methods, vec!["GET", "PUT", "GET", "PUT"]);
}

const SIX_KEYS: [&str; 6] = [
    "steam-1", "steam-2", "steam-3", "steam-4", "steam-5", "steam-6",
];

/// The shards of the six keys, in path order.
fn six_paths() -> Vec<String> {
    SIX_KEYS
        .iter()
        .map(|k| game_db_shard_path(k))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn six_rows() -> Vec<GameDbRow> {
    SIX_KEYS.iter().map(|k| row(k)).collect()
}

#[tokio::test]
async fn reports_games_whose_shards_it_did_not_get_to_as_later_and_keeps_what_it_wrote() {
    let s = setup();
    // Shards are written in path order; the second one fails.
    let paths = six_paths();
    *s.gh.failures.borrow_mut() =
        vec![Failure::new("PUT", &format!("/contents/{}", paths[1]), 500)];
    let res = s.send(request(&six_rows())).await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    let in_first: Vec<String> = SIX_KEYS
        .iter()
        .filter(|k| game_db_shard_path(k) == paths[0])
        .map(|k| (*k).to_owned())
        .collect();
    assert_eq!(texts(&body["added"]), in_first);
    let mut later = texts(&body["later"]);
    later.sort();
    let mut rest: Vec<String> = SIX_KEYS
        .iter()
        .map(|k| (*k).to_owned())
        .filter(|k| !in_first.contains(k))
        .collect();
    rest.sort();
    assert_eq!(later, rest);
    // The sender keeps the later ones and sends them again after a short wait.
    assert_eq!(retry_after(&res), DB_LATER_RETRY_AFTER as f64);
}

/// `gh.fetch` with something done before every call.
struct Before {
    gh: Rc<FakeGitHub>,
    run: Box<dyn Fn()>,
}

#[async_trait(?Send)]
impl Fetch for Before {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        (self.run)();
        self.gh.fetch(request).await
    }
}

#[tokio::test]
async fn says_when_to_send_the_rest_when_a_rate_limit_stopped_it_part_way() {
    let s = setup();
    // The first shard holds its games already (nothing to count); the second would be the first write.
    let paths = six_paths();
    let first: Vec<String> = SIX_KEYS
        .iter()
        .filter(|k| game_db_shard_path(k) == paths[0])
        .map(|k| (*k).to_owned())
        .collect();
    let first_rows: Vec<GameDbRow> = first.iter().map(|k| row(k)).collect();
    s.gh.set_db_file(&paths[0], &encode_game_db_csv(&first_rows));
    // Other requests from this client use up its hour while this one reads the first shard.
    let limits = s.limits.clone();
    *s.fetch.borrow_mut() = Rc::new(Before {
        gh: Rc::clone(&s.gh),
        run: Box::new(move || {
            limits.set(
                &format!("db:rl:client:client-0001:{}", NOW.div_euclid(3_600_000)),
                json!("2"),
            );
        }),
    });
    let res = s.send(request(&six_rows())).await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert_eq!(body["added"], json!([]));
    assert_eq!(texts(&body["present"]), first);
    assert_eq!(texts(&body["later"]).len(), SIX_KEYS.len() - first.len());
    let wait = retry_after(&res);
    assert!(wait > DB_LATER_RETRY_AFTER as f64);
    assert!(wait <= 3600.0);
}

#[tokio::test]
async fn stays_within_the_github_calls_one_request_may_make() {
    let s = setup();
    // 25 keys over many prefixes (real systems, none a store's): one shard each, more than the call budget
    // allows.
    let systems: Vec<&str> = DB_PLATFORMS
        .iter()
        .copied()
        .filter(|p| !["pc", "steam", "epic", "xbox"].contains(p) && !p.contains('-'))
        .take(25)
        .collect();
    let rows: Vec<GameDbRow> = systems
        .iter()
        .map(|p| on_platform(&format!("{p}-game"), p))
        .collect();
    let shards: BTreeSet<String> = rows.iter().map(|r| game_db_shard_path(&r.key)).collect();
    assert_eq!(shards.len(), 25);
    let res = s.send(request(&rows)).await;
    assert_eq!(res.status, 200);
    let body = json_of(&res);
    assert!(s.gh.db_calls().len() <= MAX_DB_GITHUB_CALLS as usize);
    assert_eq!(
        texts(&body["added"]).len(),
        (MAX_DB_GITHUB_CALLS / 2) as usize
    );
    assert_eq!(
        texts(&body["added"]).len() + texts(&body["later"]).len(),
        25
    );
    assert_eq!(retry_after(&res), DB_LATER_RETRY_AFTER as f64);
}

#[tokio::test]
async fn answers_502_when_github_refuses_the_first_write_and_counts_it_as_turned_away() {
    let s = setup();
    *s.gh.failures.borrow_mut() = vec![Failure::new("PUT", "/contents/", 403)];
    let res = s.send(request(&[row("steam-1")])).await;
    assert_eq!(res.status, 502);
    assert_eq!(
        error_of(&res),
        "relay cannot reach the PlayOut database (token)"
    );
    assert!(s
        .limits
        .keys()
        .iter()
        .any(|k| k.starts_with("db:rl:client:")));
}

#[tokio::test]
async fn answers_503_when_the_relay_is_not_configured_for_the_database() {
    let branch = |name: &'static str| move |env: &mut Env| env.db_branch = Some(name.to_owned());
    let repo_name =
        |name: &'static str| move |env: &mut Env| env.db_repo_name = Some(name.to_owned());
    let patches: Vec<(&str, Box<dyn FnOnce(&mut Env)>)> = vec![
        ("DB_LIMITS: undefined", Box::new(|env| env.db_limits = None)),
        (
            "DB_REPO_OWNER: undefined",
            Box::new(|env| env.db_repo_owner = None),
        ),
        (
            "DB_REPO_NAME: undefined",
            Box::new(|env| env.db_repo_name = None),
        ),
        (
            "GITHUB_TOKEN: undefined",
            Box::new(|env| env.github_token = None),
        ),
        // Any other branch of the metadata repository, above all main and the suggestion branches.
        ("DB_BRANCH: main", Box::new(branch("main"))),
        (
            "DB_BRANCH: suggest/steam-1-x",
            Box::new(branch("suggest/steam-1-x")),
        ),
        (
            "DB_BRANCH: refs/heads/database",
            Box::new(branch("refs/heads/database")),
        ),
        ("DB_BRANCH: Database", Box::new(branch("Database"))),
        // Any other repository.
        (
            "DB_REPO_NAME: PlayOut-db",
            Box::new(repo_name("PlayOut-db")),
        ),
        ("DB_REPO_NAME: PlayOut", Box::new(repo_name("PlayOut"))),
        (
            "DB_REPO_OWNER: someone",
            Box::new(|env| env.db_repo_owner = Some("someone".to_owned())),
        ),
    ];
    for (name, patch) in patches {
        let s = setup_with(patch);
        let res = s.send(request(&[row("steam-1")])).await;
        assert_eq!(res.status, 503, "{name}");
        assert_eq!(json_of(&res)["ok"], json!(false));
        assert_eq!(s.gh.calls.borrow().len(), 0);
        assert_eq!(s.gh.stray_calls.borrow().len(), 0);
    }
    // DB_BRANCH may be left out: the database branch.
    let s = setup_with(|env| env.db_branch = None);
    assert_eq!(s.send(request(&[row("steam-1")])).await.status, 200);
    assert_eq!(
        s.gh.db_file(&game_db_shard_path("steam-1")),
        Some(encode_game_db_csv(&[row("steam-1")]))
    );
    assert!(s
        .gh
        .calls
        .borrow()
        .iter()
        .all(|c| c.branch.as_deref() == Some("database")));
}
