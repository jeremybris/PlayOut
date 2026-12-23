use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::fakes::{Failure, FakeGitHub, Race};
use crate::database::{
    append_message, append_rows, group_by_shard, merge_shard, read_shard, AppendOptions,
    AppendResult, DbRepoRef, MergedShard, DB_REPO, DB_WRITE_RETRIES,
};
use crate::database_format::{encode_game_db_csv, game_db_shard_path, GameDbRow};

fn row(key: &str) -> GameDbRow {
    GameDbRow {
        key: key.to_owned(),
        title: format!("Game {key}"),
        platform: "pc".to_owned(),
        release_date: "2020".to_owned(),
        genres: vec!["Action".to_owned()],
        tags: Vec::new(),
        developers: Vec::new(),
        publishers: Vec::new(),
        local_players: None,
        steam_app_id: None,
    }
}

fn titled(key: &str, title: &str) -> GameDbRow {
    GameDbRow {
        title: title.to_owned(),
        ..row(key)
    }
}

const SHARD: &str = "data/steam/03.csv";

struct Setup {
    gh: Rc<FakeGitHub>,
    r#ref: DbRepoRef,
    waits: Rc<RefCell<Vec<u64>>>,
}

fn setup() -> Setup {
    let gh = FakeGitHub::new(&[]);
    let waits: Rc<RefCell<Vec<u64>>> = Rc::default();
    let seen = Rc::clone(&waits);
    let r#ref = DbRepoRef {
        owner: DB_REPO.owner.to_owned(),
        repo: DB_REPO.repo.to_owned(),
        branch: DB_REPO.branch.to_owned(),
        token: "t".to_owned(),
        fetch: Some(gh.as_fetch()),
        sleep: Some(Rc::new(move |ms| {
            seen.borrow_mut().push(ms);
            Box::pin(async {})
        })),
        random: Some(Rc::new(|| 0.5)),
    };
    Setup { gh, r#ref, waits }
}

fn keys(list: &[&str]) -> Vec<String> {
    list.iter().map(|k| (*k).to_owned()).collect()
}

fn result(added: &[&str], present: &[&str]) -> AppendResult {
    AppendResult {
        added: keys(added),
        present: keys(present),
    }
}

/// A commit by someone else that sets the shard to these rows.
fn race(rows: Vec<GameDbRow>) -> Race {
    Box::new(move |files| {
        files.insert(SHARD.to_owned(), encode_game_db_csv(&rows));
    })
}

// describe('mergeShard')

#[test]
fn writes_a_new_shard_exactly_as_the_format_encodes_it() {
    let rows = [row("steam-2"), row("steam-1")];
    let r = merge_shard(None, &rows).expect("the shard merges");
    assert_eq!(r.text, encode_game_db_csv(&rows));
    assert_eq!(r.added, keys(&["steam-2", "steam-1"]));
    assert_eq!(r.present, Vec::<String>::new());
}

#[test]
fn adds_only_keys_the_shard_lacks_sorted_in_and_never_changes_a_row_that_is_there() {
    let before = encode_game_db_csv(&[row("steam-1"), row("steam-3")]);
    let r = merge_shard(
        Some(&before),
        &[titled("steam-3", "Vandalised"), row("steam-2")],
    )
    .expect("the shard merges");
    assert_eq!(r.added, keys(&["steam-2"]));
    assert_eq!(r.present, keys(&["steam-3"]));
    assert_eq!(
        r.text,
        encode_game_db_csv(&[row("steam-1"), row("steam-2"), row("steam-3")])
    );
}

#[test]
fn keeps_rows_it_cannot_read_and_columns_a_later_version_added() {
    let before = concat!(
        "key,title,platform,release_date,future\n",
        "steam-9,\"Broken, =row\",pc,2099-99,kept\n",
        "steam-1,One,pc,2001,x\n"
    );
    let r = merge_shard(
        Some(before),
        &[
            row("steam-9"),
            GameDbRow {
                release_date: "2005".to_owned(),
                ..row("steam-5")
            },
        ],
    )
    .expect("the shard merges");
    assert_eq!(r.present, keys(&["steam-9"]));
    assert_eq!(
        r.text,
        concat!(
            "key,title,platform,release_date,future\n",
            "steam-1,One,pc,2001,x\n",
            "steam-5,Game steam-5,pc,2005,\n",
            "steam-9,\"Broken, =row\",pc,2099-99,kept\n"
        )
    );
}

#[test]
fn leaves_a_shard_with_nothing_new_as_it_is_and_refuses_one_without_a_key_column() {
    let before = encode_game_db_csv(&[row("steam-1")]);
    assert_eq!(
        merge_shard(Some(&before), &[row("steam-1")]).expect("the shard merges"),
        MergedShard {
            text: before.clone(),
            added: Vec::new(),
            present: keys(&["steam-1"])
        }
    );
    let err =
        merge_shard(Some("title,platform\nX,pc\n"), &[row("steam-1")]).expect_err("no key column");
    assert!(err.to_string().contains("key column"));
}

