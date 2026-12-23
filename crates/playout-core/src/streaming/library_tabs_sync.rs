//! The Library tabs kept the same on paired PCs (Settings › Streaming › "Sync Library tabs with the host / clients").
//! Each PC keeps a small document next to its settings (userData/library-tabs-sync.json): its tabs (without their
//! search text, which stays per PC), when they were last changed by the user here or on another PC, and by which PC.
//! A client sends its document to each paired host (POST /v1/library-tabs) and gets the host's back, on its regular
//! refresh and two seconds after a tab change; on both sides the newest document wins and replaces the tabs (a tie
//! goes to the host, so a fresh client never overwrites its host's tabs, unless the client already took another
//! host's copy). The host keeps the newest document it has seen, so a change made on one client reaches the host and
//! then every other client.
//!
//! Only a change the user makes stamps the document: restoring the tabs, the UI's first-run tabs, a migration or
//! applying another PC's copy do not (they are either the same tabs once normalized, or adopted with the old time).
//!
//! A tab's Filters > Custom picks stay on each PC and are never sent: the user's own filters
//! (settings.library.custom_filters) are this PC's, with ids made here, so another PC could not read them (a tab would
//! show every game under the wrong name there, and an older PlayOut refuses a document whose tab has them). Taking
//! another PC's tabs keeps this PC's picks of each tab, as it keeps their search text.
//!
//! A copy with no tabs has no say (it never replaces tabs), and a copy with a tab this PC cannot read (a newer
//! PlayOut's filter or sort) is refused whole, so PCs on different versions never lose tabs to each other.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::types::{LibraryTabDef, Settings};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::achievements::scan_scheduler::date_parse_ms;
use crate::logger::Logger;
use crate::store::settings_schema::{parse_library_tab_def, MAX_LIBRARY_TABS};
use crate::store::settings_store::SettingsStore;
use crate::util::fs::{read_json, rename_retry, RenameRetryOptions};

/// A PC's synced Library tabs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryTabsDoc {
    /// The document's version, always [`TABS_DOC_VERSION`].
    pub v: u32,
    /// The tabs, without their search text (`query`).
    pub tabs: Vec<LibraryTabDef>,
    /// When the user last changed them (ISO, the clock of the PC that keeps this copy).
    pub updated_at: String,
    /// The PC whose change this is (its streaming identity).
    pub by: String,
}

/// `LibraryTabsDoc.v`.
pub const TABS_DOC_VERSION: u32 = 1;
/// The time of tabs never changed since the sync came (a new install, an upgrade): any edited copy beats it.
pub const NEVER_EDITED: &str = "1970-01-01T00:00:00.000Z";
/// Times before this (2000-01-01) are "never edited" (NEVER_EDITED): not clock-corrected.
const EDITED_AFTER_MS: i64 = 946_684_800_000;
/// Largest document taken or sent (JSON). The host's request cap is set from it.
pub const MAX_TABS_DOC_BYTES: usize = 256 * 1024;
/// A copy dated further ahead than this (on this PC's clock) is refused: a wrong clock must not win forever.
const MAX_FUTURE_MS: i64 = 24 * 60 * 60 * 1000;

