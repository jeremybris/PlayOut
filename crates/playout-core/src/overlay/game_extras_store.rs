//! The overlay's per-game memory (userData\overlay\game-extras.json): the frame rate limit picked for each game and
//! the RivaTuner profile (exe) it was written to, so it is put on again when the game starts and taken off the right
//! profile when the game's exe turns out to be another one. Keys are PlayOut game ids, or 'exe:<lower-case exe>' for
//! programs PlayOut did not start.
//!
//! It also remembers every exe a "Sync FPS + refresh" limit was written to (key '$synced'), so turning sync off takes
//! those limits off again, even after a restart or with no game running.
//!
//! Limits are on only while their game's session runs: '$on' holds every exe a limit is written to right now (taken
//! off at the session's end, or at the next start after a crash). '$autoHdr' holds the overlay's Auto HDR choice
//! (`want`, put on at each session's start) and, while PlayOut's change is in effect, Windows' own value (`before`,
//! put back at the session's end or after a crash). A file from before '$version' 2 left every game's limit on by
//! design: each one is read as on, so the next start takes them off.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::overlay_extras::FRAME_LIMIT_MAX;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use tokio::sync::oneshot;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameExtras {
    /// 0 = unlimited.
    pub frame_limit: i64,
    /// The RivaTuner profile it was written to, e.g. 'Game.exe'.
    pub exe: String,
}

/// A value that is there, even when it is `null` (TS: `'before' in record`).
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Option<bool>>, D::Error> {
    Ok(Some(Option::deserialize(deserializer)?))
}

/// The overlay's Auto HDR choice and, while it is in effect, Windows' own value before it (null: not set).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AutoHdrRecord {
    pub want: Option<bool>,
    /// `None`: no change of PlayOut's is in effect (the field is absent). `Some(None)`: one is, and Windows' own
    /// value was not set before it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub before: Option<Option<bool>>,
}

// PORT-NOTE: the TypeScript `GameExtrasStore` is an interface that createGameExtrasStore() answers with and that the
// overlay's extras take as a dependency (their tests fake it): here a trait, and create_game_extras_store() answers
// with an `Arc<dyn GameExtrasStore>`.
#[async_trait]
pub trait GameExtrasStore: Send + Sync {
    fn get(&self, key: &str) -> Option<GameExtras>;
    async fn set(&self, key: &str, value: Option<GameExtras>) -> anyhow::Result<()>;
    /// The exe a sync limit was last written to for this key, or null.
    fn get_synced(&self, key: &str) -> Option<String>;
    /// Record (or with null forget) the exe a sync limit was written to.
    async fn set_synced(&self, key: &str, exe: Option<&str>) -> anyhow::Result<()>;
    /// Every [key, exe] a sync limit is still on.
    fn all_synced(&self) -> Vec<(String, String)>;
    /// The exe a limit of this key is written to right now (during its session), or null.
    fn get_on(&self, key: &str) -> Option<String>;
    /// Record (or with null forget) the exe a limit is on in right now.
    async fn set_on(&self, key: &str, exe: Option<&str>) -> anyhow::Result<()>;
    /// Every [key, exe] a limit is still on in (a crash left them when no session runs).
    fn all_on(&self) -> Vec<(String, String)>;
    fn auto_hdr(&self) -> AutoHdrRecord;
    async fn set_auto_hdr(&self, record: AutoHdrRecord) -> anyhow::Result<()>;
    /// Forget the frame limits (the power helper was removed and put every profile back); Auto HDR stays.
    async fn clear(&self) -> anyhow::Result<()>;
}

/// The file's key for the sync record (never a game key: game ids are not this, and exe keys start with 'exe:').
pub const SYNCED_KEY: &str = "$synced";
pub const ON_KEY: &str = "$on";
pub const AUTO_HDR_KEY: &str = "$autoHdr";
pub const VERSION_KEY: &str = "$version";
/// 2: limits are on only during their game's session ('$on'). Before, they stayed in the games' profiles.
const VERSION: i64 = 2;
const RESERVED: [&str; 4] = [SYNCED_KEY, ON_KEY, AUTO_HDR_KEY, VERSION_KEY];

