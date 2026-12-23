//! Every play session, in sessions.json (port of `src/main/store/sessions-store.ts`).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::types::PlaySession;
use serde::ser::{SerializeSeq, SerializeStruct};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use tracing::{error, warn};

use super::bounded::FlushableStore;
use super::json_store::{JsonStore, JsonStoreOptions};
use crate::util::ids::new_id;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionsFile {
    /// Always 1.
    pub version: u32,
    pub sessions: Vec<PlaySession>,
    /// The ids of the sessions dropped by the MAX_SESSIONS limit (newest last, at most MAX_DROPPED_IDS): has()
    /// still knows them, so the play time sync never takes a dropped session again as a new one.
    #[serde(default)]
    pub dropped: Option<Vec<String>>,
    /// The entries of the file that are no session this version can read, each with the place it had: written back
    /// there.
    #[serde(skip)]
    unread: Vec<(usize, Value)>,
}

impl Serialize for SessionsFile {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let fields = 2 + usize::from(self.dropped.is_some());
        let mut file = serializer.serialize_struct("SessionsFile", fields)?;
        file.serialize_field("version", &self.version)?;
        file.serialize_field("sessions", &SavedSessions(self))?;
        if let Some(dropped) = &self.dropped {
            file.serialize_field("dropped", dropped)?;
        }
        file.end()
    }
}

/// `sessions` as they are saved: with the unread entries among them.
struct SavedSessions<'a>(&'a SessionsFile);

impl Serialize for SavedSessions<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let SessionsFile {
            sessions, unread, ..
        } = self.0;
        let mut list = serializer.serialize_seq(Some(sessions.len() + unread.len()))?;
        let mut unread = unread.iter().peekable();
        let mut place = 0;
        for session in sessions {
            while let Some((_, saved)) = unread.next_if(|(at, _)| *at <= place) {
                list.serialize_element(saved)?;
                place += 1;
            }
            list.serialize_element(session)?;
            place += 1;
        }
        for (_, saved) in unread {
            list.serialize_element(saved)?;
        }
        list.end()
    }
}

const MAX_SESSIONS: usize = 10_000;
const MAX_DROPPED_IDS: usize = 50_000;

/// One saved session as a PlaySession, or None when it is not one.
///
/// PORT-NOTE: TS kept whatever the array held, unchecked. A typed store cannot: an entry that is no session is left
/// out of the list, logged and written back as it was (SessionsFile.unread), and the file is backed up first
/// (SessionsStore::load). `minutes` that is no whole number (never written by PlayOut, which rounds) does not cost
/// the session: a fraction is rounded, anything else reads as 0.
fn read_session(saved: &Value) -> Option<PlaySession> {
    let mut raw = saved.clone();
    if let Value::Object(fields) = &mut raw {
        let minutes = fields.get("minutes");
        if minutes.and_then(Value::as_i64).is_none() {
            let rounded = minutes.and_then(Value::as_f64).unwrap_or(0.0).round() as i64;
            fields.insert("minutes".to_string(), Value::from(rounded));
        }
    }
    match serde_json::from_value(raw) {
        Ok(session) => Some(session),
        Err(err) => {
            error!(target: "store", "sessions.json: a session cannot be read and is left out: {err}");
            None
        }
    }
}

