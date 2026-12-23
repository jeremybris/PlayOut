// Port of src/main/scrapers/igdb-login.test.ts.

use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;

use super::igdb_login::{
    create_igdb_login, igdb_login_key, when_credentials_settle, IgdbLogin, IgdbLoginStatus,
    IGDB_CREDENTIALS_SETTLE_MS, IGDB_DEAD_LOGINS_KEPT, IGDB_WORKS_FRESH_MS,
};
use crate::streaming::igdb_login_sync::{
    pick_igdb_login, IgdbLoginChoice, IgdbLoginSide, PickIgdbLoginOptions,
};

/// A file in a new temp folder, which goes with the returned guard.
fn temp_file() -> (TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("playout-igdb-login-")
        .tempdir()
        .expect("a temp folder");
    let file = dir.path().join("igdb-login.json");
    (dir, file)
}

fn read_json(file: &PathBuf) -> Value {
    serde_json::from_str(&std::fs::read_to_string(file).expect("the saved file"))
        .expect("valid JSON")
}

/// `vi.fn()` as a listener: how often it was called.
fn count_changes(login: &IgdbLogin) -> Arc<AtomicUsize> {
    let changes = Arc::new(AtomicUsize::new(0));
    let seen = changes.clone();
    // The unsubscribe is not used: the listener stays for the test.
    drop(login.on_change(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    }));
    changes
}

/// `createIgdbLogin(() => t)` with a `t` the test moves.
fn login_at(t: &Arc<AtomicI64>) -> IgdbLogin {
    let t = t.clone();
    create_igdb_login(Some(Arc::new(move || t.load(Ordering::SeqCst))))
}

// --- igdb-login ---

#[test]
fn remembers_a_refusal_for_exactly_those_credentials_and_says_each_change_once() {
    let login = create_igdb_login(None);
    let changes = count_changes(&login);
    assert!(login.reject("id", "secret"));
    assert!(!login.reject("id", "secret"));
    assert!(login.is_rejected("id", "secret"));
    assert!(!login.is_rejected("id", "new-secret"));
    assert!(!login.accept("id", "new-secret"));
    assert!(login.is_rejected("id", "secret"));
    assert!(login.accept("id", "secret"));
    assert!(!login.is_rejected("id", "secret"));
    login.reject("id", "secret");
    assert!(login.clear());
    assert!(!login.clear());
    assert_eq!(changes.load(Ordering::SeqCst), 4);
}

#[test]
fn keeps_the_refusal_across_runs_as_a_hash_never_the_secret_a_lifted_refusal_stays_dead_for_the_sync(
) {
    let (_dir, file) = temp_file();
    let first = create_igdb_login(None);
    first.attach(&file, None);
    first.reject("my-client", "my-very-secret-value");
    let saved = std::fs::read_to_string(&file).expect("the saved file");
    assert!(!saved.contains("my-very-secret-value"));
    assert!(!saved.contains("my-client"));
    let key = igdb_login_key("my-client", "my-very-secret-value");
    assert_eq!(read_json(&file), json!({ "rejected": key, "dead": [key] }));

    let next = create_igdb_login(None);
    next.attach(&file, None);
    assert!(next.is_rejected("my-client", "my-very-secret-value"));
    assert!(!next.is_rejected("my-client", "another"));
    next.clear();
    let third = create_igdb_login(None);
    third.attach(&file, None);
    // The refusal (Settings' red status, the scraper's guard) is lifted; the sync still knows the pair is dead.
    assert!(!third.is_rejected("my-client", "my-very-secret-value"));
    assert_eq!(
        third.status("my-client", "my-very-secret-value"),
        IgdbLoginStatus::Rejected
    );
    // A token for it lifts that too: only the working pair is left to keep.
    third.accept("my-client", "my-very-secret-value");
    assert_eq!(
        third.status("my-client", "my-very-secret-value"),
        IgdbLoginStatus::Works
    );
    assert!(file.exists());
    let saved = read_json(&file);
    let mut keys: Vec<&str> = saved
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["accepted", "acceptedAt"]);
}

#[test]
fn ignores_an_unreadable_file() {
    let (_dir, file) = temp_file();
    let login = create_igdb_login(None);
    login.attach(file.join("missing").join("x.json"), None);
    assert!(!login.is_rejected("a", "b"));
}

