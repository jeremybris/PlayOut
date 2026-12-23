//! VR mods in the mock (the core's vr_mods): a few entries shaped like the real list. Final Fantasy 16 VR is
//! downloaded one release behind (its update shows); Edge of Eternity VR and the UEVR nightly are GitHub mods to
//! download; the Silent Hill f profile ships a .uevrz kept as it is; Star Wars Pinball is Quest-only (an .apk, so no
//! download here); Silent Hill Townfall VR is on Nexus Mods (Open page only). Downloads walk through the real phases
//! with 'vr-mods:progress'; every change emits 'vr-mods:changed'.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::recomp::RecompReleaseAsset;
use playout_shared::types::{PlayOutEvent, VrModsChangedPayload};
use playout_shared::vr_mods::{
    vr_mod_repo, InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModGithub, VrModKind,
    VrModProgress, VrModProgressPhase, VrModRelease, VrModsView,
};
use regex::Regex;

use super::data::strings;
use super::emitter::MockEmitter;
use super::metadata_cloud::iso_now;
use super::{js_round, MockLog};
use crate::rt;

pub struct VrModsMockDeps {
    pub emitter: MockEmitter,
    pub log: Option<MockLog>,
}

pub const MOCK_VR_ROOT: &str = "C:\\Games\\PlayOut\\VR Mods";
pub const FF16_VR: &str = "final-fantasy-16-vr";
pub const EDGE_VR: &str = "edge-of-eternity-vr";
pub const UEVR_NIGHTLY: &str = "uevr-nightly";
pub const SILENT_HILL_F_PROFILE: &str = "silent-hill-f-uevr-profile";
pub const PINBALL_QUEST: &str = "star-wars-pinball-vr-quest";
pub const TOWNFALL_NEXUS: &str = "silent-hill-townfall-vr";

const STEP_MS: u64 = 300;
const DOWNLOAD_TICKS: u64 = 8;
/// How long one mock download takes from 'checking' to 'done'.
pub const VR_DOWNLOAD_MS: u64 = STEP_MS * (4 + DOWNLOAD_TICKS);
const MB: f64 = 1024.0 * 1024.0;
const UNVERIFIED_WARNING: &str =
    "This download has no published checksum, so PlayOut could not verify it.";

fn sha(c: &str) -> String {
    c.repeat(64)
}

/// An entry with the list's defaults; the catalog lays the rest over it.
fn entry(id: &str, title: &str) -> VrModEntry {
    VrModEntry {
        id: id.to_string(),
        title: title.to_string(),
        author: String::new(),
        date: Some("2026-10-29".to_string()),
        status: String::new(),
        kind: VrModKind::Debut,
        tags: strings(&["PCVR"]),
        summary: String::new(),
        highlights: Vec::new(),
        page: None,
        github: None,
        thread: Some(
            "https://discord.com/channels/747967102895390741/1565211785726795876".to_string(),
        ),
        video: None,
        reddit: None,
        outside: false,
        accent: None,
    }
}

/// The entry's page and repository on GitHub, over its other fields.
fn on_github(entry: VrModEntry, owner: &str, repo: &str, tag: Option<&str>) -> VrModEntry {
    let release = tag
        .map(|tag| format!("/releases/tag/{tag}"))
        .unwrap_or_default();
    VrModEntry {
        page: Some(format!("https://github.com/{owner}/{repo}{release}")),
        github: Some(VrModGithub {
            owner: owner.to_string(),
            repo: repo.to_string(),
            tag: tag.map(str::to_string),
        }),
        ..entry
    }
}

