// Port of src/main/streaming/library-tabs-sync.test.ts.
//
// The Library tabs kept the same on paired PCs: the document, the newest-wins rule, and a PC's side of it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::types::{LibrarySortId, LibraryTabDef, LibraryTabFilters, Settings};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::library_tabs_sync::{
    create_library_tabs_sync, parse_tabs_doc, pick_tabs_doc, same_tabs, synced_tabs,
    LibraryTabsDoc, LibraryTabsSettings, LibraryTabsSync, LibraryTabsSyncDeps, TabsDocPick,
    TabsOfferFrom, MAX_TABS_DOC_BYTES, NEVER_EDITED,
};
use crate::logger::Logger;
use crate::store::settings_schema::parse_library_tab_def;

fn tab(id: &str) -> LibraryTabDef {
    LibraryTabDef {
        id: id.to_string(),
        filters: LibraryTabFilters::default(),
        sort: LibrarySortId::TitleAsc,
        sort_reversed: false,
        playable_first: true,
        query: None,
    }
}

fn sorted(id: &str, sort: LibrarySortId) -> LibraryTabDef {
    LibraryTabDef { sort, ..tab(id) }
}

fn searching(tab: LibraryTabDef, query: &str) -> LibraryTabDef {
    LibraryTabDef {
        query: Some(query.to_string()),
        ..tab
    }
}

