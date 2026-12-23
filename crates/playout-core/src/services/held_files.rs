// "Delete the original disc image?" with a test run (recomp/service.rs): a Delete answer does not send the disc
// image (or the unpacked game folder) to the Recycle Bin at once. It is first moved aside, by a rename, into a hidden
// holding folder right beside it — <its folder>\.playout-held\<hold id>\<its name> — and PlayOut starts the
// recompilation to see whether it runs without it. Only then does it go to the Recycle Bin (the test passed or the
// player said Delete anyway), or back to where it was (Restore). A rename inside the file's own folder never crosses a
// volume, takes no extra space and is instant; nothing is ever moved outside the file's own folder.
//
// Every scan and walker skips the holding folder (is_held_dir_name): the ROM scanner, ROM transfers, Trim Games, the
// Emulation folder sync, Delete from this PC's folder checks.

use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::translate_vars;
use serde::{Deserialize, Serialize};

use crate::i18n::t_main;
use crate::util::fs::{error_code, rename_retry, RenameRetryOptions};
use crate::util::paths::{lexical_normalize, normalize_path, resolve};

/// The hidden holding folder's name (a dot name: every scan already passes it by; is_held_dir_name says so outright).
pub const HELD_DIR: &str = ".playout-held";

/// Whether a folder name is a holding folder (never scanned, listed, synced, converted or sent).
pub fn is_held_dir_name(name: &str) -> bool {
    name.to_lowercase() == HELD_DIR
}

/// One file (or folder) moved aside: where it was and where it waits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HeldEntry {
    pub original: String,
    pub held: String,
}

/// Hold ids are PlayOut's own (new_hold_id): letters, digits and dashes only, so a path is never built from anything
/// else.
pub fn valid_hold_id(id: &str) -> bool {
    // /^[a-z0-9-]{6,64}$/i
    (6..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `Number.prototype.toString(radix)` for an integer.
fn to_radix(value: i64, radix: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = value.unsigned_abs();
    if n == 0 {
        return "0".to_string();
    }
    let mut out: Vec<u8> = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % radix) as usize]);
        n /= radix;
    }
    if value < 0 {
        out.push(b'-');
    }
    out.reverse();
    String::from_utf8_lossy(&out).into_owned()
}

/// A new hold id: the time and a random part ("m3x9k2-4f7a1c"). `now` defaults to the current time (epoch
/// milliseconds), `random` to a uniform number in [0, 1).
pub fn new_hold_id(now: Option<i64>, random: Option<&dyn Fn() -> f64>) -> String {
    let now = now.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let r = match random {
        Some(random) => random(),
        None => rand::random::<f64>(),
    };
    let rand = (r * f64::from(0xff_ffff_u32)).floor() as i64;
    format!("{}-{:0>6}", to_radix(now, 36), to_radix(rand, 16))
}

/// Node's `path.dirname` of an already resolved path: a root is its own folder.
fn dirname(full: &Path) -> PathBuf {
    match full.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => full.to_path_buf(),
    }
}

