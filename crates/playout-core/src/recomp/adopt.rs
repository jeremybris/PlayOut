//! Recompilation folders in the Recompilations folder that the manifest does not list: moved in by hand from another
//! PlayOut folder, or left when the manifest was lost. PlayOut's own installs are recognized and listed again; a
//! folder it does not recognize is left out. (Not in the TypeScript version.)

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{Local, NaiveDateTime, SecondsFormat, Utc};
use indexmap::IndexMap;
use playout_shared::recomp::{InstalledRecomp, RecompEntry};
use regex::Regex;
use serde_json::Value;

use super::assets::{is_installer_name, wildcard_match};
use super::catalog::{repo_key, RecompCatalog};
use super::import::{read_rl_app, rebase_into};
use super::install::{list_files, safe_recomp_folder, safe_recomp_id, FileInfo, ListFilesOptions};
use super::service::stub_entry;
use super::state::RecompManifest;
use crate::util::fs::list_dir;
use crate::util::paths::{normalize_path, resolve};

/// How deep a program is looked for (as `find_exe` does).
const PROGRAM_DEPTH: usize = 3;

/// A folder recognized as an install of `id`.
#[derive(Debug, Clone, PartialEq)]
pub struct UnlistedInstall {
    pub id: String,
    pub dir: PathBuf,
    /// The project's setup program in the folder (its file name), for a recompilation that comes as one.
    pub setup: Option<String>,
    /// The version the project's own files in the folder name (not checked against its releases).
    pub told_tag: Option<String>,
}

/// What [`find_unlisted_installs`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnlistedInstalls {
    pub found: Vec<UnlistedInstall>,
    /// The names of the folders left out: not a recompilation PlayOut knows, no program in it, or a second copy.
    pub left_out: Vec<String>,
}

fn is_program(file: &FileInfo) -> bool {
    [".exe", ".msi", ".bat", ".cmd"]
        .iter()
        .any(|ending| file.key.ends_with(ending))
}

/// The "(owner-repo)" a folder name of PlayOut's ends in (install.rs safe_recomp_folder), or the whole name when the
/// project has no name to show.
fn id_part(folder: &str) -> &str {
    folder
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once('('))
        .map_or(folder, |(_, id)| id)
}

/// The exact file name of the setup program `entry` comes as (None: a pattern, or not a setup program).
fn setup_name(entry: &RecompEntry) -> Option<String> {
    if !entry.installer {
        return None;
    }
    let exact = entry
        .asset_pattern
        .as_deref()
        .filter(|name| !name.contains(['*', '?']))
        .or(entry.scanned_asset.as_deref())?;
    (!exact.is_empty()).then(|| exact.to_lowercase())
}

/// The setup program of `entry` among `programs` (file names): the exact one it comes as, else one its pattern
/// matches (another version), else one named like a setup program.
fn setup_in(entry: &RecompEntry, programs: &[&str]) -> Option<String> {
    if !entry.installer {
        return None;
    }
    let exact = setup_name(entry);
    let pattern = entry.asset_pattern.as_deref();
    let last = |fits: &dyn Fn(&str) -> bool| programs.iter().filter(|p| fits(p)).max().copied();
    last(&|p| exact.as_deref() == Some(p.to_lowercase().as_str()))
        .or_else(|| last(&|p| pattern.is_some_and(|pattern| wildcard_match(pattern, p))))
        .or_else(|| last(&|p| is_installer_name(p) && !p.to_lowercase().contains("unins")))
        .map(str::to_string)
}

fn only<T: Copy>(list: &[T]) -> Option<T> {
    match list {
        [one] => Some(*one),
        _ => None,
    }
}

