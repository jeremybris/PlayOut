//! A tiny persistent JSON document (port of `src/main/store/json-store.ts`).

use std::ffi::OsString;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use playout_shared::api::Unsubscribe;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tracing::{error, warn};

use super::bounded::FlushableStore;
use crate::favorites::favorites_file::without_lone_surrogates;

/// Where failed writes are also reported (main_process.rs: the diagnostic log), besides the regular log.
pub type StoreWriteErrorSink = Arc<dyn Fn(&Path, &anyhow::Error) + Send + Sync>;
/// Where each store write's steps are traced (main_process.rs: the diagnostic log).
pub type StoreWriteTraceSink = Arc<dyn Fn(&str) + Send + Sync>;

static WRITE_ERROR_SINK: LazyLock<Mutex<Option<StoreWriteErrorSink>>> =
    LazyLock::new(|| Mutex::new(None));

/// None = not traced.
static WRITE_TRACE_SINK: LazyLock<Mutex<Option<StoreWriteTraceSink>>> =
    LazyLock::new(|| Mutex::new(None));

/// Trace store writes to `sink`: the first few of each file, then every 50th, and every slow one.
pub fn on_store_write_trace(sink: Option<StoreWriteTraceSink>) {
    *WRITE_TRACE_SINK.lock() = sink;
}

/// Report every failed store write to `sink` as well (one sink for the app).
pub fn on_store_write_error(sink: Option<StoreWriteErrorSink>) {
    *WRITE_ERROR_SINK.lock() = sink;
}

/// JSON for a store file. Indented unless `compact` (the big machine-read stores: indentation is about 11 MB of a
/// 55 MB library file, and a 20-35 MB bigger short-lived string and buffer on every save). Readers do not care:
/// every one parses it as JSON.
///
/// PORT-NOTE: TS also wrote a BigInt (a 64-bit id that slipped into the data) as its decimal string. No Rust value
/// is a BigInt: 64-bit ids are strings in the types, and a `u64` is written as the number it is.
fn serialize<T: Serialize>(data: &T, compact: bool) -> serde_json::Result<String> {
    if compact {
        serde_json::to_string(data)
    } else {
        serde_json::to_string_pretty(data)
    }
}

const READ_ATTEMPTS: u32 = 4;
const READ_RETRY_DELAY_MS: u64 = 250;
/// Backups kept of a file that turned out corrupt: `<file>.bak`, then `<file>.bak.1` up to `.bak.4`.
const MAX_BACKUPS: usize = 5;

/// `options.defaults`.
pub type StoreDefaults<T> = Arc<dyn Fn() -> T + Send + Sync>;
/// `options.normalize`.
pub type StoreNormalize<T> = Arc<dyn Fn(Value) -> Option<T> + Send + Sync>;

pub struct JsonStoreOptions<T> {
    pub file: PathBuf,
    pub defaults: StoreDefaults<T>,
    /// Turn raw parsed JSON into a valid T (fill defaults, migrate). Return None to reject the file. Without it the
    /// JSON is read as T by serde, and a file serde cannot read as T is rejected the same way.
    pub normalize: Option<StoreNormalize<T>>,
    /// Default 250.
    pub debounce_ms: Option<u64>,
    /// Write no later than this long after the first unwritten `set`, however often sets keep arriving (the art
    /// pipeline sets media every 250 ms for minutes: a trailing debounce alone would never write). Default 8 x
    /// `debounce_ms`.
    pub max_wait_ms: Option<u64>,
    /// Write without indentation. For big stores only a program reads (library, sessions, game database, metadata
    /// cloud cache); small files people may open by hand (settings, accounts ...) stay indented.
    pub compact: Option<bool>,
}

impl<T> JsonStoreOptions<T> {
    /// Options with only the required fields set (port helper: the others are optional in TS).
    pub fn new(file: impl Into<PathBuf>, defaults: impl Fn() -> T + Send + Sync + 'static) -> Self {
        JsonStoreOptions {
            file: file.into(),
            defaults: Arc::new(defaults),
            normalize: None,
            debounce_ms: None,
            max_wait_ms: None,
            compact: None,
        }
    }

