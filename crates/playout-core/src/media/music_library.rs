// The local music folder (docs/home-overlay.md, Media): every audio file under settings.music.folder, listed for
// the overlay's player and served through playout-music:// (music_protocol.rs).
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::{BoxFuture, FutureExt, Shared};
use icu_collator::CollatorBorrowed;
use parking_lot::Mutex;
use playout_shared::collation::numeric_base_collator;
use playout_shared::i18n::system_locale;
use playout_shared::overlay::MusicTrack;

use crate::util::paths::resolve;

/// Formats Chromium plays from a file, lower case without the dot.
pub const MUSIC_EXTENSIONS: [&str; 7] = ["mp3", "m4a", "aac", "flac", "ogg", "opus", "wav"];

/// How deep below the music folder the scan goes (artist/album/disc nests are 2-3 deep; 6 leaves room).
pub const MAX_DEPTH: usize = 6;
/// A cap so a folder pointed at a whole drive cannot stall the overlay or blow up the IPC payload.
pub const MAX_TRACKS: usize = 20_000;
/// The overlay asks on every open; a minute keeps that instant while still noticing new files soon.
pub const CACHE_MS: i64 = 60_000;

/// Node's `path.extname` of a file name or path: from the last dot of the last segment, `""` when there is none or
/// the segment starts with its only dot.
fn extname(file: &str) -> &str {
    let is_separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let base = match file.rfind(is_separator) {
        Some(at) => &file[at + 1..],
        None => file,
    };
    if base == ".." {
        return "";
    }
    match base.rfind('.') {
        None | Some(0) => "",
        Some(at) => &base[at..],
    }
}

/// The file's audio extension (lower case, no dot) when it is one PlayOut plays, else `None`.
pub fn music_extension(file: &str) -> Option<&'static str> {
    let ext = extname(file);
    let ext = ext.strip_prefix('.').unwrap_or(ext).to_lowercase();
    MUSIC_EXTENSIONS.iter().copied().find(|known| *known == ext)
}

/// `new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' })`: numbers by value, case and accents never
/// tell two names apart ("Røyksopp" sorts with the o's, but where the system's language has "ø" after "z").
static COLLATOR: LazyLock<CollatorBorrowed<'static>> =
    LazyLock::new(|| numeric_base_collator(Some(system_locale())));

/// JS `a < b ? -1 : a > b ? 1 : 0` on strings: by UTF-16 code unit.
fn compare_utf16(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Folder, then title, naturally ("2 x" before "10 x"); the path breaks ties so the order is stable.
pub fn compare_tracks(a: &MusicTrack, b: &MusicTrack) -> Ordering {
    COLLATOR
        .compare(&a.folder, &b.folder)
        .then_with(|| COLLATOR.compare(&a.title, &b.title))
        .then_with(|| compare_utf16(&a.path, &b.path))
}

/// A track for `rel` (relative path, forward slashes); `root_name` names files that sit in the folder itself.
pub fn track_for(rel: &str, root_name: &str) -> MusicTrack {
    let parts: Vec<&str> = rel.split('/').collect();
    let file = parts[parts.len() - 1];
    MusicTrack {
        path: rel.to_string(),
        title: file[..file.len() - extname(file).len()].to_string(),
        folder: if parts.len() > 1 {
            parts[parts.len() - 2].to_string()
        } else {
            root_name.to_string()
        },
    }
}

/// The limits of [`scan_music`]; `None` is [`MAX_DEPTH`] / [`MAX_TRACKS`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanMusicOptions {
    pub max_depth: Option<usize>,
    pub max_tracks: Option<usize>,
}

/// Scan without the cache. Breadth first, so when the cap is hit it is the deepest files that are missing. Links
/// and junctions are skipped (a junction is reported as a link on Windows), which also rules out loops.
/// Folders that cannot be read (System Volume Information…) are skipped. A missing folder gives no tracks.
pub async fn scan_music(folder: impl AsRef<Path>, limits: ScanMusicOptions) -> Vec<MusicTrack> {
    let folder = folder.as_ref().to_path_buf();
    // The walk is plain blocking file-system work: off the async threads. It never fails; a scan that could not
    // run at all gives no tracks.
    crate::main_process::spawn_blocking(move || scan_music_blocking(&folder, limits))
        .await
        .unwrap_or_default()
}

