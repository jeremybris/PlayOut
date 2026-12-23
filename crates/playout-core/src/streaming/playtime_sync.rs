// The play time added up on paired PCs (Settings › Streaming › "Sync play time"): each PC copies its play sessions of
// the games both PCs have to the other, so a game's play time, play count, last played (and with them Most played and
// Recently played) count the play on both. A session has an id that is unique across PCs (util/ids new_id), so the
// sessions are a union: one already kept (sessions_store has, which also knows the ones dropped by its limit) is never
// counted again, and sending the same sessions twice changes nothing.
//
// The library goes host to client only, so the client does the matching (remote_library.rs local_matches, the same
// groups as the favourites: favorite_groups) and every session crosses by the host's offered game id. POST /v1/playtime:
//  - `sessions`: the client's sessions for the host to take (at most MAX_SESSIONS_PER_REQUEST; each game a host id);
//  - `games` + `after`: the host's sessions of these (host) games recorded after the cursor, a page at a time.
// A cursor is (recorded time, session id) on the clock of the PC that holds the sessions (recorded: ended there, or
// taken from another PC there), so it needs no clock correction; the session times themselves are corrected (the
// other PC's clock, as the tabs sync). A game newly matched gets its whole history once (after = null).
//
// Never counted twice: a session taken from a PC is never sent back to it (`from`), a stream of a host game is played
// and timed on the host only (the client only runs Moonlight), and a session from a third PC (a host's other client)
// is passed on with its own id, which the others then know. A session of a store that reports an account-wide play
// time (Steam, Epic, Xbox: Game.store_playtime_minutes, which already counts the play on every PC of that account; the
// PCs share their store logins) carries that store, goes to the receiver's copy of that store when it has one, and
// adds no minutes there (its play count and last played still count).
//
// A game only the host has (a `remote:` card on the client) has no copy here to take sessions. The client shows when
// the host last played it instead: the host's offer carries each game's last played (which counts the host's own play,
// a stream to any client and the sessions its other clients sent it) and GET /v1/library the host's clock
// (remote_library.rs last_played_here). Only while the sync is on: a host with it off leaves the dates out of its
// offer, a client with it off drops them (streaming_service.rs rebuild). An offer without the host's clock is an older
// host's, which sends its dates whatever its switch says: they are not shown.
//
// A store game the host does not offer (not installed there, or not there at all) has no host id for its sessions to
// cross by. Only when it was last played crosses, by the game's library id, through the host to its other clients:
// POST /v1/playtime `recent`, recency_relay.rs.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{Game, PlaySession, SourceId, StoreSourceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Handle;

use crate::achievements::gog::js::{js_date_parse, to_iso_string};
use crate::logger::Logger;
use crate::util::fs::{read_json, rename_retry, RenameRetryOptions};

/// A session as sent between PCs: `game` is the host's offered id; times on the sender's clock (ISO).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WireSession {
    pub id: String,
    pub game: String,
    pub started_at: String,
    pub ended_at: String,
    pub minutes: i64,
    /// The PC store whose account play time already counts this session (account_total_store of the copy it was played
    /// on): a copy of that store on the receiving PC reads the store's total (Game.store_playtime_minutes), so the
    /// session's minutes are not added there again. Absent: no such store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
}

/// A place in a PC's sessions, in recorded order: after every session recorded before `at`, or at `at` with a lower
/// id.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct SessionCursor {
    pub at: i64,
    pub id: String,
}

/// Most sessions in one request or one answer.
pub const MAX_SESSIONS_PER_REQUEST: usize = 500;
/// Most games asked for in one request.
pub const MAX_PLAYTIME_GAMES: usize = 10_000;
/// Largest POST /v1/playtime body (the host's request cap).
pub const MAX_PLAYTIME_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Most requests in one direction of one exchange (the rest goes on the next).
pub const MAX_PLAYTIME_ROUNDS: usize = 20;
/// A session dated further ahead than this (on this PC's clock) is dropped: a wrong clock must not be last played.
const MAX_FUTURE_MS: i64 = 24 * 60 * 60 * 1000;
/// Clock differences below this are the request's own timing: ignored.
const MIN_SKEW_MS: f64 = 1000.0;
/// The PC stores that report an account-wide play time (Game.store_playtime_minutes: Steam, the Epic launcher, Xbox).
const ACCOUNT_TOTAL_SOURCES: &[SourceId] = &[SourceId::Steam, SourceId::Epic, SourceId::Xbox];

