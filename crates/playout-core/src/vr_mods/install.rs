// Downloading, updating and removing a VR mod, on the recompilations' pipeline (recomp/install.rs): the release's
// file is downloaded from GitHub (checked against GitHub's published digest when there is one), a .zip or .7z is
// unpacked into a staging folder and moved into <VR Mods>/<title (id)>, and any other file (a program, a .dll, a
// .uevrz profile, a setup program) is put in that folder as it is. NOTHING downloaded is ever run: there is no
// self-extractor handling, no setup program, no launch. An update lays the new release over the old one (the
// release's files replaced, files the player changed kept, files the old release shipped but the new one does not
// removed); the player's own files are zipped into <VR Mods>/.playout/backups/<id>/ before an update or a removal.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::anyhow;
use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use playout_shared::recomp::RecompHost;
use playout_shared::translate_vars;
use playout_shared::vr_mods::{
    vr_mod_repo, InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModProgress,
    VrModProgressPhase,
};

use super::assets::pick_vr_asset;
use crate::emulator_setup::archive::{
    detect_archive, extract_archive, ArchiveKind, ExtractArchiveDeps, SevenZipFn,
};
use crate::emulator_setup::download::{download_file, safe_file_name, HttpDeps};
use crate::emulator_setup::types::{Logger, ResolvedDownload, Runner};
use crate::i18n::t_main;
use crate::recomp::assets::AssetHint;
use crate::recomp::install::{
    backup_player_files, backup_player_files_listed, check_asset_host, default_free_space,
    dir_size, drop_links, format_bytes, list_files, overlay, remove_dropped, safe_recomp_folder,
    safe_recomp_id, sha256_of, FreeSpaceFn, ListFilesOptions, NowFn, RecompFolderRef,
};
use crate::recomp::releases::{date_parse, sha256_from_digest, GhRelease};
use crate::recomp::state::recomp_backups_dir;
use crate::util::fs::{rename_retry, RenameRetryOptions, RM_RETRY};
use crate::util::paths::{is_inside, normalize_path, resolve};
use crate::util::real_fs::promises as fs;

pub use crate::recomp::install::unverified_warning;
/// PlayOut's own files beside the mods (<root>/.playout: the download cache, 7-Zip, backups).
pub use crate::recomp::state::recomp_playout_dir as vr_playout_dir;

/// `(p: VrModProgress) => void`.
pub type OnVrModProgress = Arc<dyn Fn(VrModProgress) + Send + Sync>;

#[derive(Clone)]
pub struct VrInstallDeps {
    /// The VR Mods folder (mods live in <root>/<title (id)>).
    pub root: PathBuf,
    /// Downloads go to <cache_dir>/downloads/<id>/ and are removed once in place.
    pub cache_dir: PathBuf,
    pub http: HttpDeps,
    /// PlayOut's own 7zr.exe (downloaded on first use), only to unpack a .7z: the mod itself is never run.
    pub seven_zip: SevenZipFn,
    pub run: Runner,
    pub log: Logger,
    pub on_progress: OnVrModProgress,
    pub now: Option<NowFn>,
    /// Free bytes on the volume holding `dir` (tests); default `default_free_space`. None = unknown (not checked).
    pub free_space: Option<FreeSpaceFn>,
}

/// What [`remove_vr_mod_files`] needs (the TS `Pick<VrInstallDeps, 'root' | 'cacheDir' | 'log' | 'now'>`). A
/// `&VrInstallDeps` converts into it.
#[derive(Clone)]
pub struct VrRemoveDeps {
    pub root: PathBuf,
    pub cache_dir: PathBuf,
    pub log: Logger,
    pub now: Option<NowFn>,
}

impl From<&VrInstallDeps> for VrRemoveDeps {
    fn from(deps: &VrInstallDeps) -> Self {
        VrRemoveDeps {
            root: deps.root.clone(),
            cache_dir: deps.cache_dir.clone(),
            log: deps.log.clone(),
            now: deps.now.clone(),
        }
    }
}