/// Node's `path.basename`: the text after the last separator (trailing separators and, on Windows, a drive letter left
/// out), '' for a root. `Path::file_name` differs: it has no name for `x\..` or a share's root.
fn basename(path: &str) -> String {
    let is_separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let bytes = path.as_bytes();
    let rest = if cfg!(windows)
        && bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
    {
        &path[2..]
    } else {
        path
    };
    rest.trim_end_matches(is_separator)
        .rsplit(is_separator)
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Node's `path.isAbsolute`: on Windows a path that starts at a root (`C:\x`, `\x`, `\\server\share\x`), never a
/// drive-relative one (`C:x`).
fn is_absolute(path: &str) -> bool {
    Path::new(path).has_root()
}

/// Where `original` waits while held: <its folder>\.playout-held\<hold_id>\<its name>.
pub fn held_path_for(original: &str, hold_id: &str) -> String {
    let full = resolve(original);
    let name = basename(&full.to_string_lossy());
    // path.join normalizes what it joined (an empty name adds nothing).
    lexical_normalize(dirname(&full).join(HELD_DIR).join(hold_id).join(name))
        .to_string_lossy()
        .into_owned()
}

/// The folder a hold keeps its files in beside `original` (<its folder>\.playout-held\<hold_id>).
fn hold_dir_for(original: &str, hold_id: &str) -> PathBuf {
    lexical_normalize(dirname(&resolve(original)).join(HELD_DIR).join(hold_id))
}

/// Whether a stored entry is one PlayOut made for `hold_id`: an absolute original whose held path is exactly
/// held_path_for (a manifest edited by hand never makes PlayOut rename or trash anything else).
pub fn held_entry_valid(entry: &HeldEntry, hold_id: &str) -> bool {
    valid_hold_id(hold_id)
        && is_absolute(&entry.original)
        && !basename(&entry.original).is_empty()
        // Never a file already inside a holding folder (a hold of a hold).
        && !resolve(&entry.original)
            .to_string_lossy()
            .split(['\\', '/'])
            .any(is_held_dir_name)
        && normalize_path(&entry.held) == normalize_path(held_path_for(&entry.original, hold_id))
}

/// The file work without the Recycle Bin, injectable for tests (the TypeScript `Omit<HeldIo, 'trash'>`).
#[async_trait]
pub trait HeldFileIo: Send + Sync {
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()>;
    /// Create a folder and its parents.
    async fn mkdir(&self, dir: &Path) -> anyhow::Result<()>;
    /// Remove an empty folder (fails when it is not empty: never removes anything else).
    async fn rmdir(&self, dir: &Path) -> anyhow::Result<()>;
    /// Whether something (a file, folder or link) is at `path`.
    async fn exists(&self, path: &Path) -> bool;
}

/// The file work, injectable for tests.
#[async_trait]
pub trait HeldIo: HeldFileIo {
    /// Move to the Recycle Bin (the host's `trash_item`; never deletes for good).
    async fn trash(&self, path: &Path) -> anyhow::Result<()>;
}

/// The real file work of [`HeldFileIo`] (everything but the Recycle Bin, which the caller brings from the host).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DefaultHeldIo;

/// The TypeScript `defaultHeldIo`.
pub const DEFAULT_HELD_IO: DefaultHeldIo = DefaultHeldIo;

/// [`DEFAULT_HELD_IO`], for callers that want a value of their own.
pub fn default_held_io() -> DefaultHeldIo {
    DefaultHeldIo
}

#[async_trait]
impl HeldFileIo for DefaultHeldIo {
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        rename_retry(from, to, RenameRetryOptions::default()).await?;
        Ok(())
    }

    async fn mkdir(&self, dir: &Path) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(dir).await?;
        Ok(())
    }

    async fn rmdir(&self, dir: &Path) -> anyhow::Result<()> {
        tokio::fs::remove_dir(dir).await?;
        Ok(())
    }

    async fn exists(&self, path: &Path) -> bool {
        tokio::fs::symlink_metadata(path).await.is_ok()
    }
}

fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

/// Node's `err.code` of a failed file call, when the error is (or wraps) an `io::Error`.
fn code_of(err: &anyhow::Error) -> &'static str {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .map_or("", error_code)
}

