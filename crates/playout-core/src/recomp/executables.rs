// The program a recompilation starts (the Recompilation page's Program picker). PlayOut picks one itself when it
// installs (install.rs find_exe; a release's recomplauncher.json names its own), and the user may choose another: a
// program in the install folder (stored relative to it) or anywhere else (stored as a full path: a setup-program
// port puts the game where it chooses). A choice must be an existing .exe file; it survives updates while its file
// is still there and "Automatic" goes back to PlayOut's pick.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use playout_shared::recomp::{
    InstalledRecomp, RecompEntry, RecompExeChosen, RecompExecutable, RecompExecutableSource,
    RecompExecutables,
};
use playout_shared::translate_vars;

use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::paths::{is_inside, normalize_path, resolve};
use crate::util::real_fs::promises as fs;
use crate::util::text::js_trim;

use super::install::{key_of, list_files, rank_exes, ListFilesOptions};

/// How deep the install folder is searched for programs, and how many are listed at most.
pub const EXE_LIST_DEPTH: usize = 4;
pub const EXE_LIST_MAX: usize = 60;

/// A path as the text it is stored and shown as.
fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `path.isAbsolute`: a path with a root (on Windows `\x` and `/x` count too, `C:x` does not).
fn is_absolute(path: impl AsRef<Path>) -> bool {
    path.as_ref().has_root()
}

/// Node's `path.extname(file).toLowerCase() === '.exe'` (a file named just ".exe" has no extension).
fn has_exe_extension(file: &Path) -> bool {
    file.extension()
        .is_some_and(|ext| ext.to_string_lossy().to_lowercase() == "exe")
}

/// Node's `path.relative(dir, full)` for a `full` that is inside `dir` (both resolved).
fn relative_inside(dir: &Path, full: &Path) -> PathBuf {
    full.components()
        .skip(dir.components().count())
        .collect::<PathBuf>()
}

/// `!!(await fs.stat(path).catch(() => null))?.isFile()`.
async fn is_file(path: &Path) -> bool {
    fs::metadata(path).await.is_ok_and(|st| st.is_file())
}

/// The user chose the program (on the Recompilation page).
pub fn is_user_exe(rec: &InstalledRecomp) -> bool {
    rec.exe_chosen == Some(RecompExeChosen::User)
        && rec.exe.as_deref().is_some_and(|e| !e.is_empty())
}

/// The full path of a stored program (relative to the install folder, or a full path).
pub fn exe_full_path(rec: &InstalledRecomp, exe: &str) -> PathBuf {
    if is_absolute(exe) {
        resolve(exe)
    } else {
        resolve(Path::new(&rec.dir).join(exe))
    }
}

/// PlayOut's own pick ("Automatic"): the release's recomplauncher.json program, else the one found at install.
pub fn auto_program(rec: &InstalledRecomp, profile_program: Option<&str>) -> Option<String> {
    match profile_program {
        Some(program) => Some(program.to_string()),
        None if rec.exe_chosen == Some(RecompExeChosen::User) => rec.auto_exe.clone().flatten(),
        None => rec.exe.clone(),
    }
}

/// What [`program_of`] gives: the program a start runs, and who chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramOf {
    pub program: Option<String>,
    pub source: RecompExecutableSource,
}

/// The program a start runs, and who chose it: the user's choice, else PlayOut's pick.
pub fn program_of(rec: &InstalledRecomp, profile_program: Option<&str>) -> ProgramOf {
    if is_user_exe(rec) {
        return ProgramOf {
            program: rec.exe.clone(),
            source: RecompExecutableSource::User,
        };
    }
    if let Some(program) = profile_program.filter(|p| !p.is_empty()) {
        return ProgramOf {
            program: Some(program.to_string()),
            source: RecompExecutableSource::Developer,
        };
    }
    ProgramOf {
        program: rec.exe.clone(),
        source: RecompExecutableSource::Auto,
    }
}

/// Whether `file` is an existing .exe file.
pub async fn is_exe_file(file: impl AsRef<Path>) -> bool {
    let file = file.as_ref();
    if !has_exe_extension(file) {
        return false;
    }
    is_file(file).await
}