fn is_device_id(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn iso(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn synced_tabs_of(raw: &Value) -> Option<Vec<LibraryTabDef>> {
    let entries = raw.as_array()?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<LibraryTabDef> = Vec::new();
    for entry in entries {
        let Some(mut tab) = parse_library_tab_def(entry) else {
            continue;
        };
        if !seen.insert(tab.id.clone()) {
            continue;
        }
        tab.query = None;
        tab.filters.custom = None;
        out.push(tab);
        if out.len() == MAX_LIBRARY_TABS {
            break;
        }
    }
    Some(out)
}

/// Tabs as settings.json keeps them, repaired entry by entry like normalize_settings (a malformed tab is dropped, a
/// repeated id keeps its first, at most MAX_LIBRARY_TABS), with their search text removed. Filters naming platforms,
/// stores or systems this PC does not have are kept as they are; Filters > Custom picks (this PC's own filters) are
/// removed. None when `raw` is not a list.
///
/// `raw` is JSON from a file or another PC, or a list of tabs (TS took `unknown`).
pub fn synced_tabs<T: Serialize + ?Sized>(raw: &T) -> Option<Vec<LibraryTabDef>> {
    synced_tabs_of(&serde_json::to_value(raw).ok()?)
}

/// Whether two tab lists are the same once normalized (search text ignored).
pub fn same_tabs<A: Serialize + ?Sized, B: Serialize + ?Sized>(a: &A, b: &B) -> bool {
    synced_tabs(a).unwrap_or_default() == synced_tabs(b).unwrap_or_default()
}

/// When a document's tabs were changed. Every document here went through [`parse_tabs_doc`] or was made here, so its
/// time is readable.
fn time_of(doc: &LibraryTabsDoc) -> i64 {
    date_parse_ms(&doc.updated_at).unwrap_or(0)
}

fn never_edited(ms: i64) -> bool {
    ms < EDITED_AFTER_MS
}

/// Another PC's document, checked: None when it is not one (wrong shape, too large, a bad time or id, not a list of
/// tabs), or when any of its tabs cannot be read here (a newer PlayOut's filter or sort: taking the rest would delete
/// those tabs on every PC). `skew_ms` is the other PC's clock minus this PC's (default 0); `now_ms` this PC's time.
pub fn parse_tabs_doc(raw: &Value, now_ms: i64, skew_ms: Option<i64>) -> Option<LibraryTabsDoc> {
    let fields = raw.as_object()?;
    if fields.get("v")?.as_f64() != Some(f64::from(TABS_DOC_VERSION)) {
        return None;
    }
    if serde_json::to_string(raw).ok()?.len() > MAX_TABS_DOC_BYTES {
        return None;
    }
    let by = fields.get("by")?.as_str().filter(|by| is_device_id(by))?;
    let updated_at = fields
        .get("updatedAt")?
        .as_str()
        .filter(|at| at.encode_utf16().count() <= 40)?;
    let t = date_parse_ms(updated_at).filter(|t| *t >= 0)?;
    let entries = fields.get("tabs")?.as_array()?;
    if entries.len() > MAX_LIBRARY_TABS * 2 {
        return None;
    }
    if !entries
        .iter()
        .all(|entry| parse_library_tab_def(entry).is_some())
    {
        return None;
    }
    let tabs = synced_tabs_of(fields.get("tabs")?)?;
    // On this PC's clock (an untouched copy keeps its never-edited time).
    let local = if never_edited(t) {
        t
    } else {
        t.saturating_sub(skew_ms.unwrap_or(0))
    };
    if local > now_ms.saturating_add(MAX_FUTURE_MS) {
        return None;
    }
    Some(LibraryTabsDoc {
        v: TABS_DOC_VERSION,
        tabs,
        updated_at: iso(local)?,
        by: by.to_string(),
    })
}

/// What [`pick_tabs_doc`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabsDocPick {
    Mine,
    Theirs,
    Same,
}

impl TabsDocPick {
    pub fn as_str(&self) -> &'static str {
        match self {
            TabsDocPick::Mine => "mine",
            TabsDocPick::Theirs => "theirs",
            TabsDocPick::Same => "same",
        }
    }
}