const PROGRESS_INTERVAL_MS: u128 = 250;

fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

/// A path as the text it is stored, shown and compared as.
fn shown(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn now_of(now: &Option<NowFn>) -> DateTime<Utc> {
    match now {
        Some(now) => now(),
        None => Utc::now(),
    }
}

/// `Date.parse(text)`: NaN when it is no date.
fn parse_ms(text: &str) -> f64 {
    date_parse(text).map_or(f64::NAN, |ms| ms as f64)
}

/// `<dir>.staging`: where a release is unpacked before it goes into `dir`.
fn staging_of(dir: &Path) -> PathBuf {
    PathBuf::from(format!("{}.staging", shown(dir)))
}

/// `<cache_dir>/downloads/<id>`.
fn download_dir_of(cache_dir: &Path, id: &str) -> PathBuf {
    cache_dir.join("downloads").join(safe_recomp_id(id))
}

/// A mod's folder name: "Edge of Eternity VR (edge-of-eternity-vr)".
pub fn safe_vr_folder(mod_: &VrModEntry) -> String {
    safe_recomp_folder(RecompFolderRef {
        id: &mod_.id,
        name: &mod_.title,
    })
}

/// Where the player-file backups of one mod go.
pub fn vr_backups_dir(root: impl AsRef<Path>, id: &str) -> PathBuf {
    recomp_backups_dir(root, &safe_recomp_id(id))
}

/// Put the download into `staging`: a .zip or .7z (by its name and its content) is unpacked (zip-slip guarded, a
/// single top folder removed); anything else is copied in as it is.
async fn unpack(
    file: &Path,
    staging: &Path,
    asset_name: &str,
    deps: &VrInstallDeps,
) -> anyhow::Result<()> {
    fs::rm(staging, RM_RETRY).await?;
    let lower = asset_name.to_lowercase();
    let kind = detect_archive(file).await?;
    if (lower.ends_with(".zip") && kind == ArchiveKind::Zip)
        || (lower.ends_with(".7z") && kind == ArchiveKind::SevenZ)
    {
        return extract_archive(
            file,
            staging,
            &ExtractArchiveDeps {
                seven_zip: deps.seven_zip.clone(),
                run: deps.run.clone(),
                log: deps.log.clone(),
                remove_timeout_ms: None,
            },
            None,
        )
        .await;
    }
    fs::create_dir_all(staging).await?;
    fs::copy(file, staging.join(safe_file_name(asset_name))).await?;
    Ok(())
}

/// What a progress report adds to its phase.
#[derive(Default)]
struct ProgressExtra {
    progress: Option<f64>,
    bytes: Option<i64>,
    total: Option<i64>,
    message: Option<String>,
}

impl ProgressExtra {
    fn message(message: String) -> Self {
        ProgressExtra {
            message: Some(message),
            ..Default::default()
        }
    }
}

/// Reports one download's progress, with the warning found on the way.
struct Emitter<'a> {
    id: &'a str,
    on_progress: &'a OnVrModProgress,
    warning: Mutex<Option<String>>,
}

impl Emitter<'_> {
    fn emit(&self, phase: VrModProgressPhase, extra: ProgressExtra) {
        let warning = self.warning.lock().clone();
        (self.on_progress)(VrModProgress {
            id: self.id.to_string(),
            phase,
            progress: extra.progress,
            bytes: extra.bytes,
            total: extra.total,
            message: extra.message,
            warning,
        });
    }
}

/// The folders one download works in.
struct InstallPaths {
    dir: PathBuf,
    staging: PathBuf,
    download_dir: PathBuf,
}

