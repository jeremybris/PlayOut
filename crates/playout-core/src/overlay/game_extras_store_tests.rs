use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::game_extras_store::{
    create_game_extras_store, AutoHdrRecord, GameExtras, SerialQueue, ON_KEY, SYNCED_KEY,
    VERSION_KEY,
};

fn temp_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-extras-")
        .tempdir()
        .expect("a temp dir")
}

fn extras(frame_limit: i64, exe: &str) -> GameExtras {
    GameExtras {
        frame_limit,
        exe: exe.to_string(),
    }
}

fn read_json(file: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(file).expect("the file")).expect("JSON")
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(k, exe)| (k.to_string(), exe.to_string()))
        .collect()
}

// --- game extras store ---

#[tokio::test]
async fn remembers_persists_and_forgets_a_games_frame_limit() {
    let dir = temp_dir();
    let file = dir.path().join("overlay").join("game-extras.json");
    let store = create_game_extras_store(&file);
    assert_eq!(store.get("g1"), None);
    store.set("g1", Some(extras(60, "Game.exe"))).await.unwrap();
    store
        .set("exe:other.exe", Some(extras(30, "Other.exe")))
        .await
        .unwrap();
    assert_eq!(store.get("g1"), Some(extras(60, "Game.exe")));
    let again = create_game_extras_store(&file);
    assert_eq!(again.get("exe:other.exe"), Some(extras(30, "Other.exe")));
    again.set("g1", None).await.unwrap();
    assert_eq!(
        read_json(&file),
        json!({
            VERSION_KEY: 2,
            "exe:other.exe": { "frameLimit": 30, "exe": "Other.exe" }
        })
    );
}

#[tokio::test]
async fn reads_a_malformed_file_as_empty_and_drops_malformed_entries() {
    let dir = temp_dir();
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "{not json").unwrap();
    assert_eq!(create_game_extras_store(&bad).get("g1"), None);
    let mixed = dir.path().join("mixed.json");
    std::fs::write(
        &mixed,
        json!({
            "ok": { "frameLimit": 45, "exe": "A.exe" },
            "neg": { "frameLimit": -1, "exe": "B.exe" },
            "big": { "frameLimit": 5000, "exe": "C.exe" },
            "noexe": { "frameLimit": 60 },
            "frac": { "frameLimit": 59.5, "exe": "D.exe" }
        })
        .to_string(),
    )
    .unwrap();
    let s = create_game_extras_store(&mixed);
    assert_eq!(s.get("ok"), Some(extras(45, "A.exe")));
    for k in ["neg", "big", "noexe", "frac"] {
        assert_eq!(s.get(k), None, "{k}");
    }
}

#[tokio::test]
async fn refuses_invalid_values_and_returns_copies() {
    let dir = temp_dir();
    let s = create_game_extras_store(dir.path().join("x.json"));
    assert!(s.set("g", Some(extras(1001, "A.exe"))).await.is_err());
    assert!(s.set("", Some(extras(60, "A.exe"))).await.is_err());
    s.set("g", Some(extras(60, "A.exe"))).await.unwrap();
    let mut copy = s.get("g").expect("the entry");
    copy.frame_limit = 1;
    assert_eq!(s.get("g").expect("the entry").frame_limit, 60);
}

// --- sync records ---

#[tokio::test]
async fn persist_the_exes_a_sync_limit_is_on_next_to_the_frame_limits_until_forgotten() {
    let dir = temp_dir();
    let file = dir.path().join("g.json");
    let s = create_game_extras_store(&file);
    s.set("g1", Some(extras(60, "Game.exe"))).await.unwrap();
    s.set_synced("g1", Some("Launcher.exe")).await.unwrap();
    s.set_synced("exe:x.exe", Some("X.exe")).await.unwrap();
    let again = create_game_extras_store(&file);
    assert_eq!(again.get_synced("g1").as_deref(), Some("Launcher.exe"));
    assert_eq!(
        again.all_synced(),
        pairs(&[("g1", "Launcher.exe"), ("exe:x.exe", "X.exe")])
    );
    // Frame limits are unaffected by the sync record (and the record is not a game).
    assert_eq!(again.get("g1"), Some(extras(60, "Game.exe")));
    assert_eq!(again.get(SYNCED_KEY), None);
    assert!(again
        .set(SYNCED_KEY, Some(extras(60, "A.exe")))
        .await
        .is_err());
    assert!(again.set_synced("g2", Some("a/b.exe")).await.is_err());
    again.set_synced("g1", None).await.unwrap();
    again.set_synced("exe:x.exe", None).await.unwrap();
    assert_eq!(
        read_json(&file),
        json!({
            VERSION_KEY: 2,
            "g1": { "frameLimit": 60, "exe": "Game.exe" }
        })
    );
}