// Rust only: JSON.parse refuses a text that starts with a byte order mark.
#[test]
fn ignores_a_file_json_parse_cannot_read() {
    let (_dir, file) = temp_file();
    let record = json!({ "rejected": igdb_login_key("a", "b") });
    std::fs::write(&file, format!("\u{FEFF}{record}")).expect("written");
    let login = create_igdb_login(None);
    login.attach(&file, None);
    assert!(!login.is_rejected("a", "b"));
}

// --- whenCredentialsSettle ---

/// `vi.advanceTimersByTime(ms)`: moves the paused clock and lets the tasks that are due run.
async fn advance(ms: u64) {
    // A task spawned just now sets its timer when it first runs.
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_millis(ms)).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

fn counted_action() -> (Arc<AtomicUsize>, impl Fn() + Send + Sync + 'static) {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    (count, move || {
        seen.fetch_add(1, Ordering::SeqCst);
    })
}

#[tokio::test(start_paused = true)]
async fn waits_until_the_client_id_and_the_client_secret_have_both_been_saved_before_acting_once() {
    let (count, action) = counted_action();
    let settle = when_credentials_settle(action, None);
    // Settings saves the new Client ID, then (a second later) the new Client Secret.
    settle.changed();
    advance(1000).await;
    settle.changed();
    advance(IGDB_CREDENTIALS_SETTLE_MS - 1).await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // tokio's timers have a 1 ms resolution and round up: one more than the TS's single ms.
    advance(2).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
    advance(IGDB_CREDENTIALS_SETTLE_MS * 2).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn does_nothing_once_disposed() {
    let (count, action) = counted_action();
    let settle = when_credentials_settle(action, None);
    settle.changed();
    settle.dispose();
    advance(IGDB_CREDENTIALS_SETTLE_MS * 2).await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

// --- igdb-login status ---

#[test]
fn knows_which_credentials_worked_which_were_refused_and_which_were_never_tried() {
    let login = create_igdb_login(None);
    let changes = count_changes(&login);
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Unknown);
    // A token with no refusal to lift: remembered as working, no listener call.
    assert!(!login.accept("id", "a"));
    assert_eq!(changes.load(Ordering::SeqCst), 0);
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Works);
    assert_eq!(login.status("id", "b"), IgdbLoginStatus::Unknown);
    login.reject("id", "a");
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Rejected);
    assert!(login.accept("id", "a"));
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Works);
    // New credentials: the refusal memory is cleared, the working pair stays known by its hash.
    login.clear();
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Works);
}

#[test]
fn keeps_the_working_pair_across_runs_as_a_hash_and_still_reads_a_file_of_the_old_format() {
    let (_dir, file) = temp_file();
    let first = create_igdb_login(Some(Arc::new(|| 5000)));
    first.attach(&file, None);
    first.accept("my-client", "my-very-secret-value");
    first.reject("my-client", "old-secret");
    let saved = std::fs::read_to_string(&file).expect("the saved file");
    assert!(!saved.contains("my-very-secret-value"));
    assert_eq!(
        read_json(&file),
        json!({
            "rejected": igdb_login_key("my-client", "old-secret"),
            "accepted": igdb_login_key("my-client", "my-very-secret-value"),
            "acceptedAt": 5000,
            "dead": [igdb_login_key("my-client", "old-secret")]
        })
    );
    let next = create_igdb_login(Some(Arc::new(|| 6000)));
    next.attach(&file, None);
    assert_eq!(
        next.status("my-client", "my-very-secret-value"),
        IgdbLoginStatus::Works
    );
    assert_eq!(
        next.status("my-client", "old-secret"),
        IgdbLoginStatus::Rejected
    );

    let (_old_dir, old) = temp_file();
    std::fs::write(
        &old,
        json!({ "rejected": igdb_login_key("a", "b") }).to_string(),
    )
    .expect("written");
    let from_old = create_igdb_login(None);
    from_old.attach(&old, None);
    assert_eq!(from_old.status("a", "b"), IgdbLoginStatus::Rejected);
    assert_eq!(from_old.status("a", "c"), IgdbLoginStatus::Unknown);
}

// --- igdb-login for the paired PCs (dead pairs, fresh proof) ---