/// The body of the `try` of [`install_vr_mod`].
async fn install_steps(
    mod_: &VrModEntry,
    release: &GhRelease,
    previous: Option<&InstalledVrMod>,
    deps: &VrInstallDeps,
    paths: &InstallPaths,
    emitter: &Emitter<'_>,
) -> anyhow::Result<InstalledVrMod> {
    let InstallPaths {
        dir,
        staging,
        download_dir,
    } = paths;
    let Some(repo) = vr_mod_repo(mod_)
        .or_else(|| previous.map(|p| p.repo.clone()))
        .filter(|repo| !repo.is_empty())
    else {
        return Err(anyhow!(t_main(
            "mainVrMods.notOnGithubShort",
            Some(&translate_vars! { "title" => &mod_.title }),
        )));
    };
    if !is_inside(&deps.root, dir) {
        return Err(anyhow!("{} is not inside the VR Mods folder", shown(dir)));
    }
    emitter.emit(
        VrModProgressPhase::Checking,
        ProgressExtra::message(t_main(
            "mainVrMods.gettingReady",
            Some(&translate_vars! { "name" => &mod_.title, "version" => &release.tag_name }),
        )),
    );
    let picked = pick_vr_asset(
        &release.assets,
        &AssetHint {
            pattern: None,
            previous_name: previous.map(|p| p.asset.clone()),
            previous_tag: previous.map(|p| p.tag.clone()),
            tag: Some(release.tag_name.clone()),
        },
    );
    let Some(picked) = picked else {
        return Err(anyhow!(t_main(
            "mainVrMods.noFile",
            Some(&translate_vars! { "title" => &mod_.title, "tag" => &release.tag_name }),
        )));
    };
    let asset = picked.asset;
    check_asset_host(RecompHost::Github, &asset.browser_download_url)?;

    fs::create_dir_all(&deps.root).await?;
    if asset.size > 0 {
        let free = match &deps.free_space {
            Some(free_space) => free_space(&deps.root).await,
            None => default_free_space(&deps.root).await,
        };
        let needed = asset.size.saturating_mul(3);
        if let Some(free) = free.filter(|free| *free < needed) {
            return Err(anyhow!(t_main(
                "mainVrMods.noSpace",
                Some(&translate_vars! {
                    "title" => &mod_.title,
                    "needed" => format_bytes(needed),
                    "free" => format_bytes(free),
                }),
            )));
        }
    }

    let expected = sha256_from_digest(asset.digest.as_deref());
    if expected.is_none() {
        *emitter.warning.lock() = Some(unverified_warning());
    }

    emitter.emit(
        VrModProgressPhase::Downloading,
        ProgressExtra {
            progress: Some(0.0),
            bytes: Some(0),
            total: (asset.size != 0).then_some(asset.size as i64),
            message: None,
        },
    );
    let last: Mutex<Option<Instant>> = Mutex::new(None);
    let on_bytes = |done: u64, total: u64| {
        let t = Instant::now();
        {
            let mut last = last.lock();
            if last.is_some_and(|at| t.duration_since(at).as_millis() < PROGRESS_INTERVAL_MS)
                && done < total
            {
                return;
            }
            *last = Some(t);
        }
        emitter.emit(
            VrModProgressPhase::Downloading,
            ProgressExtra {
                progress: (total != 0).then(|| (done as f64 / total as f64).min(1.0)),
                bytes: Some(done as i64),
                total: (total != 0).then_some(total as i64),
                message: None,
            },
        );
    };
    let file = download_file(
        &ResolvedDownload {
            version: release.tag_name.clone(),
            url: asset.browser_download_url.clone(),
            file_name: asset.name.clone(),
            sha256: expected.clone(),
            size: (asset.size > 0).then_some(asset.size),
        },
        download_dir,
        &deps.http,
        Some(&on_bytes),
    )
    .await?;
    let download_bytes = fs::metadata(&file).await?.len();
    // download_file has checked `expected` (GitHub's digest) when there is one.
    emitter.emit(VrModProgressPhase::Verifying, ProgressExtra::default());
    let (sha256, verified) = match expected {
        Some(expected) => (expected, InstalledVrModVerified::Github),
        None => {
            let sha256 = sha256_of(&file).await?;
            deps.log.warn(format!(
                "{} {}: {} has no published checksum",
                mod_.id, release.tag_name, asset.name
            ));
            (sha256, InstalledVrModVerified::Unverified)
        }
    };

    let since_ms = previous.map_or(f64::NAN, |p| parse_ms(&p.updated_at));
    emitter.emit(
        VrModProgressPhase::Extracting,
        ProgressExtra::message(t_main(
            "mainVrMods.unpacking",
            Some(&translate_vars! { "file" => &asset.name }),
        )),
    );
    unpack(&file, staging, &asset.name, deps).await?;
    drop_links(staging, &deps.log).await;
    let staged = list_files(staging, ListFilesOptions::default()).await;
    if staged.is_empty() {
        return Err(anyhow!(t_main(
            "mainVrMods.empty",
            Some(&translate_vars! { "file" => &asset.name }),
        )));
    }
    let release_keys: HashSet<String> = staged.iter().map(|f| f.key.clone()).collect();
    let mut release_files: Vec<String> = release_keys.iter().cloned().collect();
    // (JS's default sort: by UTF-16 code units.)
    release_files.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    emitter.emit(
        VrModProgressPhase::Installing,
        ProgressExtra::message(if previous.is_some() {
            t_main(
                "mainVrMods.updatingTo",
                Some(&translate_vars! { "tag" => &release.tag_name }),
            )
        } else {
            t_main("mainVrMods.saving", None)
        }),
    );
    let has_files = match fs::read_dir(dir).await {
        Ok(mut entries) => matches!(entries.next_entry().await, Ok(Some(_))),
        Err(_) => false,
    };
    if !has_files {
        fs::rm(dir, RM_RETRY).await?;
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).await?;
        }
        rename_retry(staging, dir, RenameRetryOptions::default()).await?;
    } else {
        let previous_files: &[String] = previous.map_or(&[], |p| p.release_files.as_slice());
        let done = backup_player_files_listed(
            dir,
            previous_files,
            vr_backups_dir(&deps.root, &mod_.id),
            now_of(&deps.now),
            Some(since_ms),
        )
        .await
        .map_err(|err| {
            let text = t_main(
                "mainVrMods.backupFailed",
                Some(&translate_vars! { "title" => &mod_.title, "error" => message(&err) }),
            );
            // (`{ cause: err }`.)
            err.context(text)
        })?;
        let backed_up = done.keys;
        if let Some(zip) = &done.zip {
            deps.log.info(format!(
                "{}: player files backed up to {}",
                mod_.id,
                shown(zip)
            ));
        }
        let shipped: HashSet<&str> = previous_files.iter().map(String::as_str).collect();
        // The player's own file that the backup left out: kept beside the new one rather than lost.
        let set_aside = |key: &str, mtime_ms: f64| -> bool {
            !backed_up.contains(key)
                && (!shipped.contains(key) || (since_ms.is_finite() && mtime_ms > since_ms))
        };
        overlay(staging, dir, &staged, &deps.log, Some(&set_aside)).await?;
        if let Some(previous) = previous {
            remove_dropped(
                dir,
                &previous.release_files,
                &release_keys,
                &HashSet::new(),
                since_ms,
                &deps.log,
            )
            .await?;
        }
        fs::rm(staging, RM_RETRY).await?;
    }
    let _ = fs::rm(download_dir, RM_RETRY).await;

    let at = now_of(&deps.now).to_rfc3339_opts(SecondsFormat::Millis, true);
    let record = InstalledVrMod {
        id: mod_.id.clone(),
        title: mod_.title.clone(),
        repo,
        dir: shown(dir),
        tag: release.tag_name.clone(),
        published_at: release.published_at.clone(),
        asset: asset.name.clone(),
        download_bytes: download_bytes as i64,
        disk_bytes: Some(dir_size(dir).await as i64),
        sha256,
        verified,
        release_files,
        // (Empty: a record without one, as the service reads it.)
        installed_at: previous
            .map(|p| p.installed_at.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| at.clone()),
        updated_at: at,
    };
    deps.log.info(format!(
        "{}: {} {} ({}, {})",
        mod_.id,
        if previous.is_some() {
            "updated to"
        } else {
            "downloaded"
        },
        release.tag_name,
        asset.name,
        record.verified
    ));
    emitter.emit(
        VrModProgressPhase::Done,
        ProgressExtra {
            progress: Some(1.0),
            message: Some(t_main(
                "mainVrMods.downloaded",
                Some(&translate_vars! { "title" => &mod_.title, "tag" => &release.tag_name }),
            )),
            ..Default::default()
        },
    );
    Ok(record)
}

