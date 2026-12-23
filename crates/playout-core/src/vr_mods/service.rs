// VR mods (Settings › VR): the bundled VR mod list (resources/vr/vr-mods.json), a GitHub mod's releases and README
// (through the recompilations' conditional-GET cache, only for the mod being looked at: GitHub allows 60 anonymous
// calls an hour), downloads one at a time into the VR Mods folder beside the Recompilations folder, a manual update
// check of the downloaded mods, and removal. What is downloaded is remembered in <userData>/vr-mods.json. Nothing
// downloaded is ever run; linking mods to library games is for later.
//
// PORT-NOTE: the TypeScript service was one closure (`createVrModsService`) whose inner functions shared its local
// variables. Here those variables are the fields of `Inner` and the inner functions its methods; `VrModsService` is
// the public face. The TS type `VrModsMethods` (the part of PlayOutApi the service answers) is the seam
// `ipc::handlers::seams::VrModsApi`, implemented for it there.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use anyhow::anyhow;
use chrono::Utc;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::recomp::{RecompHost, RecompReleaseAsset};
use playout_shared::translate_vars;
use playout_shared::types::{PlayOutEvent, VrModsChangedPayload};
use playout_shared::vr_mods::{
    vr_mod_repo, InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModGithub, VrModKind,
    VrModProgress, VrModProgressPhase, VrModRelease, VrModsView,
};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio_util::sync::CancellationToken;

use super::assets::pick_vr_asset;
use super::install::{
    install_vr_mod, remove_vr_mod_files, vr_playout_dir, VrInstallDeps, VrRemoveDeps,
};
use crate::emulator_setup::download::{Fetch, HttpDeps};
use crate::emulator_setup::run::run_process;
use crate::emulator_setup::sevenzip::ensure_seven_zip;
use crate::emulator_setup::types::Runner;
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::recomp::assets::AssetHint;
use crate::recomp::http_cache::CachedFetchDeps;
use crate::recomp::install::NowFn;
use crate::recomp::releases::{
    fetch_readme, fetch_releases, is_newer, is_republished, latest_release, same_tag,
    sha256_from_digest, FetchReleasesOptions, GhRelease, InstalledRelease, LatestReleaseOptions,
};
use crate::util::fs::{is_missing, rename_retry, RenameRetryOptions};
use crate::util::text::js_trim;

/// `root()`: the VR Mods folder (beside the Recompilations folder).
///
/// PORT-NOTE: a promise in TS, which could reject; the folder the app gives cannot fail here.
pub type RootFn = Arc<dyn Fn() -> BoxFuture<'static, PathBuf> + Send + Sync>;
/// `openPath(path)`.
pub type OpenPathFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `fetchReleases({ host, repo }, deps, { force })`.
pub type FetchReleasesFn = Arc<
    dyn Fn(
            RecompHost,
            String,
            CachedFetchDeps,
            bool,
        ) -> BoxFuture<'static, anyhow::Result<Vec<GhRelease>>>
        + Send
        + Sync,
>;
/// `fetchReadme({ host, repo }, deps)`.
pub type FetchReadmeFn =
    Arc<dyn Fn(RecompHost, String, CachedFetchDeps) -> BoxFuture<'static, String> + Send + Sync>;
/// `installVrMod(mod, release, previous, deps)`.
pub type InstallVrModFn = Arc<
    dyn Fn(
            VrModEntry,
            GhRelease,
            Option<InstalledVrMod>,
            VrInstallDeps,
        ) -> BoxFuture<'static, anyhow::Result<InstalledVrMod>>
        + Send
        + Sync,
>;
/// `removeVrModFiles(installed, deps)`.
pub type RemoveVrModFn = Arc<
    dyn Fn(InstalledVrMod, VrRemoveDeps) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync,
>;

pub struct VrModsServiceDeps {
    pub user_data: PathBuf,
    /// The VR Mods folder (beside the Recompilations folder).
    pub root: RootFn,
    /// resources/vr/vr-mods.json.
    pub catalog_file: PathBuf,
    pub events: Arc<EventBus>,
    /// Open a folder in Explorer (fails with the shell's message).
    pub open_path: OpenPathFn,
    pub log: Logger,
    // --- seams (tests) ---
    pub fetch: Option<Fetch>,
    pub fetch_releases: Option<FetchReleasesFn>,
    pub fetch_readme: Option<FetchReadmeFn>,
    pub install: Option<InstallVrModFn>,
    pub remove: Option<RemoveVrModFn>,
    pub run: Option<Runner>,
    pub now: Option<NowFn>,
}

type Json = Map<String, Value>;

