// Setup programs that take the game as an unpacked folder (Recompilations, ARCHITECTURE.md §4.14). Some
// recompilations ship a setup program that reads the retail disc image itself and refuses anything but the exact
// retail dump (by checksum) — a trimmed XISO, as Trim Games makes, is refused. The same setups skip the image when
// the game is already unpacked in the folder they install to. So before such a setup runs, PlayOut unpacks the
// player's own image of the game there with its Xbox helper (`extract`: verified file by file, written under a
// `.playout-partial` name and renamed last, so the setup never sees a half-unpacked folder).

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::Game;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::convert::xbox_helper::{
    helper_present, parse_helper_line, spawn_helper, HelperLine, HelperOnLine, HelperRun,
};
use crate::emulation::rom_scanner::rom_game_folder;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::paths::{is_inside, resolve};
use crate::util::real_fs::{rm, RmOptions};

/// A setup program that installs from the game unpacked in a folder of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpackedGameSetup {
    /// The recompilation's entry id (compared without regard to case).
    pub recomp_id: String,
    /// The game, in the words shown to the player.
    pub game: String,
    /// The library platform whose disc images hold the game (only ever 'xbox360').
    pub platform: String,
    /// The folder the setup reads the unpacked game from, below the user's home folder.
    pub home_relative: Vec<String>,
    /// The file the setup looks for in that folder to know the game is there.
    pub marker: String,
    /// Known SHA-256 of the marker by release, for the log only (the helper already verifies its output).
    pub known_marker_sha256: Option<IndexMap<String, String>>,
}

pub static UNPACKED_GAME_SETUPS: LazyLock<Vec<UnpackedGameSetup>> = LazyLock::new(|| {
    vec![
        // Xerenge (Burnout Revenge): its installer extracts the retail redump images only (two SHA-256s), and skips
        // the image when <install>/game/default.xex exists. Install folder: %USERPROFILE%\Games\Burnout Revenge.
        UnpackedGameSetup {
            recomp_id: "github:shipa-2/xerenge".to_string(),
            game: "Burnout Revenge".to_string(),
            platform: "xbox360".to_string(),
            home_relative: vec![
                "Games".to_string(),
                "Burnout Revenge".to_string(),
                "game".to_string(),
            ],
            marker: "default.xex".to_string(),
            known_marker_sha256: Some(IndexMap::from([(
                "USA".to_string(),
                "5258c75d9ae649ed4fb71d4e2fe8808545db16092cfe764ea1a2504f5aae2e2d".to_string(),
            )])),
        },
    ]
});

/// The table's row for a recompilation, or None (`table`: UNPACKED_GAME_SETUPS when not given).
pub fn unpacked_setup_for<'a>(
    recomp_id: &str,
    table: Option<&'a [UnpackedGameSetup]>,
) -> Option<&'a UnpackedGameSetup> {
    let table: &'a [UnpackedGameSetup] = match table {
        Some(table) => table,
        None => UNPACKED_GAME_SETUPS.as_slice(),
    };
    let id = recomp_id.to_lowercase();
    table.iter().find(|s| {
        let want = s.recomp_id.to_lowercase();
        id == want || id.starts_with(&format!("{want}#"))
    })
}

pub fn setup_game_folder(setup: &UnpackedGameSetup, home: impl AsRef<Path>) -> PathBuf {
    let mut folder = home.as_ref().to_path_buf();
    for part in &setup.home_relative {
        folder.push(part);
    }
    folder
}

async fn is_file(path: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(path.as_ref())
        .await
        .map(|s| s.is_file())
        .unwrap_or(false)
}

/// The game is already unpacked where the setup looks.
pub async fn marker_present(setup: &UnpackedGameSetup, home: impl AsRef<Path>) -> bool {
    is_file(setup_game_folder(setup, home).join(&setup.marker)).await
}

/// The game's ROM path, when it has one (`!!game.romPath`).
fn rom_path_of(game: &Game) -> Option<&str> {
    game.rom_path.as_deref().filter(|p| !p.is_empty())
}