/// JS `text.length`.
pub(super) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `/^[\w-]{1,max}$/`.
pub(super) fn is_word_id(text: &str, max: usize) -> bool {
    (1..=max).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `/^[^\u0000-\u001f\u007f]{1,max}$/`: no control character, `max` counted in UTF-16 units.
pub(super) fn is_plain_text(text: &str, max: usize) -> bool {
    (1..=max).contains(&utf16_len(text)) && !text.chars().any(|c| c < ' ' || c == '\u{7f}')
}

/// The other PC's clock difference as it counts: 0 for no usable one, or one that is the request's own timing.
pub(super) fn effective_skew(skew_ms: Option<f64>) -> f64 {
    skew_ms
        .filter(|skew| skew.is_finite() && skew.abs() >= MIN_SKEW_MS)
        .unwrap_or(0.0)
}

/// `Date.parse(text)`; None for NaN.
pub(super) fn date_parse_ms(text: &str) -> Option<i64> {
    js_date_parse(text).map(|at| at.timestamp_millis())
}

/// `new Date(ms).toISOString()`; None for a time no date has.
pub(super) fn iso_of_ms(ms: f64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms as i64).map(|at| to_iso_string(&at))
}

/// `Math.round`: a half goes up.
pub(super) fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

fn is_session_id(id: &str) -> bool {
    is_word_id(id, 64)
}

fn is_game_id(id: &str) -> bool {
    is_plain_text(id, 512)
}

/// A session of another PC whose fields have the right shape; its times are looked at next (parse_wire_sessions).
struct RawWireSession<'a> {
    id: &'a str,
    game: &'a str,
    started_at: &'a str,
    ended_at: &'a str,
    /// Any length: a session longer than its own start to end is cut to that (parse_wire_sessions), never dropped.
    minutes: f64,
    /// Checked on its own: a store this PC does not know leaves the session without one, never drops it.
    store: Option<StoreSourceId>,
}

fn read_wire_session(raw: &Value) -> Option<RawWireSession<'_>> {
    let raw = raw.as_object()?;
    let text = |key: &str| raw.get(key).and_then(Value::as_str);
    Some(RawWireSession {
        id: text("id").filter(|id| is_session_id(id))?,
        game: text("game").filter(|id| is_game_id(id))?,
        started_at: text("startedAt").filter(|at| utf16_len(at) <= 64)?,
        ended_at: text("endedAt").filter(|at| utf16_len(at) <= 64)?,
        minutes: raw
            .get("minutes")
            .and_then(Value::as_f64)
            .filter(|m| m.is_finite() && *m >= 0.0)?,
        store: text("store").and_then(|store| store.parse().ok()),
    })
}

/// Another PC's sessions, checked: None when `raw` is not a list (or too long); otherwise the valid ones, the first of
/// each id, with their times on this PC's clock (`skew_ms` = that PC's clock minus this PC's, 0 by default), without
/// those that end before they start or more than a day ahead; minutes are at most the session's own start to end (a
/// game left running for days is kept, its minutes as measured: never more than the time it ran).
pub fn parse_wire_sessions<'a>(
    raw: impl Into<Option<&'a Value>>,
    now_ms: i64,
    skew_ms: impl Into<Option<f64>>,
) -> Option<Vec<WireSession>> {
    let items = raw.into()?.as_array()?;
    if items.len() > MAX_SESSIONS_PER_REQUEST {
        return None;
    }
    let skew = effective_skew(skew_ms.into());
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<WireSession> = Vec::new();
    for item in items {
        let Some(parsed) = read_wire_session(item) else {
            continue;
        };
        if seen.contains(parsed.id) {
            continue;
        }
        let (Some(start), Some(end)) = (
            date_parse_ms(parsed.started_at),
            date_parse_ms(parsed.ended_at),
        ) else {
            continue;
        };
        let (start, end) = (start as f64 - skew, end as f64 - skew);
        if end < start || end > (now_ms + MAX_FUTURE_MS) as f64 || start < 0.0 {
            continue;
        }
        let (Some(started_at), Some(ended_at)) = (iso_of_ms(start), iso_of_ms(end)) else {
            continue;
        };
        seen.insert(parsed.id);
        out.push(WireSession {
            id: parsed.id.to_string(),
            game: parsed.game.to_string(),
            started_at,
            ended_at,
            minutes: js_round(parsed.minutes).min(((end - start) / 60_000.0).ceil()) as i64,
            store: parsed.store.map(|store| store.as_str().to_string()),
        });
    }
    Some(out)
}