/// What <userData>/vr-mods.json holds: `{ version: 1, installed }`.
///
/// PORT-NOTE: the records stay the JSON they were read as (TS cast them without looking): fields this version does
/// not know, or of another type, are written back as they were. [`installed_of`] reads one.
#[derive(Debug, Clone, Default, PartialEq)]
struct StateFile {
    installed: IndexMap<String, Json>,
}

impl StateFile {
    fn get(&self, id: &str) -> Option<InstalledVrMod> {
        self.installed.get(id).map(|rec| installed_of(id, rec))
    }

    fn to_json(&self) -> anyhow::Result<String> {
        // JSON.stringify(st, null, 2).
        Ok(serde_json::to_string_pretty(
            &json!({ "version": 1, "installed": self.installed }),
        )?)
    }
}

fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

fn shown(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// `new Error(tMain(key))`.
fn tm_err(key: &str) -> anyhow::Error {
    anyhow!(t_main(key, None))
}

/// `typeof v === 'string' ? v : ''`.
fn str_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

/// `typeof v === 'string' && v ? v : null`.
fn str_or_null(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The strings of a list (anything else in it dropped); empty when it is no list.
fn list_of(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// What [`parse_catalog`] reads (the TS returned an inline `{ mods, source, updated }`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VrModCatalog {
    pub mods: Vec<VrModEntry>,
    pub source: String,
    pub updated: Option<String>,
}

/// The list's entries, dropping anything malformed (the file is generated, but never trusted blindly).
pub fn parse_catalog(text: &str) -> anyhow::Result<VrModCatalog> {
    let data: Value = serde_json::from_str(text)?;
    let Some(list) = data.get("mods").and_then(Value::as_array) else {
        return Err(anyhow!("not a VR mod list"));
    };
    let mut mods: Vec<VrModEntry> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for m in list {
        let (Some(id), Some(title)) = (
            m.get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty()),
            m.get("title").and_then(Value::as_str),
        ) else {
            continue;
        };
        if !seen.insert(id) {
            continue;
        }
        let github = m.get("github").and_then(|gh| {
            Some(VrModGithub {
                owner: gh.get("owner")?.as_str()?.to_string(),
                repo: gh.get("repo")?.as_str()?.to_string(),
                tag: str_or_null(gh.get("tag")),
            })
        });
        mods.push(VrModEntry {
            id: id.to_string(),
            title: title.to_string(),
            author: str_of(m.get("author")),
            date: str_or_null(m.get("date")),
            status: str_of(m.get("status")),
            kind: m
                .get("kind")
                .and_then(Value::as_str)
                .and_then(|kind| kind.parse().ok())
                .unwrap_or(VrModKind::Debut),
            tags: list_of(m.get("tags")),
            summary: str_of(m.get("summary")),
            highlights: list_of(m.get("highlights")),
            page: str_or_null(m.get("page")),
            github,
            thread: str_or_null(m.get("thread")),
            video: str_or_null(m.get("video")),
            reddit: str_or_null(m.get("reddit")),
            outside: m.get("outside").and_then(Value::as_bool) == Some(true),
            accent: str_or_null(m.get("accent")),
        });
    }
    Ok(VrModCatalog {
        mods,
        source: str_of(data.get("source")),
        updated: str_or_null(data.get("updated")),
    })
}

fn parse_state(text: &str) -> anyhow::Result<StateFile> {
    let data: Value = serde_json::from_str(text)?;
    let mut installed: IndexMap<String, Json> = IndexMap::new();
    if let Some(records) = data.get("installed").and_then(Value::as_object) {
        for (id, rec) in records {
            let Some(rec) = rec.as_object() else {
                continue;
            };
            let is_text = |key: &str| rec.get(key).is_some_and(Value::is_string);
            if !is_text("dir") || !is_text("tag") {
                continue;
            }
            let mut r = rec.clone();
            // (A key that is there keeps its place, as in the TS spread.)
            r.insert("id".to_string(), json!(id));
            if !is_text("title") {
                r.insert("title".to_string(), json!(id));
            }
            if !is_text("repo") {
                r.insert("repo".to_string(), json!(""));
            }
            if !rec.get("releaseFiles").is_some_and(Value::is_array) {
                r.insert("releaseFiles".to_string(), json!([]));
            }
            installed.insert(id.clone(), r);
        }
    }
    Ok(StateFile { installed })
}

/// A record of the state file, typed. A field that is missing or of another type reads as empty.
fn installed_of(id: &str, rec: &Json) -> InstalledVrMod {
    let bytes = |key: &str| -> Option<i64> {
        let n = rec.get(key)?;
        n.as_i64().or_else(|| n.as_f64().map(|n| n as i64))
    };
    InstalledVrMod {
        id: id.to_string(),
        title: str_of(rec.get("title")),
        repo: str_of(rec.get("repo")),
        dir: str_of(rec.get("dir")),
        tag: str_of(rec.get("tag")),
        published_at: rec
            .get("publishedAt")
            .and_then(Value::as_str)
            .map(str::to_string),
        asset: str_of(rec.get("asset")),
        download_bytes: bytes("downloadBytes").unwrap_or(0),
        disk_bytes: bytes("diskBytes"),
        sha256: str_of(rec.get("sha256")),
        verified: rec
            .get("verified")
            .and_then(Value::as_str)
            .and_then(|v| v.parse().ok())
            .unwrap_or(InstalledVrModVerified::Unverified),
        release_files: list_of(rec.get("releaseFiles")),
        installed_at: str_of(rec.get("installedAt")),
        updated_at: str_of(rec.get("updatedAt")),
    }
}

/// A downloaded mod the list no longer has: shown from what was remembered.
fn stub_mod(rec: &InstalledVrMod) -> VrModEntry {
    let mut parts = rec.repo.split('/');
    let owner = parts.next().unwrap_or("").to_string();
    let repo = parts.next().unwrap_or("").to_string();
    let on_github = !owner.is_empty() && !repo.is_empty();
    VrModEntry {
        id: rec.id.clone(),
        title: rec.title.clone(),
        author: owner.clone(),
        date: None,
        status: rec.tag.clone(),
        kind: VrModKind::Debut,
        tags: Vec::new(),
        summary: t_main("mainVrMods.noLongerListed", None),
        highlights: Vec::new(),
        page: on_github.then(|| format!("https://github.com/{owner}/{repo}")),
        github: on_github.then_some(VrModGithub {
            owner,
            repo,
            tag: None,
        }),
        thread: None,
        video: None,
        reddit: None,
        outside: false,
        accent: None,
    }
}

/// `{ pattern: null, previousName, previousTag, tag }`: what picking a file goes by.
fn hint_of(rec: Option<&InstalledVrMod>, tag: Option<&str>) -> AssetHint {
    AssetHint {
        pattern: None,
        previous_name: rec.map(|r| r.asset.clone()).filter(|a| !a.is_empty()),
        previous_tag: rec.map(|r| r.tag.clone()),
        tag: tag.map(str::to_string),
    }
}

/// What the republished test reads of an installed mod.
fn release_of(rec: &InstalledVrMod) -> InstalledRelease {
    InstalledRelease {
        tag: rec.tag.clone(),
        asset: Some(rec.asset.clone()),
        download_bytes: u64::try_from(rec.download_bytes).ok(),
        sha256: Some(rec.sha256.clone()),
        published_at: rec.published_at.clone(),
    }
}

/// The newest release with a file PlayOut can keep; a mod with only pre-releases gets its newest pre-release.
fn newest<'r>(
    releases: &'r [GhRelease],
    installed: Option<&InstalledVrMod>,
) -> Option<&'r GhRelease> {
    let hint = hint_of(installed, None);
    let has_download = |r: &GhRelease| -> bool {
        pick_vr_asset(&r.assets, &hint_of(installed, Some(&r.tag_name))).is_some()
    };
    let latest = |allow_pre: Option<bool>| {
        latest_release(
            releases,
            installed.map(|r| r.tag.as_str()),
            &hint,
            LatestReleaseOptions {
                has_download: Some(&has_download),
                allow_pre,
            },
        )
    };
    latest(None).or_else(|| latest(Some(true)))
}