/// A library game that is a disc image of `platform` on this PC.
fn is_image_of(game: &Game, platform: &str) -> bool {
    game.remote.is_none()
        && rom_path_of(game).is_some()
        && game.source.as_str() == "rom"
        && (game.platform_id == platform
            || game
                .id
                .to_lowercase()
                .starts_with(&format!("rom:{platform}:")))
}

/// The image to unpack: the game being launched when it is an image of the setup's platform, else a library game of
/// that platform matched to the recompilation (`belongs`). The first one whose file exists; for a game that is an
/// extracted game folder (an Xbox 360 game's default.xex), that folder (copy_folder takes it).
pub async fn find_setup_image(
    setup: &UnpackedGameSetup,
    launched: &Game,
    games: &[Game],
    belongs: impl Fn(&Game) -> bool,
) -> Option<String> {
    let mut candidates: Vec<&Game> = Vec::new();
    if is_image_of(launched, &setup.platform) {
        candidates.push(launched);
    }
    for g in games {
        if g.id != launched.id && is_image_of(g, &setup.platform) && belongs(g) {
            candidates.push(g);
        }
    }
    for g in candidates {
        let Some(rom_path) = rom_path_of(g) else {
            continue;
        };
        match rom_game_folder(rom_path, g) {
            Some(folder) => {
                if is_file(rom_path).await {
                    return Some(folder);
                }
            }
            None => {
                if is_file(rom_path).await {
                    return Some(rom_path.to_string());
                }
            }
        }
    }
    None
}

/// Told the progress of an unpacking, 0-100.
pub type OnPercent = Arc<dyn Fn(f64) + Send + Sync>;

/// Unpack `image` into `out_dir` (absent or empty); `on_percent` 0-100. Fails with the reason in plain words.
pub type ExtractImage = Arc<
    dyn Fn(String, PathBuf, OnPercent, CancellationToken) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

const RM_TREE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// `outDir + '.playout-partial'`.
fn partial_of(out_dir: &Path) -> PathBuf {
    let mut partial = out_dir.as_os_str().to_os_string();
    partial.push(".playout-partial");
    PathBuf::from(partial)
}

/// A link like `from`, at `to` (Node's `cp` keeps links as links, a relative target made absolute so that it still
/// leads to the same place).
fn copy_link(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut target = std::fs::read_link(from)?;
    if !target.is_absolute() {
        target = resolve(from.parent().unwrap_or(from).join(target));
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, to)
    }
    #[cfg(windows)]
    {
        if std::fs::metadata(from).map(|m| m.is_dir()).unwrap_or(false) {
            std::os::windows::fs::symlink_dir(&target, to)
        } else {
            std::os::windows::fs::symlink_file(&target, to)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, to);
        Err(std::io::Error::other("links cannot be copied here"))
    }
}

/// `fs.cp(from, to, { recursive: true, errorOnExist: false, force: false })`: folders are merged, a file already
/// there is kept. As Node's, refuses a folder whose copy would lie inside it (it would be copied without end).
fn copy_all(from: &Path, to: &Path) -> std::io::Result<()> {
    let (src, dest) = (resolve(from), resolve(to));
    let inside = dest.starts_with(&src) || (cfg!(windows) && is_inside(&src, &dest));
    if inside && std::fs::symlink_metadata(from)?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Invalid src or dest: cp returned EINVAL (cannot copy {} to a subdirectory of self {}) {}",
                from.display(),
                to.display(),
                to.display()
            ),
        ));
    }
    copy_tree(from, to)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        if std::fs::symlink_metadata(to).is_ok() {
            return Ok(());
        }
        return copy_link(from, to);
    }
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        // The folder's own mode, once it is filled (a read-only folder could not be written into).
        #[cfg(unix)]
        std::fs::set_permissions(to, meta.permissions())?;
        return Ok(());
    }
    if !meta.is_file() {
        // A pipe or a socket: Node's `cp` refuses them too (reading a pipe would wait without end).
        return Err(std::io::Error::other(format!(
            "cannot copy {}: neither a file nor a folder",
            from.display()
        )));
    }
    if std::fs::symlink_metadata(to).is_ok() {
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to).map(|_| ())
}