fn catalog() -> Vec<VrModEntry> {
    vec![
        on_github(
            VrModEntry {
                author: "markmon (mark-mon)".into(),
                status: "v0.9.0 beta".into(),
                kind: VrModKind::Alpha,
                accent: Some("#ff806c".into()),
                tags: strings(&[
                    "PCVR",
                    "VRS foveated rendering",
                    "third person, gamepad",
                ]),
                summary: "A Final Fantasy XVI VR mod released as v0.9.0 beta; the author thinks it is fully playable. VRS foveated rendering helps performance.".into(),
                highlights: strings(&[
                    "Quad views rendering tried and dropped",
                    "DLSS ghosting being worked on",
                ]),
                video: Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".into()),
                ..entry(FF16_VR, "Final Fantasy 16 VR")
            },
            "mark-mon",
            "final-fantasy-16-vr",
            None,
        ),
        on_github(
            VrModEntry {
                author: "markmon (mark-mon)".into(),
                status: "First build".into(),
                accent: Some("#baf56a".into()),
                tags: strings(&["PCVR", "gamepad", "third-person"]),
                summary: "VR mod for Edge of Eternity, a third-person action JRPG, played with a gamepad.".into(),
                highlights: strings(&["Gamepad play", "Part of a run of markmon releases"]),
                ..entry(EDGE_VR, "Edge of Eternity VR")
            },
            "mark-mon",
            "edge-of-eternity-vr",
            None,
        ),
        on_github(
            VrModEntry {
                author: "keton".into(),
                date: Some("2026-10-21".into()),
                status: "Profile v3".into(),
                kind: VrModKind::Profile,
                accent: Some("#8fd3ff".into()),
                tags: strings(&["PCVR", "UEVR profile", "motion controls"]),
                summary: "A UEVR profile with motion controls and a fixed HUD for Silent Hill f.".into(),
                reddit: Some(
                    "https://www.reddit.com/r/virtualreality/comments/1x0000/silent_hill_f_uevr/".into(),
                ),
                ..entry(SILENT_HILL_F_PROFILE, "Silent Hill f UEVR profile")
            },
            "keton",
            "silent-hill-f-uevr",
            Some("v3"),
        ),
        on_github(
            VrModEntry {
                author: "praydog".into(),
                date: Some("2026-10-12".into()),
                status: "Nightly 1123".into(),
                kind: VrModKind::Tool,
                accent: Some("#ffd477".into()),
                tags: strings(&["PCVR", "Unreal Engine", "injector"]),
                summary: "The universal Unreal Engine VR injector, nightly build.".into(),
                highlights: strings(&["Most UEVR profiles need a recent nightly"]),
                ..entry(UEVR_NIGHTLY, "UEVR nightly")
            },
            "praydog",
            "UEVR-nightly",
            None,
        ),
        on_github(
            VrModEntry {
                author: "questporter".into(),
                date: Some("2026-10-05".into()),
                status: "v1.2".into(),
                accent: Some("#c792ea".into()),
                tags: strings(&["Quest standalone", "native mod"]),
                summary: "A standalone Quest port, installed on the headset with SideQuest.".into(),
                outside: true,
                ..entry(PINBALL_QUEST, "Star Wars Pinball VR (Quest port)")
            },
            "questporter",
            "swpinball-quest",
            None,
        ),
        VrModEntry {
            author: "Ripper".into(),
            date: Some("2026-09-30".into()),
            status: "v1.0".into(),
            accent: Some("#ff9ec7".into()),
            tags: strings(&["PCVR", "motion controls"]),
            summary: "Full motion controls for Silent Hill Townfall, published on Nexus Mods.".into(),
            page: Some("https://www.nexusmods.com/silenthilltownfall/mods/122".into()),
            ..entry(TOWNFALL_NEXUS, "Silent Hill Townfall VR")
        },
    ]
}

fn asset(name: &str, size_mb: f64, sha256: Option<String>) -> Option<RecompReleaseAsset> {
    Some(RecompReleaseAsset {
        name: name.to_string(),
        size: js_round(size_mb * MB) as u64,
        sha256,
    })
}