fn scan_music_blocking(folder: &Path, limits: ScanMusicOptions) -> Vec<MusicTrack> {
    let max_depth = limits.max_depth.unwrap_or(MAX_DEPTH);
    let max_tracks = limits.max_tracks.unwrap_or(MAX_TRACKS);
    let root = resolve(folder);
    let root_name = match root.file_name() {
        Some(name) if !name.is_empty() => name.to_string_lossy().into_owned(),
        _ => root.to_string_lossy().into_owned(),
    };
    let mut tracks: Vec<MusicTrack> = Vec::new();
    // Relative folders at this depth, forward slashes, '' = the root.
    let mut level: Vec<String> = vec![String::new()];
    let mut depth = 0;
    while depth <= max_depth && !level.is_empty() {
        let mut next: Vec<String> = Vec::new();
        for rel in &level {
            let dir = if rel.is_empty() {
                root.clone()
            } else {
                root.join(rel)
            };
            let Ok(reader) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<(String, std::fs::FileType)> = Vec::new();
            for entry in reader.flatten() {
                // The type as the folder lists it: a link is a link, never what it points at.
                if let Ok(file_type) = entry.file_type() {
                    entries.push((entry.file_name().to_string_lossy().into_owned(), file_type));
                }
            }
            // Sorted so the cap cuts the same files every time.
            entries.sort_by(|a, b| compare_utf16(&a.0, &b.0));
            for (name, file_type) in entries {
                if file_type.is_symlink() {
                    continue;
                }
                let child = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                if file_type.is_dir() {
                    next.push(child);
                } else if file_type.is_file() && music_extension(&name).is_some() {
                    tracks.push(track_for(&child, &root_name));
                    if tracks.len() >= max_tracks {
                        tracks.sort_by(compare_tracks);
                        return tracks;
                    }
                }
            }
        }
        level = next;
        depth += 1;
    }
    tracks.sort_by(compare_tracks);
    tracks
}

/// A folder's tracks, shared by everyone who asked for the same scan (what the TS `Promise<MusicTrack[]>` was):
/// awaiting it any number of times gives the same list.
pub type MusicScan = Shared<BoxFuture<'static, Arc<Vec<MusicTrack>>>>;

struct CacheEntry {
    at: i64,
    tracks: MusicScan,
}

static CACHE: LazyLock<Mutex<HashMap<String, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Windows paths are case-insensitive, so "D:\Music" and "d:\music\" share one entry.
fn cache_key(folder: &Path) -> String {
    let resolved = resolve(folder).to_string_lossy().into_owned();
    if cfg!(windows) {
        resolved.to_lowercase()
    } else {
        resolved
    }
}

/// The folder's tracks, cached per folder for CACHE_MS. A scan in flight is shared, so the overlay opening twice
/// does not walk the folder twice. `now` is for tests.
///
/// The scan starts at once and runs to its end whether or not anyone awaits it, as a JS promise does (outside a
/// tokio runtime, which only happens if a caller has none yet, it starts when first awaited).
///
/// PORT-NOTE: the TS also dropped the entry of a scan that failed; `scan_music` cannot fail here, so there is
/// nothing to drop.
pub fn list_music(folder: impl AsRef<Path>, now: Option<i64>) -> MusicScan {
    let now = now.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let key = cache_key(folder.as_ref());
    let mut cache = CACHE.lock();
    if let Some(hit) = cache.get(&key) {
        if now - hit.at < CACHE_MS {
            return hit.tracks.clone();
        }
    }
    let folder: PathBuf = folder.as_ref().to_path_buf();
    let scan = async move { Arc::new(scan_music(folder, ScanMusicOptions::default()).await) };
    let tracks: MusicScan = match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            let task = crate::main_process::spawn_awaited_on(&runtime, scan);
            async move { task.await.unwrap_or_default() }
                .boxed()
                .shared()
        }
        Err(_) => scan.boxed().shared(),
    };
    cache.insert(
        key,
        CacheEntry {
            at: now,
            tracks: tracks.clone(),
        },
    );
    tracks
}

/// Forget the cache: one folder (after the user picks it again) or all of them.
pub fn clear_music_cache(folder: Option<&str>) {
    match folder {
        None => CACHE.lock().clear(),
        Some(folder) => {
            CACHE.lock().remove(&cache_key(Path::new(folder)));
        }
    }
}