fn texts(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn with_platforms(id: &str, platforms: &[&str]) -> LibraryTabDef {
    let mut t = tab(id);
    t.filters.platforms = texts(platforms);
    t
}

/// A tab with Filters > Custom picks.
fn custom(tab: LibraryTabDef, ids: &[&str]) -> LibraryTabDef {
    let mut t = tab;
    t.filters.custom = Some(texts(ids));
    t
}

fn doc_by(tabs: Vec<LibraryTabDef>, updated_at: &str, by: &str) -> LibraryTabsDoc {
    LibraryTabsDoc {
        v: 1,
        tabs,
        updated_at: updated_at.to_string(),
        by: by.to_string(),
    }
}

fn doc(tabs: Vec<LibraryTabDef>, updated_at: &str) -> LibraryTabsDoc {
    doc_by(tabs, updated_at, "pc-a")
}

fn json_of<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

/// 2026-11-17T12:00:00.000Z
const NOW: i64 = 1_794_916_800_000;

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn at(minutes: f64) -> String {
    iso(NOW + (minutes * 60_000.0) as i64)
}

fn ids(tabs: &[LibraryTabDef]) -> Vec<&str> {
    tabs.iter().map(|t| t.id.as_str()).collect()
}

// --- syncedTabs / sameTabs ---

#[test]
fn drops_malformed_and_repeated_tabs_removes_the_search_text_keeps_unknown_filter_ids() {
    let tabs = synced_tabs(&json!([
        searching(with_platforms("t1", &["only-on-the-other-pc", "ps2"]), "zelda"),
        { "id": "t2", "bogus": true },
        tab("t1"),
        tab("t3"),
    ]))
    .unwrap();
    assert_eq!(ids(&tabs), ["t1", "t3"]);
    assert_eq!(tabs[0].filters.platforms, ["only-on-the-other-pc", "ps2"]);
    assert!(json_of(&tabs[0]).get("query").is_none());
}

#[test]
fn migrates_tabs_as_settings_json_does_the_removed_playable_first_sort() {
    let mut old = json_of(&tab("t1"));
    old["sort"] = json!("playable");
    old["sortReversed"] = json!(true);
    let tabs = synced_tabs(&json!([old])).unwrap();
    assert_eq!(tabs[0].sort, LibrarySortId::Recent);
    assert!(!tabs[0].sort_reversed);
    assert!(tabs[0].playable_first);
}

#[test]
fn treats_the_same_tabs_with_different_search_text_or_older_fields_left_out_as_the_same() {
    let mut legacy = json_of(&tab("t1"));
    legacy.as_object_mut().unwrap().remove("playableFirst");
    assert!(same_tabs(&[searching(tab("t1"), "a")], &json!([legacy])));
    assert!(!same_tabs(
        &[tab("t1")],
        &[sorted("t1", LibrarySortId::Recent)]
    ));
    assert!(!same_tabs(&[tab("t1"), tab("t2")], &[tab("t2"), tab("t1")]));
}

#[test]
fn sends_a_tab_without_a_developer_publisher_filter_as_an_older_playout_has_it_one_with_them_keeps_them(
) {
    // Empty lists (a UI that wrote them) are left out: the tab is byte-for-byte a 0.9.41 tab.
    let mut empty = tab("t1");
    empty.filters.developers = Some(Vec::new());
    empty.filters.publishers = Some(Vec::new());
    let sent = synced_tabs(&[empty.clone()]).unwrap().remove(0);
    assert!(json_of(&sent)["filters"].get("developers").is_none());
    assert!(json_of(&sent)["filters"].get("publishers").is_none());
    assert_eq!(
        serde_json::to_string(&sent).unwrap(),
        serde_json::to_string(&tab("t1")).unwrap()
    );
    assert!(same_tabs(&[empty], &[tab("t1")]));
    // With names: kept as they are.
    let mut named = tab("t2");
    named.filters.developers = Some(texts(&["Atlus"]));
    named.filters.publishers = Some(texts(&["Sega"]));
    let kept = synced_tabs(&[named]).unwrap().remove(0);
    assert_eq!(kept.filters.developers, Some(texts(&["Atlus"])));
    assert_eq!(kept.filters.publishers, Some(texts(&["Sega"])));
    // A copy from an older PlayOut with the single developer name is read as a list of one.
    let mut old = json_of(&tab("t3"));
    old["filters"]["developer"] = json!("Atlus");
    let read = json_of(&synced_tabs(&json!([old])).unwrap());
    assert_eq!(read[0]["filters"]["developers"], json!(["Atlus"]));
    assert!(read[0]["filters"].get("developer").is_none());
}

// --- parseTabsDoc ---

#[test]
fn takes_a_good_copy_and_puts_its_time_on_this_clock() {
    let parsed = parse_tabs_doc(
        &json_of(&doc_by(vec![tab("t1")], &at(0.0), "pc-b")),
        NOW,
        Some(60_000),
    );
    assert_eq!(parsed, Some(doc_by(vec![tab("t1")], &at(-1.0), "pc-b")));
}

#[test]
fn keeps_a_never_edited_time_as_it_is() {
    let parsed = parse_tabs_doc(&json_of(&doc(vec![], NEVER_EDITED)), NOW, Some(60_000)).unwrap();
    assert_eq!(parsed.updated_at, NEVER_EDITED);
}

#[test]
fn refuses_what_is_not_a_copy() {
    let mut other_version = json_of(&doc(vec![], &at(0.0)));
    other_version["v"] = json!(2);
    let mut no_list = json_of(&doc(vec![], &at(0.0)));
    no_list["tabs"] = json!("x");
    for (name, raw) in [
        ("not an object", json!("x")),
        ("another version", other_version),
        ("no list", no_list),
        ("a bad time", json_of(&doc(vec![], "yesterday"))),
        ("a bad id", json_of(&doc_by(vec![], &at(0.0), "a b/c"))),
        ("far in the future", json_of(&doc(vec![], &at(60.0 * 25.0)))),
    ] {
        assert_eq!(parse_tabs_doc(&raw, NOW, None), None, "{name}");
    }
}

/// The document's JSON with `tabs` replaced by raw JSON tabs.
fn raw_doc(tabs: Value, updated_at: &str, by: &str) -> Value {
    let mut raw = json_of(&doc_by(vec![], updated_at, by));
    raw["tabs"] = tabs;
    raw
}

#[test]
fn refuses_a_whole_copy_with_a_tab_this_pc_cannot_read_a_newer_playouts_filter_or_sort() {
    let mut new_filter = json_of(&tab("t2"));
    new_filter["filters"]["newThing"] = json!([]);
    let refused = |tabs: Value| parse_tabs_doc(&raw_doc(tabs, &at(0.0), "pc-a"), NOW, None);
    assert_eq!(refused(json!([tab("t1"), new_filter])), None);
    let mut new_sort = json_of(&tab("t2"));
    new_sort["sort"] = json!("some-new-sort");
    assert_eq!(refused(json!([new_sort])), None);
    assert_eq!(refused(json!([{ "id": 5 }])), None);
    // Repeated ids are only folded, not a reason to refuse.
    assert_eq!(
        refused(json!([tab("t1"), tab("t1")])).unwrap().tabs,
        [tab("t1")]
    );
}

#[test]
fn refuses_a_copy_larger_than_the_cap() {
    let platforms: Vec<String> = (0..400)
        .map(|j| format!("{:x<100}", format!("platform-{j}")))
        .collect();
    let big: Vec<LibraryTabDef> = (0..40)
        .map(|i| {
            let mut t = tab(&format!("t{i}"));
            t.filters.platforms = platforms.clone();
            t
        })
        .collect();
    let raw = json_of(&doc(big, &at(0.0)));
    assert!(raw.to_string().len() > MAX_TABS_DOC_BYTES);
    assert_eq!(parse_tabs_doc(&raw, NOW, None), None);
}

// --- pickTabsDoc ---

fn a() -> Vec<LibraryTabDef> {
    vec![tab("t1")]
}

fn b() -> Vec<LibraryTabDef> {
    vec![sorted("t1", LibrarySortId::Recent)]
}

#[test]
fn takes_the_newer_copy_both_ways() {
    let (early, late) = (at(0.0), at(1.0));
    assert_eq!(
        pick_tabs_doc(&doc(a(), &early), &doc(b(), &late), false, None),
        TabsDocPick::Theirs
    );
    assert_eq!(
        pick_tabs_doc(&doc(a(), &late), &doc(b(), &early), true, None),
        TabsDocPick::Mine
    );
    assert_eq!(
        pick_tabs_doc(&doc(a(), &early), &doc(b(), &late), true, None),
        TabsDocPick::Theirs
    );
}

#[test]
fn gives_a_tie_to_the_hosts_copy() {
    let now = at(0.0);
    assert_eq!(
        pick_tabs_doc(&doc(a(), &now), &doc(b(), &now), true, None),
        TabsDocPick::Theirs
    );
    assert_eq!(
        pick_tabs_doc(&doc(a(), &now), &doc(b(), &now), false, None),
        TabsDocPick::Mine
    );
    let (mine, theirs) = (doc(a(), NEVER_EDITED), doc(b(), NEVER_EDITED));
    assert_eq!(
        pick_tabs_doc(&mine, &theirs, true, None),
        TabsDocPick::Theirs
    );
    // Not when this PC's copy was already taken from another PC (a client of two hosts).
    assert_eq!(
        pick_tabs_doc(&mine, &theirs, true, Some(false)),
        TabsDocPick::Mine
    );
}

#[test]
fn never_picks_a_copy_without_tabs_and_any_copy_with_tabs_beats_an_empty_one() {
    assert_eq!(
        pick_tabs_doc(&doc(a(), &at(0.0)), &doc(vec![], &at(5.0)), true, None),
        TabsDocPick::Mine
    );
    assert_eq!(
        pick_tabs_doc(
            &doc(a(), NEVER_EDITED),
            &doc(vec![], NEVER_EDITED),
            true,
            None
        ),
        TabsDocPick::Mine
    );
    assert_eq!(
        pick_tabs_doc(&doc(vec![], &at(5.0)), &doc(a(), NEVER_EDITED), false, None),
        TabsDocPick::Theirs
    );
}

#[test]
fn changes_nothing_for_the_same_tabs() {
    assert_eq!(
        pick_tabs_doc(&doc(a(), &at(0.0)), &doc(a(), &at(5.0)), true, None),
        TabsDocPick::Same
    );
}

// ---- a PC's side --------------------------------------------------------------------------------------------------

type Listener = Arc<dyn Fn(&Settings) + Send + Sync>;

/// The settings of a PC, in memory: a write tells the listeners at once, as the store does.
struct FakeSettings {
    settings: Mutex<Settings>,
    listeners: Arc<Mutex<Vec<(usize, Listener)>>>,
    next: AtomicUsize,
}

impl FakeSettings {
    fn set(&self, tabs: Vec<LibraryTabDef>) {
        let settings = {
            let mut settings = self.settings.lock();
            settings.ui.library_tabs = Some(tabs);
            settings.clone()
        };
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for listener in listeners {
            listener(&settings);
        }
    }

    fn tabs(&self) -> Option<Vec<LibraryTabDef>> {
        self.settings.lock().ui.library_tabs.clone()
    }
}

impl LibraryTabsSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.settings.lock().clone()
    }

    fn on_change(&self, listener: Listener) -> Unsubscribe {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        let listeners = self.listeners.clone();
        Box::new(move || listeners.lock().retain(|(other, _)| *other != id))
    }
}

