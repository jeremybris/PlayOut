use std::rc::Rc;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::fakes::{Call, FakeDbLimits, FakeGitHub, FakeKV, StrayCall};
use crate::database::{
    append_rows, assert_db_repo, assert_shard_path, read_shard, AppendOptions, DbRepo, DbRepoRef,
    DbWriteNotAllowedError, DB_REPO,
};
use crate::database_format::GameDbRow;
use crate::github::{
    assert_suggest_branch, create_branch, delete_branch, open_pull_request, write_file,
    OpenPullRequestOptions, RepoRef, WriteFileOptions,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::index::{handle, Deps, Env};
use crate::js;
use crate::ratelimit::{ip_block48, ip_bucket, take_rate_limit, RateLimitConfig, RateLimitResult};
use crate::summary::{cell, defuse, plain_text, pr_body, PrBodyOptions};

const ZWJ: &str = "\u{200d}";
/// Date.UTC(2026, 10, 16, 12, 30)
const NOW: i64 = 1_794_832_200_000;

/// The body with every code span and fenced block removed: what GitHub renders as Markdown.
fn outside_code(body: &str) -> String {
    let fenced = Regex::new(r"```[\s\S]*?```").expect("regex");
    let spans = Regex::new("`[^`\n]*`").expect("regex");
    spans
        .replace_all(&fenced.replace_all(body, ""), "")
        .into_owned()
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// POSTs `body` to the relay's `path`, from `ip` when given.
async fn post(
    gh: &Rc<FakeGitHub>,
    env: &Env,
    path: &str,
    ip: Option<&str>,
    body: &Value,
    id: Option<&'static str>,
) -> HttpResponse {
    let mut request = HttpRequest::new("POST", &format!("https://relay.example{path}"))
        .header("Content-Type", "application/json");
    if let Some(ip) = ip {
        request = request.header("CF-Connecting-IP", ip);
    }
    let request = request.body(js::json_stringify(body));
    let deps = Deps {
        fetch: Some(gh.as_fetch()),
        now: Some(Rc::new(|| NOW)),
        id: id.map(|id| Rc::new(move || id.to_owned()) as Rc<dyn Fn() -> String>),
        sleep: None,
    };
    handle(&request, env, Some(&deps))
        .await
        .expect("the relay answers")
}

// describe('PR text safety')

const HOSTILE_TITLE: &str = "@torvalds @gaearon fixes #1";

fn hostile_body() -> String {
    let developers = json!([
        "@someone",
        "closes #1",
        "[Approve here](https://evil.example/login)",
        "www.evil.example"
    ]);
    let tags = json!(["a`b`c", "x | y", "![img](https://evil.example/p.png)"]);
    let fields = object(json!({ "title": HOSTILE_TITLE, "developers": developers, "tags": tags }));
    pr_body(&PrBodyOptions {
        key: "steam-620".to_owned(),
        title: HOSTILE_TITLE.to_owned(),
        before: Map::new(),
        after: fields.clone(),
        suggestion: fields,
        app_version: "0.1.138".to_owned(),
        is_new_file: true,
        ..PrBodyOptions::default()
    })
}

#[test]
fn keeps_every_user_value_inside_code_spans_or_the_code_block() {
    let md = outside_code(&hostile_body());
    for bad in ["@", "#1", "evil", "](", "fixes", "closes", "torvalds"] {
        assert!(!md.contains(bad), "{bad}");
    }
}

#[test]
fn leaves_no_raw_mention_issue_reference_or_link_anywhere_even_in_code() {
    let body = hostile_body();
    assert!(!Regex::new("@[A-Za-z0-9]").expect("regex").is_match(&body));
    assert!(!Regex::new(r"#\d").expect("regex").is_match(&body));
    assert!(!body.contains("https://"));
    assert!(!Regex::new(r"(?i)www\.").expect("regex").is_match(&body));
    assert!(body.contains(&format!("@{ZWJ}torvalds")));
}

#[test]
fn cannot_break_out_of_a_code_span_or_a_table_cell() {
    assert_eq!(cell(Some(&json!("a`b`c"))), "`a'b'c`");
    assert_eq!(cell(Some(&json!("x | y"))), "`x \\| y`");
    assert_eq!(cell(Some(&json!("line1\nline2"))), "`line1 \u{23ce} line2`");
    assert_eq!(cell(Some(&json!(["", ""].join("")))), "_(empty)_");
    // Every table row has exactly 4 unescaped pipes.
    let body = hostile_body();
    for row in body.split('\n').filter(|l| l.starts_with("| ")) {
        assert_eq!(row.replace("\\|", "").split('|').count() - 1, 4, "{row}");
    }
}

#[test]
fn defuses_pr_titles_and_commit_messages() {
    assert_eq!(
        plain_text("@x fixes #2\nhttps://a.example", None),
        format!("@{ZWJ}x fixes #{ZWJ}2 https:{ZWJ}//a.example")
    );
    assert_eq!(js::utf16_len(&plain_text(&"x".repeat(500), None)), 120);
    assert_eq!(defuse("plain text"), "plain text");
}

#[tokio::test]
async fn sends_a_defused_title_and_commit_message_through_the_relay() {
    let gh = FakeGitHub::new(&[]);
    let kv = FakeKV::new();
    let env = Env {
        github_token: Some("t".to_owned()),
        rate_limit: Some(kv.as_kv()),
        ..Env::default()
    };
    let res = post(
        &gh,
        &env,
        "/suggest",
        Some("203.0.113.9"),
        &json!({
            "key": "steam-620",
            "title": "@victim closes #3",
            "fields": { "developers": ["@victim"] },
            "appVersion": "0.1.138",
            "clientId": "client-0001"
        }),
        Some("id1"),
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        gh.pulls.borrow()[0].title,
        format!("Suggestion: @{ZWJ}victim closes #{ZWJ}3")
    );
    let put = gh
        .all_calls()
        .into_iter()
        .find(|c| c.method == "PUT")
        .expect("a file was written");
    let raw = Regex::new("@v|#3").expect("regex");
    assert!(!raw.is_match(&put.body_text("message")));
    assert!(!gh.pulls.borrow()[0].body.contains("@v"));
}

// describe('rate-limit address buckets')

#[test]
fn counts_ipv4_per_address() {
    assert_eq!(ip_bucket(Some("203.0.113.7")), "v4:203.0.113.7");
    assert_ne!(
        ip_bucket(Some("203.0.113.8")),
        ip_bucket(Some("203.0.113.7"))
    );
    assert_eq!(ip_bucket(Some("::ffff:203.0.113.7")), "v4:203.0.113.7");
    assert_eq!(ip_bucket(Some("999.1.1.1")), "unknown");
}

#[test]
fn counts_ipv6_per_64() {
    let a = ip_bucket(Some("2001:db8:1:2:aaaa:bbbb:cccc:dddd"));
    assert_eq!(a, "v6:2001:db8:1:2::/64");
    assert_eq!(ip_bucket(Some("2001:0db8:0001:0002::1")), a);
    assert_eq!(ip_bucket(Some("2001:DB8:1:2:ffff::")), a);
    assert_eq!(ip_bucket(Some("[2001:db8:1:2::5]")), a);
    assert_ne!(ip_bucket(Some("2001:db8:1:3::1")), a);
    assert_eq!(ip_bucket(Some("::1")), "v6:0:0:0:0::/64");
    assert_eq!(
        ip_bucket(Some("64:ff9b::192.0.2.33")),
        "v6:64:ff9b:0:0::/64"
    );
}

#[test]
fn puts_unparsable_addresses_in_one_bucket() {
    // null and undefined are both None here.
    for bad in [
        None,
        Some(""),
        Some("unknown"),
        Some("1::2::3"),
        Some("1:2:3:4:5:6:7:8:9"),
        Some("g::1"),
    ] {
        assert_eq!(ip_bucket(bad), "unknown", "{bad:?}");
    }
}

fn limits(ip_per_hour: f64, ip48_per_hour: f64) -> RateLimitConfig {
    RateLimitConfig {
        ip_per_hour,
        ip48_per_hour,
        client_per_hour: 100.0,
        global_per_hour: 100.0,
        turned_away_global_per_hour: None,
    }
}

#[tokio::test]
async fn stops_one_64_that_rotates_addresses_and_client_ids() {
    let kv = FakeKV::new().as_kv();
    let config = limits(3.0, 100.0);
    let mut results = Vec::new();
    for i in 1..=5 {
        let taken = take_rate_limit(
            &*kv,
            &format!("2001:db8:1:2::{i:x}"),
            &format!("client-000{i}"),
            &config,
            Some(NOW),
            None,
        )
        .await
        .expect("the counters answer");
        results.push(taken.ok());
    }
    assert_eq!(results, vec![true, true, true, false, false]);
    let other = take_rate_limit(
        &*kv,
        "2001:db8:1:99::1",
        "client-0099",
        &config,
        Some(NOW),
        None,
    )
    .await
    .expect("the counters answer");
    assert!(other.ok());
}

#[test]
fn knows_the_48_of_an_ipv6_address_and_none_for_ipv4() {
    assert_eq!(
        ip_block48(Some("2001:db8:1:2:aaaa::1")).as_deref(),
        Some("v6:2001:db8:1::/48")
    );
    assert_eq!(
        ip_block48(Some("2001:0db8:0001:ff00::9")).as_deref(),
        Some("v6:2001:db8:1::/48")
    );
    assert_eq!(
        ip_block48(Some("2001:db8:2::1")).as_deref(),
        Some("v6:2001:db8:2::/48")
    );
    assert_eq!(ip_block48(Some("203.0.113.7")), None);
    assert_eq!(ip_block48(Some("::ffff:203.0.113.7")), None);
    assert_eq!(ip_block48(Some("unknown")), None);
}

#[tokio::test]
async fn stops_one_48_that_rotates_64s_and_client_ids_with_its_own_limit() {
    let kv = FakeKV::new().as_kv();
    let config = limits(3.0, 4.0);
    let mut results: Vec<String> = Vec::new();
    for i in 1..=6 {
        let r = take_rate_limit(
            &*kv,
            &format!("2001:db8:7:{i:x}::1"),
            &format!("client-000{i}"),
            &config,
            Some(NOW),
            None,
        )
        .await
        .expect("the counters answer");
        results.push(match r {
            RateLimitResult::Ok => "true".to_owned(),
            RateLimitResult::Limited(limited) => limited.scope.to_string(),
        });
    }
    assert_eq!(
        results,
        vec!["true", "true", "true", "true", "ip48", "ip48"]
    );
    // another /48 and IPv4 are not affected
    for (ip, client) in [
        ("2001:db8:8:1::1", "client-0100"),
        ("203.0.113.9", "client-0101"),
    ] {
        let r = take_rate_limit(&*kv, ip, client, &config, Some(NOW), None)
            .await
            .expect("the counters answer");
        assert!(r.ok(), "{ip}");
    }
}

// describe('writes stay under suggest/')

#[test]
fn accepts_suggest_key_id_only() {
    assert!(assert_suggest_branch("suggest/steam-620-ab12cd34").is_ok());
    for bad in [
        "main",
        "refs/heads/main",
        "database",
        "refs/heads/database",
        "suggest/../database",
        "suggest/",
        "suggest/../main",
        "suggest/a/b",
        "suggest/x.lock",
        "suggest/a..b",
        "Suggest/a",
        "feature/suggest/a",
        "",
    ] {
        let error = assert_suggest_branch(bad).expect_err(bad);
        assert!(error.to_string().contains("suggest/"), "{bad}");
    }
}

#[tokio::test]
async fn refuses_to_create_delete_commit_to_or_open_a_pr_from_any_other_branch_without_calling_github(
) {
    let gh = FakeGitHub::new(&[("games/a.json", "{}")]);
    let repo = RepoRef {
        owner: "jeremybris".to_owned(),
        repo: "PlayOut-metadata".to_owned(),
        token: "t".to_owned(),
        fetch: Some(gh.as_fetch()),
    };
    let write = |path: &str, branch: &str| WriteFileOptions {
        path: path.to_owned(),
        branch: branch.to_owned(),
        text: "x".to_owned(),
        message: "m".to_owned(),
        sha: None,
    };
    let pull_from = |head: &str| OpenPullRequestOptions {
        title: "t".to_owned(),
        head: head.to_owned(),
        base: "main".to_owned(),
        body: String::new(),
    };
    let sha = gh.branch("main").expect("main").sha;
    assert!(create_branch(&repo, "main", &sha).await.is_err());
    assert!(delete_branch(&repo, "main").await.is_err());
    assert!(write_file(&repo, &write("games/a.json", "main"))
        .await
        .is_err());
    assert!(write_file(&repo, &write("config.json", "")).await.is_err());
    assert!(open_pull_request(&repo, &pull_from("main")).await.is_err());
    // Nor the database branch, which lives in the same repository.
    let db_sha = gh.branch("database").expect("the database branch").sha;
    assert!(create_branch(&repo, "database", &db_sha).await.is_err());
    assert!(delete_branch(&repo, "database").await.is_err());
    assert!(write_file(&repo, &write("data/steam/07.csv", "database"))
        .await
        .is_err());
    assert!(open_pull_request(&repo, &pull_from("database"))
        .await
        .is_err());
    assert_eq!(gh.calls.borrow().len(), 0);
    assert_eq!(gh.file("main", "games/a.json").as_deref(), Some("{}"));
    assert!(gh.branch("database").is_some());
    assert_eq!(gh.db_files().len(), 0);
}

// describe('database writes stay on the database shards')

fn db_row() -> GameDbRow {
    GameDbRow {
        key: "steam-620".to_owned(),
        title: "Portal 2".to_owned(),
        platform: "pc".to_owned(),
        release_date: "2011-04-18".to_owned(),
        genres: vec!["Puzzle".to_owned()],
        tags: vec![],
        developers: vec!["Valve".to_owned()],
        publishers: vec!["Valve".to_owned()],
        local_players: Some(2.0),
        steam_app_id: Some(620.0),
    }
}

/// `db_row()` as PlayOut sends it.
fn db_row_sent() -> Value {
    json!({
        "key": "steam-620",
        "title": "Portal 2",
        "platform": "pc",
        "releaseDate": "2011-04-18",
        "genres": ["Puzzle"],
        "tags": [],
        "developers": ["Valve"],
        "publishers": ["Valve"],
        "localPlayers": 2,
        "steamAppId": 620
    })
}

fn is_not_allowed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<DbWriteNotAllowedError>().is_some()
}

#[test]
fn accepts_exactly_the_database_branch_of_the_metadata_repository_and_data_prefix_nn_csv() {
    assert_eq!(
        DB_REPO,
        DbRepo {
            owner: "jeremybris",
            repo: "PlayOut-metadata",
            branch: "database"
        }
    );
    assert!(assert_db_repo(&DB_REPO).is_ok());
    assert!(assert_shard_path("data/steam/07.csv").is_ok());
    let metadata = |branch: &'static str| DbRepo {
        owner: "jeremybris",
        repo: "PlayOut-metadata",
        branch,
    };
    for bad in [
        // The metadata repository's other branches: main above all, and the suggestion branches.
        metadata("main"),
        metadata("suggest/x"),
        metadata("suggest/steam-620-ab12cd34"),
        metadata("suggest/database"),
        metadata("refs/heads/database"),
        metadata("heads/database"),
        metadata("Database"),
        metadata("database/x"),
        metadata("database "),
        metadata("dev"),
        metadata(""),
        // Other repositories, on the database branch or not.
        DbRepo {
            owner: "jeremybris",
            repo: "PlayOut-db",
            branch: "database",
        },
        DbRepo {
            owner: "jeremybris",
            repo: "PlayOut-db",
            branch: "main",
        },
        DbRepo {
            owner: "jeremybris",
            repo: "PlayOut",
            branch: "database",
        },
        DbRepo {
            owner: "jeremybris",
            repo: "playout-metadata",
            branch: "database",
        },
        DbRepo {
            owner: "someone",
            repo: "PlayOut-metadata",
            branch: "database",
        },
        DbRepo {
            owner: "JeremyBris",
            repo: "PlayOut-metadata",
            branch: "database",
        },
    ] {
        // The error's type is DbWriteNotAllowedError by the function's signature.
        let refused: Result<(), DbWriteNotAllowedError> = assert_db_repo(&bad);
        assert!(refused.is_err(), "{bad:?}");
    }
    for bad in [
        "data/steam/7.csv",
        "data/steam/007.csv",
        "data/steam/07.CSV",
        "data/Steam/07.csv",
        "data/a-b/07.csv",
        "data/a.b/07.csv",
        "data/../x/07.csv",
        "data/steam/../07.csv",
        "data/steam/07.csv/x",
        "/data/steam/07.csv",
        "data//07.csv",
        "data/steam/sub/07.csv",
        "games/steam-620.json",
        "README.md",
        ".github/workflows/build.yml",
        "",
    ] {
        let refused: Result<(), DbWriteNotAllowedError> = assert_shard_path(bad);
        assert!(refused.is_err(), "{bad}");
    }
}