#[tokio::test]
async fn drops_malformed_sync_records_and_clears_everything() {
    let dir = temp_dir();
    let file = dir.path().join("m.json");
    std::fs::write(
        &file,
        json!({ SYNCED_KEY: { "ok": "A.exe", "bad": 5, "path": "C:/x.exe" } }).to_string(),
    )
    .unwrap();
    let s = create_game_extras_store(&file);
    assert_eq!(s.all_synced(), pairs(&[("ok", "A.exe")]));
    s.set("g", Some(extras(30, "G.exe"))).await.unwrap();
    s.clear().await.unwrap();
    assert_eq!(s.all_synced(), pairs(&[]));
    assert_eq!(s.get("g"), None);
    assert_eq!(read_json(&file), json!({ VERSION_KEY: 2 }));
}

// --- limits on and Auto HDR ---

#[tokio::test]
async fn persist_the_exes_a_limit_is_on_and_the_auto_hdr_record_clear_keeps_auto_hdr() {
    let dir = temp_dir();
    let file = dir.path().join("on.json");
    let s = create_game_extras_store(&file);
    s.set("g1", Some(extras(60, "Game.exe"))).await.unwrap();
    s.set_on("g1", Some("Game.exe")).await.unwrap();
    s.set_auto_hdr(AutoHdrRecord {
        want: Some(true),
        before: Some(None),
    })
    .await
    .unwrap();
    let again = create_game_extras_store(&file);
    assert_eq!(again.all_on(), pairs(&[("g1", "Game.exe")]));
    assert_eq!(again.get_on("g1").as_deref(), Some("Game.exe"));
    assert_eq!(
        again.auto_hdr(),
        AutoHdrRecord {
            want: Some(true),
            before: Some(None)
        }
    );
    assert_eq!(again.get(ON_KEY), None);
    assert!(again.set_on("$autoHdr", Some("A.exe")).await.is_err());
    again.set_on("g1", None).await.unwrap();
    again
        .set_auto_hdr(AutoHdrRecord {
            want: Some(true),
            before: None,
        })
        .await
        .unwrap();
    assert_eq!(
        read_json(&file),
        json!({
            VERSION_KEY: 2,
            "g1": { "frameLimit": 60, "exe": "Game.exe" },
            "$autoHdr": { "want": true }
        })
    );
    again.set_on("g1", Some("Game.exe")).await.unwrap();
    again.clear().await.unwrap();
    assert_eq!(again.all_on(), pairs(&[]));
    assert_eq!(
        again.auto_hdr(),
        AutoHdrRecord {
            want: Some(true),
            before: None
        }
    );
}

#[tokio::test]
async fn reads_every_limit_of_a_file_from_before_version_2_as_on() {
    // (they stayed in the profiles then)
    let dir = temp_dir();
    let file = dir.path().join("old.json");
    std::fs::write(
        &file,
        json!({
            "g1": { "frameLimit": 60, "exe": "Game.exe" },
            "g2": { "frameLimit": 0, "exe": "Other.exe" },
            SYNCED_KEY: { "g3": "Three.exe" }
        })
        .to_string(),
    )
    .unwrap();
    let s = create_game_extras_store(&file);
    assert_eq!(s.all_on(), pairs(&[("g1", "Game.exe")]));
    assert_eq!(s.all_synced(), pairs(&[("g3", "Three.exe")]));
    s.set_on("g1", None).await.unwrap();
    // Once written as version 2, an empty record stays empty.
    assert_eq!(create_game_extras_store(&file).all_on(), pairs(&[]));
}

// --- the port's own: the queue that stands for a promise chain ---

#[tokio::test]
async fn work_given_up_before_its_turn_does_not_let_the_next_one_overtake() {
    let queue = SerialQueue::new();
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    let first = queue.run({
        let order = order.clone();
        async move {
            let _ = wait.await;
            order.lock().push("first");
        }
    });
    let given_up = queue.run(async {});
    let last = queue.run({
        let order = order.clone();
        async move { order.lock().push("last") }
    });
    drop(given_up);
    let last = tokio::spawn(last);
    let first = tokio::spawn(first);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(order.lock().is_empty());
    go.send(()).expect("the first work waits");
    first.await.unwrap();
    last.await.unwrap();
    assert_eq!(*order.lock(), vec!["first", "last"]);
}

#[tokio::test]
async fn reads_a_file_with_bytes_that_are_not_utf_8() {
    let dir = temp_dir();
    let file = dir.path().join("bytes.json");
    let mut bytes =
        br#"{"ok":{"frameLimit":45,"exe":"A.exe"},"odd":{"frameLimit":30,"exe":""#.to_vec();
    bytes.push(0xff);
    bytes.extend_from_slice(br#".exe"}}"#);
    std::fs::write(&file, bytes).unwrap();
    let s = create_game_extras_store(&file);
    assert_eq!(s.get("ok"), Some(extras(45, "A.exe")));
    assert_eq!(s.get("odd"), Some(extras(30, "\u{fffd}.exe")));
}