struct Pc {
    sync: LibraryTabsSync,
    settings: Arc<FakeSettings>,
    applied: Arc<Mutex<Vec<Vec<LibraryTabDef>>>>,
    file: PathBuf,
    clock: Arc<AtomicI64>,
    /// The PC's own folder, when the test gave none.
    _dir: Option<TempDir>,
}

impl Pc {
    /// The user changes the tabs (what the UI's settings write does).
    fn edit(&self, tabs: Vec<LibraryTabDef>) {
        self.settings.set(tabs);
    }

    fn tabs(&self) -> Vec<LibraryTabDef> {
        self.settings.tabs().unwrap()
    }

    fn doc(&self) -> LibraryTabsDoc {
        self.sync.doc().unwrap()
    }

    fn set_clock(&self, now: i64) {
        self.clock.store(now, Ordering::SeqCst);
    }

    fn applied(&self) -> usize {
        self.applied.lock().len()
    }

    /// `offer`, from a document as this side types it.
    fn offer(&self, theirs: &LibraryTabsDoc, name: &str, is_host: bool) -> bool {
        self.sync.offer(&json_of(theirs), from(name, is_host))
    }

    /// What the TS `afterEach` does.
    async fn end(self) {
        self.sync.dispose();
        self.sync.flush().await;
    }
}