/// A cursor sent by another PC (or saved here), or None.
// PORT-NOTE: `at` is whole milliseconds here (every PlayOut writes it so); a fraction is cut off, which at worst asks
// for one session again (the sessions are a union).
pub fn parse_cursor<'a>(raw: impl Into<Option<&'a Value>>) -> Option<SessionCursor> {
    let raw = raw.into()?.as_object()?;
    let at = raw.get("at")?.as_f64()?;
    let id = raw.get("id")?.as_str()?;
    (at.is_finite() && at >= 0.0 && is_session_id(id)).then(|| SessionCursor {
        at: at as i64,
        id: id.to_string(),
    })
}

/// Game ids sent by another PC: the valid ones (None when not a list, or too long).
pub fn parse_game_ids<'a>(raw: impl Into<Option<&'a Value>>) -> Option<Vec<String>> {
    let items = raw.into()?.as_array()?;
    if items.len() > MAX_PLAYTIME_GAMES {
        return None;
    }
    Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| is_game_id(id))
            .map(str::to_string)
            .collect(),
    )
}

/// Where a session is in recorded order: when this PC took it from another, else when it ended; None if not ended.
pub fn cursor_of(s: &PlaySession) -> Option<SessionCursor> {
    let ended_at = s.ended_at.as_deref().filter(|at| !at.is_empty())?;
    if !is_session_id(&s.id) {
        return None;
    }
    let at = date_parse_ms(s.synced_at.as_deref().unwrap_or(ended_at))?;
    (at >= 0).then(|| SessionCursor {
        at,
        id: s.id.clone(),
    })
}

/// Order of two cursors (None = before everything).
pub fn compare_cursors(a: Option<&SessionCursor>, b: Option<&SessionCursor>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (Some(a), Some(b)) => a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)),
    }
}

/// What [`sessions_after`] answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionsAfter {
    pub page: Vec<PlaySession>,
    /// The cursor of the last session of the page (the one asked from when there is none).
    pub next: Option<SessionCursor>,
    /// Whether more are left.
    pub more: bool,
}

/// The ended sessions that `include` keeps and that come after `after`, in recorded order: the first `limit` (default
/// MAX_SESSIONS_PER_REQUEST), the cursor of the last one given (or `after` when none), and whether more are left.
pub fn sessions_after(
    sessions: &[PlaySession],
    include: impl Fn(&PlaySession) -> bool,
    after: Option<&SessionCursor>,
    limit: impl Into<Option<usize>>,
) -> SessionsAfter {
    let limit = limit.into().unwrap_or(MAX_SESSIONS_PER_REQUEST);
    let mut picked: Vec<(&PlaySession, SessionCursor)> = Vec::new();
    for s in sessions {
        let Some(c) = cursor_of(s) else {
            continue;
        };
        if compare_cursors(Some(&c), after) != Ordering::Greater || !include(s) {
            continue;
        }
        picked.push((s, c));
    }
    picked.sort_by(|(_, a), (_, b)| compare_cursors(Some(a), Some(b)));
    let more = picked.len() > limit;
    picked.truncate(limit);
    SessionsAfter {
        next: picked
            .last()
            .map(|(_, c)| c.clone())
            .or_else(|| after.cloned()),
        page: picked.into_iter().map(|(s, _)| s.clone()).collect(),
        more,
    }
}

/// One PC's copy of a game, as far as the stores' play time goes (the TS took any object with these fields: this PC's
/// `Game`, a host's `HostGame`).
pub trait StoreCopy {
    fn source(&self) -> SourceId;
    fn store_playtime_minutes(&self) -> Option<i64> {
        None
    }
}