/// Download `release` of `mod_` into its folder (an update when `previous` is given; its folder is reused). Reports
/// progress through `deps.on_progress` (ending with 'done', or 'failed' before the error is returned).
pub async fn install_vr_mod(
    mod_: &VrModEntry,
    release: &GhRelease,
    previous: Option<&InstalledVrMod>,
    deps: &VrInstallDeps,
) -> anyhow::Result<InstalledVrMod> {
    let emitter = Emitter {
        id: &mod_.id,
        on_progress: &deps.on_progress,
        warning: Mutex::new(None),
    };
    let dir = match previous {
        Some(previous) => resolve(&previous.dir),
        None => resolve(deps.root.join(safe_vr_folder(mod_))),
    };
    let paths = InstallPaths {
        staging: staging_of(&dir),
        download_dir: download_dir_of(&deps.cache_dir, &mod_.id),
        dir,
    };
    match install_steps(mod_, release, previous, deps, &paths, &emitter).await {
        Ok(record) => Ok(record),
        Err(err) => {
            let _ = fs::rm(&paths.staging, RM_RETRY).await;
            let _ = fs::rm(&paths.download_dir, RM_RETRY).await;
            deps.log.warn(format!(
                "{}: download of {} failed: {}",
                mod_.id,
                release.tag_name,
                message(&err)
            ));
            emitter.emit(
                VrModProgressPhase::Failed,
                ProgressExtra::message(message(&err)),
            );
            Err(err)
        }
    }
}