/// A program the user chose, as it is stored: relative to the install folder when inside it, else the full path.
/// Fails (in words) unless it is an existing .exe file; a relative path must stay inside the install folder.
pub async fn check_exe_choice(rec: &InstalledRecomp, path: &str) -> anyhow::Result<String> {
    let raw = js_trim(path);
    if raw.is_empty() {
        return Err(anyhow!(t_main("mainRecomp.programs.choose", None)));
    }
    let dir = resolve(&rec.dir);
    let full = if is_absolute(raw) {
        resolve(raw)
    } else {
        resolve(dir.join(raw))
    };
    if !is_absolute(raw) && !is_inside(&dir, &full) {
        return Err(anyhow!(t_main(
            "mainRecomp.programs.notInFolder",
            Some(&translate_vars! { "file" => raw }),
        )));
    }
    if !has_exe_extension(&full) {
        let name = full.file_name().map(text).unwrap_or_default();
        return Err(anyhow!(t_main(
            "mainRecomp.programs.notExe",
            Some(&translate_vars! { "file" => name }),
        )));
    }
    if !is_exe_file(&full).await {
        return Err(anyhow!(t_main(
            "mainRecomp.programs.notFound",
            Some(&translate_vars! { "file" => text(&full) }),
        )));
    }
    Ok(if is_inside(&dir, &full) {
        text(relative_inside(&dir, &full))
    } else {
        text(&full)
    })
}

/// Make `exe` (as check_exe_choice returned it) the user's choice (mutates `rec`; PlayOut's pick is kept aside).
pub fn choose_exe(rec: &mut InstalledRecomp, exe: &str) {
    if rec.exe_chosen != Some(RecompExeChosen::User) {
        rec.auto_exe = Some(rec.exe.clone());
    }
    rec.exe = Some(exe.to_string());
    rec.exe_chosen = Some(RecompExeChosen::User);
}

/// Back to PlayOut's own pick (mutates `rec`); `fallback` when the pick before the choice is not known. The player
/// chose Automatic, so the pick counts as confirmed: UP starts it without asking.
pub fn automatic_exe(rec: &mut InstalledRecomp, fallback: Option<&str>) {
    if rec.exe_chosen == Some(RecompExeChosen::User) {
        rec.exe = rec
            .auto_exe
            .clone()
            .flatten()
            .or_else(|| fallback.map(str::to_string));
    }
    rec.exe_chosen = Some(RecompExeChosen::Confirmed);
    rec.auto_exe = None;
}

/// PlayOut's own pick has started the game: it counts as confirmed (mutates `rec`; a user's choice is kept).
pub fn confirm_exe(rec: &mut InstalledRecomp) {
    if rec.exe_chosen.is_none() {
        rec.exe_chosen = Some(RecompExeChosen::Confirmed);
    }
}

fn same_path(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            !a.is_empty() && !b.is_empty() && normalize_path(a) == normalize_path(b)
        }
        _ => false,
    }
}

/// The `warn` of a logger (the TS `Pick<Logger, 'warn'>`): what [`carry_exe_choice`] reports through.
pub trait WarnLog {
    fn warn(&self, message: &str);
}

impl WarnLog for Logger {
    fn warn(&self, message: &str) {
        Logger::warn(self, message);
    }
}

/// After an update or a reinstall: the user's choice in `prior` carries over to the new `record` while its file is
/// still there (a program inside the install folder: at the same relative path); else PlayOut's new pick is used and
/// that is logged.
pub async fn carry_exe_choice(
    record: &mut InstalledRecomp,
    prior: Option<&InstalledRecomp>,
    log: &(impl WarnLog + ?Sized),
) {
    let Some(prior) = prior else {
        return;
    };
    if record.exe_chosen == Some(RecompExeChosen::User) {
        return;
    }
    // PlayOut's pick was confirmed and the update did not change it: still confirmed.
    if prior.exe_chosen == Some(RecompExeChosen::Confirmed) {
        if same_path(record.exe.as_deref(), prior.exe.as_deref()) {
            record.exe_chosen = Some(RecompExeChosen::Confirmed);
        }
        return;
    }
    if !is_user_exe(prior) {
        return;
    }
    let Some(chosen) = prior.exe.clone() else {
        return;
    };
    let full = exe_full_path(record, &chosen);
    let placed = is_absolute(&chosen) || is_inside(resolve(&record.dir), &full);
    if placed && is_exe_file(&full).await {
        record.auto_exe = Some(record.exe.clone());
        record.exe = Some(chosen);
        record.exe_chosen = Some(RecompExeChosen::User);
        return;
    }
    log.warn(&format!(
        "recomp: {}: the program chosen for it ({chosen}) is not there after the update; using PlayOut's pick ({})",
        record.id,
        record.exe.as_deref().unwrap_or("none")
    ));
}