fn release(tag: &str, published_at: &str, asset: Option<RecompReleaseAsset>) -> VrModRelease {
    VrModRelease {
        tag: tag.to_string(),
        name: tag.to_string(),
        published_at: Some(published_at.to_string()),
        prerelease: false,
        notes: format!("## {tag}\n\n- Fixes and improvements."),
        url: format!("https://github.com/example/releases/tag/{tag}"),
        asset,
        newest: None,
        pins: None,
    }
}

fn releases_for(id: &str) -> Vec<VrModRelease> {
    match id {
        FF16_VR => vec![
            release(
                "v0.9.0",
                "2026-10-29T18:00:00Z",
                asset("FF16VR-v0.9.0.zip", 42.0, Some(sha("a"))),
            ),
            release(
                "v0.8.0",
                "2026-10-20T18:00:00Z",
                asset("FF16VR-v0.8.0.zip", 40.0, Some(sha("b"))),
            ),
        ],
        EDGE_VR => vec![release(
            "v0.1.0",
            "2026-10-29T12:00:00Z",
            asset("EdgeOfEternityVR.zip", 18.0, Some(sha("c"))),
        )],
        SILENT_HILL_F_PROFILE => vec![release(
            "v3",
            "2026-10-21T09:00:00Z",
            asset("SilentHillf.uevrz", 0.4, None),
        )],
        UEVR_NIGHTLY => vec![VrModRelease {
            prerelease: true,
            ..release(
                "nightly-1123",
                "2026-10-12T03:00:00Z",
                asset("uevr.zip", 9.0, Some(sha("d"))),
            )
        }],
        PINBALL_QUEST => vec![release("v1.2", "2026-10-05T10:00:00Z", None)],
        _ => Vec::new(),
    }
}

fn readme_for(m: &VrModEntry) -> String {
    [
        &format!("# {}", m.title),
        "",
        &m.summary,
        "",
        "## Installing",
        "",
        "1. Download the release and unpack it next to the game.",
        "2. Start the game with your headset connected.",
        "",
        "PlayOut keeps the download in its VR Mods folder; follow these steps to use it.",
    ]
    .join("\n")
}

static NOT_IN_FILE_NAMES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*]+"#).expect("static regex"));

fn safe_folder(m: &VrModEntry) -> String {
    let title = NOT_IN_FILE_NAMES.replace_all(&m.title, " ");
    format!("{} ({})", title.trim(), m.id)
}

/// A mod's progress in a phase, with nothing else to say.
fn progress_of(id: &str, phase: VrModProgressPhase) -> VrModProgress {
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

#[derive(Default)]
struct State {
    installed: IndexMap<String, InstalledVrMod>,
    updates: IndexMap<String, String>,
    progress: HashMap<String, VrModProgress>,
    /// Downloads waiting for their turn (mod id, asked tag): one runs at a time, in the order asked.
    queue: VecDeque<(String, Option<String>)>,
    /// A task is working through the queue.
    downloading: bool,
}

impl State {
    fn phase(&self, id: &str) -> Option<VrModProgressPhase> {
        self.progress.get(id).map(|p| p.phase)
    }

    fn is_removing(&self, id: &str) -> bool {
        self.phase(id) == Some(VrModProgressPhase::Removing)
    }

    fn is_busy(&self, id: &str) -> bool {
        !matches!(
            self.phase(id),
            None | Some(VrModProgressPhase::Done | VrModProgressPhase::Failed)
        )
    }
}

struct Inner {
    deps: VrModsMockDeps,
    mods: Vec<VrModEntry>,
    releases: HashMap<String, Vec<VrModRelease>>,
    state: Mutex<State>,
}

/// The VR mods' part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct VrModsApi {
    inner: Arc<Inner>,
}

/// What [`create_vr_mods_mock`] returns.
#[derive(Clone)]
pub struct VrModsMock {
    pub api: VrModsApi,
}