fn to_release(r: &GhRelease, installed: Option<&InstalledVrMod>) -> VrModRelease {
    let picked = pick_vr_asset(&r.assets, &hint_of(installed, Some(&r.tag_name)));
    VrModRelease {
        tag: r.tag_name.clone(),
        name: r
            .name
            .as_deref()
            .map(js_trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&r.tag_name)
            .to_string(),
        published_at: r.published_at.clone(),
        prerelease: r.prerelease,
        notes: r.body.clone().unwrap_or_default(),
        url: r.html_url.clone(),
        asset: picked.map(|picked| RecompReleaseAsset {
            sha256: sha256_from_digest(picked.asset.digest.as_deref()),
            name: picked.asset.name,
            size: picked.asset.size,
        }),
        newest: None,
        pins: None,
    }
}

/// A report of `id` with nothing but its phase.
fn base(id: &str, phase: VrModProgressPhase) -> VrModProgress {
    VrModProgress {
        id: id.to_string(),
        phase,
        progress: None,
        bytes: None,
        total: None,
        message: None,
        warning: None,
    }
}

/// Whether a mod whose last report is `p` is being downloaded or removed.
fn is_busy(p: &VrModProgress) -> bool {
    !matches!(
        p.phase,
        VrModProgressPhase::Done | VrModProgressPhase::Failed
    )
}

