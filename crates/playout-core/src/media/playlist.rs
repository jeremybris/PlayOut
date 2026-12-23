// Per-game playlists (game.user.playlist): paths relative to the music folder, forward slashes. Pure helpers; every
// function returns a new array. Paths are compared without case, since the folder lives on Windows.
use std::collections::{HashMap, HashSet};

use playout_shared::overlay::MusicTrack;

/// Forward slashes, no leading './' or '/', no empty segments.
pub fn normalize_track_path(p: &str) -> String {
    p.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn key(p: &str) -> String {
    normalize_track_path(p).to_lowercase()
}

/// Normalized, empty entries dropped, the first of each duplicate kept.
pub fn dedupe_playlist<S: AsRef<str>>(list: &[S]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        let p = normalize_track_path(raw.as_ref());
        let k = p.to_lowercase();
        if p.is_empty() || seen.contains(&k) {
            continue;
        }
        seen.insert(k);
        out.push(p);
    }
    out
}

/// Append a track (or insert it at `index`); a track already in the list stays where it is.
pub fn add_track<S: AsRef<str>>(list: &[S], track: &str, index: Option<i64>) -> Vec<String> {
    let mut clean = dedupe_playlist(list);
    let p = normalize_track_path(track);
    let lower = p.to_lowercase();
    if p.is_empty() || clean.iter().any(|x| x.to_lowercase() == lower) {
        return clean;
    }
    let at = match index {
        None => clean.len(),
        Some(index) => clamp(index, 0, clean.len()),
    };
    clean.insert(at, p);
    clean
}

pub fn remove_track<S: AsRef<str>>(list: &[S], track: &str) -> Vec<String> {
    let k = key(track);
    dedupe_playlist(list)
        .into_iter()
        .filter(|p| p.to_lowercase() != k)
        .collect()
}

/// Move a track to position `to` (clamped); unchanged when the track is not in the list.
pub fn move_track<S: AsRef<str>>(list: &[S], track: &str, to: i64) -> Vec<String> {
    let mut clean = dedupe_playlist(list);
    let k = key(track);
    let Some(from) = clean.iter().position(|p| p.to_lowercase() == k) else {
        return clean;
    };
    let item = clean.remove(from);
    let at = clamp(to, 0, clean.len());
    clean.insert(at, item);
    clean
}

/// Move a track one place up (-1) or down (+1): what the overlay's controller buttons do.
pub fn shift_track<S: AsRef<str>>(list: &[S], track: &str, delta: i64) -> Vec<String> {
    let k = key(track);
    match dedupe_playlist(list)
        .iter()
        .position(|p| p.to_lowercase() == k)
    {
        None => dedupe_playlist(list),
        Some(from) => move_track(list, track, (from as i64).saturating_add(delta)),
    }
}

/// Drop paths no longer in the library; the kept ones take the library's spelling (case).
pub fn prune_playlist<S: AsRef<str>>(list: &[S], tracks: &[MusicTrack]) -> Vec<String> {
    // Later tracks replace earlier ones of the same key, as `new Map(entries)` does.
    let by_key: HashMap<String, &str> = tracks
        .iter()
        .map(|t| (t.path.to_lowercase(), t.path.as_str()))
        .collect();
    let mut out: Vec<String> = Vec::new();
    for p in dedupe_playlist(list) {
        // An empty path is falsy in JS: never kept.
        match by_key.get(&p.to_lowercase()) {
            Some(hit) if !hit.is_empty() => out.push((*hit).to_string()),
            _ => {}
        }
    }
    out
}

/// The playlist's tracks in playlist order, skipping paths the library does not have.
pub fn playlist_tracks<S: AsRef<str>>(list: &[S], tracks: &[MusicTrack]) -> Vec<MusicTrack> {
    let by_key: HashMap<String, &MusicTrack> =
        tracks.iter().map(|t| (t.path.to_lowercase(), t)).collect();
    dedupe_playlist(list)
        .iter()
        .filter_map(|p| by_key.get(&p.to_lowercase()).map(|t| (*t).clone()))
        .collect()
}

/// True when two playlists hold the same paths in the same order (to skip saving an unchanged one).
pub fn same_playlist<A: AsRef<str>, B: AsRef<str>>(a: &[A], b: &[B]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.as_ref() == y.as_ref())
}

// PORT-NOTE: the TS clamp also truncated a fraction and sent NaN / Infinity to `hi`; positions are integers here, so
// only the clamping is left.
fn clamp(n: i64, lo: usize, hi: usize) -> usize {
    let lo = lo as i64;
    let hi = hi as i64;
    hi.min(lo.max(n)) as usize
}