/// A JS string's `length` (UTF-16 code units).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `/^[^\\/:*?"<>|\x00-\x1f]{1,260}$/`: a file name (control characters cannot be in one).
fn is_exe_name(exe: &str) -> bool {
    (1..=260).contains(&js_len(exe))
        && !exe.chars().any(|c| {
            matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c <= '\u{1f}'
        })
}

/// `/^.{1,300}$/s`
fn is_key(key: &str) -> bool {
    (1..=300).contains(&js_len(key))
}

/// A well-formed entry of the file (TS `valid(v: unknown)`).
fn valid_value(v: &Value) -> Option<GameExtras> {
    let o = v.as_object()?;
    let limit = o.get("frameLimit")?.as_f64()?;
    // Number.isInteger
    if !limit.is_finite() || limit.fract() != 0.0 || limit < 0.0 || limit > FRAME_LIMIT_MAX as f64 {
        return None;
    }
    let exe = o.get("exe")?.as_str()?;
    let len = js_len(exe);
    if len == 0 || len > 260 {
        return None;
    }
    Some(GameExtras {
        frame_limit: limit as i64,
        exe: exe.to_string(),
    })
}

/// A value the store accepts (TS `valid()` of a typed value: the limit is a whole number by its type).
fn valid(v: &GameExtras) -> bool {
    let len = js_len(&v.exe);
    v.frame_limit >= 0 && v.frame_limit <= FRAME_LIMIT_MAX && len > 0 && len <= 260
}

#[derive(Default)]
struct Loaded {
    entries: IndexMap<String, GameExtras>,
    synced: IndexMap<String, String>,
    on: IndexMap<String, String>,
    auto_hdr: AutoHdrRecord,
}

fn exe_map(v: &Value, into: &mut IndexMap<String, String>) {
    if let Value::Object(map) = v {
        for (k, exe) in map {
            if let Some(exe) = exe.as_str() {
                if is_key(k) && is_exe_name(exe) {
                    into.insert(k.clone(), exe.to_string());
                }
            }
        }
    }
}

fn auto_hdr_of(v: &Value) -> AutoHdrRecord {
    let Value::Object(o) = v else {
        return AutoHdrRecord::default();
    };
    AutoHdrRecord {
        want: o.get("want").and_then(Value::as_bool),
        before: o.get("before").map(Value::as_bool),
    }
}

/// The file's entries that are well formed; a missing or malformed file reads as empty.
// PORT-NOTE: JavaScript lists an object's whole-number keys ("123") first, in numeric order; here every key keeps
// its place in the file. Game keys are never whole numbers ('<source>:<id>', 'exe:<name>').
fn load(file: &Path) -> Loaded {
    let mut out = Loaded::default();
    let raw: Value = match std::fs::read(file)
        .ok()
        // readFileSync's 'utf8' replaces bytes that are not UTF-8 (one bad name does not lose the whole file) and
        // leaves a byte order mark in, which JSON.parse does not take either.
        .and_then(|bytes| serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok())
    {
        Some(raw) => raw,
        None => return out,
    };
    let Value::Object(raw) = raw else {
        return out;
    };
    for (k, v) in &raw {
        if k == SYNCED_KEY {
            exe_map(v, &mut out.synced);
        } else if k == ON_KEY {
            exe_map(v, &mut out.on);
        } else if k == AUTO_HDR_KEY {
            out.auto_hdr = auto_hdr_of(v);
        } else if is_key(k) {
            if let Some(entry) = valid_value(v) {
                out.entries.insert(k.clone(), entry);
            }
        }
    }
    if raw.get(VERSION_KEY).and_then(Value::as_f64) != Some(VERSION as f64) {
        for (k, e) in &out.entries {
            if e.frame_limit > 0 && !out.on.contains_key(k) {
                out.on.insert(k.clone(), e.exe.clone());
            }
        }
    }
    out
}

/// Work done one at a time, in the order it was asked for (TS: `queue = queue.then(work, work)`): the place in the
/// queue is taken when [`SerialQueue::run`] is called, not when its future is first polled. Work that fails, or
/// whose future is dropped, never holds up what comes after it, nor lets it overtake what came before.
#[derive(Default)]
pub(crate) struct SerialQueue {
    tail: Mutex<Option<oneshot::Receiver<Handover>>>,
}