/// Why a download of a busy mod is refused.
fn busy_message(phase: VrModProgressPhase) -> String {
    t_main(
        if phase == VrModProgressPhase::Removing {
            "mainVrMods.beingRemoved"
        } else {
            "mainVrMods.alreadyDownloading"
        },
        None,
    )
}

/// Why removing a busy mod is refused.
fn remove_busy_message(phase: VrModProgressPhase) -> String {
    t_main(
        if phase == VrModProgressPhase::Removing {
            "mainVrMods.alreadyRemoving"
        } else {
            "mainVrMods.downloadingWait"
        },
        None,
    )
}

/// One download waiting for its turn: the mod's id and the release chosen (None: the newest).
type Job = (String, Option<String>);

struct Inner {
    weak: Weak<Inner>,
    deps: VrModsServiceDeps,
    controller: CancellationToken,
    state_file: PathBuf,
    /// The last report of each mod.
    progress: Mutex<HashMap<String, VrModProgress>>,
    updates: Mutex<IndexMap<String, String>>,
    /// The downloads waiting: one task works through them in order (made with the first one).
    queue: Mutex<Option<UnboundedSender<Job>>>,
    /// Held by the change of the state file under way (tokio's mutex hands it out in the order it was asked for).
    write_turn: tokio::sync::Mutex<()>,
    disposed: AtomicBool,
    /// The mod list once read; a list that could not be read is tried again the next time.
    catalog: tokio::sync::Mutex<Option<Arc<VrModCatalog>>>,
    dirs_healed: AtomicBool,
}

impl Inner {
    fn log(&self) -> &Logger {
        &self.deps.log
    }

    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn now_fn(&self) -> NowFn {
        self.deps
            .now
            .clone()
            .unwrap_or_else(|| Arc::new(|| Utc::now()))
    }

    async fn catalog(&self) -> Arc<VrModCatalog> {
        let mut kept = self.catalog.lock().await;
        if let Some(catalog) = kept.as_ref() {
            return catalog.clone();
        }
        let file = &self.deps.catalog_file;
        let read = match tokio::fs::read(file).await {
            Ok(bytes) => parse_catalog(&String::from_utf8_lossy(&bytes)),
            Err(err) => Err(err.into()),
        };
        match read {
            Ok(catalog) => kept.insert(Arc::new(catalog)).clone(),
            Err(err) => {
                self.log()
                    .warn(format!("VR mod list {}: {}", shown(file), message(&err)));
                Arc::new(VrModCatalog::default())
            }
        }
    }

    /// Installed mods whose folder is gone while the VR Mods folder holds one of that name (the user moved the
    /// PlayOut folder): their records point there. Checked once per start.
    async fn heal_moved_dirs(&self, mut st: StateFile) -> StateFile {
        if self.dirs_healed.swap(true, Ordering::SeqCst) {
            return st;
        }
        let root = (self.deps.root)().await;
        if root.as_os_str().is_empty() {
            return st;
        }
        let mut fixes: IndexMap<String, String> = IndexMap::new();
        for (id, rec) in &st.installed {
            let dir = str_of(rec.get("dir"));
            if dir.is_empty() || Path::new(&dir).exists() {
                continue;
            }
            let here = match Path::new(&dir).file_name() {
                Some(name) => root.join(name),
                None => root.clone(),
            };
            if here.exists() {
                fixes.insert(id.clone(), shown(here));
            }
        }
        if fixes.is_empty() {
            return st;
        }
        fn point(st: &mut StateFile, id: &str, dir: &str) {
            if let Some(rec) = st.installed.get_mut(id) {
                rec.insert("dir".to_string(), json!(dir));
            }
        }
        for (id, dir) in &fixes {
            let old = str_of(st.installed.get(id).and_then(|rec| rec.get("dir")));
            self.log()
                .info(format!("VR mod {id}: {old} is gone; it is {dir} now"));
            point(&mut st, id, dir);
        }
        let saved = self
            .update_state(|s| {
                for (id, dir) in &fixes {
                    point(s, id, dir);
                }
            })
            .await;
        if let Err(err) = saved {
            self.log().warn(format!(
                "VR mod folders could not be saved: {}",
                message(&err)
            ));
        }
        st
    }