#[test]
fn keeps_the_last_refused_pairs_dead_across_credential_changes_only_a_token_for_that_pair_lifts_it()
{
    let login = create_igdb_login(None);
    login.reject("id", "s1");
    // The credentials change (the user, or a pair taken from another PC): the refusal is lifted, the pair stays dead.
    login.clear();
    assert!(!login.is_rejected("id", "s1"));
    assert_eq!(login.status("id", "s1"), IgdbLoginStatus::Rejected);
    login.reject("id", "s2");
    assert_eq!(login.status("id", "s1"), IgdbLoginStatus::Rejected);
    assert_eq!(login.status("id", "s2"), IgdbLoginStatus::Rejected);
    login.accept("id", "s1");
    assert_eq!(login.status("id", "s1"), IgdbLoginStatus::Works);
    assert_eq!(login.status("id", "s2"), IgdbLoginStatus::Rejected);
    // Only the newest few are kept.
    for i in 0..IGDB_DEAD_LOGINS_KEPT {
        login.reject("id", &format!("x{i}"));
    }
    assert_eq!(login.status("id", "s2"), IgdbLoginStatus::Unknown);
    assert_eq!(login.status("id", "x0"), IgdbLoginStatus::Rejected);
}

#[test]
fn counts_a_token_as_proof_that_a_pair_works_for_a_day_only_renewed_by_the_next_token() {
    let t = Arc::new(AtomicI64::new(1_000_000));
    let login = login_at(&t);
    let (_dir, file) = temp_file();
    login.attach(&file, None);
    login.accept("id", "a");
    t.fetch_add(IGDB_WORKS_FRESH_MS - 1, Ordering::SeqCst);
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Works);
    t.fetch_add(1, Ordering::SeqCst);
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Unknown);
    login.accept("id", "a");
    assert_eq!(login.status("id", "a"), IgdbLoginStatus::Works);
    assert_eq!(
        read_json(&file)["acceptedAt"],
        json!(t.load(Ordering::SeqCst))
    );
    // A file without the time (from before it): no proof until the next token.
    let (_old_dir, old) = temp_file();
    std::fs::write(
        &old,
        json!({ "accepted": igdb_login_key("id", "a") }).to_string(),
    )
    .expect("written");
    let from_old = login_at(&t);
    from_old.attach(&old, None);
    assert_eq!(from_old.status("id", "a"), IgdbLoginStatus::Unknown);
}

#[test]
fn never_lets_a_dead_secret_come_back_to_a_pc_that_took_the_working_one_no_ping_pong() {
    const ID: &str = "abcdefghij0123456789abcdefghij";
    const S1: &str = "dead0123456789abcdefghij012345";
    const S2: &str = "live0123456789abcdefghij012345";
    let t = Arc::new(AtomicI64::new(10 * IGDB_WORKS_FRESH_MS));
    let side = |secret: &str, changed_at: i64, works: IgdbLoginStatus| IgdbLoginSide {
        client_id: ID.to_string(),
        client_secret: secret.to_string(),
        changed_at,
        works,
    };
    let host = login_at(&t);
    let options = || {
        let host = host.clone();
        PickIgdbLoginOptions {
            i_am_host: true,
            rejected_here: Arc::new(move |id: &str, secret: &str| {
                host.status(id, secret) == IgdbLoginStatus::Rejected
            }),
            verified: None,
        }
    };
    host.reject(ID, S1);
    // The host takes client C's new secret; the credential change lifts the refusal (main_process.rs calls clear()).
    assert_eq!(
        pick_igdb_login(
            &side(S1, 1000, IgdbLoginStatus::Rejected),
            &side(S2, 2000, IgdbLoginStatus::Works),
            options()
        ),
        IgdbLoginChoice::Take
    );
    host.clear();
    host.accept(ID, S2);
    // Client C2 still has the dead S1, says it works and (a clock changed since) looks newer: the host keeps S2.
    assert_eq!(
        pick_igdb_login(
            &side(S2, 2000, IgdbLoginStatus::Works),
            &side(S1, 2500, IgdbLoginStatus::Works),
            options()
        ),
        IgdbLoginChoice::Keep
    );
    // C2's own proof of S1 from weeks ago is not sent as 'works' any more.
    let c2 = login_at(&t);
    c2.accept(ID, S1);
    t.fetch_add(14 * IGDB_WORKS_FRESH_MS, Ordering::SeqCst);
    assert_eq!(c2.status(ID, S1), IgdbLoginStatus::Unknown);
}