fn from(name: &str, is_host: bool) -> TabsOfferFrom {
    TabsOfferFrom {
        name: name.to_string(),
        is_host,
        skew_ms: None,
    }
}

fn temp_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-tabs-")
        .tempdir()
        .unwrap()
}

async fn pc_in(id: &str, tabs: Option<Vec<LibraryTabDef>>, dir: Option<&Path>) -> Pc {
    let own = dir.is_none().then(temp_dir);
    let folder = dir.unwrap_or_else(|| own.as_ref().unwrap().path());
    let mut settings = default_settings();
    settings.ui.library_tabs = tabs;
    let settings = Arc::new(FakeSettings {
        settings: Mutex::new(settings),
        listeners: Arc::default(),
        next: AtomicUsize::new(0),
    });
    let applied: Arc<Mutex<Vec<Vec<LibraryTabDef>>>> = Arc::default();
    let clock = Arc::new(AtomicI64::new(NOW));
    let file = folder.join("library-tabs-sync.json");
    let sync = create_library_tabs_sync(LibraryTabsSyncDeps {
        file: file.clone(),
        settings: settings.clone(),
        // What main_process.rs does: settings.update, whose change listeners run at once.
        apply: {
            let (settings, applied) = (settings.clone(), applied.clone());
            Arc::new(move |next| {
                applied.lock().push(next.clone());
                settings.set(next);
            })
        },
        device_id: {
            let id = id.to_string();
            Arc::new(move || id.clone())
        },
        log: Logger::silent(),
        now: Some({
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        }),
    });
    sync.load().await;
    Pc {
        sync,
        settings,
        applied,
        file,
        clock,
        _dir: own,
    }
}

async fn pc(id: &str, tabs: Vec<LibraryTabDef>) -> Pc {
    pc_in(id, Some(tabs), None).await
}

/// One client↔host exchange as the service runs it: the client's copy goes up, the host's answer comes back.
fn exchange(client: &Pc, host: &Pc) {
    host.offer(&client.doc(), "Client", false);
    client.offer(&host.doc(), "Host", true);
}