fn normalize(raw: Value, unread: &AtomicUsize) -> Option<SessionsFile> {
    // `typeof r !== 'object'`: an array passes, and reads as a file without sessions.
    let mut fields = match raw {
        Value::Object(fields) => fields,
        Value::Array(_) => serde_json::Map::new(),
        _ => return None,
    };
    let dropped: Vec<String> = match fields.remove("dropped") {
        Some(Value::Array(ids)) => ids
            .into_iter()
            .filter_map(|id| match id {
                Value::String(id) => Some(id),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut sessions = Vec::new();
    let mut unread_entries = Vec::new();
    if let Some(Value::Array(saved)) = fields.remove("sessions") {
        for (place, entry) in saved.into_iter().enumerate() {
            match read_session(&entry) {
                Some(session) => sessions.push(session),
                None => unread_entries.push((place, entry)),
            }
        }
    }
    unread.store(unread_entries.len(), Ordering::Relaxed);
    Some(SessionsFile {
        version: 1,
        sessions,
        unread: unread_entries,
        dropped: if dropped.is_empty() {
            None
        } else {
            Some(dropped)
        },
    })
}

pub struct SessionsStore {
    store: JsonStore<SessionsFile>,
    /// The ids of the sessions and dropped sessions (built on first use, kept up to date after).
    ids: Mutex<Option<HashSet<String>>>,
    /// How many entries of the file the last load had to leave out (see read_session).
    unread: Arc<AtomicUsize>,
}

impl SessionsStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        let unread = Arc::new(AtomicUsize::new(0));
        let counter = unread.clone();
        SessionsStore {
            store: JsonStore::new(
                JsonStoreOptions::new(file, || SessionsFile {
                    version: 1,
                    sessions: Vec::new(),
                    dropped: None,
                    unread: Vec::new(),
                })
                .normalize(move |raw| {
                    counter.store(0, Ordering::Relaxed);
                    normalize(raw, &counter)
                })
                .debounce_ms(1000)
                // Every play session ever, read only by PlayOut: no indentation.
                .compact(true),
            ),
            ids: Mutex::new(None),
            unread,
        }
    }

    pub async fn load(&self) -> anyhow::Result<SessionsFile> {
        *self.ids.lock() = None;
        let file = self.store.load().await?;
        // What could not be read is written back as it was; keep the file as it was beside it too (`.bak`), once:
        // such an entry stays in the file, and every start would add another copy.
        if self.unread.swap(0, Ordering::Relaxed) > 0 && !self.store.has_backup().await {
            if let Err(err) = self.store.back_up_file().await {
                warn!(target: "store", "Could not back up {}: {err:#}", self.store.file().display());
            }
        }
        Ok(file)
    }

    pub fn start(&self, game_id: &str, started_at: &str) -> PlaySession {
        let session = PlaySession {
            id: new_id(Some("s")),
            game_id: game_id.to_string(),
            started_at: started_at.to_string(),
            ended_at: None,
            minutes: 0,
            from: None,
            synced_at: None,
            store: None,
            unknown: Default::default(),
        };
        let mut ids = self.ids.lock();
        self.store.mutate(|d| {
            d.sessions.push(session.clone());
            Self::trim(d, &mut ids);
        });
        if let Some(ids) = ids.as_mut() {
            ids.insert(session.id.clone());
        }
        session
    }

    /// Sessions played on another PC (the play time sync), each as given; one already here (or dropped) is skipped.
    /// Returns the ones added.
    pub fn add(&self, sessions: &[PlaySession]) -> Vec<PlaySession> {
        let mut added: Vec<PlaySession> = Vec::new();
        let mut ids = self.ids.lock();
        {
            let known = self.known_ids(&mut ids);
            for s in sessions {
                if known.contains(&s.id) {
                    continue;
                }
                known.insert(s.id.clone());
                added.push(s.clone());
            }
        }
        if !added.is_empty() {
            self.store.mutate(|d| {
                d.sessions.extend(added.iter().cloned());
                Self::trim(d, &mut ids);
            });
        }
        added
    }

    /// Whether a session of this id is here, or was (dropped by the limit).
    pub fn has(&self, id: &str) -> bool {
        let mut ids = self.ids.lock();
        self.known_ids(&mut ids).contains(id)
    }

    pub fn end(&self, session_id: &str, ended_at: &str, minutes: i64) -> Option<PlaySession> {
        self.store.mutate(|d| {
            let found = d.sessions.iter_mut().find(|s| s.id == session_id)?;
            found.ended_at = Some(ended_at.to_string());
            found.minutes = minutes;
            Some(found.clone())
        })
    }

    /// Move a game's sessions to its new id (a converted ROM).
    pub fn rekey(&self, from_id: &str, to_id: &str) {
        self.store.mutate(|d| {
            for s in d.sessions.iter_mut() {
                if s.game_id == from_id {
                    s.game_id = to_id.to_string();
                }
            }
        });
    }

    pub fn for_game(&self, game_id: &str) -> Vec<PlaySession> {
        self.store.read(|d| {
            d.sessions
                .iter()
                .filter(|s| s.game_id == game_id)
                .cloned()
                .collect()
        })
    }

    pub fn all(&self) -> Vec<PlaySession> {
        self.store.read(|d| d.sessions.clone())
    }

    /// `flush()` that tells whether the write reached the disk (false = it failed); never fails.
    pub async fn try_flush(&self) -> bool {
        self.store.try_flush().await
    }

    pub async fn flush(&self) {
        self.store.flush().await
    }

    fn known_ids<'a>(&self, ids: &'a mut Option<HashSet<String>>) -> &'a mut HashSet<String> {
        ids.get_or_insert_with(|| {
            self.store.read(|d| {
                d.dropped
                    .iter()
                    .flatten()
                    .cloned()
                    .chain(d.sessions.iter().map(|s| s.id.clone()))
                    // One this version cannot read is in the file too: the play time sync must not add it again.
                    .chain(d.unread.iter().filter_map(|(_, saved)| {
                        saved.get("id").and_then(Value::as_str).map(str::to_string)
                    }))
                    .collect()
            })
        })
    }

    /// The sessions past MAX_SESSIONS go, those taken from other PCs (`from`) first, oldest first: one taken from a
    /// host never pushes out this PC's own, which the play time sync may still have to send to another host. Their
    /// ids are kept (dropped).
    fn trim(d: &mut SessionsFile, ids: &mut Option<HashSet<String>>) {
        if d.sessions.len() <= MAX_SESSIONS {
            return;
        }
        let mut over = d.sessions.len() - MAX_SESSIONS;
        let mut gone: Vec<String> = Vec::new();
        let mut kept: Vec<PlaySession> = Vec::with_capacity(MAX_SESSIONS);
        for s in std::mem::take(&mut d.sessions) {
            // `s.from` truthy: an empty string is no PC.
            if over > 0 && s.from.as_deref().is_some_and(|from| !from.is_empty()) {
                gone.push(s.id);
                over -= 1;
            } else {
                kept.push(s);
            }
        }
        if over > 0 {
            gone.extend(kept.drain(..over).map(|s| s.id));
        }
        d.sessions = kept;
        let mut dropped = d.dropped.take().unwrap_or_default();
        dropped.extend(gone);
        let too_many = dropped.len() > MAX_DROPPED_IDS;
        if too_many {
            dropped.drain(..dropped.len() - MAX_DROPPED_IDS);
        }
        d.dropped = Some(dropped);
        // An id past the dropped limit is forgotten too.
        if too_many {
            *ids = None;
        }
    }
}

#[async_trait]
impl FlushableStore for SessionsStore {
    async fn try_flush(&self) -> bool {
        SessionsStore::try_flush(self).await
    }
}