    async fn read_state(&self) -> StateFile {
        // After the changes asked for so far.
        let read = {
            let _turn = self.write_turn.lock().await;
            tokio::fs::read(&self.state_file).await
        };
        let failed = match read {
            Ok(bytes) => match parse_state(&String::from_utf8_lossy(&bytes)) {
                Ok(st) => return self.heal_moved_dirs(st).await,
                Err(err) => message(&err),
            },
            Err(err) if is_missing(&err) => return StateFile::default(),
            Err(err) => err.to_string(),
        };
        self.log().warn(format!(
            "{}: {failed}; read as empty",
            shown(&self.state_file)
        ));
        StateFile::default()
    }

    /// Change the state file: serialized, written through a temp file.
    async fn update_state(&self, f: impl FnOnce(&mut StateFile) + Send) -> anyhow::Result<()> {
        let _turn = self.write_turn.lock().await;
        let mut st = match tokio::fs::read(&self.state_file).await {
            Ok(bytes) => parse_state(&String::from_utf8_lossy(&bytes)).unwrap_or_default(),
            Err(_) => StateFile::default(),
        };
        f(&mut st);
        tokio::fs::create_dir_all(&self.deps.user_data).await?;
        let tmp = PathBuf::from(format!(
            "{}.{}.tmp",
            shown(&self.state_file),
            std::process::id()
        ));
        tokio::fs::write(&tmp, st.to_json()?).await?;
        rename_retry(&tmp, &self.state_file, RenameRetryOptions::default()).await?;
        Ok(())
    }

    fn http_cache(&self) -> CachedFetchDeps {
        CachedFetchDeps {
            fetch: self.deps.fetch.clone(),
            signal: Some(self.controller.clone()),
            ..CachedFetchDeps::new(
                self.deps.user_data.join("cache").join("vr-mods"),
                self.log().clone(),
            )
        }
    }

    fn report(&self, p: VrModProgress) {
        self.progress.lock().insert(p.id.clone(), p.clone());
        self.deps.events.emit(PlayOutEvent::VrModsProgress(p));
    }

    /// The phase of `id` while it is being downloaded or removed.
    fn busy(&self, id: &str) -> Option<VrModProgressPhase> {
        self.progress
            .lock()
            .get(id)
            .filter(|p| is_busy(p))
            .map(|p| p.phase)
    }

    /// `if (busy(id)) throw ...; report(p)`, in one step: of two calls at the same moment one is refused.
    fn claim(
        &self,
        p: VrModProgress,
        refusal: fn(VrModProgressPhase) -> String,
    ) -> anyhow::Result<()> {
        {
            let mut progress = self.progress.lock();
            if let Some(current) = progress.get(&p.id).filter(|current| is_busy(current)) {
                return Err(anyhow!(refusal(current.phase)));
            }
            progress.insert(p.id.clone(), p.clone());
        }
        self.deps.events.emit(PlayOutEvent::VrModsProgress(p));
        Ok(())
    }

    fn changed(&self, ids: Vec<String>) {
        self.deps
            .events
            .emit(PlayOutEvent::VrModsChanged(VrModsChangedPayload { ids }));
    }

    fn forget_update(&self, id: &str) {
        self.updates.lock().shift_remove(id);
    }

    async fn mod_of(&self, id: &str) -> Option<VrModEntry> {
        let catalog = self.catalog().await;
        if let Some(hit) = catalog.mods.iter().find(|m| m.id == id) {
            return Some(hit.clone());
        }
        self.read_state().await.get(id).as_ref().map(stub_mod)
    }

    async fn require_github(&self, id: &str) -> anyhow::Result<(VrModEntry, String)> {
        let Some(mod_) = self.mod_of(id).await else {
            return Err(tm_err("mainVrMods.notListed"));
        };
        let Some(repo) = vr_mod_repo(&mod_) else {
            return Err(anyhow!(t_main(
                "mainVrMods.notOnGithub",
                Some(&translate_vars! { "title" => &mod_.title }),
            )));
        };
        Ok((mod_, repo))
    }

    async fn releases_of(&self, repo: &str, force: bool) -> anyhow::Result<Vec<GhRelease>> {
        let cache = self.http_cache();
        match &self.deps.fetch_releases {
            Some(fetch) => fetch(RecompHost::Github, repo.to_string(), cache, force).await,
            None => {
                let options = FetchReleasesOptions { force: Some(force) };
                fetch_releases(RecompHost::Github, repo, &cache, options).await
            }
        }
    }

