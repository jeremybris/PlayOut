// "Delete the original disc image?" (Recompilations, ARCHITECTURE.md §4.14): once a recompilation is ready and no
// longer needs the player's disc image, PlayOut offers to move the image to the Recycle Bin. The library card stays
// (Game.rom_removed) and starts the recompilation. When to ask:
// after STARTS_BEFORE_IMAGE_ASK (3) successful starts of the same program, whether the player identified it (picked it
// under Program, in UP's "Which program starts…" prompt, or confirmed PlayOut's pick with Automatic) or PlayOut did
// (one program fits, the developer names it, a setup program put it in place); the count starts again when the program
// changes.
// Never for a recompilation that still reads the image at every start (a game file passed on the command line, in an
// environment variable or copied into its folder from the image: gamefiles.rs prepare_launch), and once per
// recompilation and image (Keep it is remembered). The decisions are pure here; service.rs does the file work.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use playout_shared::recomp::{
    GameFileHow, GameFileState, InstalledRecomp, RecompExeIdentified, RecompExeIdentifiedBy,
    STARTS_BEFORE_IMAGE_ASK,
};
use playout_shared::types::Game;

use crate::i18n::t_main;
use crate::util::paths::{is_inside, normalize_path};

/// Disc image files (and the sheets that list them): what the question is about. Cartridge ROMs are not asked about.
pub static DISC_IMAGE_EXTENSIONS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        ".iso", ".xiso", ".chd", ".cso", ".zso", ".ciso", ".rvz", ".gcz", ".wbfs", ".wia", ".nkit",
        ".cue", ".gdi", ".cdi", ".m3u", ".img", ".mdf", ".nrg", ".pbp", ".ecm", ".god",
    ])
});

/// Node's `path.extname` (either separator ends a folder name; a name that only starts with a dot has none).
fn extname(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['\\', '/']);
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    match base.rfind('.') {
        Some(at) if at > 0 && base != ".." => &base[at..],
        _ => "",
    }
}

/// Node's `path.dirname`: the folder holding `path` (a root is its own).
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        Some(_) => ".".to_string(),
        None => path.to_string(),
    }
}

/// Whether `path` names a disc image (by its extension).
pub fn is_disc_image(path: &str) -> bool {
    DISC_IMAGE_EXTENSIONS.contains(extname(path).to_lowercase().as_str())
}

/// One question per recompilation and image.
pub fn image_offer_key(recomp_id: &str, image: &str) -> String {
    format!("{recomp_id}|{}", normalize_path(image))
}

/// A library game whose disc image may be asked about: a ROM of this PC (not a host's), installed, with a disc image
/// file, not already moved to the Recycle Bin.
pub fn has_disc_image(game: &Game) -> bool {
    game.remote.is_none()
        && !game.id.starts_with("remote:")
        && game.source.as_str() == "rom"
        && game.installed
        && game.rom_removed.is_none()
        && game
            .rom_path
            .as_deref()
            .is_some_and(|rom| !rom.is_empty() && is_disc_image(rom))
}

/// How a game file reaches the recompilation at every start (so the file must stay).
const READ_AT_START: [GameFileHow; 3] = [GameFileHow::Flag, GameFileHow::Env, GameFileHow::Folder];

/// Whether the recompilation reads the image (any of its `files`) at every start: a need it is chosen or picked for
/// from the library is passed as an argument, an environment variable, or copied in from it before each start. A need
/// given a folder that holds the image (one that takes a folder) reads it too.
pub fn reads_image_at_start<F: AsRef<str>>(states: &[GameFileState], files: &[F]) -> bool {
    states.iter().any(|s| {
        s.path.as_deref().is_some_and(|path| {
            !path.is_empty()
                && READ_AT_START.contains(&s.need.how)
                && files.iter().any(|f| is_inside(path, f.as_ref()))
        })
    })
}

/// Why the image must stay (what `image_stays` answers: 'reads' | 'not-ready').
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageStays {
    /// The recompilation reads it at every start.
    Reads,
    /// A game file the recompilation needs is not chosen yet.
    NotReady,
}

impl ImageStays {
    /// The original string.
    pub fn as_str(&self) -> &'static str {
        match self {
            ImageStays::Reads => "reads",
            ImageStays::NotReady => "not-ready",
        }
    }
}

impl std::fmt::Display for ImageStays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ImageStays {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "reads" => Ok(ImageStays::Reads),
            "not-ready" => Ok(ImageStays::NotReady),
            other => Err(anyhow::anyhow!("unknown ImageStays: {other}")),
        }
    }
}

/// Why the image (its `files`) must stay for a recompilation with these game-file states, or None when it may go:
/// it 'reads' it at every start (reads_image_at_start), or it is 'not-ready' (a game file it needs is not chosen yet,
/// so it cannot be played, and the player may still need the image to pick or make that file from).
pub fn image_stays<F: AsRef<str>>(states: &[GameFileState], files: &[F]) -> Option<ImageStays> {
    if reads_image_at_start(states, files) {
        return Some(ImageStays::Reads);
    }
    if states.iter().any(|s| !s.ready) {
        return Some(ImageStays::NotReady);
    }
    None
}