pub fn create_vr_mods_mock(deps: VrModsMockDeps) -> VrModsMock {
    let mods = catalog();
    let releases = mods
        .iter()
        .map(|m| (m.id.clone(), releases_for(&m.id)))
        .collect();
    let mut state = State::default();
    // Final Fantasy 16 VR: downloaded one release behind.
    if let Some(m) = mods.iter().find(|m| m.id == FF16_VR) {
        state.installed.insert(
            FF16_VR.to_string(),
            InstalledVrMod {
                id: FF16_VR.to_string(),
                title: m.title.clone(),
                repo: "mark-mon/final-fantasy-16-vr".to_string(),
                dir: format!("{MOCK_VR_ROOT}\\{}", safe_folder(m)),
                tag: "v0.8.0".to_string(),
                published_at: Some("2026-10-20T18:00:00Z".to_string()),
                asset: "FF16VR-v0.8.0.zip".to_string(),
                download_bytes: (40.0 * MB) as i64,
                disk_bytes: Some((96.0 * MB) as i64),
                sha256: sha("b"),
                verified: InstalledVrModVerified::Github,
                release_files: strings(&["ff16vr.dll", "ff16vr.ini"]),
                installed_at: "2026-10-21T08:00:00Z".to_string(),
                updated_at: "2026-10-21T08:00:00Z".to_string(),
            },
        );
        state
            .updates
            .insert(FF16_VR.to_string(), "v0.9.0".to_string());
    }
    VrModsMock {
        api: VrModsApi {
            inner: Arc::new(Inner {
                deps,
                mods,
                releases,
                state: Mutex::new(state),
            }),
        },
    }
}

impl Inner {
    fn log(&self, line: &str) {
        if let Some(log) = &self.deps.log {
            log(line);
        }
    }

    fn report(&self, p: VrModProgress) {
        self.state.lock().progress.insert(p.id.clone(), p.clone());
        self.deps.emitter.emit(PlayOutEvent::VrModsProgress(p));
    }

    fn changed(&self, ids: Vec<String>) {
        self.deps
            .emitter
            .emit(PlayOutEvent::VrModsChanged(VrModsChangedPayload { ids }));
    }

