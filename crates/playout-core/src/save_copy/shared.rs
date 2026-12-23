//! Small pieces both save copies in the Emulation folder use: the recompilations' (`recomp::service`, copies in
//! "Recompilations Saves") and the PC games' (`pc_saves::service`, copies in "PC Saves"). The copying itself
//! (three-way hashes, backups, all-or-nothing restores) is `recomp::cloud`, shared by both.
//!
//! Port of `src/main/save-copy/shared.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use crate::util::fs::is_missing_folder;
use crate::util::real_fs::{mkdir_sync, read_file_sync, write_file_sync};
use crate::util::text::js_trim;

/// The file in PlayOut's data folder holding this install's own id (machine_id_of).
pub const MACHINE_ID_FILE: &str = "save-copy-machine-id";

/// `/^[0-9a-f-]{16,64}$/i`
fn is_machine_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// This PlayOut install's own random id, made once and kept in `<userData>/save-copy-machine-id`: written into each
/// copy's meta.json so "this PC's own copy" never mistakes another PC with the same computer name for this one. Read
/// synchronously (a few bytes, once per service); when it cannot be stored, a fresh id serves this run.
pub fn machine_id_of(user_data: &Path) -> String {
    let file = user_data.join(MACHINE_ID_FILE);
    if let Ok(bytes) = read_file_sync(&file) {
        let text = String::from_utf8_lossy(&bytes);
        let id = js_trim(&text);
        if is_machine_id(id) {
            return id.to_string();
        }
    }
    // made below
    let id = uuid::Uuid::new_v4().to_string();
    // When this fails: this run only.
    if mkdir_sync(user_data).is_ok() {
        let _ = write_file_sync(&file, &id);
    }
    id
}

/// The last job in one key's queue: its number, and the signal it gives when it no longer holds the queue.
struct Tail {
    ticket: u64,
    /// `None` (or closed): the job is over. `Some`: it was given up while it still waited, and the job to wait for
    /// is this one.
    over: oneshot::Receiver<Option<Tail>>,
}

#[derive(Default)]
struct Locks {
    next_ticket: u64,
    tails: HashMap<String, Tail>,
}

/// A job's place in its key's queue. Dropping it (the job ended, failed, panicked or was cancelled) lets the next job
/// run, and forgets the key when no other job joined meanwhile. Dropped while it still waits, it hands the job it
/// waited for on to the next one, which must not run beside that job.
struct Turn {
    locks: Arc<Mutex<Locks>>,
    key: String,
    ticket: u64,
    /// The job before this one, until it is over.
    prev: Option<Tail>,
    over: Option<oneshot::Sender<Option<Tail>>>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut locks = self.locks.lock();
        // The job ahead that is still running or waiting, if any.
        let mut ahead = self.prev.take();
        while let Some(tail) = ahead.as_mut() {
            match tail.over.try_recv() {
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => ahead = None,
                Ok(before) => ahead = before,
            }
        }
        let is_last = locks
            .tails
            .get(&self.key)
            .is_some_and(|t| t.ticket == self.ticket);
        if !is_last {
            if let Some(over) = self.over.take() {
                let _ = over.send(ahead);
            }
        } else if let Some(ahead) = ahead {
            locks.tails.insert(std::mem::take(&mut self.key), ahead);
        } else {
            locks.tails.remove(&self.key);
        }
    }
}

/// Jobs run one at a time per key (one game's or recompilation's syncs never overlap); different keys run side by
/// side. A failed job does not stop the next one. Made by [`create_keyed_lock`].
#[derive(Clone, Default)]
pub struct KeyedLock {
    locks: Arc<Mutex<Locks>>,
}