/// The player picked or confirmed the program `exe_full` (mutates `rec`). Its successful starts so far still count
/// when it is the program already being counted.
pub fn note_player_exe(rec: &mut InstalledRecomp, exe_full: &str) {
    let exe = normalize_path(exe_full);
    let starts = match &rec.exe_identified {
        Some(cur) if cur.exe == exe => cur.starts,
        _ => 0,
    };
    rec.exe_identified = Some(RecompExeIdentified {
        exe,
        by: RecompExeIdentifiedBy::Player,
        starts,
    });
}

/// A start of `exe_full` succeeded (mutates `rec`). `by_player`: the player chose that program (Program, UP's
/// prompt). Returns whether to ask now: once that same program has started STARTS_BEFORE_IMAGE_ASK times, whoever
/// identified it.
pub fn count_start(rec: &mut InstalledRecomp, exe_full: &str, by_player: bool) -> bool {
    let exe = normalize_path(exe_full);
    let cur = rec.exe_identified.as_ref();
    let same = cur.is_some_and(|c| c.exe == exe);
    let cur_by = cur.map(|c| c.by);
    let cur_starts = cur.map_or(0, |c| c.starts);
    if by_player || (cur_by == Some(RecompExeIdentifiedBy::Player) && same) {
        let starts = if same { cur_starts } else { 0 } + 1;
        rec.exe_identified = Some(RecompExeIdentified {
            exe,
            by: RecompExeIdentifiedBy::Player,
            starts,
        });
        return starts >= STARTS_BEFORE_IMAGE_ASK;
    }
    let starts = if cur_by == Some(RecompExeIdentifiedBy::Auto) && same {
        cur_starts + 1
    } else {
        1
    };
    rec.exe_identified = Some(RecompExeIdentified {
        exe,
        by: RecompExeIdentifiedBy::Auto,
        starts,
    });
    starts >= STARTS_BEFORE_IMAGE_ASK
}

// --- "Delete the unpacked game folder" ------------------------------------------------------------------------------
// A setup program that takes the game unpacked (game_folder.rs, Xerenge) installs from the folder PlayOut unpacked the
// player's disc image into. Such a folder is often the installed game's own data: Xerenge's installer treats
// <install>\game as the game (it is "installed" when <install>\game\default.xex and <install>\xerenge.conf exist), puts
// its title updates and mods folder in it, and installs only the program and its libraries in <install>\bin, which
// reads the game from <install>\game. So it is offered (the Delete dropdown, in the same question) only once the game
// the player plays is installed somewhere else, leaving PlayOut's unpacked copy unused (unpacked_folder_use).

/// A question about the unpacked game folder alone (no disc image left to ask about).
pub fn folder_offer_key(recomp_id: &str, folder: &str) -> String {
    format!("{recomp_id}|folder|{}", normalize_path(folder))
}

/// What the recompilation uses on disk, for unpacked_folder_use.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecompDiskUse {
    /// The program that starts the game (full path); None when it is not known.
    pub program: Option<String>,
    /// The folder it is started in.
    pub cwd: Option<String>,
    /// Every installed recompilation's install folder (and the Recompilations folder itself).
    pub install_dirs: Vec<String>,
    /// The game files chosen for it (full paths).
    pub game_files: Vec<String>,
}

fn related(a: &str, b: &str) -> bool {
    is_inside(a, b) || is_inside(b, a)
}

/// Why the unpacked game folder `folder` is (or may be) used by the recompilation, or None when it may go. The rule,
/// kept wide on purpose because what a setup's game reads at run time is not known:
/// - the program that starts the game is not identified;
/// - its program is anywhere inside the folder's parent (the setup's install folder: Xerenge's
///   <install>\bin\burnout.exe reads <install>\game), or the folder is anywhere below the program's own folder;
/// - the folder it is started in holds the folder or is inside it;
/// - an install folder of a recompilation (or the Recompilations folder) holds it or is inside it;
/// - a game file chosen for it is inside the folder, or holds it.
pub fn unpacked_folder_use(folder: &str, use_: &RecompDiskUse) -> Option<String> {
    let Some(program) = use_.program.as_deref().filter(|p| !p.is_empty()) else {
        return Some(t_main("mainRecomp.folderUse.programUnknown", None));
    };
    if is_inside(folder, program) {
        return Some(t_main("mainRecomp.folderUse.programInside", None));
    }
    if is_inside(dirname(folder), program) {
        return Some(t_main("mainRecomp.folderUse.installedAround", None));
    }
    if is_inside(dirname(program), folder) {
        return Some(t_main("mainRecomp.folderUse.programAbove", None));
    }
    if use_
        .cwd
        .as_deref()
        .is_some_and(|cwd| !cwd.is_empty() && related(cwd, folder))
    {
        return Some(t_main("mainRecomp.folderUse.cwdAbove", None));
    }
    if use_
        .install_dirs
        .iter()
        .any(|d| !d.is_empty() && related(d, folder))
    {
        return Some(t_main("mainRecomp.folderUse.recompAround", None));
    }
    if use_
        .game_files
        .iter()
        .any(|f| !f.is_empty() && related(f, folder))
    {
        return Some(t_main("mainRecomp.folderUse.holdsGameFile", None));
    }
    None
}