/// Counts the changes the sync says the user made.
fn count_changes(sync: &LibraryTabsSync) -> Arc<AtomicUsize> {
    let changes = Arc::new(AtomicUsize::new(0));
    let seen = changes.clone();
    // The unsubscribe is not used: the listener stays for the test.
    drop(sync.on_local_change(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    }));
    changes
}

#[tokio::test]
async fn starts_never_edited_from_the_current_tabs_and_writes_its_file() {
    let a = pc("pc-a", vec![tab("t1")]).await;
    assert_eq!(a.doc(), doc_by(vec![tab("t1")], NEVER_EDITED, "pc-a"));
    a.sync.flush().await;
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&a.file).unwrap()).unwrap();
    assert_eq!(saved["updatedAt"], json!(NEVER_EDITED));
    a.end().await;
}

#[tokio::test]
async fn a_users_change_stamps_it_search_text_alone_does_not() {
    let a = pc("pc-a", vec![tab("t1")]).await;
    let changes = count_changes(&a.sync);
    a.set_clock(NOW + 1000);
    a.edit(vec![tab("t1"), tab("t2")]);
    assert_eq!(a.doc().updated_at, iso(NOW + 1000));
    assert_eq!(changes.load(Ordering::SeqCst), 1);
    a.set_clock(NOW + 5000);
    a.edit(vec![searching(tab("t1"), "mario"), tab("t2")]);
    assert_eq!(a.doc().updated_at, iso(NOW + 1000));
    assert_eq!(changes.load(Ordering::SeqCst), 1);
    a.end().await;
}

#[tokio::test]
async fn the_uis_first_tabs_none_before_are_adopted_without_a_stamp() {
    let a = pc_in("pc-a", None, None).await;
    a.edit(vec![tab("t1"), tab("t2")]);
    assert_eq!(a.doc().updated_at, NEVER_EDITED);
    assert_eq!(ids(&a.doc().tabs), ["t1", "t2"]);
    a.end().await;
}

#[tokio::test]
async fn a_migration_rewrite_the_same_tabs_once_normalized_is_not_a_change() {
    // PORT-NOTE: TS put the old tab ('playable') in the settings as it was. A typed tab cannot hold that sort: the
    // settings store migrates it on load, and what is left of the case is that rewriting the migrated tab changes
    // nothing. The document of an older start still has the old tab, so that is where it is kept here.
    let dir = temp_dir();
    let mut legacy = json_of(&tab("t1"));
    legacy["sort"] = json!("playable");
    std::fs::write(
        dir.path().join("library-tabs-sync.json"),
        raw_doc(json!([legacy]), NEVER_EDITED, "pc-a").to_string(),
    )
    .unwrap();
    let migrated = parse_library_tab_def(&legacy).unwrap();
    let a = pc_in("pc-a", Some(vec![migrated]), Some(dir.path())).await;
    a.edit(vec![sorted("t1", LibrarySortId::Recent)]);
    assert_eq!(a.doc().updated_at, NEVER_EDITED);
    a.end().await;
}

#[tokio::test]
async fn keeps_its_stamp_across_a_restart() {
    let dir = temp_dir();
    let a = pc_in("pc-a", Some(vec![tab("t1")]), Some(dir.path())).await;
    a.edit(vec![tab("t2")]);
    let stamp = a.doc().updated_at;
    a.sync.flush().await;
    let again = pc_in("pc-a", Some(vec![tab("t2")]), Some(dir.path())).await;
    assert_ne!(stamp, NEVER_EDITED);
    assert_eq!(again.doc().updated_at, stamp);
    a.end().await;
    again.end().await;
}

#[tokio::test]
async fn takes_a_newer_copy_keeps_this_pcs_search_text_and_does_not_restamp_it() {
    let a = pc("pc-a", vec![searching(tab("t1"), "zelda")]).await;
    let changes = count_changes(&a.sync);
    let theirs = doc_by(
        vec![tab("t2"), sorted("t1", LibrarySortId::Recent)],
        &at(1.0),
        "pc-b",
    );
    assert!(a.offer(&theirs, "Office", false));
    assert_eq!(
        a.tabs(),
        [
            tab("t2"),
            searching(sorted("t1", LibrarySortId::Recent), "zelda")
        ]
    );
    assert_eq!(a.doc(), theirs);
    assert_eq!(changes.load(Ordering::SeqCst), 0);
    a.end().await;
}