    fn enqueue(&self, id: &str, tag: Option<&str>) -> anyhow::Result<()> {
        self.claim(base(id, VrModProgressPhase::Queued), busy_message)?;
        let job: Job = (id.to_string(), tag.map(str::to_string));
        let mut queue = self.queue.lock();
        // Given back when there is no task to take it (none made yet, or its runtime is gone).
        let waiting = match queue.as_ref() {
            Some(tx) => tx.send(job).err().map(|unsent| unsent.0),
            None => Some(job),
        };
        if let Some(job) = waiting {
            let (tx, mut rx) = unbounded_channel::<Job>();
            let weak = self.weak.clone();
            tokio::spawn(async move {
                while let Some((id, tag)) = rx.recv().await {
                    let Some(me) = weak.upgrade() else {
                        break;
                    };
                    me.run_install(&id, tag.as_deref()).await;
                }
            });
            let _ = tx.send(job);
            *queue = Some(tx);
        }
        Ok(())
    }

    async fn run_install(&self, id: &str, tag: Option<&str>) {
        if self.disposed() {
            return;
        }
        if let Err(err) = crate::main_process::caught(self.run_install_steps(id, tag)).await {
            // (Not when the install has reported its failure itself.)
            if self.busy(id).is_some() || !self.progress.lock().contains_key(id) {
                self.report(VrModProgress {
                    message: Some(message(&err)),
                    ..base(id, VrModProgressPhase::Failed)
                });
            }
            self.log().warn(format!("{id}: {}", message(&err)));
        }
    }

    async fn run_install_steps(&self, id: &str, tag: Option<&str>) -> anyhow::Result<()> {
        let tag = tag.filter(|tag| !tag.is_empty());
        let (mod_, repo) = self.require_github(id).await?;
        let previous = self.read_state().await.get(id);
        self.report(VrModProgress {
            message: Some(t_main("mainVrMods.lookingForRelease", None)),
            ..base(id, VrModProgressPhase::Checking)
        });
        let releases = self.releases_of(&repo, false).await?;
        let release = match tag {
            Some(tag) => releases
                .iter()
                .find(|r| !r.draft && same_tag(&r.tag_name, tag)),
            None => newest(&releases, previous.as_ref()),
        };
        let Some(release) = release else {
            return Err(anyhow!(match tag {
                Some(tag) => t_main(
                    "mainVrMods.releaseNotFound",
                    Some(&translate_vars! { "tag" => tag, "title" => &mod_.title }),
                ),
                None => t_main(
                    "mainVrMods.noRelease",
                    Some(&translate_vars! { "title" => &mod_.title }),
                ),
            }));
        };
        let up_to_date = previous.as_ref().is_some_and(|previous| {
            tag.is_none()
                && same_tag(&release.tag_name, &previous.tag)
                && !is_republished(
                    release,
                    &release_of(previous),
                    &hint_of(Some(previous), None),
                )
        });
        if up_to_date {
            self.forget_update(id);
            self.report(VrModProgress {
                progress: Some(1.0),
                message: Some(t_main(
                    "mainVrMods.upToDate",
                    Some(&translate_vars! { "title" => &mod_.title }),
                )),
                ..base(id, VrModProgressPhase::Done)
            });
            self.changed(vec![id.to_string()]);
            return Ok(());
        }
        let root = (self.deps.root)().await;
        let http = HttpDeps {
            fetch: self.deps.fetch.clone(),
            signal: Some(self.controller.clone()),
            ..HttpDeps::new(self.log().clone())
        };
        let playout_dir = vr_playout_dir(&root);
        // PORT-NOTE: the install's own 'done' report waits until the record is stored. In TS nothing could run
        // between that report and the write being queued; here another thread could remove the mod, or read the list
        // without it, in that moment. (A record that cannot be stored now ends as 'failed', where TS had already
        // said 'done' and only logged it.)
        let finished: Arc<Mutex<Option<VrModProgress>>> = Arc::new(Mutex::new(None));
        let install_deps = VrInstallDeps {
            cache_dir: playout_dir.join("cache"),
            seven_zip: {
                let http = http.clone();
                Arc::new(move || {
                    let (dir, http) = (playout_dir.clone(), http.clone());
                    async move { ensure_seven_zip(dir, http).await }.boxed()
                })
            },
            root,
            http,
            run: match &self.deps.run {
                Some(run) => run.clone(),
                None => Arc::new(run_process),
            },
            log: self.log().clone(),
            on_progress: {
                let finished = finished.clone();
                let weak = self.weak.clone();
                Arc::new(move |p: VrModProgress| {
                    if p.phase == VrModProgressPhase::Done {
                        *finished.lock() = Some(p);
                    } else if let Some(me) = weak.upgrade() {
                        me.report(p);
                    }
                })
            },
            now: Some(self.now_fn()),
            free_space: None,
        };
        let record = match &self.deps.install {
            Some(install) => install(mod_, release.clone(), previous, install_deps).await?,
            None => install_vr_mod(&mod_, release, previous.as_ref(), &install_deps).await?,
        };
        let Value::Object(mut record) = serde_json::to_value(&record)? else {
            return Err(anyhow!("{id}: not a record"));
        };
        self.update_state(|s| {
            // The first download's time stays.
            if let Some(at) = s
                .installed
                .get(id)
                .and_then(|kept| kept.get("installedAt"))
                .filter(|at| !at.is_null())
            {
                record.insert("installedAt".to_string(), at.clone());
            }
            s.installed.insert(id.to_string(), record);
        })
        .await?;
        self.forget_update(id);
        let done = finished.lock().take();
        if let Some(done) = done {
            self.report(done);
        }
        self.changed(vec![id.to_string()]);
        Ok(())
    }