/// The folders of `root` that are recompilations of `catalog` and that no record owns (`claimed`: the records'
/// folders; `listed`: their ids). `past`: ids PlayOut knew before (a catalog listed them, or it installed them): a
/// recompilation the catalogs dropped is still recognized by its folder's name.
///
/// A folder is recognized by the id its name ends in, as PlayOut names them; else (renamed since) by the setup program
/// in it, when just one recompilation comes as a file of that name; else by the repository the project's own
/// recomplauncher.json names, when it has just one recompilation. In every case a program must be in it. Of two folders of one
/// recompilation, the one with the name PlayOut gives it is taken, else neither.
pub async fn find_unlisted_installs(
    root: impl AsRef<Path>,
    catalog: &RecompCatalog,
    past: &[String],
    listed: &HashSet<String>,
    claimed: &[String],
) -> UnlistedInstalls {
    let root = resolve(root.as_ref());
    let taken: HashSet<String> = claimed.iter().map(normalize_path).collect();
    let mut out = UnlistedInstalls::default();
    let mut folders: Vec<(String, PathBuf)> = list_dir(&root)
        .await
        .into_iter()
        .filter(|d| d.is_directory())
        .map(|d| {
            let dir = root.join(&d.name);
            (d.name, dir)
        })
        .filter(|(name, dir)| {
            // PlayOut's own folder, and what an install or an uninstall is working on.
            !name.starts_with('.')
                && !name.to_lowercase().ends_with(".staging")
                && !taken.contains(&normalize_path(dir))
        })
        .collect();
    if folders.is_empty() {
        return out;
    }
    folders.sort();

    let mut by_folder_id: HashMap<String, Vec<&RecompEntry>> = HashMap::new();
    let mut by_setup: HashMap<String, Vec<&RecompEntry>> = HashMap::new();
    for entry in catalog.entries.values() {
        by_folder_id
            .entry(safe_recomp_id(&entry.id))
            .or_default()
            .push(entry);
        if let Some(name) = setup_name(entry) {
            by_setup.entry(name).or_default().push(entry);
        }
    }

    let gone: Vec<RecompEntry> = past
        .iter()
        .filter(|id| !catalog.entries.contains_key(*id))
        .map(|id| stub_entry(id, None))
        .collect();
    let mut gone_by_folder_id: HashMap<String, Vec<&RecompEntry>> = HashMap::new();
    for entry in &gone {
        gone_by_folder_id
            .entry(safe_recomp_id(&entry.id))
            .or_default()
            .push(entry);
    }

    // Per recompilation, its folders: (name, folder, setup program, found by its name).
    let mut matched: Vec<(&RecompEntry, String, UnlistedInstall, bool)> = Vec::new();
    for (name, dir) in folders {
        let files = list_files(
            &dir,
            ListFilesOptions {
                max_depth: Some(PROGRAM_DEPTH),
                enter: None,
            },
        )
        .await;
        let folder_id = id_part(&name).to_lowercase();
        let named = by_folder_id
            .get(&folder_id)
            .or_else(|| gone_by_folder_id.get(&folder_id))
            .and_then(|entries| {
                only(entries).or_else(|| {
                    let same = |e: &&&RecompEntry| {
                        safe_recomp_folder(**e).to_lowercase() == name.to_lowercase()
                    };
                    only(&entries.iter().filter(same).copied().collect::<Vec<_>>())
                })
            });
        let own_files = || files.iter().filter(|f| !f.key.contains('/'));
        // What the project's own files in it say: its repository, its version.
        let told = read_rl_app(&dir, None).await;
        let entry = named
            .or_else(|| {
                let ids: Vec<&RecompEntry> = own_files()
                    .filter_map(|f| by_setup.get(&f.key))
                    .flatten()
                    .copied()
                    .collect();
                only(&ids)
            })
            .or_else(|| {
                let repo = told.as_ref()?.repo.as_ref()?;
                let ids = catalog.by_repo.get(&repo_key(repo.host, &repo.repo))?;
                let [id] = ids.as_slice() else {
                    return None;
                };
                catalog.entries.get(id)
            });
        let Some(entry) = entry.filter(|e| !listed.contains(&e.id)) else {
            out.left_out.push(name);
            continue;
        };
        if !files.iter().any(is_program) {
            out.left_out.push(name);
            continue;
        }
        let programs: Vec<&str> = own_files()
            .filter(|f| is_program(f))
            .map(|f| f.rel.as_str())
            .collect();
        let setup = setup_in(entry, &programs);
        let install = UnlistedInstall {
            id: entry.id.clone(),
            dir,
            setup,
            told_tag: told.and_then(|t| t.tag),
        };
        matched.push((entry, name, install, named.is_some()));
    }

    for (entry, name, install, by_name) in &matched {
        let own_name = safe_recomp_folder(*entry).to_lowercase();
        let rivals: Vec<_> = matched
            .iter()
            .filter(|(other, ..)| other.id == entry.id)
            .collect();
        let exact = |n: &str| n.to_lowercase() == own_name;
        let wins = rivals.len() == 1
            || exact(name)
            || (*by_name
                && !rivals.iter().any(|(_, n, ..)| exact(n))
                && rivals.iter().filter(|(.., named)| *named).count() == 1);
        if wins {
            out.found.push(install.clone());
        } else {
            out.left_out.push(name.clone());
        }
    }
    out
}

/// What PlayOut's own log tells of an install.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoggedInstall {
    /// The version last installed or updated to.
    pub tag: Option<String>,
    /// When (ISO, UTC).
    pub at: Option<String>,
    /// The user chose to stay on it (Change version).
    pub pinned: bool,
    /// The program last started: its full path then.
    pub program: Option<String>,
    /// The user chose that program.
    pub chosen: bool,
}

/// The time a line of the log opens with ("[2026-12-01 20:33:23.272] ...", local time), as ISO in UTC.
fn logged_at(head: &str) -> Option<String> {
    let stamp = head.trim_start().strip_prefix('[')?.split_once(']')?.0;
    let at = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S%.f").ok()?;
    let at = at.and_local_timezone(Local).latest()?;
    Some(
        at.with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true),
    )
}

