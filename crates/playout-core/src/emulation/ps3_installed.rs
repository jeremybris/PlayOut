//! The PS3 games installed in RPCS3's hard drive (Emulation\Updates and DLC\PS3\dev_hdd0\game), listed in the library
//! beside the ROM folder's games, as RPCS3's own game list does: every folder whose PARAM.SFO says it is a hard drive
//! game (category HG) and that holds the program to start (USRDIR\EBOOT.BIN). The other folders there are disc games'
//! updates, DLC and data (category GD): no games.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use futures::future::join_all;
use playout_shared::types::{Game, ScannedGame, SourceId, SystemDefinition};
use serde_json::Value;

use super::ps3_hdd::{active_ps3_hdd_dir, is_playout_copy, ps3_title_ids, PS3_HDD_AREA};
use super::rom_scanner::{is_hidden_name, rom_to_scanned_game, Candidate, Ps3Kind};
use super::sfo::{read_small, sfo_string, sfo_title};
use crate::util::fs::is_file;

/// The mark (`extra.ps3Hdd`) of a library game installed in RPCS3's hard drive: its files are not in the ROM folder.
pub const PS3_HDD_EXTRA: &str = "ps3Hdd";

/// The category a PARAM.SFO gives a hard drive game.
const HDD_GAME: &str = "HG";

/// A game installed in RPCS3's hard drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPs3Game {
    /// Its folder's name in dev_hdd0\game (NPUA80088).
    pub folder: String,
    pub path: PathBuf,
    pub title: String,
}

/// Whether a library game is one installed in RPCS3's hard drive.
pub fn is_installed_ps3_game(game: &Game) -> bool {
    game.source == SourceId::Rom
        && game
            .extra
            .as_ref()
            .and_then(|extra| extra.get(PS3_HDD_EXTRA))
            == Some(&Value::Bool(true))
}

/// dev_hdd0\game of a PS3 hard drive folder (active_ps3_hdd_dir).
pub fn ps3_game_dir(hdd_dir: impl AsRef<Path>) -> PathBuf {
    hdd_dir.as_ref().join("dev_hdd0").join("game")
}

/// The game installed in this folder of dev_hdd0\game; None when it holds none.
pub async fn installed_ps3_game_at(path: &Path) -> Option<InstalledPs3Game> {
    let folder = path.file_name()?.to_string_lossy().into_owned();
    // RPCS3's and PlayOut's own folders: work in progress, set aside.
    if is_hidden_name(&folder) || is_playout_copy(&folder) {
        return None;
    }
    let sfo = read_small(path.join("PARAM.SFO"), 64 * 1024).await?;
    if sfo_string(&sfo, "CATEGORY").as_deref() != Some(HDD_GAME)
        || !is_file(path.join("USRDIR").join("EBOOT.BIN")).await
    {
        return None;
    }
    let title = sfo_title(&sfo).unwrap_or_else(|| folder.clone());
    Some(InstalledPs3Game {
        folder,
        path: path.to_path_buf(),
        title,
    })
}

/// The games installed in `hdd_dir` (active_ps3_hdd_dir), by folder name. Fails when dev_hdd0\game is there but cannot
/// be listed.
pub async fn installed_ps3_games(hdd_dir: &Path) -> std::io::Result<Vec<InstalledPs3Game>> {
    let dir = ps3_game_dir(hdd_dir);
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut games = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        games.extend(installed_ps3_game_at(&entry.path()).await);
    }
    games.sort_by(|a, b| a.folder.cmp(&b.folder));
    Ok(games)
}

/// Where the games installed in the PS3 hard drive of an Emulation folder are now.
pub async fn installed_ps3_paths(emulation_dir: &Path) -> Vec<PathBuf> {
    let hdd = active_ps3_hdd_dir(emulation_dir).await;
    let games = installed_ps3_games(&hdd).await.unwrap_or_default();
    games.into_iter().map(|game| game.path).collect()
}

/// Its external id: the name its folder has in a host's download list. It does not depend on where the hard drive is,
/// so a game stays the same one when the Emulation folder moves, and on every PC.
pub fn installed_ps3_external_id(folder: &str) -> String {
    format!("{PS3_HDD_AREA}/dev_hdd0/game/{folder}")
}

/// The folder in dev_hdd0\game that an installed game's external id names; None for any other id.
pub fn installed_ps3_folder(external_id: &str) -> Option<&str> {
    let area = installed_ps3_external_id("");
    let folder = external_id.get(area.len()..)?;
    let own = external_id[..area.len()].eq_ignore_ascii_case(&area);
    (own && !folder.is_empty() && !folder.contains(['/', '\\'])).then_some(folder)
}

/// The library's game that stands for an installed game the scan left out (scan_installed_ps3_games), by its external id:
/// a .ps3 file, a shortcut or a folder of the ROM folder with its serial. None when that game is not installed.
pub async fn game_standing_for(external_id: &str, hdd_dir: &Path, games: &[Game]) -> Option<Game> {
    let path = ps3_game_dir(hdd_dir).join(installed_ps3_folder(external_id)?);
    installed_ps3_game_at(&path).await?;
    let ids = ps3_title_ids(&path, None).await;
    for game in games {
        if game.source != SourceId::Rom
            || game.platform_id != "ps3"
            || game.remote.is_some()
            || !game.installed
        {
            continue;
        }
        let Some(rom_path) = game.rom_path.as_deref().filter(|p| !p.is_empty()) else {
            continue;
        };
        if ps3_title_ids(rom_path, None)
            .await
            .iter()
            .any(|id| ids.contains(id))
        {
            return Some(game.clone());
        }
    }
    None
}