#[tokio::test]
async fn never_sends_a_tabs_custom_picks_and_keeps_them_when_taking_another_copy() {
    let a = pc("pc-a", vec![custom(tab("t1"), &["cf1"])]).await;
    // Sent without it: another PC (an older PlayOut too, whose tab schema is strict) reads the tab as it is.
    let sent = json_of(&a.doc());
    assert!(sent["tabs"][0]["filters"].get("custom").is_none());
    assert!(parse_tabs_doc(&sent, NOW, None).is_some());
    // Picking or unpicking a custom filter is not a change to sync.
    a.set_clock(NOW + 1000);
    a.edit(vec![custom(tab("t1"), &["cf1", "cf2"])]);
    assert_eq!(a.doc().updated_at, NEVER_EDITED);
    // A copy from a PC that still sends them (or a newer tab) never brings another PC's filter ids here.
    let theirs = doc_by(
        vec![
            custom(sorted("t1", LibrarySortId::Recent), &["cf-other"]),
            custom(tab("t2"), &["cf-x"]),
        ],
        &at(1.0),
        "pc-b",
    );
    assert!(a.offer(&theirs, "Office", false));
    assert_eq!(
        a.tabs(),
        [
            custom(sorted("t1", LibrarySortId::Recent), &["cf1", "cf2"]),
            tab("t2")
        ]
    );
    a.end().await;
}

#[tokio::test]
async fn ignores_an_older_copy_and_a_malformed_one() {
    let a = pc("pc-a", vec![tab("t1")]).await;
    a.set_clock(NOW + 120_000);
    a.edit(vec![sorted("t1", LibrarySortId::Size)]);
    assert!(!a.offer(&doc_by(vec![tab("t9")], &at(1.0), "pc-b"), "B", true));
    assert!(!a.sync.offer(
        &json!({ "v": 1, "tabs": [{ "id": 5 }], "by": "x" }),
        from("B", true)
    ));
    assert_eq!(a.applied(), 0);
    assert_eq!(a.tabs(), [sorted("t1", LibrarySortId::Size)]);
    a.end().await;
}

#[tokio::test]
async fn a_clients_change_reaches_the_host_then_the_hosts_other_client() {
    let host = pc("host", vec![tab("t1")]).await;
    let a = pc("client-a", vec![tab("x1")]).await;
    let b = pc("client-b", vec![tab("y1")]).await;
    // First contact (all never edited): every client takes the host's tabs.
    exchange(&a, &host);
    exchange(&b, &host);
    assert_eq!(a.tabs(), [tab("t1")]);
    assert_eq!(b.tabs(), [tab("t1")]);
    assert_eq!(host.applied(), 0);

    // A edits; its next exchange gives the host the change; B's next exchange takes it.
    a.set_clock(NOW + 60_000);
    let edited = vec![tab("t1"), with_platforms("t2", &["only-on-a"])];
    a.edit(edited.clone());
    exchange(&a, &host);
    assert_eq!(host.tabs(), edited);
    exchange(&b, &host);
    assert_eq!(b.tabs(), edited);

    // The host edits later: both clients take it.
    host.set_clock(NOW + 120_000);
    let later = vec![sorted("t2", LibrarySortId::Recent)];
    host.edit(later.clone());
    exchange(&a, &host);
    exchange(&b, &host);
    assert_eq!(a.tabs(), later);
    assert_eq!(b.tabs(), later);

    // Nothing more moves once all agree.
    let counts = || [&host, &a, &b].map(Pc::applied);
    let before = counts();
    exchange(&a, &host);
    exchange(&b, &host);
    assert_eq!(counts(), before);
    for pc in [host, a, b] {
        pc.end().await;
    }
}