/// Which copy wins: `Theirs` when the other PC's (already on this PC's clock, parse_tabs_doc) is newer, or as new and
/// it is this PC's host while this PC's copy is its own (`mine_is_own`, default true: not one already taken from
/// another PC, so a client of two hosts keeps the first host's copy instead of taking each in turn); otherwise `Mine`.
/// A copy without tabs never wins, and loses to any copy with tabs. Copies with the same tabs never need a change
/// (`Same`).
pub fn pick_tabs_doc(
    mine: &LibraryTabsDoc,
    theirs: &LibraryTabsDoc,
    theirs_is_host: bool,
    mine_is_own: Option<bool>,
) -> TabsDocPick {
    if same_tabs(&mine.tabs, &theirs.tabs) {
        return TabsDocPick::Same;
    }
    if theirs.tabs.is_empty() {
        return TabsDocPick::Mine;
    }
    if mine.tabs.is_empty() {
        return TabsDocPick::Theirs;
    }
    let a = time_of(mine);
    let b = time_of(theirs);
    if b > a || (b == a && theirs_is_host && mine_is_own.unwrap_or(true)) {
        TabsDocPick::Theirs
    } else {
        TabsDocPick::Mine
    }
}

/// The settings as the sync reads them (TS: the inline `{ get, onChange }`).
pub trait LibraryTabsSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

impl LibraryTabsSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        SettingsStore::on_change(self, move |settings: &Settings| listener(settings))
    }
}

#[derive(Clone)]
pub struct LibraryTabsSyncDeps {
    /// userData/library-tabs-sync.json.
    pub file: PathBuf,
    pub settings: Arc<dyn LibraryTabsSettings>,
    /// Replace this PC's Library tabs (settings ui.library_tabs; the UI gets them by its settings event).
    pub apply: Arc<dyn Fn(Vec<LibraryTabDef>) + Send + Sync>,
    /// This PC's streaming identity (the document's `by`).
    pub device_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub log: Logger,
    /// The clock (ms since the epoch), for tests.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

/// Who a document given to [`LibraryTabsSync::offer`] comes from (TS: the inline `{ name, isHost, skewMs? }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabsOfferFrom {
    pub name: String,
    pub is_host: bool,
    /// That PC's clock minus this one's.
    pub skew_ms: Option<i64>,
}

type ChangeListener = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    doc: Option<LibraryTabsDoc>,
    applying: bool,
    /// The settings changed while a copy was being applied.
    changed_while_applying: bool,
    listeners: Vec<(u64, ChangeListener)>,
    next_listener: u64,
    off: Option<Unsubscribe>,
    dirty: bool,
    /// The runtime the writes run on (load()'s): a settings change can come from any thread.
    runtime: Option<tokio::runtime::Handle>,
}

struct Inner {
    deps: LibraryTabsSyncDeps,
    state: Mutex<State>,
    /// One write at a time, in order.
    writing: tokio::sync::Mutex<()>,
}

/// This PC's side of the sync. A handle: clones share the state.
#[derive(Clone)]
pub struct LibraryTabsSync {
    inner: Arc<Inner>,
}

pub fn create_library_tabs_sync(deps: LibraryTabsSyncDeps) -> LibraryTabsSync {
    LibraryTabsSync {
        inner: Arc::new(Inner {
            deps,
            state: Mutex::new(State::default()),
            writing: tokio::sync::Mutex::new(()),
        }),
    }
}

async fn write_doc(file: &Path, doc: &LibraryTabsDoc) -> anyhow::Result<()> {
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut tmp = file.to_path_buf().into_os_string();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, serde_json::to_string_pretty(doc)?).await?;
    rename_retry(&tmp, file, RenameRetryOptions::default()).await?;
    Ok(())
}