/// What work given up before its turn leaves to the one after it: the work it was itself waiting for.
struct Handover(oneshot::Receiver<Handover>);

/// A place in a [`SerialQueue`]. Dropping it lets the next one start, or (dropped before its own turn came) makes the
/// next one wait for what this one waited for.
struct Turn {
    before: Option<oneshot::Receiver<Handover>>,
    done: Option<oneshot::Sender<Handover>>,
}

impl Turn {
    /// Until everything before this place is over.
    async fn come(&mut self) {
        while let Some(before) = self.before.as_mut() {
            // An error: the work before is over (its sender is gone).
            let earlier = before.await.ok().map(|Handover(earlier)| earlier);
            self.before = earlier;
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let (Some(before), Some(done)) = (self.before.take(), self.done.take()) {
            // Fails when nothing waits after this one: then there is nobody to tell.
            let _ = done.send(Handover(before));
        }
    }
}

impl SerialQueue {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn run<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        let (done, next) = oneshot::channel();
        let before = self.tail.lock().replace(next);
        let turn = Turn {
            before,
            done: Some(done),
        };
        async move {
            // Dropped when this work is over (or given up): that lets the next one start.
            let mut turn = turn;
            turn.come().await;
            work.await
        }
    }
}

/// Which of the two exe maps a call works on.
#[derive(Clone, Copy)]
enum ExeMap {
    Synced,
    On,
}

struct FileGameExtrasStore {
    file: PathBuf,
    loaded: Mutex<Option<Loaded>>,
    queue: SerialQueue,
}

impl FileGameExtrasStore {
    /// The file's data, read at the first use.
    fn data<R>(&self, f: impl FnOnce(&mut Loaded) -> R) -> R {
        let mut loaded = self.loaded.lock();
        f(loaded.get_or_insert_with(|| load(&self.file)))
    }

    /// The whole file's text for this data.
    fn text(d: &Loaded) -> String {
        let mut out: Map<String, Value> = Map::new();
        out.insert(VERSION_KEY.to_string(), Value::from(VERSION));
        for (k, v) in &d.entries {
            out.insert(
                k.clone(),
                serde_json::json!({ "frameLimit": v.frame_limit, "exe": v.exe }),
            );
        }
        let exes = |map: &IndexMap<String, String>| {
            Value::Object(
                map.iter()
                    .map(|(k, exe)| (k.clone(), Value::from(exe.clone())))
                    .collect(),
            )
        };
        if !d.synced.is_empty() {
            out.insert(SYNCED_KEY.to_string(), exes(&d.synced));
        }
        if !d.on.is_empty() {
            out.insert(ON_KEY.to_string(), exes(&d.on));
        }
        if d.auto_hdr.want.is_some() || d.auto_hdr.before.is_some() {
            let mut record = Map::new();
            record.insert("want".to_string(), Value::from(d.auto_hdr.want));
            if let Some(before) = d.auto_hdr.before {
                record.insert("before".to_string(), Value::from(before));
            }
            out.insert(AUTO_HDR_KEY.to_string(), Value::Object(record));
        }
        // JSON.stringify(value, null, 2)
        serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_else(|_| "{}".to_string())
    }

    /// Write the whole file atomically (a temp file renamed over it), one write at a time.
    fn save(&self) -> impl Future<Output = anyhow::Result<()>> + Send {
        let file = self.file.clone();
        // The place in the queue is taken with the data still locked: two threads saving at once can never write the
        // older text last.
        self.data(|d| {
            let text = Self::text(d);
            self.queue.run(async move {
                if let Some(dir) = file.parent() {
                    tokio::fs::create_dir_all(dir).await?;
                }
                let mut tmp = file.clone().into_os_string();
                tmp.push(format!(".{}.tmp", std::process::id()));
                let tmp = PathBuf::from(tmp);
                tokio::fs::write(&tmp, text).await?;
                tokio::fs::rename(&tmp, &file).await?;
                Ok::<(), anyhow::Error>(())
            })
        })
    }