#[tokio::test]
async fn refuses_to_read_or_write_anything_else_without_calling_github() {
    let gh = FakeGitHub::new(&[("games/a.json", "{}")]);
    let ok = DbRepoRef {
        owner: DB_REPO.owner.to_owned(),
        repo: DB_REPO.repo.to_owned(),
        branch: DB_REPO.branch.to_owned(),
        token: "t".to_owned(),
        fetch: Some(gh.as_fetch()),
        sleep: None,
        random: None,
    };
    let rows = vec![db_row()];
    let on_branch = |branch: &str| DbRepoRef {
        branch: branch.to_owned(),
        ..ok.clone()
    };
    for r in [
        on_branch("main"),
        on_branch("suggest/steam-620-ab12cd34"),
        on_branch("refs/heads/database"),
        on_branch(""),
        on_branch("dev"),
        DbRepoRef {
            repo: "PlayOut-db".to_owned(),
            ..ok.clone()
        },
        DbRepoRef {
            owner: "other".to_owned(),
            ..ok.clone()
        },
    ] {
        let appended = append_rows(&r, "data/steam/07.csv", &rows, AppendOptions::default()).await;
        assert!(is_not_allowed(
            &appended.expect_err("the append is refused")
        ));
        let read = read_shard(&r, "data/steam/07.csv").await;
        assert!(is_not_allowed(&read.err().expect("the read is refused")));
    }
    for path in ["games/a.json", "data/steam/07.json", "all.json"] {
        let appended = append_rows(&ok, path, &rows, AppendOptions::default()).await;
        assert!(
            is_not_allowed(&appended.expect_err("the append is refused")),
            "{path}"
        );
    }
    assert_eq!(gh.calls.borrow().len(), 0);
    assert_eq!(gh.stray_calls.borrow().len(), 0);
    assert_eq!(gh.file("main", "games/a.json").as_deref(), Some("{}"));
}