// describe('appendRows')

#[tokio::test]
async fn creates_a_shard_on_the_database_branch_named_explicitly_with_a_plain_commit_message() {
    let s = setup();
    let appended = append_rows(
        &s.r#ref,
        SHARD,
        &[row("steam-1"), row("steam-2")],
        AppendOptions::default(),
    )
    .await
    .expect("the rows are appended");
    assert_eq!(appended, result(&["steam-1", "steam-2"], &[]));
    assert_eq!(
        s.gh.db_file(SHARD),
        Some(encode_game_db_csv(&[row("steam-1"), row("steam-2")]))
    );
    let put =
        s.gh.db_calls()
            .into_iter()
            .find(|c| c.method == "PUT")
            .expect("a write");
    assert_eq!(put.path, format!("/contents/{SHARD}"));
    assert_eq!(put.body_text("branch"), "database");
    assert_eq!(put.body_text("message"), "Add 2 games from PlayOut");
    assert!(put.body.as_ref().expect("a body").get("sha").is_none());
    assert_eq!(append_message(1), "Add 1 game from PlayOut");
    // Reads name the branch too (ref=database: GitHub would read main without it); nothing else is touched.
    let touched: Vec<(String, Option<String>)> =
        s.gh.all_calls()
            .into_iter()
            .map(|c| (c.method, c.branch))
            .collect();
    assert_eq!(
        touched,
        vec![
            ("GET".to_owned(), Some("database".to_owned())),
            ("PUT".to_owned(), Some("database".to_owned())),
        ]
    );
    assert_eq!(s.gh.branch("main").expect("main").files.len(), 0);
    assert_eq!(s.gh.suggest_branches(), Vec::<String>::new());
}