impl KeyedLock {
    /// Runs `job` once every job that joined `key`'s queue before this call is over, and answers what it answers.
    ///
    /// As in the TypeScript, the place in the queue is taken when this is called, not when the answer is first
    /// awaited.
    // PORT-NOTE: a promise runs whether it is awaited or not; a Rust future only runs while it is polled. A returned
    // future that is dropped gives its turn up (the job never runs, the next one does); one that is kept without
    // being awaited holds the jobs behind it back, so await it (or spawn it) right away, as every caller does.
    pub fn with_lock<T, F, Fut>(&self, key: &str, job: F) -> impl Future<Output = T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let (sender, receiver) = oneshot::channel();
        let turn = {
            let mut locks = self.locks.lock();
            locks.next_ticket += 1;
            let ticket = locks.next_ticket;
            let prev = locks.tails.insert(
                key.to_string(),
                Tail {
                    ticket,
                    over: receiver,
                },
            );
            Turn {
                locks: Arc::clone(&self.locks),
                key: key.to_string(),
                ticket,
                prev,
                over: Some(sender),
            }
        };
        async move {
            let mut turn = turn;
            // `prev` stays in the turn while it is waited for: a turn dropped meanwhile hands it on.
            while let Some(prev) = turn.prev.as_mut() {
                let before = (&mut prev.over).await.ok().flatten();
                turn.prev = before;
            }
            job().await
        }
    }

    /// How many keys have a job running or waiting (for tests: a finished key is forgotten).
    #[cfg(test)]
    fn keys_held(&self) -> usize {
        self.locks.lock().tails.len()
    }
}

/// Jobs run one at a time per key (one game's or recompilation's syncs never overlap); different keys run side by
/// side. A failed job does not stop the next one.
pub fn create_keyed_lock() -> KeyedLock {
    KeyedLock::default()
}

/// A future answered within `ms`, else `fallback` (a disconnected network or USB drive can take long to answer).
async fn within<T>(work: impl Future<Output = T>, ms: u64, fallback: T) -> T {
    match tokio::time::timeout(Duration::from_millis(ms), work).await {
        Ok(value) => value,
        Err(_) => fallback,
    }
}

/// Whether Node calls this file error ENOENT.
// A network share that cannot be reached, or a file where the folder should be, is a folder that cannot be read, not
// one that is not there yet.
fn is_enoent(err: &io::Error) -> bool {
    is_missing_folder(err)
}

/// The folder names in `dir`, read once with a time limit: `Some(vec![])` when it does not exist yet, `None` when it
/// cannot be read (or not in time).
pub async fn folder_names_within(dir: &Path, ms: u64) -> Option<Vec<String>> {
    let dir = dir.to_path_buf();
    // The read goes on in its own thread when the time is up: a file call cannot be cancelled.
    let read = crate::main_process::spawn_blocking(move || -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            // As Dirent.isDirectory(): a link to a folder is not a folder.
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        Ok(names)
    });
    let read = async move {
        match read.await {
            Ok(Ok(names)) => Some(names),
            Ok(Err(err)) if is_enoent(&err) => Some(Vec::new()),
            _ => None,
        }
    };
    within(read, ms, None).await
}

/// Whether a file or folder is there, answered within `ms` (false when it takes longer).
pub async fn path_there_within(p: &Path, ms: u64) -> bool {
    let p = p.to_path_buf();
    let check = async move { tokio::fs::metadata(&p).await.is_ok() };
    within(check, ms, false).await
}