    /// Record (or with null forget) an exe under a key in one of the exe maps.
    async fn set_in(&self, which: ExeMap, key: &str, exe: Option<&str>) -> anyhow::Result<()> {
        if !is_key(key) || RESERVED.contains(&key) {
            return Err(anyhow!("Not a game key"));
        }
        if let Some(exe) = exe {
            if !is_exe_name(exe) {
                return Err(anyhow!("Not a program name"));
            }
        }
        let changed = self.data(|d| {
            let map = match which {
                ExeMap::Synced => &mut d.synced,
                ExeMap::On => &mut d.on,
            };
            match exe {
                // shift_remove: the other records keep their order, as a JS Map's do.
                None => map.shift_remove(key).is_some(),
                Some(exe) => {
                    if map.get(key).map(String::as_str) == Some(exe) {
                        false
                    } else {
                        map.insert(key.to_string(), exe.to_string());
                        true
                    }
                }
            }
        });
        if !changed {
            return Ok(());
        }
        self.save().await
    }
}

#[async_trait]
impl GameExtrasStore for FileGameExtrasStore {
    fn get(&self, key: &str) -> Option<GameExtras> {
        self.data(|d| d.entries.get(key).cloned())
    }

    async fn set(&self, key: &str, value: Option<GameExtras>) -> anyhow::Result<()> {
        if !is_key(key) || RESERVED.contains(&key) {
            return Err(anyhow!("Not a game key"));
        }
        if let Some(value) = &value {
            if !valid(value) {
                return Err(anyhow!("Not a valid frame limit"));
            }
        }
        let changed = self.data(|d| match value {
            None => d.entries.shift_remove(key).is_some(),
            Some(value) => {
                d.entries.insert(key.to_string(), value);
                true
            }
        });
        if !changed {
            return Ok(());
        }
        self.save().await
    }

    fn get_synced(&self, key: &str) -> Option<String> {
        self.data(|d| d.synced.get(key).cloned())
    }

    async fn set_synced(&self, key: &str, exe: Option<&str>) -> anyhow::Result<()> {
        self.set_in(ExeMap::Synced, key, exe).await
    }

    fn all_synced(&self) -> Vec<(String, String)> {
        self.data(|d| {
            d.synced
                .iter()
                .map(|(k, exe)| (k.clone(), exe.clone()))
                .collect()
        })
    }

    fn get_on(&self, key: &str) -> Option<String> {
        self.data(|d| d.on.get(key).cloned())
    }

    async fn set_on(&self, key: &str, exe: Option<&str>) -> anyhow::Result<()> {
        self.set_in(ExeMap::On, key, exe).await
    }

    fn all_on(&self) -> Vec<(String, String)> {
        self.data(|d| {
            d.on.iter()
                .map(|(k, exe)| (k.clone(), exe.clone()))
                .collect()
        })
    }

    fn auto_hdr(&self) -> AutoHdrRecord {
        self.data(|d| d.auto_hdr.clone())
    }

    async fn set_auto_hdr(&self, record: AutoHdrRecord) -> anyhow::Result<()> {
        // The record's fields are what they may be by their types (TS checked `typeof ... === 'boolean'`).
        let next = record;
        let changed = self.data(|d| {
            if d.auto_hdr == next {
                false
            } else {
                d.auto_hdr = next;
                true
            }
        });
        if !changed {
            return Ok(());
        }
        self.save().await
    }

    async fn clear(&self) -> anyhow::Result<()> {
        let changed = self.data(|d| {
            if d.entries.is_empty() && d.synced.is_empty() && d.on.is_empty() {
                return false;
            }
            d.entries.clear();
            d.synced.clear();
            d.on.clear();
            true
        });
        if !changed {
            return Ok(());
        }
        self.save().await
    }
}

pub fn create_game_extras_store(file: impl Into<PathBuf>) -> Arc<dyn GameExtrasStore> {
    Arc::new(FileGameExtrasStore {
        file: file.into(),
        loaded: Mutex::new(None),
        queue: SerialQueue::new(),
    })
}