impl Inner {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => Utc::now().timestamp_millis(),
        }
    }

    fn my_id(&self) -> String {
        let id = (self.deps.device_id)();
        if id.is_empty() {
            "local".to_string()
        } else {
            id
        }
    }

    /// Write the document if it changed since the last write.
    async fn write(&self) {
        let _turn = self.writing.lock().await;
        let doc = {
            let mut state = self.state.lock();
            if !state.dirty {
                return;
            }
            let Some(doc) = state.doc.clone() else {
                return;
            };
            state.dirty = false;
            doc
        };
        if let Err(err) = write_doc(&self.deps.file, &doc).await {
            self.deps
                .log
                .warn(format!("saving the synced Library tabs: {err:#}"));
        }
    }

    fn save(self: &Arc<Self>, state: &mut State) {
        state.dirty = true;
        if let Some(runtime) = &state.runtime {
            let inner = self.clone();
            let log = self.deps.log.clone();
            runtime.spawn(crate::main_process::log_panic(log, async move {
                inner.write().await
            }));
        }
    }

    /// The settings changed (or may have): the user's change of the tabs is kept and stamped.
    ///
    /// PORT-NOTE: TS looked at the settings its listener was given. Settings can change on several threads here, and a
    /// listener called late would take the tabs of an older change for the user's newest one, so the settings are read
    /// again.
    fn local_change(self: &Arc<Self>) {
        // Everything the PC tells is asked before the state is locked: the closures are the service's own.
        let settings = self.deps.settings.get();
        let by = self.my_id();
        let now = self.now();
        let listeners = {
            let mut state = self.state.lock();
            if state.applying {
                state.changed_while_applying = true;
                return;
            }
            let Some(doc) = &state.doc else { return };
            let tabs = synced_tabs(&settings.ui.library_tabs).unwrap_or_default();
            if same_tabs(&tabs, &doc.tabs) {
                return;
            }
            // The UI's first tabs (built from the platforms when there were none; the last tab cannot be removed):
            // adopted as never edited, not an edit, so a new PC takes the other PCs' tabs instead of overwriting them.
            if doc.tabs.is_empty() {
                state.doc = Some(LibraryTabsDoc {
                    v: TABS_DOC_VERSION,
                    tabs,
                    updated_at: NEVER_EDITED.to_string(),
                    by,
                });
                self.save(&mut state);
                return;
            }
            // Strictly after the last change kept (another PC's clock may have dated it a moment ahead).
            let stamp = now.max(time_of(doc) + 1);
            state.doc = Some(LibraryTabsDoc {
                v: TABS_DOC_VERSION,
                tabs,
                updated_at: iso(stamp).unwrap_or_else(|| NEVER_EDITED.to_string()),
                by,
            });
            self.save(&mut state);
            state
                .listeners
                .iter()
                .map(|(_, listener)| listener.clone())
                .collect::<Vec<_>>()
        };
        // Outside the lock: a listener asks for the document.
        for listener in listeners {
            listener();
        }
    }
}