// PORT-NOTE: the TypeScript file has no test file; these cover the port's own seams.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn machine_id_is_made_once_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let user_data = tmp.path().join("data");
        let id = machine_id_of(&user_data);
        assert!(is_machine_id(&id));
        assert_eq!(
            std::fs::read_to_string(user_data.join(MACHINE_ID_FILE)).unwrap(),
            id
        );
        assert_eq!(machine_id_of(&user_data), id);
    }

    #[test]
    fn machine_id_file_that_is_not_an_id_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(MACHINE_ID_FILE), "not an id").unwrap();
        let id = machine_id_of(tmp.path());
        assert_ne!(id, "not an id");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(MACHINE_ID_FILE)).unwrap(),
            id
        );

        std::fs::write(tmp.path().join(MACHINE_ID_FILE), "  ABCDEF01-2345-6789\r\n").unwrap();
        assert_eq!(machine_id_of(tmp.path()), "ABCDEF01-2345-6789");
    }

    #[tokio::test(start_paused = true)]
    async fn keyed_lock_runs_one_job_per_key_at_a_time_in_order() {
        let lock = create_keyed_lock();
        let running = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::new()));
        let job = |n: u32, ms: u64| {
            let running = Arc::clone(&running);
            let order = Arc::clone(&order);
            move || async move {
                assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                order.lock().push(n);
                n
            }
        };
        let a = lock.with_lock("k", job(1, 30));
        let b = lock.with_lock("k", job(2, 10));
        let c = lock.with_lock("k", job(3, 1));
        // Awaited in another order than they were queued in.
        let (c, a, b) = tokio::join!(c, a, b);
        assert_eq!((a, b, c), (1, 2, 3));
        assert_eq!(*order.lock(), vec![1, 2, 3]);
        assert_eq!(lock.keys_held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn keyed_lock_keys_run_side_by_side_and_a_failed_job_does_not_stop_the_next() {
        let lock = create_keyed_lock();
        let start = tokio::time::Instant::now();
        let slow =
            |ms: u64| move || async move { tokio::time::sleep(Duration::from_millis(ms)).await };
        tokio::join!(lock.with_lock("a", slow(50)), lock.with_lock("b", slow(50)));
        assert_eq!(start.elapsed(), Duration::from_millis(50));

        let failed: anyhow::Result<()> =
            lock.with_lock("a", || async { anyhow::bail!("no") }).await;
        assert!(failed.is_err());
        assert_eq!(lock.with_lock("a", || async { 7 }).await, 7);

        // A job given up before it ran does not hold the next one back.
        let dropped = lock.with_lock("a", || async { 1 });
        let next = lock.with_lock("a", || async { 2 });
        drop(dropped);
        assert_eq!(next.await, 2);
        assert_eq!(lock.keys_held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn keyed_lock_a_job_given_up_while_it_waits_does_not_let_the_next_run_beside_the_first() {
        let lock = create_keyed_lock();
        let running = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::new()));
        let job = |n: u32| {
            let running = Arc::clone(&running);
            let order = Arc::clone(&order);
            move || async move {
                assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0);
                tokio::time::sleep(Duration::from_millis(50)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                order.lock().push(n);
            }
        };

        // Given up in the middle of the queue, after it started to wait.
        let first = lock.with_lock("k", job(1));
        let given_up = lock.with_lock("k", job(2));
        let last = lock.with_lock("k", job(3));
        let (_, gave_up, _) = tokio::join!(
            first,
            tokio::time::timeout(Duration::from_millis(10), given_up),
            last
        );
        assert!(gave_up.is_err());
        assert_eq!(*order.lock(), vec![1, 3]);
        assert_eq!(lock.keys_held(), 0);

        // Given up at the end of the queue: a job that joins later still waits for the first.
        let first = lock.with_lock("k", job(4));
        let given_up = [lock.with_lock("k", job(5)), lock.with_lock("k", job(6))];
        drop(given_up);
        let last = lock.with_lock("k", job(7));
        tokio::join!(last, first);
        assert_eq!(*order.lock(), vec![1, 3, 4, 7]);
        assert_eq!(lock.keys_held(), 0);

        // The same with no job after it: the key is forgotten once the first is over.
        let first = lock.with_lock("k", job(8));
        drop(lock.with_lock("k", job(9)));
        assert_eq!(lock.keys_held(), 1);
        first.await;
        assert_eq!(lock.keys_held(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_network_share_that_cannot_be_reached_is_not_a_missing_folder() {
        let enoent = |raw: i32| is_enoent(&io::Error::from_raw_os_error(raw));
        // File, path, drive not found; a name that is none.
        assert!([2, 3, 15, 123].into_iter().all(enoent));
        // Bad network path, bad share name, not a folder, access denied, device not ready.
        assert!(![53, 67, 267, 5, 21].into_iter().any(enoent));
    }

    #[tokio::test]
    async fn folder_names_and_path_there() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("one")).unwrap();
        std::fs::create_dir(tmp.path().join("two")).unwrap();
        std::fs::write(tmp.path().join("file.txt"), "x").unwrap();
        let mut names = folder_names_within(tmp.path(), 5000).await.unwrap();
        names.sort();
        assert_eq!(names, vec!["one".to_string(), "two".to_string()]);
        assert_eq!(
            folder_names_within(&tmp.path().join("missing"), 5000).await,
            Some(Vec::new())
        );
        // A file is not a folder that can be listed.
        assert_eq!(
            folder_names_within(&tmp.path().join("file.txt"), 5000).await,
            None
        );

        assert!(path_there_within(&tmp.path().join("file.txt"), 5000).await);
        assert!(path_there_within(&tmp.path().join("one"), 5000).await);
        assert!(!path_there_within(&tmp.path().join("missing"), 5000).await);
    }

    #[tokio::test(start_paused = true)]
    async fn within_answers_the_fallback_when_the_work_takes_too_long() {
        let slow = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            1
        };
        assert_eq!(within(slow, 10, 0).await, 0);
        assert_eq!(within(async { 1 }, 10, 0).await, 1);
    }
}
