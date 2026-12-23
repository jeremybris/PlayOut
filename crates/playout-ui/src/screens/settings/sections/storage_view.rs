//! Settings › Storage's numbers: the games on this PC with their sizes, and the drive bar's totals.

use std::cmp::Ordering;
use std::collections::HashSet;

use playout_shared::recomp_play::recomp_in_place_of;
use playout_shared::types::{Game, StorageDrive};

use crate::lib::install_size::measured_size;
use crate::lib::library::display_title;
use crate::lib::platforms::locale_compare;

#[derive(Debug, Clone, PartialEq)]
pub struct StorageGame {
    pub game: Game,
    /// What it takes on disk; None when not known yet.
    pub bytes: Option<i64>,
    /// The store's figure stands in (the folder could not be measured): shown as "About …".
    pub estimate: bool,
    /// Where its files are (the measured folder or file, else its install folder or ROM), when known.
    pub path: Option<String>,
}

/// A game's files: the path its size was measured at, else its install folder, ROM or deleted ROM.
fn path_of(game: &Game) -> Option<String> {
    let measured = game.install_size.as_ref().and_then(|s| s.path.as_ref());
    let deleted_rom = || {
        let removed = game.rom_removed.as_ref()?;
        removed.install_size.as_ref()?.path.as_ref()
    };
    measured
        .or(game.install_dir.as_ref())
        .or(game.rom_path.as_ref())
        .or_else(deleted_rom)
        .cloned()
}

/// A game whose files are on this PC: installed here (not a paired host's), or played from its recompilation.
fn on_this_pc(game: &Game) -> bool {
    if game.remote.is_some() || game.id.starts_with("remote:") {
        return false;
    }
    game.installed || recomp_in_place_of(game).is_some()
}

/// The games on this PC, largest first (unknown sizes last, then by title): the size the user entered, else the one
/// measured here, else the store's figure as an estimate.
pub fn storage_games(games: &[Game]) -> Vec<StorageGame> {
    let mut list: Vec<StorageGame> = games
        .iter()
        .filter(|game| on_this_pc(game))
        .map(|game| {
            let entered = game.user.install_size.filter(|bytes| *bytes != 0);
            let measured = || {
                measured_size(game)
                    .map(|size| size.bytes)
                    .filter(|bytes| *bytes > 0)
            };
            let known = entered.or_else(measured);
            let store = game
                .metadata
                .storage
                .as_ref()
                .and_then(|storage| storage.bytes)
                .filter(|bytes| *bytes != 0);
            StorageGame {
                game: game.clone(),
                bytes: known.or(store),
                estimate: known.is_none() && store.is_some(),
                path: path_of(game),
            }
        })
        .collect();
    list.sort_by(|a, b| {
        let (a_bytes, b_bytes) = (a.bytes.unwrap_or(-1), b.bytes.unwrap_or(-1));
        b_bytes
            .cmp(&a_bytes)
            .then_with(|| locale_compare(&display_title(&a.game), &display_title(&b.game)))
    });
    list
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StorageTotals {
    /// The drives' size, free space, the games' sizes and everything else ("Other"), in bytes.
    pub total: i64,
    pub free: i64,
    pub games: i64,
    pub other: i64,
    /// The bar's parts, 0..1 of `total`.
    pub games_share: f64,
    pub other_share: f64,
}

/// The bar of all fixed drives together: "Other" is what is used but not by the games listed (size − free − games),
/// never scanned. Only games on those drives count (one on a USB or network drive is listed but outside the bar), a game
/// inside another one's folder (an extra entry for its launcher, say) counts once, and the games never count for more
/// than the used space (estimates can overshoot).
pub fn storage_totals(drives: &[StorageDrive], games: &[StorageGame]) -> StorageTotals {
    let total: i64 = drives.iter().map(|d| d.total_bytes).sum();
    let free = total.min(drives.iter().map(|d| d.free_bytes).sum());
    let used = total - free;
    let counted: i64 = counted_games(drives, games)
        .iter()
        .map(|g| g.bytes.unwrap_or(0))
        .sum();
    let game_bytes = used.min(counted);
    let other = (used - game_bytes).max(0);
    let share = |bytes: i64| {
        if total > 0 {
            bytes as f64 / total as f64
        } else {
            0.0
        }
    };
    StorageTotals {
        total,
        free,
        games: game_bytes,
        other,
        games_share: share(game_bytes),
        other_share: share(other),
    }
}

/// Lower-case, back-slashed, without a trailing slash: comparable paths.
fn norm(path: &str) -> String {
    path.replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// `path.slice(0, 2)`: the drive ("c:").
fn drive_of(path: &str) -> String {
    path.chars().take(2).collect()
}

/// The games the bar adds up: on one of the drives (a game whose place is unknown counts), and not inside a folder of
/// another counted game (outer folders first, so a launcher entry inside its game's folder is the one left out).
pub fn counted_games(drives: &[StorageDrive], games: &[StorageGame]) -> Vec<StorageGame> {
    let roots: HashSet<String> = drives
        .iter()
        .map(|d| drive_of(&d.root).to_lowercase())
        .collect();
    // Each game with its comparable path; None (an unknown place) sorts last.
    let mut by_path_length: Vec<(&StorageGame, Option<String>)> = games
        .iter()
        .map(|g| {
            let path = g.path.as_deref().filter(|path| !path.is_empty());
            (g, path.map(norm))
        })
        .filter(|(_, path)| {
            path.as_deref()
                .is_none_or(|path| roots.contains(&drive_of(path)))
        })
        .collect();
    let length = |path: &str| path.encode_utf16().count();
    by_path_length.sort_by(|(_, a), (_, b)| match (a, b) {
        (Some(a), Some(b)) => length(a).cmp(&length(b)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
    let mut kept: Vec<StorageGame> = Vec::new();
    let mut folders: Vec<String> = Vec::new();
    for (g, path) in by_path_length {
        let path = path.filter(|path| !path.is_empty());
        if let Some(path) = &path {
            let inside = |folder: &String| {
                path.strip_prefix(folder.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
            };
            if folders.iter().any(inside) {
                continue;
            }
        }
        kept.push(g.clone());
        folders.extend(path);
    }
    kept
}