/// An already extracted game (a game folder in the library): copied to where the setup looks, the folder kept.
/// An [`ExtractImage`] (`Arc::new(copy_folder)`).
pub fn copy_folder(
    folder: String,
    out_dir: PathBuf,
    on_percent: OnPercent,
    signal: CancellationToken,
) -> BoxFuture<'static, anyhow::Result<()>> {
    async move {
        if signal.is_cancelled() {
            return Err(anyhow!("stopped"));
        }
        // Like the helper: into `<outDir>.playout-partial`, renamed only when whole (a failed copy leaves nothing
        // behind).
        let partial = partial_of(&out_dir);
        rm(&partial, RM_TREE).await?;
        let copied: anyhow::Result<()> = async {
            let from = PathBuf::from(&folder);
            let to = partial.clone();
            crate::main_process::spawn_blocking(move || copy_all(&from, &to)).await??;
            if signal.is_cancelled() {
                return Err(anyhow!("stopped"));
            }
            rm(&out_dir, RM_TREE).await?;
            tokio::fs::rename(&partial, &out_dir).await?;
            Ok(())
        }
        .await;
        if let Err(err) = copied {
            let _ = rm(&partial, RM_TREE).await;
            return Err(err);
        }
        on_percent(100.0);
        Ok(())
    }
    .boxed()
}

/// Whether `path` is a folder (find_setup_image gave an extracted game folder).
pub async fn is_folder(path: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(path.as_ref())
        .await
        .map(|s| s.is_dir())
        .unwrap_or(false)
}

/// The Xbox helper's `extract` (it writes `<outDir>.playout-partial`, verifies it, then renames it to `outDir`).
/// `run`: spawn_helper when not given.
pub fn helper_extractor(helper_exe: impl Into<PathBuf>, run: Option<HelperRun>) -> ExtractImage {
    let helper_exe: PathBuf = helper_exe.into();
    let run: HelperRun = run.unwrap_or_else(|| Arc::new(spawn_helper));
    Arc::new(move |image, out_dir, on_percent, signal| {
        let helper_exe = helper_exe.clone();
        let run = run.clone();
        async move {
            if !helper_present(&helper_exe).await {
                return Err(anyhow!(t_main("mainRecomp.setup.helperMissing", None)));
            }
            let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let on_line: HelperOnLine = {
                let failure = failure.clone();
                Arc::new(move |line: &str| match parse_helper_line(line) {
                    Some(HelperLine::Progress {
                        percent, overall, ..
                    }) => on_percent(overall.unwrap_or(percent)),
                    Some(HelperLine::Error { message, .. }) => *failure.lock() = Some(message),
                    _ => {}
                })
            };
            let code = run(
                helper_exe,
                vec![
                    "extract".to_string(),
                    image,
                    out_dir.to_string_lossy().into_owned(),
                ],
                on_line,
                signal,
            )
            .await?;
            if code != 0 {
                let failure = failure.lock().take();
                return Err(anyhow!(failure.unwrap_or_else(|| t_main(
                    "mainRecomp.setup.helperStopped",
                    Some(&translate_vars! { "code" => f64::from(code) })
                ))));
            }
            Ok(())
        }
        .boxed()
    })
}

async fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

#[derive(Clone)]
pub struct UnpackDeps {
    pub home: PathBuf,
    pub extract: ExtractImage,
    pub log: Logger,
    pub on_percent: Option<OnPercent>,
    pub signal: Option<CancellationToken>,
}

/// What `unpack_setup_game` answers (`{ ok: true; folder } | { ok: false; message }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnpackResult {
    Ok { folder: PathBuf },
    Failed { message: String },
}

impl UnpackResult {
    /// `result.ok`.
    pub fn ok(&self) -> bool {
        matches!(self, UnpackResult::Ok { .. })
    }

    /// The folder the game was unpacked into.
    pub fn folder(&self) -> Option<&Path> {
        match self {
            UnpackResult::Ok { folder } => Some(folder),
            UnpackResult::Failed { .. } => None,
        }
    }