/// Remove the hold's folders when empty (<dir>\.playout-held\<id>, then <dir>\.playout-held); never anything else.
// PORT-NOTE: TypeScript asked for `Pick<HeldIo, 'rmdir'>` only; the narrowest Rust seam is HeldFileIo.
pub async fn cleanup_hold_dirs(
    entries: &[HeldEntry],
    hold_id: &str,
    io: &(impl HeldFileIo + ?Sized),
) {
    let mut dirs: IndexMap<String, PathBuf> = IndexMap::new();
    for e in entries {
        let d = hold_dir_for(&e.original, hold_id);
        dirs.insert(normalize_path(&d), d);
    }
    for d in dirs.values() {
        let _ = io.rmdir(d).await;
        let _ = io.rmdir(&dirname(d)).await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveAsideResult {
    /// `{ ok: true }`
    Ok,
    /// `{ ok: false, message, stuck }`. `stuck`: entries that could not be put back after a failure (they are still
    /// held: keep the record).
    Failed {
        message: String,
        stuck: Vec<HeldEntry>,
    },
}

impl MoveAsideResult {
    /// The TypeScript `ok` field.
    pub fn ok(&self) -> bool {
        matches!(self, MoveAsideResult::Ok)
    }
}

/// One entry of move_aside: `Ok` when it now waits in its holding folder.
async fn move_one_aside(e: &HeldEntry, io: &(impl HeldFileIo + ?Sized)) -> anyhow::Result<()> {
    let held = Path::new(&e.held);
    if io.exists(held).await {
        anyhow::bail!("{} exists already", e.held);
    }
    io.mkdir(&dirname(held)).await?;
    io.rename(Path::new(&e.original), held).await?;
    Ok(())
}

/// Move every entry aside, in order. On a failure the ones moved go back (reverse order) and nothing is held; when one
/// of those cannot go back it is listed in `stuck` (still held, for the player to restore).
pub async fn move_aside(
    entries: &[HeldEntry],
    hold_id: &str,
    io: &(impl HeldFileIo + ?Sized),
) -> MoveAsideResult {
    let mut moved: Vec<&HeldEntry> = Vec::new();
    let mut failure: Option<String> = None;
    for e in entries {
        if !held_entry_valid(e, hold_id) {
            failure = Some(t_main(
                "mainDelete.held.cannotMoveAside",
                Some(&translate_vars! { "path" => e.original.clone() }),
            ));
            break;
        }
        match move_one_aside(e, io).await {
            Ok(()) => moved.push(e),
            Err(err) => {
                failure = Some(if code_of(&err) == "EXDEV" {
                    t_main(
                        "mainDelete.held.otherDrive",
                        Some(&translate_vars! { "file" => basename(&e.original) }),
                    )
                } else {
                    t_main(
                        "mainDelete.held.couldNotMoveAside",
                        Some(&translate_vars! {
                            "file" => basename(&e.original),
                            "error" => message(&err)
                        }),
                    )
                });
                break;
            }
        }
    }
    let Some(failure) = failure else {
        return MoveAsideResult::Ok;
    };
    let mut stuck: Vec<HeldEntry> = Vec::new();
    for e in moved.into_iter().rev() {
        if io
            .rename(Path::new(&e.held), Path::new(&e.original))
            .await
            .is_err()
        {
            stuck.push(e.clone());
        }
    }
    cleanup_hold_dirs(entries, hold_id, io).await;
    MoveAsideResult::Failed {
        message: failure,
        stuck,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutBackResult {
    pub ok: bool,
    pub message: String,
    /// Entries back at their original path (now or already).
    pub restored: Vec<HeldEntry>,
    /// Entries still held (a rename failed, or nothing was moved because of a conflict).
    pub left: Vec<HeldEntry>,
}

struct PutBackPlan<'a> {
    e: &'a HeldEntry,
    held: bool,
    there: bool,
}

/// One entry of put_back: `Ok` when it is back at its original path.
async fn put_one_back(e: &HeldEntry, io: &(impl HeldFileIo + ?Sized)) -> anyhow::Result<()> {
    let original = Path::new(&e.original);
    io.mkdir(&dirname(original)).await?;
    io.rename(Path::new(&e.held), original).await?;
    Ok(())
}

/// Put every entry back at its exact original path. Nothing is overwritten: when something is at an original path
/// while its file is still held, nothing moves and the message says which path is in the way. An entry already back
/// (or never moved) counts as restored; one found in neither place is reported as missing.
pub async fn put_back(
    entries: &[HeldEntry],
    hold_id: &str,
    io: &(impl HeldFileIo + ?Sized),
) -> PutBackResult {
    let mut plan: Vec<PutBackPlan<'_>> = Vec::new();
    for e in entries {
        if !held_entry_valid(e, hold_id) {
            return PutBackResult {
                ok: false,
                message: t_main(
                    "mainDelete.held.notMovedByPlayOut",
                    Some(&translate_vars! { "path" => e.original.clone() }),
                ),
                restored: Vec::new(),
                left: entries.to_vec(),
            };
        }
        let held = io.exists(Path::new(&e.held)).await;
        let there = io.exists(Path::new(&e.original)).await;
        plan.push(PutBackPlan { e, held, there });
    }
    if let Some(blocked) = plan.iter().find(|p| p.held && p.there) {
        return PutBackResult {
            ok: false,
            message: t_main(
                "mainDelete.held.blocked",
                Some(&translate_vars! { "path" => blocked.e.original.clone() }),
            ),
            restored: Vec::new(),
            left: entries.to_vec(),
        };
    }
    let mut restored: Vec<HeldEntry> = Vec::new();
    let mut left: Vec<HeldEntry> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut failure: Option<String> = None;
    // Back in the reverse order: the card's own file (moved last) first, then the sheets, then the files they list, so a
    // restore that stops part way never leaves a track that shows up as a game of its own at the next scan.
    for p in plan.iter().rev() {
        if !p.held {
            if p.there {
                restored.push(p.e.clone());
            } else {
                missing.push(basename(&p.e.original));
            }
            continue;
        }
        match put_one_back(p.e, io).await {
            Ok(()) => restored.push(p.e.clone()),
            Err(err) => {
                if failure.is_none() {
                    failure = Some(t_main(
                        "mainDelete.held.couldNotPutBack",
                        Some(&translate_vars! {
                            "file" => basename(&p.e.original),
                            "error" => message(&err)
                        }),
                    ));
                }
                left.push(p.e.clone());
            }
        }
    }
    if left.is_empty() {
        cleanup_hold_dirs(entries, hold_id, io).await;
    }
    if let Some(failure) = failure {
        return PutBackResult {
            ok: false,
            message: t_main(
                "mainDelete.held.stillAside",
                Some(&translate_vars! { "error" => failure }),
            ),
            restored,
            left,
        };
    }
    PutBackResult {
        ok: true,
        message: if missing.is_empty() {
            "Restored".to_string()
        } else {
            t_main(
                "mainDelete.held.restoredMissing",
                Some(&translate_vars! { "files" => missing.join(", ") }),
            )
        },
        restored,
        left,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashHeldResult {
    pub ok: bool,
    pub message: String,
    /// Entries still held (their move to the Recycle Bin failed).
    pub left: Vec<HeldEntry>,
}

/// Move the held entries to the Recycle Bin, in order (from where they wait: the hidden folder beside their original
/// place). An entry no longer held (put back by hand) is left alone. Stops at the first failure: the rest stay held.
pub async fn trash_held(
    entries: &[HeldEntry],
    hold_id: &str,
    io: &(impl HeldIo + ?Sized),
) -> TrashHeldResult {
    for (i, e) in entries.iter().enumerate() {
        if !held_entry_valid(e, hold_id) {
            return TrashHeldResult {
                ok: false,
                message: t_main(
                    "mainDelete.held.notMovedByPlayOutDelete",
                    Some(&translate_vars! { "path" => e.held.clone() }),
                ),
                left: entries[i..].to_vec(),
            };
        }
        let held = Path::new(&e.held);
        if !io.exists(held).await {
            continue;
        }
        if let Err(err) = io.trash(held).await {
            return TrashHeldResult {
                ok: false,
                message: t_main(
                    "mainDelete.held.recycleFailed",
                    Some(&translate_vars! {
                        "file" => basename(&e.original),
                        "error" => message(&err)
                    }),
                ),
                left: entries[i..].to_vec(),
            };
        }
    }
    cleanup_hold_dirs(entries, hold_id, io).await;
    TrashHeldResult {
        ok: true,
        message: t_main("mainDelete.held.moved", None),
        left: Vec::new(),
    }
}
