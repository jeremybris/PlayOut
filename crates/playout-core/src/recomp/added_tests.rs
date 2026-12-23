// The list of recompilations added in the browser (userData/recomp-added.json), in a temp folder.

use playout_shared::recomp::{AddedRecomp, AddedRecompState};
use serde_json::{json, Value};

use super::added::{
    is_plain_line, one_line, parse_added_entry, read_added, with_added, write_added, ADDED_FILE,
};

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-recomp-added-")
        .tempdir()
        .expect("temp dir")
}

fn entry() -> AddedRecomp {
    AddedRecomp {
        id: "github:zeldaret/mm".into(),
        repo: "ZeldaRET/mm".into(),
        game: "Majora's Mask".into(),
        system_id: "n64".into(),
        blurb: Some("A port.".into()),
        stars: Some(5),
        license: Some("MIT".into()),
        archived: None,
        fork: None,
        added_at: "2026-11-27T12:00:00.000Z".into(),
        state: AddedRecompState::Suggested,
        pr_url: Some("https://github.com/jeremybris/PlayOut-metadata/pull/4".into()),
        refused: None,
    }
}

fn entry_with(over: impl FnOnce(&mut AddedRecomp)) -> AddedRecomp {
    let mut e = entry();
    over(&mut e);
    e
}

fn entry_of(id: &str, repo: &str) -> AddedRecomp {
    entry_with(|e| {
        e.id = id.into();
        e.repo = repo.into();
    })
}

fn as_json(e: &AddedRecomp) -> Value {
    serde_json::to_value(e).expect("an entry is JSON")
}

#[tokio::test]
async fn round_trips_the_list_atomically() {
    let dir = temp_dir();
    let list = vec![
        entry(),
        entry_with(|e| {
            e.id = "github:a/b".into();
            e.repo = "a/b".into();
            e.state = AddedRecompState::Local;
            e.pr_url = None;
        }),
    ];
    write_added(dir.path(), &list).await.expect("written");
    assert_eq!(
        read_added(dir.path()).await,
        vec![
            entry(),
            AddedRecomp {
                id: "github:a/b".into(),
                repo: "a/b".into(),
                game: "Majora's Mask".into(),
                system_id: "n64".into(),
                blurb: Some("A port.".into()),
                stars: Some(5),
                license: Some("MIT".into()),
                archived: None,
                fork: None,
                added_at: "2026-11-27T12:00:00.000Z".into(),
                state: AddedRecompState::Local,
                pr_url: None,
                refused: None,
            },
        ]
    );
    let mut names: Vec<String> = std::fs::read_dir(dir.path())
        .expect("the folder is read")
        .map(|e| {
            e.expect("a file")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    assert_eq!(names, vec![ADDED_FILE.to_string()]);
}

#[tokio::test]
async fn reads_nothing_from_a_missing_or_broken_file() {
    let dir = temp_dir();
    assert_eq!(read_added(dir.path()).await, vec![]);
    std::fs::write(dir.path().join(ADDED_FILE), "{ broken").expect("written");
    assert_eq!(read_added(dir.path()).await, vec![]);
}

#[tokio::test]
async fn drops_entries_that_are_not_valid_and_keeps_each_id_once() {
    let dir = temp_dir();
    let mut weird = as_json(&entry_of("github:a/d", "a/d"));
    weird["state"] = json!("weird");
    weird["prUrl"] = json!("https://evil.example/x");
    let file = json!({
        "version": 1,
        "entries": [
            as_json(&entry()),
            as_json(&entry()),
            as_json(&entry_with(|e| e.id = "github:other/mm".into())),
            as_json(&entry_of("github:a/..", "a/..")),
            as_json(&entry_with(|e| {
                e.id = "github:a/b".into();
                e.repo = "a/b".into();
                e.system_id = "nope".into();
            })),
            as_json(&entry_with(|e| {
                e.id = "github:a/c".into();
                e.repo = "a/c".into();
                e.game = "   ".into();
            })),
            weird,
            "junk"
        ]
    });
    std::fs::write(dir.path().join(ADDED_FILE), file.to_string()).expect("written");
    let list = read_added(dir.path()).await;
    assert_eq!(
        list.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec!["github:zeldaret/mm", "github:a/d"]
    );
    assert_eq!(list[1].state, AddedRecompState::Local);
    assert_eq!(list[1].pr_url, None);
}

// Not in the TypeScript tests: what Node reads and serde_json / read_to_string would refuse, losing the whole list.
#[tokio::test]
async fn keeps_the_list_of_a_file_with_half_a_surrogate_pair_or_bytes_that_are_not_utf_8() {
    let dir = temp_dir();
    let file = dir.path().join(ADDED_FILE);
    let text = json!({ "version": 1, "entries": [as_json(&entry())] }).to_string();
    // As the TypeScript version saved a blurb it had cut in the middle of an emoji.
    std::fs::write(&file, text.replace("A port.", "A port \\ud83d…")).expect("written");
    let list = read_added(dir.path()).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].blurb.as_deref(), Some("A port \u{fffd}…"));

    let (before, after) = text.split_once("A port.").expect("the blurb");
    let bytes = [before.as_bytes(), b"A port \xff", after.as_bytes()].concat();
    std::fs::write(&file, bytes).expect("written");
    let list = read_added(dir.path()).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].blurb.as_deref(), Some("A port \u{fffd}"));
}

#[test]
fn keeps_text_to_one_plain_line() {
    assert_eq!(one_line("  a\n\tb  ", 100), "a b");
    assert_eq!(one_line("x".repeat(10), 5), "xxxx…");
    assert_eq!(one_line(None::<&str>, 5), "");
    assert_eq!(one_line(&Value::Null, 5), "");
    assert!(is_plain_line("A native port <3"));
    assert!(!is_plain_line("<b>bold</b>"));
    assert!(!is_plain_line("javascript:alert(1)"));
    let mut raw = as_json(&entry());
    raw["game"] = json!("a\nb");
    assert_eq!(
        parse_added_entry(&raw).map(|e| e.game),
        Some("a b".to_string())
    );
}

#[test]
fn replaces_an_entry_of_the_same_id_and_moves_it_to_the_end() {
    let a = entry_of("github:a/a", "a/a");
    let b = entry_of("github:b/b", "b/b");
    let published = AddedRecomp {
        state: AddedRecompState::Published,
        ..a.clone()
    };
    assert_eq!(
        with_added(&[a, b], published)
            .iter()
            .map(|e| (e.id.as_str(), e.state))
            .collect::<Vec<_>>(),
        vec![
            ("github:b/b", AddedRecompState::Suggested),
            ("github:a/a", AddedRecompState::Published)
        ]
    );
}