    pub fn normalize(
        mut self,
        normalize: impl Fn(Value) -> Option<T> + Send + Sync + 'static,
    ) -> Self {
        self.normalize = Some(Arc::new(normalize));
        self
    }

    pub fn debounce_ms(mut self, debounce_ms: u64) -> Self {
        self.debounce_ms = Some(debounce_ms);
        self
    }

    pub fn max_wait_ms(mut self, max_wait_ms: u64) -> Self {
        self.max_wait_ms = Some(max_wait_ms);
        self
    }

    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = Some(compact);
        self
    }
}

impl<T> Clone for JsonStoreOptions<T> {
    fn clone(&self) -> Self {
        JsonStoreOptions {
            file: self.file.clone(),
            defaults: self.defaults.clone(),
            normalize: self.normalize.clone(),
            debounce_ms: self.debounce_ms,
            max_wait_ms: self.max_wait_ms,
            compact: self.compact,
        }
    }
}

/// How the store reads its file: `tokio::fs::read`, or a test's stand-in (the seam the TS tests got by spying on
/// `fs.readFile`).
pub(crate) type FileReader = Arc<
    dyn Fn(PathBuf) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<u8>>> + Send>> + Send + Sync,
>;

type Listener<T> = Arc<dyn Fn(&T) + Send + Sync>;

struct Schedule {
    /// When the pending write is due (None = no write scheduled).
    due: Option<tokio::time::Instant>,
    /// The debounce timer's task is alive: it sleeps until `due`, then writes (or sleeps on, when `due` moved).
    timer_running: bool,
    /// When the oldest unwritten change was made (None = nothing pending).
    dirty_since: Option<tokio::time::Instant>,
    loaded: bool,
}

struct Inner<T> {
    options: JsonStoreOptions<T>,
    data: RwLock<Arc<T>>,
    schedule: Mutex<Schedule>,
    /// Writes run one after the other, in the order they were asked for (TS: the write chain).
    write_chain: tokio::sync::Mutex<()>,
    listeners: Mutex<Vec<(u64, Listener<T>)>>,
    next_listener: AtomicU64,
    writes: AtomicU64,
    reader: FileReader,
}

/// A tiny persistent JSON document: load once, mutate in memory, debounced atomic writes (tmp file + rename).
/// A corrupt file is copied to `<file>.bak` (`.bak.1` ... when that exists already) and replaced by defaults.
///
/// PORT-NOTE: a cheap handle (clones share the one document), so the debounce timer's task can hold the store. The
/// data sits behind a lock: `get` returns a copy, `snapshot` the shared current value and `read` borrows it; a
/// mutator (`set`, `mutate`) runs with the lock held and must not call back into the same store. Listeners run
/// after the lock is released. The debounce timer needs a tokio runtime: a `set` outside one only marks the data
/// changed, and it is written by the next `flush`.
pub struct JsonStore<T> {
    inner: Arc<Inner<T>>,
}

impl<T> Clone for JsonStore<T> {
    fn clone(&self) -> Self {
        JsonStore {
            inner: self.inner.clone(),
        }
    }
}

