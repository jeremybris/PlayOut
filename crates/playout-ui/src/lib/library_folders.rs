// The Library header's folder button: the folders on this PC that hold the games a tab's Platform filter (systems and
// stores) pick (Filters > Platform: each system's folder in the ROMs folder; Filters > Platform below the line: the
// folders a store keeps its games in, like Steam's steamapps\common). Other filters do not count.

use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::translate_vars;
use playout_shared::types::{Game, SourceId};
use regex::Regex;

use super::platforms::locale_compare;
use crate::i18n::{t, tv};

/// The most folders one press opens (a manual-games filter can name many).
pub const MAX_FOLDERS: usize = 10;

const SLASHES: [char; 2] = ['\\', '/'];

/// Windows-style folder of a path (works on both slash kinds); '' for a bare name.
fn parent_of(path: &str) -> &str {
    let trimmed = path.trim_end_matches(SLASHES);
    match trimmed.rfind(SLASHES) {
        Some(cut) if cut > 0 => &trimmed[..cut],
        _ => "",
    }
}

/// Comparable form of a path (case and slashes).
fn key_of(path: &str) -> String {
    path.replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// The folder a game's files live in, at the level the user browses: a ROM's system folder (the ROMs folder's
/// `xbox360` for `xbox360\Halo\default.xex`), a store game's library folder (Steam's `common`, an Xbox game's
/// `XboxGames`). None for a game not on this PC, or in a protected Windows folder.
pub fn game_folder_of(game: &Game) -> Option<String> {
    static CONTENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[\\/]content[\\/]*$").expect("static regex"));
    static WINDOWS_APPS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[\\/]windowsapps([\\/]|$)").expect("static regex"));

    if game.remote.is_some() || game.id.starts_with("remote:") {
        return None;
    }
    if game.source == SourceId::Rom {
        let removed = || game.rom_removed.as_ref().map(|r| r.rom_path.as_str());
        let mut folder = game.rom_path.as_deref().or_else(removed)?;
        // A game installed in RPCS3's hard drive: dev_hdd0's game folder.
        let installed = game.extra.as_ref().and_then(|extra| extra.get("ps3Hdd"));
        if installed == Some(&serde_json::Value::Bool(true)) {
            let parent = parent_of(folder);
            return (!parent.is_empty()).then(|| parent.to_string());
        }
        // external_id is the path below the ROMs folder ("xbox360/Halo/default.xex"): its first part is the system's
        // folder.
        let depth = game
            .external_id
            .split(SLASHES)
            .filter(|part| !part.is_empty())
            .count();
        for _ in 1..depth {
            folder = parent_of(folder);
        }
        return (!folder.is_empty()).then(|| folder.to_string());
    }
    let install_dir = game
        .install_dir
        .as_deref()
        .filter(|dir| game.installed && !dir.is_empty())?;
    // An Xbox app game's folder is "<Game>\Content": its library is two levels up.
    let dir = if CONTENT.is_match(install_dir) {
        parent_of(install_dir)
    } else {
        install_dir
    };
    let library = parent_of(dir);
    (!library.is_empty() && !WINDOWS_APPS.is_match(library)).then(|| library.to_string())
}

/// What [`filter_folders`] answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterFolders {
    pub folders: Vec<String>,
    /// How many folders were left out.
    pub more: usize,
}

/// The folders to open for a tab's Platform / PC filters: those of the games `games` (the tab's games for just those
/// filters), the most games first, plus each picked system's folder in the ROMs folder (`roms_root`) when it has no
/// game yet. At most MAX_FOLDERS; `more` counts the ones left out.
pub fn filter_folders(
    games: &[Game],
    system_filters: &[String],
    roms_root: Option<&str>,
) -> FilterFolders {
    // By key_of: the folder as first written, and its number of games.
    let mut counts: IndexMap<String, (String, usize)> = IndexMap::new();
    for folder in games.iter().filter_map(game_folder_of) {
        counts.entry(key_of(&folder)).or_insert((folder, 0)).1 += 1;
    }
    if let Some(root) = roms_root.filter(|root| !root.is_empty()) {
        for system in system_filters {
            let folder = format!("{}\\{system}", root.trim_end_matches(SLASHES));
            counts.entry(key_of(&folder)).or_insert((folder, 0));
        }
    }
    let mut ordered: Vec<(String, usize)> = counts.into_values().collect();
    ordered.sort_by(|(path_a, games_a), (path_b, games_b)| {
        games_b
            .cmp(games_a)
            .then_with(|| locale_compare(path_a, path_b))
    });
    FilterFolders {
        more: ordered.len().saturating_sub(MAX_FOLDERS),
        folders: ordered
            .into_iter()
            .take(MAX_FOLDERS)
            .map(|(path, _)| path)
            .collect(),
    }
}

/// Whether `path` is `root` or a folder inside it (case and slashes ignored).
fn is_inside(root: &str, path: &str) -> bool {
    let (r, p) = (key_of(root), key_of(path));
    p == r || p.starts_with(&format!("{r}\\"))
}

/// The folder button's error when none of the folders it tried is there (`missing`, from the core): which ones, then
/// advice that fits them. ROM folders (inside the ROMs folder `roms_root`, or a ROM game's folder in `games`) move
/// with the Emulation folder; a store game's folder belongs to its store, which the Emulation folder has nothing to do
/// with.
pub fn missing_folders_message(
    missing: &[String],
    games: &[Game],
    roms_root: Option<&str>,
) -> String {
    let rom_folders: HashSet<String> = games
        .iter()
        .filter(|game| game.source == SourceId::Rom)
        .filter_map(game_folder_of)
        .map(|folder| key_of(&folder))
        .collect();
    let is_rom = |path: &String| -> bool {
        roms_root.is_some_and(|root| is_inside(root, path)) || rom_folders.contains(&key_of(path))
    };
    let path = missing.first().cloned().unwrap_or_default();
    let mut parts = vec![if missing.len() > 1 {
        tv(
            "lib.folders.notFoundMore",
            translate_vars! { "path" => path, "count" => missing.len() - 1 },
        )
    } else {
        tv("lib.folders.notFound", translate_vars! { "path" => path })
    }];
    if missing.iter().any(is_rom) {
        parts.push(t("lib.folders.movedRoms"));
    }
    if missing.iter().any(|path| !is_rom(path)) {
        parts.push(t("lib.folders.movedGames"));
    }
    parts.join(" ")
}