    fn require_mod(&self, id: &str) -> ApiResult<&VrModEntry> {
        self.mods
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| ApiError::new(format!("Unknown VR mod {id}")))
    }

    fn require_github(&self, id: &str) -> ApiResult<&VrModEntry> {
        let m = self.require_mod(id)?;
        if m.github.is_none() {
            return Err(ApiError::new(format!(
                "{} is not on GitHub: open its page to get it.",
                m.title
            )));
        }
        Ok(m)
    }

    fn releases_of(&self, id: &str) -> &[VrModRelease] {
        self.releases.get(id).map(Vec::as_slice).unwrap_or_default()
    }

    /// The newest release with a file to download, test builds only when there is no other.
    fn newest(&self, id: &str) -> Option<&VrModRelease> {
        let list = || self.releases_of(id).iter().filter(|r| r.asset.is_some());
        list().find(|r| !r.prerelease).or_else(|| list().next())
    }

    async fn run_download(&self, id: &str, tag: Option<&str>) -> ApiResult<()> {
        use VrModProgressPhase::{
            Checking, Done, Downloading, Extracting, Failed, Installing, Verifying,
        };
        let m = self.require_mod(id)?;
        let tag = tag.filter(|tag| !tag.is_empty());
        self.report(VrModProgress {
            message: Some("Looking for the newest release…".to_string()),
            ..progress_of(id, Checking)
        });
        rt::sleep_ms(STEP_MS).await;
        let r = match tag {
            Some(tag) => self.releases_of(id).iter().find(|r| r.tag == tag),
            None => self.newest(id),
        };
        let Some((r, asset)) = r.and_then(|r| Some((r, r.asset.as_ref()?))) else {
            self.report(VrModProgress {
                message: Some(format!(
                    "{} has no release PlayOut can download (it may be for Quest, or packed in a way PlayOut cannot open): open its page.",
                    m.title
                )),
                ..progress_of(id, Failed)
            });
            return Ok(());
        };
        let previous = self.state.lock().installed.get(id).cloned();
        if tag.is_none() && previous.as_ref().is_some_and(|p| p.tag == r.tag) {
            self.report(VrModProgress {
                progress: Some(1.0),
                message: Some(format!("{} is up to date", m.title)),
                ..progress_of(id, Done)
            });
            return Ok(());
        }
        let total = asset.size as i64;
        let warning = asset
            .sha256
            .is_none()
            .then(|| UNVERIFIED_WARNING.to_string());
        for i in 1..=DOWNLOAD_TICKS {
            rt::sleep_ms(STEP_MS).await;
            let part = i as f64 / DOWNLOAD_TICKS as f64;
            self.report(VrModProgress {
                progress: Some(part),
                bytes: Some(js_round(total as f64 * part) as i64),
                total: Some(total),
                warning: warning.clone(),
                ..progress_of(id, Downloading)
            });
        }
        for phase in [Verifying, Extracting, Installing] {
            self.report(VrModProgress {
                total: Some(total),
                warning: warning.clone(),
                ..progress_of(id, phase)
            });
            rt::sleep_ms(STEP_MS).await;
        }
        let at = iso_now();
        let (dir, installed_at) = match previous {
            Some(previous) => (previous.dir, previous.installed_at),
            None => (format!("{MOCK_VR_ROOT}\\{}", safe_folder(m)), at.clone()),
        };
        let unpacked = if asset.name.ends_with(".zip") {
            2.3
        } else {
            1.0
        };
        {
            let mut state = self.state.lock();
            state.installed.insert(
                id.to_string(),
                InstalledVrMod {
                    id: id.to_string(),
                    title: m.title.clone(),
                    repo: vr_mod_repo(m).unwrap_or_default(),
                    dir,
                    tag: r.tag.clone(),
                    published_at: r.published_at.clone(),
                    asset: asset.name.clone(),
                    download_bytes: total,
                    disk_bytes: Some(js_round(total as f64 * unpacked) as i64),
                    sha256: asset.sha256.clone().unwrap_or_else(|| sha("e")),
                    verified: if asset.sha256.is_some() {
                        InstalledVrModVerified::Github
                    } else {
                        InstalledVrModVerified::Unverified
                    },
                    release_files: vec![asset.name.to_lowercase()],
                    installed_at,
                    updated_at: at,
                },
            );
            state.updates.shift_remove(id);
        }
        self.report(VrModProgress {
            progress: Some(1.0),
            message: Some(format!("{} {} is downloaded", m.title, r.tag)),
            warning,
            ..progress_of(id, Done)
        });
        self.changed(vec![id.to_string()]);
        Ok(())
    }

    fn enqueue(self: &Arc<Self>, id: &str, tag: Option<&str>) -> ApiResult<()> {
        {
            let state = self.state.lock();
            if state.is_busy(id) {
                return Err(ApiError::new(if state.is_removing(id) {
                    "That VR mod is being removed; wait for it to finish."
                } else {
                    "That VR mod is already downloading."
                }));
            }
        }
        self.report(progress_of(id, VrModProgressPhase::Queued));
        let start = {
            let mut state = self.state.lock();
            state
                .queue
                .push_back((id.to_string(), tag.map(str::to_string)));
            !std::mem::replace(&mut state.downloading, true)
        };
        if start {
            let inner = Arc::clone(self);
            rt::spawn_detached(async move { inner.work_through_queue().await });
        }
        Ok(())
    }

    // PORT-NOTE: TS chained each download onto the promise of the one before it; here one task takes them in turn.
    async fn work_through_queue(&self) {
        loop {
            let next = {
                let mut state = self.state.lock();
                let next = state.queue.pop_front();
                state.downloading = next.is_some();
                next
            };
            let Some((id, tag)) = next else {
                return;
            };
            // A download that fails says so in its progress; the next one runs all the same.
            let _ = self.run_download(&id, tag.as_deref()).await;
        }
    }
}