    /// Delete `id`'s folder and forget it; whether it was downloaded at all.
    async fn remove_steps(&self, id: &str) -> anyhow::Result<bool> {
        let Some(rec) = self.read_state().await.get(id) else {
            return Ok(false);
        };
        let root = (self.deps.root)().await;
        let deps = VrRemoveDeps {
            cache_dir: vr_playout_dir(&root).join("cache"),
            root,
            log: self.log().clone(),
            now: Some(self.now_fn()),
        };
        match &self.deps.remove {
            Some(remove) => remove(rec, deps).await?,
            None => remove_vr_mod_files(&rec, deps).await?,
        }
        self.update_state(|s| {
            s.installed.shift_remove(id);
        })
        .await?;
        self.forget_update(id);
        Ok(true)
    }

    async fn run_remove(&self, id: &str) -> anyhow::Result<()> {
        match crate::main_process::caught(self.remove_steps(id)).await {
            Ok(removed) => {
                self.report(base(id, VrModProgressPhase::Done));
                if removed {
                    self.changed(vec![id.to_string()]);
                }
                Ok(())
            }
            Err(err) => {
                self.report(VrModProgress {
                    message: Some(t_main(
                        "mainVrMods.removeFailed",
                        Some(&translate_vars! { "error" => message(&err) }),
                    )),
                    ..base(id, VrModProgressPhase::Failed)
                });
                Err(err)
            }
        }
    }
}

/// The VR mods service: see the top of the file.
pub struct VrModsService {
    inner: Arc<Inner>,
}

pub fn create_vr_mods_service(deps: VrModsServiceDeps) -> VrModsService {
    VrModsService {
        inner: Arc::new_cyclic(|weak| Inner {
            weak: weak.clone(),
            controller: CancellationToken::new(),
            state_file: deps.user_data.join("vr-mods.json"),
            progress: Mutex::new(HashMap::new()),
            updates: Mutex::new(IndexMap::new()),
            queue: Mutex::new(None),
            write_turn: tokio::sync::Mutex::new(()),
            disposed: AtomicBool::new(false),
            catalog: tokio::sync::Mutex::new(None),
            dirs_healed: AtomicBool::new(false),
            deps,
        }),
    }
}

impl VrModsService {
    /// The list, the VR Mods folder and what is downloaded (a downloaded mod the list dropped included).
    pub async fn get_vr_mods(&self) -> anyhow::Result<VrModsView> {
        let me = &self.inner;
        let (catalog, st) = futures::join!(me.catalog(), me.read_state());
        let installed: IndexMap<String, InstalledVrMod> = st
            .installed
            .iter()
            .map(|(id, rec)| (id.clone(), installed_of(id, rec)))
            .collect();
        let listed: HashSet<&str> = catalog.mods.iter().map(|m| m.id.as_str()).collect();
        let mut mods = catalog.mods.clone();
        mods.extend(
            installed
                .values()
                .filter(|rec| !listed.contains(rec.id.as_str()))
                .map(stub_mod),
        );
        let root = shown((me.deps.root)().await);
        let updates = me.updates.lock().clone();
        Ok(VrModsView {
            root,
            source: catalog.source.clone(),
            updated: catalog.updated.clone(),
            mods,
            installed,
            updates,
        })
    }