/// Remove a downloaded mod: its player files are backed up first, then the folder and any leftover download go. Only
/// a folder inside the VR Mods folder is ever deleted.
pub async fn remove_vr_mod_files(
    installed: &InstalledVrMod,
    deps: impl Into<VrRemoveDeps>,
) -> anyhow::Result<()> {
    let deps: VrRemoveDeps = deps.into();
    let dir = resolve(&installed.dir);
    if !is_inside(&deps.root, &dir) || normalize_path(&dir) == normalize_path(resolve(&deps.root)) {
        return Err(anyhow!(t_main(
            "mainVrMods.outsideFolder",
            Some(&translate_vars! { "folder" => shown(&dir) }),
        )));
    }
    match backup_player_files(
        &dir,
        &installed.release_files,
        vr_backups_dir(&deps.root, &installed.id),
        now_of(&deps.now),
        Some(parse_ms(&installed.updated_at)),
    )
    .await
    {
        Ok(Some(zip)) => deps.log.info(format!(
            "{}: player files backed up to {} before removing",
            installed.id,
            shown(&zip)
        )),
        Ok(None) => {}
        Err(err) => deps.log.warn(format!(
            "{}: player files could not be backed up ({})",
            installed.id,
            message(&err)
        )),
    }
    fs::rm(&dir, RM_RETRY).await?;
    let _ = fs::rm(staging_of(&dir), RM_RETRY).await;
    let _ = fs::rm(download_dir_of(&deps.cache_dir, &installed.id), RM_RETRY).await;
    deps.log
        .info(format!("{}: removed from {}", installed.id, shown(&dir)));
    Ok(())
}