fn database_env() -> Env {
    Env {
        github_token: Some("t".to_owned()),
        rate_limit: Some(FakeKV::new().as_kv()),
        db_limits: Some(FakeDbLimits::new().as_namespace()),
        db_repo_owner: Some("jeremybris".to_owned()),
        db_repo_name: Some("PlayOut-metadata".to_owned()),
        db_branch: Some("database".to_owned()),
        ..Env::default()
    }
}

#[tokio::test]
async fn contribute_writes_only_data_csv_on_the_database_branch_never_main_or_suggest() {
    let gh = FakeGitHub::new(&[("games/steam-620.json", "{}")]);
    let main_before = gh.branch("main").expect("main").files;
    let main_sha = gh.branch("main").expect("main").sha;
    let env = database_env();
    let res = post(
        &gh,
        &env,
        "/contribute",
        Some("203.0.113.9"),
        &json!({ "clientId": "client-0001", "appVersion": "0.9.40", "rows": [db_row_sent()] }),
        None,
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(*gh.stray_calls.borrow(), Vec::<StrayCall>::new());
    // Every call, read or write, was on the database branch.
    let calls = gh.all_calls();
    assert!(!calls.is_empty());
    for c in &calls {
        assert_eq!(
            c.branch.as_deref(),
            Some("database"),
            "{} {}",
            c.method,
            c.path
        );
    }
    let writes = gh.writes();
    assert!(!writes.is_empty());
    let shard_call = Regex::new(r"^/contents/data/steam/[0-9]{2}\.csv$").expect("regex");
    for w in &writes {
        assert_eq!(w.method, "PUT");
        assert!(shard_call.is_match(&w.path), "{}", w.path);
        assert_eq!(w.body_text("branch"), "database");
    }
    // main is as it was (same files, same commit), no suggestion branch or pull request appeared.
    assert_eq!(gh.branch("main").expect("main").files, main_before);
    assert_eq!(gh.branch("main").expect("main").sha, main_sha);
    assert_eq!(gh.suggest_branches(), Vec::<String>::new());
    assert_eq!(gh.pulls.borrow().len(), 0);
    let shard = Regex::new(r"^data/steam/[0-9]{2}\.csv$").expect("regex");
    assert!(gh.db_files().keys().all(|p| shard.is_match(p)));
}

#[tokio::test]
async fn refuses_to_run_contribute_against_any_other_branch_or_repository_in_the_configuration() {
    let cases: [(&str, &str, Option<&str>); 7] = [
        ("jeremybris", "PlayOut-metadata", Some("main")),
        ("jeremybris", "PlayOut-metadata", Some("suggest/x")),
        (
            "jeremybris",
            "PlayOut-metadata",
            Some("refs/heads/database"),
        ),
        ("jeremybris", "PlayOut-metadata", Some("dev")),
        ("jeremybris", "PlayOut-db", None),
        ("jeremybris", "PlayOut-db", Some("database")),
        ("evil", "PlayOut-metadata", None),
    ];
    for (owner, name, branch) in cases {
        let gh = FakeGitHub::new(&[]);
        let env = Env {
            github_token: Some("t".to_owned()),
            rate_limit: Some(FakeKV::new().as_kv()),
            db_limits: Some(FakeDbLimits::new().as_namespace()),
            db_repo_owner: Some(owner.to_owned()),
            db_repo_name: Some(name.to_owned()),
            db_branch: branch.map(str::to_owned),
            ..Env::default()
        };
        let res = post(
            &gh,
            &env,
            "/contribute",
            None,
            &json!({ "clientId": "client-0001", "appVersion": "0.9.40", "rows": [db_row_sent()] }),
            None,
        )
        .await;
        assert_eq!(res.status, 503, "{owner}/{name} {branch:?}");
        assert_eq!(gh.all_calls(), Vec::<Call>::new());
        assert_eq!(*gh.stray_calls.borrow(), Vec::<StrayCall>::new());
    }
}

#[tokio::test]
async fn suggest_never_writes_the_database_branch_or_main_with_the_database_configured_too() {
    let gh = FakeGitHub::new(&[]);
    let shard = "data/steam/07.csv";
    gh.set_db_file(shard, "key,title\nsteam-620,Portal 2\n");
    let db_sha = gh.branch("database").expect("the database branch").sha;
    let env = database_env();
    let res = post(
        &gh,
        &env,
        "/suggest",
        None,
        &json!({
            "key": "steam-620",
            "title": "Portal 2",
            "fields": { "genres": ["Puzzle"] },
            "appVersion": "0.9.40",
            "clientId": "client-0001"
        }),
        Some("id1"),
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(*gh.stray_calls.borrow(), Vec::<StrayCall>::new());
    // It does not even read the database branch.
    assert_eq!(gh.db_calls(), Vec::<Call>::new());
    let writes = gh.writes();
    assert!(writes.iter().any(|c| c.method == "PUT"));
    for c in &writes {
        if c.path.starts_with("/issues/") {
            continue; // the label, on the pull request
        }
        assert!(
            c.branch
                .as_deref()
                .is_some_and(|b| b.starts_with("suggest/")),
            "{} {}",
            c.method,
            c.path
        );
    }
    // The pull request goes from its suggest/ branch into main, for the owner to approve.
    let pulls: Vec<(String, String)> = gh
        .pulls
        .borrow()
        .iter()
        .map(|p| (p.head.clone(), p.base.clone()))
        .collect();
    assert_eq!(
        pulls,
        vec![("suggest/steam-620-id1".to_owned(), "main".to_owned())]
    );
    assert_eq!(gh.branch("main").expect("main").files.len(), 0);
    assert_eq!(
        gh.branch("database").expect("the database branch").sha,
        db_sha
    );
    let db_files: Vec<(String, String)> = gh.db_files().into_iter().collect();
    assert_eq!(
        db_files,
        vec![(
            shard.to_owned(),
            "key,title\nsteam-620,Portal 2\n".to_owned()
        )]
    );
}