    /// Why it was not unpacked.
    pub fn message(&self) -> Option<&str> {
        match self {
            UnpackResult::Ok { .. } => None,
            UnpackResult::Failed { message } => Some(message),
        }
    }
}

/// How many entries the folder holds; None when it cannot be listed (`fs.readdir(folder).catch(() => null)`).
async fn entry_count(folder: &Path) -> Option<usize> {
    let mut entries = tokio::fs::read_dir(folder).await.ok()?;
    let mut count = 0;
    loop {
        match entries.next_entry().await {
            Ok(Some(_)) => count += 1,
            Ok(None) => return Some(count),
            Err(_) => return None,
        }
    }
}

/// Unpack the player's image of the game into the folder the setup reads. Never touches a folder that already holds
/// files; a folder unpacked without the marker (not this game's disc) is removed again.
pub async fn unpack_setup_game(
    setup: &UnpackedGameSetup,
    image: &str,
    deps: UnpackDeps,
) -> UnpackResult {
    let folder = setup_game_folder(setup, &deps.home);
    let folder_text = folder.to_string_lossy().into_owned();
    let fail = |why: String| UnpackResult::Failed {
        message: t_main(
            "mainRecomp.setup.couldNotUnpack",
            Some(&translate_vars! { "game" => &setup.game, "why" => why }),
        ),
    };
    if entry_count(&folder).await.is_some_and(|count| count > 0) {
        return fail(t_main(
            "mainRecomp.setup.folderHasFiles",
            Some(&translate_vars! { "folder" => &folder_text, "marker" => &setup.marker }),
        ));
    }
    let unpacked: anyhow::Result<()> = async {
        if let Some(parent) = folder.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        deps.log.info(format!(
            "recomp: unpacking {image} into {folder_text} for {}",
            setup.recomp_id
        ));
        let on_percent: OnPercent = deps
            .on_percent
            .clone()
            .unwrap_or_else(|| Arc::new(|_percent: f64| {}));
        (deps.extract)(
            image.to_string(),
            folder.clone(),
            on_percent,
            deps.signal.clone().unwrap_or_default(),
        )
        .await
    }
    .await;
    if let Err(err) = unpacked {
        let why = err.to_string();
        // Stopped (PlayOut closing): the killed helper could not clean up its partial folder; only that one is
        // removed.
        if deps.signal.as_ref().is_some_and(|s| s.is_cancelled()) {
            let _ = rm(partial_of(&folder), RM_TREE).await;
        }
        deps.log.warn(format!(
            "recomp: unpacking {image} for {} failed ({why})",
            setup.recomp_id
        ));
        return fail(why);
    }
    let marker = folder.join(&setup.marker);
    if !is_file(&marker).await {
        deps.log.warn(format!(
            "recomp: {image} unpacked without {}; removing {folder_text}",
            setup.marker
        ));
        let _ = rm(&folder, RM_TREE).await;
        return fail(t_main(
            "mainRecomp.setup.wrongDisc",
            Some(&translate_vars! { "marker" => &setup.marker, "game" => &setup.game }),
        ));
    }
    let known: Vec<(&String, &String)> = setup
        .known_marker_sha256
        .iter()
        .flat_map(|known| known.iter())
        .collect();
    if !known.is_empty() {
        let digest = sha256_file(&marker).await.ok();
        let release = known
            .iter()
            .find(|(_, h)| Some(h.to_lowercase()) == digest)
            .map(|(release, _)| release.as_str())
            .filter(|release| !release.is_empty());
        deps.log.info(match release {
            Some(release) => format!(
                "recomp: {} of {} is the {release} release",
                setup.marker, setup.game
            ),
            None => format!(
                "recomp: {} of {} (sha256 {}) matches no known release (another region is fine)",
                setup.marker,
                setup.game,
                digest.as_deref().unwrap_or("unknown")
            ),
        });
    }
    deps.log.info(format!(
        "recomp: {} unpacked into {folder_text}",
        setup.game
    ));
    UnpackResult::Ok { folder }
}