    /// A GitHub mod's releases, each with the file PlayOut would download.
    pub async fn get_vr_mod_releases(&self, id: &str) -> anyhow::Result<Vec<VrModRelease>> {
        let me = &self.inner;
        let (_, repo) = me.require_github(id).await?;
        let installed = me.read_state().await.get(id);
        let releases = me.releases_of(&repo, false).await?;
        Ok(releases
            .iter()
            .filter(|r| !r.draft)
            .map(|r| to_release(r, installed.as_ref()))
            .collect())
    }

    /// A GitHub mod's README as Markdown ('' when it has none or GitHub cannot be reached).
    pub async fn get_vr_mod_readme(&self, id: &str) -> anyhow::Result<String> {
        let me = &self.inner;
        let (_, repo) = me.require_github(id).await?;
        let cache = me.http_cache();
        Ok(match &me.deps.fetch_readme {
            Some(fetch) => fetch(RecompHost::Github, repo, cache).await,
            None => fetch_readme(RecompHost::Github, &repo, &cache).await,
        })
    }

    /// Download a GitHub mod (`tag`: that release, else the newest). Answers once it waits in the queue.
    pub async fn download_vr_mod(&self, id: &str, tag: Option<&str>) -> anyhow::Result<()> {
        let me = &self.inner;
        if let Some(phase) = me.busy(id) {
            return Err(anyhow!(busy_message(phase)));
        }
        me.require_github(id).await?;
        me.enqueue(id, tag)
    }

    /// Bring a downloaded mod to its newest release. Answers once it waits in the queue.
    pub async fn update_vr_mod(&self, id: &str) -> anyhow::Result<()> {
        let me = &self.inner;
        if let Some(phase) = me.busy(id) {
            return Err(anyhow!(busy_message(phase)));
        }
        if !me.read_state().await.installed.contains_key(id) {
            return Err(tm_err("mainVrMods.notDownloaded"));
        }
        me.enqueue(id, None)
    }

    /// Ask GitHub about every downloaded mod: the newer release of each that has one, by id.
    pub async fn check_vr_mod_updates(&self) -> anyhow::Result<IndexMap<String, String>> {
        let me = &self.inner;
        let st = me.read_state().await;
        for (id, rec) in &st.installed {
            if me.disposed() {
                break;
            }
            let rec = installed_of(id, rec);
            if rec.repo.is_empty() {
                continue;
            }
            match me.releases_of(&rec.repo, true).await {
                Ok(releases) => {
                    let latest = newest(&releases, Some(&rec)).filter(|latest| {
                        is_newer(&latest.tag_name, &rec.tag, &releases)
                            || is_republished(latest, &release_of(&rec), &hint_of(Some(&rec), None))
                    });
                    match latest {
                        Some(latest) => {
                            me.updates
                                .lock()
                                .insert(id.clone(), latest.tag_name.clone());
                        }
                        None => me.forget_update(id),
                    }
                }
                Err(err) => me
                    .log()
                    .warn(format!("update check of {id}: {}", message(&err))),
            }
        }
        me.changed(st.installed.keys().cloned().collect());
        let updates = me.updates.lock().clone();
        Ok(updates)
    }

    /// Delete a downloaded mod's folder (the player's files in it are backed up first).
    pub async fn remove_vr_mod(&self, id: &str) -> anyhow::Result<()> {
        // Busy for the whole removal (set before the first await): a download or update of the same mod is refused
        // until the folder and its record are gone, and the UI disables its buttons meanwhile.
        self.inner.claim(
            VrModProgress {
                message: Some(t_main("mainVrMods.removing", None)),
                ..base(id, VrModProgressPhase::Removing)
            },
            remove_busy_message,
        )?;
        // PORT-NOTE: a task of its own, so that it ends (and the mod is free again) even when the caller stops
        // waiting: a JS promise goes on, a dropped Rust future does not.
        let me = self.inner.clone();
        let id = id.to_string();
        crate::main_process::spawn_awaited(async move { me.run_remove(&id).await }).await?
    }

    /// Open a downloaded mod's folder in Explorer; without an id, the VR Mods folder (made when missing).
    pub async fn open_vr_mod_folder(&self, id: Option<&str>) -> anyhow::Result<()> {
        let me = &self.inner;
        if let Some(id) = id.filter(|id| !id.is_empty()) {
            let Some(rec) = me.read_state().await.get(id) else {
                return Err(tm_err("mainVrMods.notDownloaded"));
            };
            return (me.deps.open_path)(Path::new(&rec.dir)).await;
        }
        let root = (me.deps.root)().await;
        tokio::fs::create_dir_all(&root).await?;
        (me.deps.open_path)(&root).await
    }

    /// Stop: what is being fetched or downloaded is given up, and nothing waiting is started.
    pub fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        self.inner.controller.cancel();
    }
}