#[tokio::test]
async fn a_client_of_two_never_edited_hosts_takes_the_first_ones_copy_and_leaves_each_host_its_own()
{
    let h1 = pc("host-1", vec![tab("h1")]).await;
    let h2 = pc("host-2", vec![tab("h2")]).await;
    let c = pc("client", vec![tab("c")]).await;
    for _ in 0..3 {
        exchange(&c, &h1);
        exchange(&c, &h2);
    }
    assert_eq!(c.tabs(), [tab("h1")]);
    assert_eq!(c.doc().updated_at, NEVER_EDITED);
    assert_eq!(h2.tabs(), [tab("h2")]);
    assert_eq!(h2.applied(), 0);
    assert_eq!(c.applied(), 1);
    let counts = || [&h1, &h2, &c].map(Pc::applied);
    let before = counts();
    exchange(&c, &h1);
    exchange(&c, &h2);
    assert_eq!(counts(), before);
    for pc in [h1, h2, c] {
        pc.end().await;
    }
}

#[tokio::test]
async fn a_new_host_without_tabs_yet_never_wipes_a_clients_it_takes_the_clients_instead() {
    let host = pc_in("host", None, None).await;
    let c = pc("client", vec![tab("c1"), tab("c2")]).await;
    exchange(&c, &host);
    assert_eq!(c.applied(), 0);
    assert_eq!(c.tabs(), [tab("c1"), tab("c2")]);
    assert_eq!(host.tabs(), [tab("c1"), tab("c2")]);
    assert_eq!(host.doc().updated_at, NEVER_EDITED);
    host.end().await;
    c.end().await;
}

#[tokio::test]
async fn never_applies_an_empty_list_even_a_newer_one() {
    let a = pc("pc-a", vec![tab("t1")]).await;
    assert!(!a.offer(&doc_by(vec![], &at(5.0), "pc-b"), "B", true));
    assert_eq!(a.applied(), 0);
    a.end().await;
}

#[tokio::test]
async fn refuses_a_newer_playouts_copy_whole_so_an_older_pc_keeps_and_serves_its_tabs() {
    let host = pc("host", vec![tab("t1"), tab("t2")]).await;
    let mut newer = json_of(&tab("t3"));
    newer["filters"]["newThing"] = json!(["x"]);
    let raw = raw_doc(json!([tab("t1"), newer]), &at(5.0), "client");
    assert!(!host.sync.offer(&raw, from("Client", false)));
    assert_eq!(host.applied(), 0);
    assert_eq!(ids(&host.doc().tabs), ["t1", "t2"]);
    host.end().await;
}

#[tokio::test]
async fn first_tabs_built_after_an_empty_copy_are_adopted_as_never_edited_not_stamped() {
    let a = pc_in("pc-a", None, None).await;
    let changes = count_changes(&a.sync);
    a.edit(vec![tab("d1")]);
    assert_eq!(a.doc(), doc_by(vec![tab("d1")], NEVER_EDITED, "pc-a"));
    assert_eq!(changes.load(Ordering::SeqCst), 0);
    a.end().await;
}

#[tokio::test]
async fn corrects_for_the_other_pcs_clock() {
    let a = pc("pc-a", vec![tab("t1")]).await;
    a.set_clock(NOW + 60_000);
    a.edit(vec![sorted("t1", LibrarySortId::Recent)]);
    let two_minutes_ahead = || TabsOfferFrom {
        skew_ms: Some(120_000),
        ..from("B", false)
    };
    // Edited 30 s after this PC's change in real time, on a clock 2 minutes ahead.
    let theirs = doc_by(
        vec![sorted("t1", LibrarySortId::Size)],
        &at(1.0 + 0.5 + 2.0),
        "pc-b",
    );
    assert!(a.sync.offer(&json_of(&theirs), two_minutes_ahead()));
    assert_eq!(a.doc().updated_at, at(1.5));
    // Raw time after this PC's next change, but 30 s before it once the 2 minutes are taken off: not taken.
    let older = doc_by(vec![sorted("t1", LibrarySortId::Added)], &at(4.5), "pc-b");
    a.set_clock(NOW + 3 * 60_000);
    a.edit(vec![sorted("t1", LibrarySortId::Release)]);
    assert!(!a.sync.offer(&json_of(&older), two_minutes_ahead()));
    a.end().await;
}