/// `<path><suffix>` (a suffix appended to the whole file name, as TS's template strings did).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// `n.toLocaleString('en-US')` of a count: thousands separated by commas.
fn with_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl<T> JsonStore<T>
where
    T: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
{
    pub fn new(options: JsonStoreOptions<T>) -> Self {
        Self::with_reader(
            options,
            Arc::new(|file| Box::pin(async move { tokio::fs::read(file).await })),
        )
    }

    /// `new` with the file read through `reader` (tests: a file that is locked or unreadable).
    pub(crate) fn with_reader(options: JsonStoreOptions<T>, reader: FileReader) -> Self {
        let data = (options.defaults)();
        JsonStore {
            inner: Arc::new(Inner {
                options,
                data: RwLock::new(Arc::new(data)),
                schedule: Mutex::new(Schedule {
                    due: None,
                    timer_running: false,
                    dirty_since: None,
                    loaded: false,
                }),
                write_chain: tokio::sync::Mutex::new(()),
                listeners: Mutex::new(Vec::new()),
                next_listener: AtomicU64::new(0),
                writes: AtomicU64::new(0),
                reader,
            }),
        }
    }

    pub fn file(&self) -> &Path {
        &self.inner.options.file
    }

    pub async fn load(&self) -> anyhow::Result<T> {
        if self.inner.schedule.lock().loaded {
            return Ok(self.get());
        }
        let text = self.read_text().await?;
        self.inner.schedule.lock().loaded = true;
        if let Some(text) = text {
            match self.parse(&text) {
                Ok(normalized) => {
                    *self.inner.data.write() = Arc::new(normalized);
                    return Ok(self.get());
                }
                Err(err) => {
                    error!(
                        target: "store",
                        "Corrupt store {}: {err}; keeping a .bak and using defaults",
                        self.file().display()
                    );
                    let _ = self.back_up_corrupt(&text).await;
                }
            }
        }
        *self.inner.data.write() = Arc::new((self.inner.options.defaults)());
        Ok(self.get())
    }

    /// The file's text as a valid T, or why it is not one.
    fn parse(&self, text: &str) -> anyhow::Result<T> {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        // PORT-NOTE: JSON.parse takes half a surrogate pair (a text cut in the middle of an emoji, which JSON.stringify
        // wrote as "\ud83d"); serde_json refuses the whole file, which would replace a library of the TypeScript
        // version by an empty one over one character. No Rust string can hold one, so it is read as U+FFFD.
        let raw: Value = serde_json::from_str(text)
            .or_else(|err| serde_json::from_str(&without_lone_surrogates(text)).map_err(|_| err))?;
        match &self.inner.options.normalize {
            Some(normalize) => {
                normalize(raw).ok_or_else(|| anyhow::anyhow!("rejected by normalize()"))
            }
            // PORT-NOTE: TS took the parsed JSON as T unchecked; serde reads it, and what it cannot read is
            // corrupt.
            None => Ok(serde_json::from_value(raw)?),
        }
    }

    /// Copy the file as it is on disk to the first free backup name (`.bak`, `.bak.1`, ...), as for a corrupt file:
    /// for a store whose loader had to leave part of a readable file out.
    pub async fn back_up_file(&self) -> anyhow::Result<()> {
        match self.read_text().await? {
            Some(text) => self.back_up_corrupt(&text).await,
            None => Ok(()),
        }
    }

    /// Whether a backup of the file is there (`<file>.bak`).
    pub async fn has_backup(&self) -> bool {
        tokio::fs::try_exists(with_suffix(self.file(), ".bak"))
            .await
            .unwrap_or(false)
    }

    /// Copy the corrupt file to the first free backup name (`.bak`, `.bak.1`, ...), never over an earlier backup:
    /// the first one usually holds the most data (later ones are the defaults that replaced it, corrupted again). A
    /// file already backed up (it stays on disk until the next write, so every start sees it again) takes no
    /// further slot. Only when every slot is taken is the last one replaced.
    async fn back_up_corrupt(&self, text: &str) -> anyhow::Result<()> {
        let file = self.file();
        let names: Vec<PathBuf> = (0..MAX_BACKUPS)
            .map(|i| {
                if i == 0 {
                    with_suffix(file, ".bak")
                } else {
                    with_suffix(file, &format!(".bak.{i}"))
                }
            })
            .collect();
        for name in &names {
            // `copyFile(..., COPYFILE_EXCL)`: only into a name that does not exist yet.
            let created = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(name)
                .await;
            match created {
                Ok(mut target) => {
                    let copied = async {
                        let bytes = tokio::fs::read(file).await?;
                        target.write_all(&bytes).await?;
                        target.flush().await
                    }
                    .await;
                    if let Err(err) = copied {
                        drop(target);
                        let _ = tokio::fs::remove_file(name).await;
                        return Err(err.into());
                    }
                    return Ok(());
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    if let Ok(bytes) = tokio::fs::read(name).await {
                        if String::from_utf8_lossy(&bytes) == text {
                            return Ok(());
                        }
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
        if let Some(last) = names.last() {
            tokio::fs::copy(file, last).await?;
        }
        Ok(())
    }

    /// The file's text, or None only when it does not exist. A file that exists but cannot be read (locked by a
    /// backup or an antivirus scan) gets a few more tries and then fails: defaults here would overwrite it on the
    /// next write.
    async fn read_text(&self) -> anyhow::Result<Option<String>> {
        let file = self.file();
        let mut attempt = 1;
        loop {
            match (self.inner.reader)(file.to_path_buf()).await {
                // Node's 'utf8': bytes that are no UTF-8 read as U+FFFD.
                Ok(bytes) => return Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
                Err(err) if crate::util::fs::is_missing(&err) => return Ok(None),
                Err(err) => {
                    if attempt >= READ_ATTEMPTS {
                        return Err(anyhow::Error::new(err)
                            .context(format!("Could not read {}", file.display())));
                    }
                    warn!(target: "store", "Could not read {}: {err}; retrying", file.display());
                    tokio::time::sleep(Duration::from_millis(READ_RETRY_DELAY_MS)).await;
                }
            }
            attempt += 1;
        }
    }

    /// A copy of the document.
    pub fn get(&self) -> T {
        T::clone(&self.inner.data.read())
    }

    /// The document as it is now, shared (no copy; a later change does not show in it).
    pub fn snapshot(&self) -> Arc<T> {
        Arc::clone(&self.inner.data.read())
    }

    /// Look at the document without copying it. `f` must not call back into this store.
    pub fn read<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.inner.data.read())
    }

    /// Mutate in place and schedule a write. Returns a copy of the document; `mutate` does the same without one.
    pub fn set(&self, mutator: impl FnOnce(&mut T)) -> T {
        self.mutate(mutator);
        self.get()
    }

    /// `set` that returns what the mutator returned instead of a copy of the document (port helper, for the big
    /// stores).
    pub fn mutate<R>(&self, mutator: impl FnOnce(&mut T) -> R) -> R {
        let result = {
            let mut data = self.inner.data.write();
            mutator(Arc::make_mut(&mut data))
        };
        self.schedule_write();
        result
    }

    pub fn replace(&self, data: T) -> T {
        *self.inner.data.write() = Arc::new(data);
        self.schedule_write();
        self.get()
    }

    pub fn on_change(&self, listener: impl Fn(&T) + Send + Sync + 'static) -> Unsubscribe {
        let id = self.inner.next_listener.fetch_add(1, Ordering::Relaxed);
        self.inner.listeners.lock().push((id, Arc::new(listener)));
        let inner = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = inner.upgrade() {
                inner.listeners.lock().retain(|(other, _)| *other != id);
            }
        })
    }

    /// Write immediately (awaits any in-flight write). Never fails: a failed write is logged and reported.
    pub async fn flush(&self) {
        self.try_flush().await;
    }

    /// `flush()` for a caller that needs the outcome (the saves at closing): false when this write failed. Never
    /// fails.
    pub async fn try_flush(&self) -> bool {
        {
            let mut schedule = self.inner.schedule.lock();
            schedule.due = None;
            schedule.dirty_since = None;
        }
        let _turn = self.inner.write_chain.lock().await;
        match self.write_atomic().await {
            Ok(()) => true,
            Err(err) => {
                error!(target: "store", "write failed {} {err:#}", self.file().display());
                let sink = WRITE_ERROR_SINK.lock().clone();
                if let Some(sink) = sink {
                    // The sink must not break the store.
                    let _ = crate::main_process::catch_panic(|| sink(self.file(), &err));
                }
                false
            }
        }
    }

    fn schedule_write(&self) {
        let listeners: Vec<Listener<T>> = self
            .inner
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        if !listeners.is_empty() {
            let data = self.snapshot();
            for listener in listeners {
                if crate::main_process::catch_panic(|| listener(&data)).is_err() {
                    error!(target: "store", "store listener failed");
                }
            }
        }
        let debounce_ms = self.inner.options.debounce_ms.unwrap_or(250);
        let max_wait_ms = self
            .inner
            .options
            .max_wait_ms
            .unwrap_or(debounce_ms.saturating_mul(8));
        let mut schedule = self.inner.schedule.lock();
        // Without a runtime there is no timer to write later: the next flush writes.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let now = tokio::time::Instant::now();
        let dirty_since = *schedule.dirty_since.get_or_insert(now);
        // Trailing debounce, capped: a stream of sets closer together than `debounce_ms` still lands on disk every
        // `max_wait_ms`.
        let deadline = dirty_since + Duration::from_millis(max_wait_ms);
        let delay = Duration::from_millis(debounce_ms).min(deadline.saturating_duration_since(now));
        schedule.due = Some(now + delay);
        if !schedule.timer_running {
            schedule.timer_running = true;
            runtime.spawn(self.clone().run_timer());
        }
    }

    /// The debounce timer: sleeps until the write is due and writes; a `set` meanwhile moves `due` (never earlier),
    /// a flush clears it.
    ///
    /// PORT-NOTE: TS cleared and re-armed a timeout on every `set`. One task that re-reads `due` does the same
    /// without cancelling anything: cancelling a task whose time had come but which had not run yet (a coarse
    /// system timer wakes it together with the next `set`) would put the write off for ever.
    async fn run_timer(self) {
        loop {
            let due = {
                let mut schedule = self.inner.schedule.lock();
                match schedule.due {
                    Some(due) => due,
                    None => {
                        schedule.timer_running = false;
                        return;
                    }
                }
            };
            tokio::time::sleep_until(due).await;
            {
                let mut schedule = self.inner.schedule.lock();
                match schedule.due {
                    Some(due) if due <= tokio::time::Instant::now() => {
                        schedule.due = None;
                        schedule.timer_running = false;
                    }
                    Some(_) => continue,
                    None => {
                        schedule.timer_running = false;
                        return;
                    }
                }
            }
            self.flush().await;
            return;
        }
    }

    async fn write_atomic(&self) -> anyhow::Result<()> {
        let file = self.file();
        let n = self.inner.writes.fetch_add(1, Ordering::Relaxed) + 1;
        let started = std::time::Instant::now();
        // Traced: the first three writes of a file, every 50th, and any that took over 2 s (step by step, so a
        // write that never finishes shows where it stopped).
        let sink = WRITE_TRACE_SINK.lock().clone();
        let traced = sink.is_some() && (n <= 3 || n % 50 == 0);
        let trace = |text: &str| {
            if let Some(sink) = &sink {
                let line = format!(
                    "store write #{n} {}: {text} ({} ms)",
                    file.display(),
                    started.elapsed().as_millis()
                );
                // Never break a write.
                let _ = crate::main_process::catch_panic(|| sink(&line));
            }
        };
        if traced {
            trace("start");
        }
        if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = with_suffix(file, &format!(".{}.tmp", std::process::id()));
        let written: anyhow::Result<()> = async {
            // Scoped so the (up to 50 MB) text is freed while the rename waits.
            {
                // Under the read lock (no copy of the document): a `set` waits for the text, as it did in JS, where
                // serializing held the one thread.
                let text = {
                    let data = self.inner.data.read();
                    serialize(&**data, self.inner.options.compact.unwrap_or(false))
                }?;
                if traced {
                    trace(&format!(
                        "serialized {} chars",
                        with_thousands(text.encode_utf16().count())
                    ));
                }
                tokio::fs::write(&tmp, text).await?;
            }
            if traced {
                trace("temp file written");
            }
            tokio::fs::rename(&tmp, file).await?;
            Ok(())
        }
        .await;
        if let Err(err) = written {
            // A failed write or rename (a full disk, an antivirus lock) must not leave the temp file behind: one
            // per failed save piled up. The next write starts a new one anyway.
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err);
        }
        let ms = started.elapsed().as_millis();
        if traced || ms > 2000 {
            trace(if ms > 2000 { "saved (slow)" } else { "saved" });
        }
        Ok(())
    }
}

#[async_trait]
impl<T> FlushableStore for JsonStore<T>
where
    T: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
{
    async fn try_flush(&self) -> bool {
        JsonStore::try_flush(self).await
    }
}