/// What the service wrote to the log of each recompilation, oldest line first, by id (the player may have renamed
/// its folder since): "recomp: <id> installed at <tag> in <folder>" (service/installs.rs) and "recomp: launching
/// <game> with <id>: <program> <arguments> (cwd <folder>)" (service/launch.rs). One uninstalled since is not in it.
pub fn logged_installs(log: &str) -> HashMap<String, LoggedInstall> {
    static LAUNCHING: LazyLock<Regex> = LazyLock::new(|| {
        let line = r"(?i)^recomp: launching .* with ((?:github|gitlab|codeberg):\S+): (.+?\.exe) .*?\(cwd (.*)\)$";
        Regex::new(line).expect("static regex")
    });
    let mut out: HashMap<String, LoggedInstall> = HashMap::new();
    for line in log.lines() {
        let Some((head, told)) = line.split_once("(recomp)") else {
            continue;
        };
        let told = told.trim();
        if let Some((id, _)) = told.split_once(": uninstalled from ") {
            out.remove(id);
            continue;
        }
        let Some((id, rest)) = told
            .strip_prefix("recomp: ")
            .and_then(|rest| rest.split_once(' '))
        else {
            continue;
        };
        if id == "launching" {
            if let Some(found) = LAUNCHING.captures(told) {
                let install = out.entry(found[1].to_string()).or_default();
                install.program = Some(found[2].to_string());
                install.chosen = found[3].ends_with(", chosen by the user");
            }
            continue;
        }
        let Some((tag, dir)) = rest
            .strip_prefix("installed at ")
            .or_else(|| rest.strip_prefix("updated at "))
            .and_then(|rest| rest.split_once(" in "))
        else {
            continue;
        };
        let install = out.entry(id.to_string()).or_default();
        install.tag = Some(tag.to_string());
        install.at = logged_at(head);
        install.pinned = dir.ends_with(" (pinned)");
    }
    out
}

/// The program at its full path `was`, when it is still there and was not in a Recompilations folder (a game a setup
/// program installed elsewhere).
pub async fn program_elsewhere(was: &str) -> Option<String> {
    let path = Path::new(was);
    let ours = path.components().any(|c| {
        c.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("Recompilations")
    });
    let there =
        path.is_absolute() && !ours && tokio::fs::metadata(path).await.is_ok_and(|st| st.is_file());
    there.then(|| was.to_string())
}

/// `rec` with its folder at `to`: every path of it inside the old folder (game files, saves, programs) goes along.
pub fn follow_folder(rec: &InstalledRecomp, to: &Path) -> anyhow::Result<InstalledRecomp> {
    fn walk(value: &mut Value, from: &str, to: &Path) {
        match value {
            Value::String(text) if Path::new(text.as_str()).is_absolute() => {
                if let Some(now) = rebase_into(&*text, from, to) {
                    *text = now.to_string_lossy().into_owned();
                }
            }
            Value::Array(list) => list.iter_mut().for_each(|v| walk(v, from, to)),
            Value::Object(map) => map.values_mut().for_each(|v| walk(v, from, to)),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(rec)?;
    walk(&mut value, &rec.dir, to);
    let mut now: InstalledRecomp = serde_json::from_value(value)?;
    now.dir = to.to_string_lossy().into_owned();
    if let Some(known) = now.exe_identified.as_mut() {
        known.exe = normalize_path(&known.exe);
    }
    Ok(now)
}

/// Takes what `list` (the recomps.json now in the folder) has and `mine` (the one PlayOut read at its start) has not:
/// the old list moved in while PlayOut is open, which the next write would replace. The ids taken.
pub fn take_moved_in(mine: &mut RecompManifest, list: RecompManifest) -> Vec<String> {
    fn add<V>(to: &mut IndexMap<String, V>, from: IndexMap<String, V>) {
        for (key, value) in from {
            to.entry(key).or_insert(value);
        }
    }
    let same_copies = list.saves_migrated && list.saves_root == mine.saves_root;
    let mut taken = Vec::new();
    for (id, mut rec) in list.installed {
        if mine.installed.contains_key(&id) {
            continue;
        }
        if !list.saves_migrated {
            rec.cloud.enabled = true;
        }
        if !same_copies {
            // What was last synced says nothing about the copies in this Emulation folder.
            rec.cloud.synced_hash = None;
            rec.cloud.pending = false;
            rec.cloud.error = None;
            rec.cloud.conflict = None;
        }
        taken.push(id.clone());
        mine.installed.insert(id, rec);
    }
    if taken.is_empty() {
        return taken;
    }
    add(&mut mine.preferred, list.preferred);
    add(&mut mine.image_offers, list.image_offers);
    add(&mut mine.unpacked_folders, list.unpacked_folders);
    add(&mut mine.held_images, list.held_images);
    for id in list.favorites {
        if !mine.favorites.contains(&id) {
            mine.favorites.push(id);
        }
    }
    if mine.cloud_dir.is_none() {
        mine.cloud_dir = list.cloud_dir;
    }
    taken
}

/// Where a program that was at `was` is in `dir` now (relative to it): the longest end of the old path that is a file
/// there.
pub async fn program_now(dir: &Path, was: &str) -> Option<String> {
    let parts: Vec<&str> = was.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    for from in 1..parts.len() {
        let rel: PathBuf = parts[from..].iter().collect();
        if tokio::fs::metadata(dir.join(&rel))
            .await
            .is_ok_and(|st| st.is_file())
        {
            return Some(rel.to_string_lossy().into_owned());
        }
    }
    None
}