impl StoreCopy for Game {
    fn source(&self) -> SourceId {
        self.source
    }
    fn store_playtime_minutes(&self) -> Option<i64> {
        self.store_playtime_minutes
    }
}

impl<T: StoreCopy + ?Sized> StoreCopy for &T {
    fn source(&self) -> SourceId {
        (**self).source()
    }
    fn store_playtime_minutes(&self) -> Option<i64> {
        (**self).store_playtime_minutes()
    }
}

/// The store whose account play time counts a session played on `game`: its source when that store reports an
/// account-wide total (ACCOUNT_TOTAL_SOURCES, or any store whose total this PC read), else None.
pub fn account_total_store(game: &(impl StoreCopy + ?Sized)) -> Option<&'static str> {
    let source = game.source();
    if source == SourceId::Rom || source == SourceId::Manual {
        return None;
    }
    (ACCOUNT_TOTAL_SOURCES.contains(&source) || game.store_playtime_minutes().is_some())
        .then(|| source.as_str())
}

/// A session as sent: `game` is the id the other PC knows the game by; `played_on` this PC's copy it is a session of
/// (for its store; a session taken from another PC keeps the store it came with).
pub fn to_wire(s: &PlaySession, game: &str, played_on: Option<&Game>) -> WireSession {
    let taken = s.from.as_deref().is_some_and(|from| !from.is_empty());
    let store = if taken {
        s.store.clone().filter(|store| !store.is_empty())
    } else {
        played_on.and_then(account_total_store).map(str::to_string)
    };
    WireSession {
        id: s.id.clone(),
        game: game.to_string(),
        started_at: s.started_at.clone(),
        ended_at: s.ended_at.clone().unwrap_or_else(|| s.started_at.clone()),
        minutes: s.minutes,
        store,
    }
}

/// Which of a PC's copies of one game takes a session played on `store`: the copy of that store when there is one (its
/// account total already counts the session, so it is not counted twice), else `fallback`.
pub fn copy_for_store<'a, T: StoreCopy>(
    copies: &'a [T],
    store: Option<&str>,
    fallback: &'a T,
) -> &'a T {
    store
        .filter(|store| !store.is_empty())
        .and_then(|store| copies.iter().find(|c| c.source().as_str() == store))
        .unwrap_or(fallback)
}

// --- the client's state with each host (userData/playtime-sync.json) ----------------------------------------------

/// What a client has exchanged with one host.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaytimeHostState {
    /// This PC's sessions sent: up to here (this PC's recorded order).
    pub sent: Option<SessionCursor>,
    /// This PC's games whose whole history was sent (a game newly matched sends all of it once).
    pub sent_games: Vec<String>,
    /// The host's sessions taken: up to here (the host's recorded order; its cursor, as it gave it).
    pub received: Option<SessionCursor>,
    /// The host's games (offered ids) whose whole history was taken.
    pub received_games: Vec<String>,
}

fn is_host_id(id: &str) -> bool {
    is_word_id(id, 128)
}

fn parse_host_state(raw: &Value) -> PlaytimeHostState {
    let Some(r) = raw.as_object() else {
        return PlaytimeHostState::default();
    };
    PlaytimeHostState {
        sent: parse_cursor(r.get("sent")),
        sent_games: parse_game_ids(r.get("sentGames")).unwrap_or_default(),
        received: parse_cursor(r.get("received")),
        received_games: parse_game_ids(r.get("receivedGames")).unwrap_or_default(),
    }
}

/// A small JSON file written soon after each change, one write at a time; a change made while one is under way is
/// written after it (the `writing` promise chain and `dirty` flag of the TypeScript, which this file and
/// recency_relay.rs each had).
pub(super) struct StateFile {
    file: PathBuf,
    /// The file's text as things are now (asked when a write's turn comes).
    text: Box<dyn Fn() -> serde_json::Result<String> + Send + Sync>,
    failed: Box<dyn Fn(&anyhow::Error) + Send + Sync>,
    dirty: AtomicBool,
    turn: tokio::sync::Mutex<()>,
    runtime: Option<Handle>,
}