impl LibraryTabsSync {
    /// Read the document (or create it from the current tabs, never edited). Before anything else.
    pub async fn load(&self) {
        let inner = &self.inner;
        let saved: Value = read_json(&inner.deps.file).await.unwrap_or(Value::Null);
        // A saved copy is this PC's own: no clock correction, and no future limit beyond the usual.
        let doc = parse_tabs_doc(&saved, inner.now(), None);
        let fresh = doc.is_none();
        let doc = doc.unwrap_or_else(|| LibraryTabsDoc {
            v: TABS_DOC_VERSION,
            tabs: synced_tabs(&inner.deps.settings.get().ui.library_tabs).unwrap_or_default(),
            updated_at: NEVER_EDITED.to_string(),
            by: inner.my_id(),
        });
        let previous = {
            let mut state = inner.state.lock();
            state.runtime = tokio::runtime::Handle::try_current().ok();
            state.doc = Some(doc);
            if fresh {
                inner.save(&mut state);
            }
            state.off.take()
        };
        if let Some(off) = previous {
            off();
        }
        let weak: Weak<Inner> = Arc::downgrade(inner);
        let off = inner.deps.settings.on_change(Arc::new(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.local_change();
            }
        }));
        inner.state.lock().off = Some(off);
        // A change made while the file was read.
        inner.local_change();
    }

    /// This PC's document, to send (None before load).
    pub fn doc(&self) -> Option<LibraryTabsDoc> {
        self.inner.state.lock().doc.clone()
    }

    /// Another PC's document (unchecked): taken when it wins (pick_tabs_doc), replacing this PC's tabs. Returns
    /// whether this PC's tabs changed.
    pub fn offer(&self, raw: &Value, from: TabsOfferFrom) -> bool {
        let inner = &self.inner;
        let log = &inner.deps.log;
        if inner.state.lock().doc.is_none() {
            return false;
        }
        let Some(theirs) = parse_tabs_doc(raw, inner.now(), from.skew_ms) else {
            log.debug(format!(
                "ignored {}'s Library tabs: not a valid copy (or from a newer PlayOut)",
                from.name
            ));
            return false;
        };
        let my_id = inner.my_id();
        let settings = inner.deps.settings.get();
        let tabs = {
            let mut state = inner.state.lock();
            let Some(doc) = &state.doc else { return false };
            let pick = pick_tabs_doc(doc, &theirs, from.is_host, Some(doc.by == my_id));
            // Never an empty list (pick_tabs_doc already refuses one).
            if pick != TabsDocPick::Theirs || theirs.tabs.is_empty() {
                return false;
            }
            // This PC's search text and Filters > Custom picks of each tab stay.
            let mine: HashMap<&str, &LibraryTabDef> = settings
                .ui
                .library_tabs
                .iter()
                .flatten()
                .map(|tab| (tab.id.as_str(), tab))
                .collect();
            let tabs: Vec<LibraryTabDef> = theirs
                .tabs
                .iter()
                .map(|theirs| {
                    let mut tab = theirs.clone();
                    if let Some(own) = mine.get(tab.id.as_str()) {
                        if own.query.as_deref().is_some_and(|query| !query.is_empty()) {
                            tab.query = own.query.clone();
                        }
                        if own.filters.custom.as_ref().is_some_and(|c| !c.is_empty()) {
                            tab.filters.custom = own.filters.custom.clone();
                        }
                    }
                    tab
                })
                .collect();
            // Kept with its own time: a tie taken from one host stays a tie for this PC's other hosts, which keep
            // theirs.
            state.doc = Some(theirs.clone());
            state.applying = true;
            state.changed_while_applying = false;
            tabs
        };
        let count = tabs.len();
        // Back to normal even when `apply` panics (TS: `finally`).
        struct Applying<'a>(&'a Inner);
        impl Drop for Applying<'_> {
            fn drop(&mut self) {
                self.0.state.lock().applying = false;
            }
        }
        let applying = Applying(inner);
        (inner.deps.apply)(tabs);
        drop(applying);
        let changed_meanwhile = {
            let mut state = inner.state.lock();
            inner.save(&mut state);
            std::mem::take(&mut state.changed_while_applying)
        };
        log.info(format!(
            "Library tabs taken from {} ({count} tabs, changed {})",
            from.name, theirs.updated_at
        ));
        // `apply`'s own settings change is one of these, and finds the same tabs. A change the user made on another
        // thread meanwhile is found here.
        if changed_meanwhile {
            inner.local_change();
        }
        true
    }

    /// Called (after the change is stored) when the user changes the tabs on this PC. Returns the unsubscribe.
    pub fn on_local_change(&self, listener: impl Fn() + Send + Sync + 'static) -> Unsubscribe {
        let id = {
            let mut state = self.inner.state.lock();
            let id = state.next_listener;
            state.next_listener += 1;
            state.listeners.push((id, Arc::new(listener)));
            id
        };
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner
                    .state
                    .lock()
                    .listeners
                    .retain(|(other, _)| *other != id);
            }
        })
    }

    /// Write a pending document now.
    pub async fn flush(&self) {
        self.inner.write().await;
    }

    pub fn dispose(&self) {
        let off = {
            let mut state = self.inner.state.lock();
            state.listeners.clear();
            state.off.take()
        };
        if let Some(off) = off {
            off();
        }
    }
}