impl VrModsApi {
    pub async fn get_vr_mods(&self) -> ApiResult<VrModsView> {
        let state = self.inner.state.lock();
        Ok(VrModsView {
            root: MOCK_VR_ROOT.to_string(),
            source: "https://htmlpreview.github.io/?https://gist.githubusercontent.com/elliotttate/62874c06da42b6942587038711742bb2/raw/index.html".to_string(),
            updated: Some("2026-10-29".to_string()),
            mods: self.inner.mods.clone(),
            installed: state.installed.clone(),
            updates: state.updates.clone(),
        })
    }

    pub async fn get_vr_mod_releases(&self, mod_id: &str) -> ApiResult<Vec<VrModRelease>> {
        self.inner.require_github(mod_id)?;
        rt::sleep_ms(STEP_MS).await;
        Ok(self.inner.releases_of(mod_id).to_vec())
    }

    pub async fn get_vr_mod_readme(&self, mod_id: &str) -> ApiResult<String> {
        let m = self.inner.require_github(mod_id)?;
        rt::sleep_ms(STEP_MS).await;
        Ok(readme_for(m))
    }

    pub async fn download_vr_mod(&self, mod_id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.inner.require_github(mod_id)?;
        self.inner.enqueue(mod_id, tag)
    }

    pub async fn update_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        if !self.inner.state.lock().installed.contains_key(mod_id) {
            return Err(ApiError::new("That VR mod is not downloaded."));
        }
        self.inner.enqueue(mod_id, None)
    }

    pub async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>> {
        rt::sleep_ms(STEP_MS).await;
        let (ids, updates) = {
            let mut state = self.inner.state.lock();
            let State {
                installed, updates, ..
            } = &mut *state;
            for rec in installed.values() {
                match self.inner.newest(&rec.id) {
                    Some(latest) if latest.tag != rec.tag => {
                        updates.insert(rec.id.clone(), latest.tag.clone());
                    }
                    _ => {
                        updates.shift_remove(&rec.id);
                    }
                }
            }
            (installed.keys().cloned().collect(), updates.clone())
        };
        self.inner.changed(ids);
        Ok(updates)
    }

    pub async fn remove_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        {
            let state = self.inner.state.lock();
            if state.is_busy(mod_id) {
                return Err(ApiError::new(if state.is_removing(mod_id) {
                    "That VR mod is already being removed."
                } else {
                    "That VR mod is downloading; wait for it to finish."
                }));
            }
            if !state.installed.contains_key(mod_id) {
                return Ok(());
            }
        }
        // Busy while the folder is deleted, as the core does: a download of it is refused meanwhile.
        self.inner.report(VrModProgress {
            message: Some("Removing…".to_string()),
            ..progress_of(mod_id, VrModProgressPhase::Removing)
        });
        rt::sleep_ms(STEP_MS).await;
        {
            let mut state = self.inner.state.lock();
            state.installed.shift_remove(mod_id);
            state.updates.shift_remove(mod_id);
        }
        self.inner
            .report(progress_of(mod_id, VrModProgressPhase::Done));
        self.inner.changed(vec![mod_id.to_string()]);
        Ok(())
    }

    pub async fn open_vr_mod_folder(&self, mod_id: Option<&str>) -> ApiResult<()> {
        let dir = match mod_id.filter(|id| !id.is_empty()) {
            Some(id) => {
                let state = self.inner.state.lock();
                let rec = state
                    .installed
                    .get(id)
                    .ok_or_else(|| ApiError::new("That VR mod is not downloaded."))?;
                rec.dir.clone()
            }
            None => MOCK_VR_ROOT.to_string(),
        };
        self.inner.log(&format!("openVrModFolder({dir})"));
        Ok(())
    }
}