impl StateFile {
    pub(super) fn new(
        file: PathBuf,
        text: impl Fn() -> serde_json::Result<String> + Send + Sync + 'static,
        failed: impl Fn(&anyhow::Error) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(StateFile {
            file,
            text: Box::new(text),
            failed: Box::new(failed),
            dirty: AtomicBool::new(false),
            turn: tokio::sync::Mutex::new(()),
            runtime: Handle::try_current().ok(),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.file
    }

    /// Something changed: write the file soon. Without a runtime to write on, the next `flush` does.
    pub(super) fn save(self: &Arc<Self>) {
        self.dirty.store(true, AtomicOrdering::SeqCst);
        let runtime = Handle::try_current().ok().or_else(|| self.runtime.clone());
        if let Some(runtime) = runtime {
            let this = Arc::clone(self);
            runtime.spawn(async move { this.write_if_dirty().await });
        }
    }

    /// Wait until every change made so far is on disk (or its write failed).
    pub(super) async fn flush(self: &Arc<Self>) {
        // On its own task: a caller that stops waiting must not cut a write in half.
        let this = Arc::clone(self);
        let _ =
            crate::main_process::spawn_awaited(async move { this.write_if_dirty().await }).await;
    }

    async fn write_if_dirty(&self) {
        let _turn = self.turn.lock().await;
        if !self.dirty.swap(false, AtomicOrdering::SeqCst) {
            return;
        }
        if let Err(err) = crate::main_process::caught(self.write()).await {
            (self.failed)(&err);
        }
    }

    async fn write(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.file.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut tmp = self.file.clone().into_os_string();
        tmp.push(format!(".{}.tmp", std::process::id()));
        let text = (self.text)()?;
        tokio::fs::write(&tmp, text).await?;
        rename_retry(&tmp, &self.file, RenameRetryOptions::default()).await?;
        Ok(())
    }
}

/// What [`create_playtime_sync_state`] is made with.
#[derive(Debug, Clone)]
pub struct CreatePlaytimeSyncStateOptions {
    pub file: PathBuf,
    pub log: Logger,
}

type Hosts = Arc<Mutex<IndexMap<String, PlaytimeHostState>>>;

/// The client's cursors with each host, in a file (written soon after each change). Cheap to clone: one state.
#[derive(Clone)]
pub struct PlaytimeSyncState {
    hosts: Hosts,
    saved: Arc<StateFile>,
}

/// The file's shape.
#[derive(Serialize)]
struct SavedPlaytimeState<'a> {
    version: u32,
    hosts: &'a IndexMap<String, PlaytimeHostState>,
}

/// The client's cursors with each host, in `file` (written soon after each change).
pub fn create_playtime_sync_state(deps: CreatePlaytimeSyncStateOptions) -> PlaytimeSyncState {
    let hosts: Hosts = Arc::default();
    let CreatePlaytimeSyncStateOptions { file, log } = deps;
    let kept = Arc::clone(&hosts);
    let saved = StateFile::new(
        file,
        move || {
            serde_json::to_string(&SavedPlaytimeState {
                version: 1,
                hosts: &kept.lock(),
            })
        },
        move |err| log.warn(format!("saving the play time sync's state: {err:#}")),
    );
    PlaytimeSyncState { hosts, saved }
}

impl PlaytimeSyncState {
    /// What the file has (nothing when it is missing or damaged) replaces the state.
    pub async fn load(&self) {
        let saved: Option<Value> = read_json(self.saved.path()).await;
        let mut hosts = self.hosts.lock();
        hosts.clear();
        let raw = saved.as_ref().and_then(|saved| saved.get("hosts"));
        for (id, state) in raw.and_then(Value::as_object).into_iter().flatten() {
            if is_host_id(id) {
                hosts.insert(id.clone(), parse_host_state(state));
            }
        }
    }

    /// The state with a host (a fresh one when none).
    pub fn get(&self, host_id: &str) -> PlaytimeHostState {
        self.hosts.lock().get(host_id).cloned().unwrap_or_default()
    }

    pub fn set(&self, host_id: &str, state: PlaytimeHostState) {
        if !is_host_id(host_id) {
            return;
        }
        self.hosts.lock().insert(host_id.to_string(), state);
        self.saved.save();
    }

    pub async fn flush(&self) {
        self.saved.flush().await;
    }
}