/// The program `rec` starts and the programs in its install folder (EXE_LIST_DEPTH folders deep), the most likely
/// game first and the ones that are not the game last (marked, never left out); at most EXE_LIST_MAX, always with the
/// current program and PlayOut's pick among them when they are in the folder.
pub async fn list_executables(
    rec: &InstalledRecomp,
    entry: &RecompEntry,
    profile_program: Option<&str>,
) -> RecompExecutables {
    let ProgramOf { program, source } = program_of(rec, profile_program);
    let current_full = program
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|p| text(exe_full_path(rec, p)));
    let auto = auto_program(rec, profile_program);
    let auto_full = auto
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|p| text(exe_full_path(rec, p)));
    let files = list_files(
        &rec.dir,
        ListFilesOptions {
            max_depth: Some(EXE_LIST_DEPTH),
            ..Default::default()
        },
    )
    .await;
    let ranked = rank_exes(&files, entry);
    let is_current = |path: &str| same_path(Some(path), current_full.as_deref());
    let is_auto = |path: &str| same_path(Some(path), auto_full.as_deref());
    let mut candidates: Vec<RecompExecutable> = Vec::new();
    for (index, r) in ranked.iter().enumerate() {
        let full = text(&r.file.path);
        let (current, auto) = (is_current(&full), is_auto(&full));
        // Past the cap: only the program in use and PlayOut's pick are still listed.
        if index >= EXE_LIST_MAX && !current && !auto {
            continue;
        }
        candidates.push(RecompExecutable {
            path: text(&r.file.rel),
            full,
            note: r.note.clone(),
            current,
            auto,
        });
    }
    let dir = resolve(&rec.dir);
    let outside = current_full
        .as_deref()
        .is_some_and(|full| !is_inside(&dir, full));
    // (Any file: PlayOut's pick may be a setup .msi.)
    let missing = match current_full.as_deref() {
        Some(full) => !is_file(Path::new(full)).await,
        None => false,
    };
    let truncated = ranked.len() > candidates.len();
    RecompExecutables {
        id: rec.id.clone(),
        dir: rec.dir.clone(),
        current: program,
        current_full,
        source,
        auto,
        outside,
        missing,
        candidates,
        truncated,
    }
}

/// Folders deeper than this are not searched for the program PlayOut picks (install.rs find_exe).
const UNCLEAR_MAX_DEPTH: usize = 3;

/// Whether the program to start is unclear, so the UP button asks the player which one starts the game (once: the
/// pick is saved as the user's choice). Clear when the user chose it, the developer's recomplauncher.json names it,
/// the player accepted PlayOut's pick (`exe_chosen` 'confirmed': Automatic, or it has started the game), the record is
/// a setup program (UP runs the setup, as before), or the install folder has at most one program that could be the
/// game. Not counted: uninstallers, crash reporters, runtimes, updaters, setup programs and tools (`note`), programs
/// deeper than PlayOut looks for its pick, and files the release did not ship (game files PlayOut copied into the
/// folder, the user's own files; only when the release's files are known).
pub fn exe_unclear(view: &RecompExecutables, rec: &InstalledRecomp, setup_program: bool) -> bool {
    if view.source != RecompExecutableSource::Auto || rec.exe_chosen.is_some() || setup_program {
        return false;
    }
    let shipped: Option<HashSet<&str>> = if rec.release_files.is_empty() {
        None
    } else {
        Some(rec.release_files.iter().map(String::as_str).collect())
    };
    let games = view
        .candidates
        .iter()
        .filter(|c| {
            if c.note.is_some() || is_absolute(&c.path) {
                return false;
            }
            let key = key_of(&c.path);
            key.split('/').count() - 1 <= UNCLEAR_MAX_DEPTH
                && shipped
                    .as_ref()
                    .is_none_or(|shipped| shipped.contains(key.as_str()))
        })
        .count();
    games > 1
}