#[tokio::test]
async fn keeps_a_file_of_the_same_path_on_main_as_it_is() {
    let s = setup();
    s.gh.set_file("main", SHARD, "main,untouched\n");
    s.gh.set_db_file(SHARD, &encode_game_db_csv(&[row("steam-1")]));
    let appended = append_rows(&s.r#ref, SHARD, &[row("steam-2")], AppendOptions::default())
        .await
        .expect("the rows are appended");
    assert_eq!(appended, result(&["steam-2"], &[]));
    assert_eq!(
        s.gh.db_file(SHARD),
        Some(encode_game_db_csv(&[row("steam-1"), row("steam-2")]))
    );
    assert_eq!(
        s.gh.file("main", SHARD).as_deref(),
        Some("main,untouched\n")
    );
}

#[tokio::test]
async fn appends_to_an_existing_shard_with_its_sha_and_writes_nothing_when_every_key_is_there() {
    let s = setup();
    s.gh.set_db_file(SHARD, &encode_game_db_csv(&[row("steam-1")]));
    let appended = append_rows(
        &s.r#ref,
        SHARD,
        &[row("steam-1"), row("steam-2")],
        AppendOptions::default(),
    )
    .await
    .expect("the rows are appended");
    assert_eq!(appended, result(&["steam-2"], &["steam-1"]));
    let put =
        s.gh.db_calls()
            .into_iter()
            .find(|c| c.method == "PUT")
            .expect("a write");
    assert!(put.body.as_ref().expect("a body").get("sha").is_some());
    s.gh.calls.borrow_mut().clear();
    let asked = Cell::new(0);
    let again = append_rows(
        &s.r#ref,
        SHARD,
        &[row("steam-2")],
        AppendOptions {
            before_write: Some(Box::new(|_added: &[String]| {
                asked.set(asked.get() + 1);
                Box::pin(async { Ok(()) })
            })),
        },
    )
    .await
    .expect("nothing is appended");
    assert_eq!(again, result(&[], &["steam-2"]));
    let methods: Vec<String> = s.gh.db_calls().into_iter().map(|c| c.method).collect();
    assert_eq!(methods, vec!["GET"]);
    assert_eq!(asked.get(), 0);
}

#[tokio::test]
async fn reads_again_and_retries_when_another_commit_landed_first_409_and_422() {
    for status in [409, 422] {
        let s = setup();
        s.gh.stale_status.set(Some(status));
        s.gh.set_db_file(SHARD, &encode_game_db_csv(&[row("steam-1")]));
        // Someone else adds steam-2 (with their own title) and then steam-4 between our read and our write.
        s.gh.races.borrow_mut().extend([
            race(vec![row("steam-1"), titled("steam-2", "Theirs")]),
            race(vec![
                row("steam-1"),
                titled("steam-2", "Theirs"),
                row("steam-4"),
            ]),
        ]);
        let r = append_rows(
            &s.r#ref,
            SHARD,
            &[row("steam-2"), row("steam-3")],
            AppendOptions::default(),
        )
        .await
        .expect("the rows are appended");
        assert_eq!(r, result(&["steam-3"], &["steam-2"]));
        assert_eq!(
            s.gh.db_file(SHARD),
            Some(encode_game_db_csv(&[
                row("steam-1"),
                titled("steam-2", "Theirs"),
                row("steam-3"),
                row("steam-4"),
            ]))
        );
        let methods: Vec<String> = s.gh.db_calls().into_iter().map(|c| c.method).collect();
        assert_eq!(methods, vec!["GET", "PUT", "GET", "PUT", "GET", "PUT"]);
        let waits = s.waits.borrow();
        assert_eq!(waits.len(), 2);
        assert!(waits[1] > waits[0]);
    }
}

#[tokio::test]
async fn creating_a_shard_someone_else_just_created_is_a_stale_write_too() {
    let s = setup();
    s.gh.stale_status.set(Some(422));
    s.gh.races
        .borrow_mut()
        .push_back(race(vec![row("steam-7")]));
    let appended = append_rows(&s.r#ref, SHARD, &[row("steam-1")], AppendOptions::default())
        .await
        .expect("the rows are appended");
    assert_eq!(appended, result(&["steam-1"], &[]));
    assert_eq!(
        s.gh.db_file(SHARD),
        Some(encode_game_db_csv(&[row("steam-1"), row("steam-7")]))
    );
}

// it(`gives up after ${DB_WRITE_RETRIES} retries`)
#[tokio::test]
async fn gives_up_after_db_write_retries_retries() {
    let s = setup();
    s.gh.set_db_file(SHARD, &encode_game_db_csv(&[row("steam-1")]));
    for i in 0..10 {
        s.gh.races
            .borrow_mut()
            .push_back(race(vec![titled("steam-1", &format!("Race {i}"))]));
    }
    let err = append_rows(&s.r#ref, SHARD, &[row("steam-2")], AppendOptions::default())
        .await
        .expect_err("every write is stale");
    assert!(err.to_string().contains("409"));
    let puts = s.gh.db_calls().iter().filter(|c| c.method == "PUT").count();
    assert_eq!(puts, DB_WRITE_RETRIES as usize + 1);
}

#[tokio::test]
async fn does_not_retry_other_errors() {
    let s = setup();
    *s.gh.failures.borrow_mut() = vec![Failure::new("PUT", "/contents/", 403)];
    let err = append_rows(&s.r#ref, SHARD, &[row("steam-2")], AppendOptions::default())
        .await
        .expect_err("the write is refused");
    assert!(err.to_string().contains("403"));
    let puts = s.gh.db_calls().iter().filter(|c| c.method == "PUT").count();
    assert_eq!(puts, 1);
}

#[tokio::test]
async fn reads_a_shard_over_1_mb_through_the_raw_media_type() {
    let s = setup();
    s.gh.large_files.set(true);
    let text = encode_game_db_csv(&[row("steam-1")]);
    s.gh.set_db_file(SHARD, &text);
    let read = read_shard(&s.r#ref, SHARD)
        .await
        .expect("the shard is read");
    assert_eq!(read.map(|file| file.text), Some(text));
    let appended = append_rows(&s.r#ref, SHARD, &[row("steam-2")], AppendOptions::default())
        .await
        .expect("the rows are appended");
    assert_eq!(appended, result(&["steam-2"], &[]));
    assert_eq!(
        s.gh.db_file(SHARD),
        Some(encode_game_db_csv(&[row("steam-1"), row("steam-2")]))
    );
}

#[tokio::test]
async fn reads_a_missing_shard_as_an_empty_one() {
    let s = setup();
    assert_eq!(
        read_shard(&s.r#ref, SHARD)
            .await
            .expect("the read succeeds"),
        None
    );
}

// describe('groupByShard')

#[test]
fn groups_rows_by_their_shard_shards_in_path_order() {
    let rows: Vec<GameDbRow> = ["steam-1", "gog-1", "steam-2", "steam-1000"]
        .into_iter()
        .map(row)
        .collect();
    let groups = group_by_shard(&rows, game_db_shard_path);
    let paths: Vec<String> = groups.iter().map(|(p, _)| p.clone()).collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);
    let mut grouped: Vec<String> = groups
        .iter()
        .flat_map(|(_, r)| r.iter().map(|x| x.key.clone()))
        .collect();
    grouped.sort();
    let mut all: Vec<String> = rows.iter().map(|r| r.key.clone()).collect();
    all.sort();
    assert_eq!(grouped, all);
    for (path, list) in &groups {
        for r in list {
            assert_eq!(&game_db_shard_path(&r.key), path);
        }
    }
}