fn to_scanned_game(system: &SystemDefinition, game: &InstalledPs3Game) -> ScannedGame {
    let candidate = Candidate {
        path: game.path.clone(),
        name: game.folder.clone(),
        is_directory: true,
        ps3_kind: Some(Ps3Kind::Psn),
        plain_folder: true,
        ..Candidate::default()
    };
    let parent = game.path.parent().unwrap_or(&game.path);
    let mut scanned = rom_to_scanned_game(system, parent, &candidate);
    scanned.external_id = installed_ps3_external_id(&game.folder);
    scanned.title = game.title.clone();
    if let Some(extra) = scanned.extra.as_mut() {
        extra.insert(PS3_HDD_EXTRA.to_string(), Value::Bool(true));
    }
    scanned
}

/// What the ROM folder's PS3 games already stand for: installed games' folders (a folder linked into roms\ps3), and the
/// serials that .ps3 files and RPCS3 shortcuts start and that PSN games kept as a folder there have (what RPCS3
/// installed under such a serial is the game's update, which may look like a whole game).
async fn listed_already(roms: &[ScannedGame]) -> (HashSet<PathBuf>, HashSet<String>) {
    let mut folders = HashSet::new();
    let mut serials = HashSet::new();
    for rom in roms.iter().filter(|rom| rom.platform_id == "ps3") {
        let Some(path) = rom.rom_path.as_deref().map(Path::new) else {
            continue;
        };
        let ext = path
            .extension()
            .map(|ext| ext.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let has_the_serial = if tokio::fs::metadata(path).await.is_ok_and(|st| st.is_dir()) {
            if let Ok(real) = tokio::fs::canonicalize(path).await {
                folders.insert(real);
            }
            let kind = rom.extra.as_ref().and_then(|extra| extra.get("ps3Kind"));
            let psn = kind.and_then(Value::as_str) == Some(Ps3Kind::Psn.as_str());
            // ES-DE's Game Serial layout as a folder: Game.ps3\Game.ps3 holds the serial.
            psn || match path.file_name() {
                Some(name) => ext == "ps3" && is_file(path.join(name)).await,
                None => false,
            }
        } else {
            ext == "ps3" || ext == "lnk"
        };
        if has_the_serial {
            serials.extend(ps3_title_ids(path, None).await);
        }
    }
    (folders, serials)
}

/// The games installed in `hdd_dir` as the library lists them, without those a game of the ROM folder (`roms`) stands
/// for already.
pub async fn scan_installed_ps3_games(
    system: &SystemDefinition,
    hdd_dir: &Path,
    roms: &[ScannedGame],
) -> std::io::Result<Vec<ScannedGame>> {
    let installed = installed_ps3_games(hdd_dir).await?;
    if installed.is_empty() {
        return Ok(Vec::new());
    }
    let (folders, serials) = listed_already(roms).await;
    let mut out = Vec::new();
    for game in &installed {
        let real = tokio::fs::canonicalize(&game.path).await;
        if real.is_ok_and(|real| folders.contains(&real)) {
            continue;
        }
        if !serials.is_empty()
            && ps3_title_ids(&game.path, None)
                .await
                .iter()
                .any(|id| serials.contains(id))
        {
            continue;
        }
        out.push(to_scanned_game(system, game));
    }
    Ok(out)
}

/// The library's installed PS3 games whose folder cannot be read right now (access denied, a drive failing): a scan that
/// did not find them says nothing about them, so their cards stay.
pub async fn unreadable_installed_ps3_games(games: &[Game]) -> HashSet<String> {
    let unreadable = games.iter().map(|game| async move {
        if !game.installed || !is_installed_ps3_game(game) {
            return None;
        }
        let path = Path::new(game.rom_path.as_deref().filter(|p| !p.is_empty())?);
        let sfo = tokio::fs::read(path.join("PARAM.SFO")).await;
        sfo.is_err_and(|err| err.kind() != ErrorKind::NotFound)
            .then(|| game.id.clone())
    });
    join_all(unreadable).await.into_iter().flatten().collect()
}

/// Whether `path` is an installed game's own folder in `hdd_dir`, and a real one: the only thing of RPCS3's hard drive
/// that deleting the game may take. A linked folder's files belong somewhere else.
pub async fn is_own_installed_folder(hdd_dir: &Path, path: &Path) -> bool {
    let real_folder = tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|st| st.is_dir() && !st.file_type().is_symlink());
    let Some(parent) = path.parent().filter(|_| real_folder) else {
        return false;
    };
    same_folder(parent, &ps3_game_dir(hdd_dir)).await && installed_ps3_game_at(path).await.is_some()
}

/// Whether two paths lead to one folder that is there.
pub async fn same_folder(a: &Path, b: &Path) -> bool {
    match (
        tokio::fs::canonicalize(a).await,
        tokio::fs::canonicalize(b).await,
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
