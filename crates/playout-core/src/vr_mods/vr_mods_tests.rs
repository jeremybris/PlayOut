//! Port of `src/main/vr-mods/vr-mods.test.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use chrono::{SecondsFormat, Utc};
use futures::future::FutureExt;
use indexmap::IndexMap;
use playout_shared::recomp::RecompHost;
use playout_shared::types::PlayOutEvent;
use playout_shared::vr_mods::{
    InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModGithub, VrModKind, VrModProgress,
    VrModProgressPhase,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::assets::{has_vr_asset, pick_vr_asset};
use super::install::{
    install_vr_mod, remove_vr_mod_files, safe_vr_folder, unverified_warning, VrInstallDeps,
};
use super::service::{create_vr_mods_service, parse_catalog, VrModsService, VrModsServiceDeps};
use crate::emulator_setup::download::{Fetch, FetchRequest, FetchResponse, HttpDeps};
use crate::emulator_setup::types::RunnerOptions;
use crate::events::EventBus;
use crate::logger::Logger;
use crate::recomp::assets::{AssetHint, ReleaseAsset};
use crate::recomp::http_cache::CachedFetchDeps;
use crate::recomp::install::{write_zip, WriteZipEntry};
use crate::recomp::releases::GhRelease;

const EOE: &str = "edge-of-eternity-vr";
const EOE_FOLDER: &str = "Edge of Eternity VR (edge-of-eternity-vr)";

fn asset(name: &str) -> ReleaseAsset {
    ReleaseAsset {
        name: name.to_string(),
        size: 10,
        browser_download_url: format!("https://github.com/o/r/releases/download/v1/{name}"),
        digest: None,
    }
}

/// The name of the file picked of `names`, for the release `tag`.
fn picked(names: &[&str], tag: Option<&str>) -> Option<String> {
    let assets: Vec<ReleaseAsset> = names.iter().map(|name| asset(name)).collect();
    let hint = AssetHint {
        tag: tag.map(str::to_string),
        ..Default::default()
    };
    pick_vr_asset(&assets, &hint).map(|picked| picked.asset.name)
}

// --- pickVrAsset -----------------------------------------------------------------------------------------------------

#[test]
fn prefers_the_windows_build_like_a_recompilation() {
    assert_eq!(
        picked(
            &["Mod-v1-Linux.zip", "Mod-v1-Windows.zip", "Mod-v1.apk"],
            None
        )
        .as_deref(),
        Some("Mod-v1-Windows.zip")
    );
}

#[test]
fn picks_the_windows_zip_of_vr_waker_hd_tpvr_jak_and_daxter_quest_vr_and_hotd2_vr_their_real_release_files(
) {
    assert_eq!(
        picked(
            &[
                "required_packages.txt",
                "VR-WakerHD-Linux-0.7.0-x86_64.AppImage",
                "VR-WakerHD-Quest3-0.7.0.apk",
                "VR-WakerHD-SteamOS-aarch64-0.7.0.AppImage",
                "VR-WakerHD-Windows-0.7.0-x86_64.zip",
            ],
            Some("v0.7.0")
        )
        .as_deref(),
        Some("VR-WakerHD-Windows-0.7.0-x86_64.zip")
    );
    assert_eq!(
        picked(
            &[
                "tpvr-linux-arm64.AppImage",
                "tpvr-linux-x86_64.AppImage",
                "tpvr-quest-arm64.apk",
                "tpvr-windows-x64.zip",
            ],
            Some("2.5.0")
        )
        .as_deref(),
        Some("tpvr-windows-x64.zip")
    );
    assert_eq!(
        picked(
            &[
                "JakQuestVR-0.1.9-windows.zip",
                "JakQuestVR-0.1.9.apk",
                "SHA256SUMS.txt",
            ],
            Some("v0.1.9")
        )
        .as_deref(),
        Some("JakQuestVR-0.1.9-windows.zip")
    );
    assert_eq!(
        picked(
            &["hotd2-vr-pcvr.zip", "hotd2-vr-quest.apk"],
            Some("v0.4-test1")
        )
        .as_deref(),
        Some("hotd2-vr-pcvr.zip")
    );
}

#[test]
fn lists_vr_waker_hd_tpvr_jak_and_daxter_quest_vr_and_hotd2_vr_in_the_bundled_catalog_on_github() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/vr/vr-mods.json");
    let catalog = parse_catalog(&std::fs::read_to_string(file).unwrap()).unwrap();
    let repos: Vec<String> = catalog
        .mods
        .iter()
        .filter_map(|m| m.github.as_ref())
        .map(|github| format!("{}/{}", github.owner, github.repo))
        .collect();
    for repo in [
        "VR-WakerHD/VR-WakerHD",
        "JoeyAW/TPVR",
        "moistman42069/JakAndDaxter-Quest-VR",
        "mikermak/hotd2-vr",
    ] {
        assert!(repos.iter().any(|r| r == repo), "{repo}");
    }
}

#[test]
fn keeps_plain_files_vr_mods_ship_a_uevrz_profile_a_dll_a_pak() {
    assert_eq!(
        picked(&["Game.uevrz", "notes.txt"], None).as_deref(),
        Some("Game.uevrz")
    );
    assert_eq!(
        picked(&["dxgi.dll", "Mod_P.pak"], None).as_deref(),
        Some("Mod_P.pak")
    );
}

#[test]
fn has_nothing_for_a_quest_only_release_a_rar_or_only_sources() {
    assert!(!has_vr_asset(&[asset("Mod-v1.2.apk")], "v1.2"));
    assert!(!has_vr_asset(&[asset("Mod.rar")], "v1"));
    assert!(!has_vr_asset(
        &[asset("Mod-source.zip"), asset("checksums.sha256")],
        "v1"
    ));
}

// --- the fixture -----------------------------------------------------------------------------------------------------

/// What `beforeEach` made: a temp folder with the VR Mods folder in it, the files the fake host serves, and the
/// progress reported.
struct Fixture {
    tmp: tempfile::TempDir,
    root: PathBuf,
    served: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    progress: Arc<Mutex<Vec<VrModProgress>>>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("vr-mods-")
            .tempdir()
            .unwrap();
        let root = tmp.path().join("VR Mods");
        Fixture {
            tmp,
            root,
            served: Arc::default(),
            progress: Arc::default(),
        }
    }

    fn tmp(&self) -> &Path {
        self.tmp.path()
    }

    fn progress(&self) -> Vec<VrModProgress> {
        self.progress.lock().unwrap().clone()
    }

    /// `serve(name, data, { digest, tag })`.
    fn serve(&self, name: &str, data: Vec<u8>, tag: &str, digest: bool) -> ReleaseAsset {
        let url = format!(
            "https://github.com/mark-mon/edge-of-eternity-vr/releases/download/{tag}/{name}"
        );
        let asset = ReleaseAsset {
            name: name.to_string(),
            size: data.len() as u64,
            browser_download_url: url.clone(),
            digest: digest.then(|| format!("sha256:{}", hex::encode(Sha256::digest(&data)))),
        };
        self.served.lock().unwrap().insert(url, data);
        asset
    }

    /// A zip of `files` (path -> text), made with PlayOut's writer.
    async fn zip_of(&self, files: &[(&str, &str)]) -> Vec<u8> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let src = self.tmp().join(format!("src-{n}"));
        let mut entries: Vec<WriteZipEntry> = Vec::new();
        for (rel, text) in files {
            let path = rel
                .split('/')
                .fold(src.clone(), |path, part| path.join(part));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            entries.push(WriteZipEntry {
                name: rel.to_string(),
                path,
            });
        }
        let zip = self.tmp().join(format!("z-{n}.zip"));
        write_zip(&zip, &entries).await.unwrap();
        std::fs::read(zip).unwrap()
    }

    fn fetch(&self) -> Fetch {
        let served = self.served.clone();
        Arc::new(move |request: FetchRequest| {
            let data = served.lock().unwrap().get(&request.url).cloned();
            async move {
                Ok(match data {
                    None => FetchResponse::from_bytes(404, "missing"),
                    Some(data) => {
                        let length = data.len().to_string();
                        FetchResponse::from_bytes(200, data).with_header("content-length", &length)
                    }
                })
            }
            .boxed()
        })
    }

    fn deps(&self) -> VrInstallDeps {
        let progress = self.progress.clone();
        VrInstallDeps {
            root: self.root.clone(),
            cache_dir: self.root.join(".playout").join("cache"),
            http: HttpDeps {
                fetch: Some(self.fetch()),
                signal: None,
                log: Logger::silent(),
                retry_delay_ms: Some(0),
            },
            seven_zip: Arc::new(|| {
                async { Err(anyhow!("7-Zip is not available in tests")) }.boxed()
            }),
            run: Arc::new(|_: &str, _: &[String], _: Option<RunnerOptions>| {
                async { Err(anyhow!("nothing is run in tests")) }.boxed()
            }),
            log: Logger::silent(),
            on_progress: Arc::new(move |p: VrModProgress| progress.lock().unwrap().push(p)),
            now: None,
            free_space: Some(Arc::new(|_: &Path| {
                async { Some(1_000_000_000_000) }.boxed()
            })),
        }
    }
}

fn mod_() -> VrModEntry {
    VrModEntry {
        id: EOE.to_string(),
        title: "Edge of Eternity VR".to_string(),
        author: "markmon".to_string(),
        date: Some("2026-10-29".to_string()),
        status: "First build".to_string(),
        kind: VrModKind::Debut,
        tags: vec!["PCVR".to_string()],
        summary: String::new(),
        highlights: vec![],
        page: Some("https://github.com/mark-mon/edge-of-eternity-vr".to_string()),
        github: Some(VrModGithub {
            owner: "mark-mon".to_string(),
            repo: EOE.to_string(),
            tag: None,
        }),
        thread: None,
        video: None,
        reddit: None,
        outside: false,
        accent: None,
    }
}

fn release(tag: &str, assets: Vec<ReleaseAsset>) -> GhRelease {
    GhRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: None,
        prerelease: false,
        draft: false,
        body: None,
        html_url: String::new(),
        assets,
    }
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

// --- installVrMod ----------------------------------------------------------------------------------------------------

#[tokio::test]
async fn unpacks_a_zip_into_root_title_id_verified_against_github_digest() {
    let fx = Fixture::new();
    let zip = fx
        .zip_of(&[("EoE-VR/dxgi.dll", "mod"), ("EoE-VR/EoE-VR.ini", "cfg")])
        .await;
    let rel = release("v1", vec![fx.serve("EoE-VR.zip", zip, "v1", true)]);
    let rec = install_vr_mod(&mod_(), &rel, None, &fx.deps())
        .await
        .unwrap();
    let dir = fx.root.join(EOE_FOLDER);
    assert_eq!(Path::new(&rec.dir), dir);
    assert_eq!(read(dir.join("dxgi.dll")), "mod");
    assert_eq!(rec.id, EOE);
    assert_eq!(rec.title, "Edge of Eternity VR");
    assert_eq!(rec.repo, "mark-mon/edge-of-eternity-vr");
    assert_eq!(rec.tag, "v1");
    assert_eq!(rec.verified, InstalledVrModVerified::Github);
    assert_eq!(rec.release_files, ["dxgi.dll", "eoe-vr.ini"]);
    let phases: Vec<VrModProgressPhase> = fx.progress().iter().map(|p| p.phase).collect();
    for phase in [
        VrModProgressPhase::Checking,
        VrModProgressPhase::Downloading,
        VrModProgressPhase::Verifying,
        VrModProgressPhase::Extracting,
        VrModProgressPhase::Installing,
        VrModProgressPhase::Done,
    ] {
        assert!(phases.contains(&phase), "{phase}");
    }
}

#[tokio::test]
async fn keeps_a_program_as_it_is_never_run_never_opened_with_the_unverified_warning() {
    let fx = Fixture::new();
    let mut exe = b"MZ".to_vec();
    exe.extend_from_slice(&[0; 64]);
    exe.extend_from_slice(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]);
    let rel = release(
        "v1",
        vec![fx.serve("UEVRInjector.exe", exe.clone(), "v1", false)],
    );
    let rec = install_vr_mod(&mod_(), &rel, None, &fx.deps())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(Path::new(&rec.dir).join("UEVRInjector.exe")).unwrap(),
        exe
    );
    assert_eq!(rec.verified, InstalledVrModVerified::Unverified);
    assert_eq!(
        fx.progress().last().unwrap().warning,
        Some(unverified_warning())
    );
}

#[tokio::test]
async fn refuses_a_download_whose_checksum_does_not_match() {
    let fx = Fixture::new();
    let zip = fx.zip_of(&[("a.dll", "x")]).await;
    let a = ReleaseAsset {
        digest: Some(format!("sha256:{}", "0".repeat(64))),
        ..fx.serve("m.zip", zip, "v1", true)
    };
    assert!(
        install_vr_mod(&mod_(), &release("v1", vec![a]), None, &fx.deps())
            .await
            .is_err()
    );
    assert_eq!(
        fx.progress().last().unwrap().phase,
        VrModProgressPhase::Failed
    );
    assert!(!fx.root.join(safe_vr_folder(&mod_())).exists());
}

#[tokio::test]
async fn updates_over_the_old_release_dropped_files_go_the_player_s_own_files_stay() {
    let fx = Fixture::new();
    let v1 = fx.zip_of(&[("mod.dll", "v1"), ("old.pak", "old")]).await;
    let rel = release("v1", vec![fx.serve("m.zip", v1, "v1", true)]);
    let first = install_vr_mod(&mod_(), &rel, None, &fx.deps())
        .await
        .unwrap();
    std::fs::write(Path::new(&first.dir).join("mine.ini"), "player").unwrap();
    let v2 = fx.zip_of(&[("mod.dll", "v2")]).await;
    let previous = InstalledVrMod {
        updated_at: (Utc::now() + chrono::Duration::seconds(60))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
        ..first
    };
    let rel = release("v2", vec![fx.serve("m.zip", v2, "v2", true)]);
    let second = install_vr_mod(&mod_(), &rel, Some(&previous), &fx.deps())
        .await
        .unwrap();
    let dir = Path::new(&second.dir);
    assert_eq!(read(dir.join("mod.dll")), "v2");
    assert!(!dir.join("old.pak").exists());
    assert_eq!(read(dir.join("mine.ini")), "player");
}

#[tokio::test]
async fn removes_only_folders_inside_the_vr_mods_folder() {
    let fx = Fixture::new();
    let zip = fx.zip_of(&[("mod.dll", "x")]).await;
    let rel = release("v1", vec![fx.serve("m.zip", zip, "v1", true)]);
    let rec = install_vr_mod(&mod_(), &rel, None, &fx.deps())
        .await
        .unwrap();
    remove_vr_mod_files(&rec, &fx.deps()).await.unwrap();
    assert!(!Path::new(&rec.dir).exists());
    let outside = InstalledVrMod {
        dir: fx.tmp().join("elsewhere").to_string_lossy().into_owned(),
        ..rec
    };
    let err = remove_vr_mod_files(&outside, &fx.deps()).await.unwrap_err();
    assert!(err.to_string().contains("not inside"), "{err}");
}

// --- parseCatalog ----------------------------------------------------------------------------------------------------

#[test]
fn drops_malformed_and_duplicate_entries() {
    let text = json!({
        "source": "s",
        "updated": "2026-10-29",
        "mods": [
            { "id": "a", "title": "A", "kind": "tool", "github": { "owner": "o", "repo": "r", "tag": null } },
            { "id": "a", "title": "A again" },
            { "title": "no id" },
            "junk"
        ]
    })
    .to_string();
    let catalog = parse_catalog(&text).unwrap();
    let ids: Vec<&str> = catalog.mods.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["a"]);
    assert_eq!(catalog.mods[0].kind, VrModKind::Tool);
    assert_eq!(
        catalog.mods[0].github,
        Some(VrModGithub {
            owner: "o".to_string(),
            repo: "r".to_string(),
            tag: None
        })
    );
}

// --- createVrModsService ---------------------------------------------------------------------------------------------

struct Harness {
    svc: VrModsService,
    events: Arc<Mutex<Vec<PlayOutEvent>>>,
    opened: Arc<Mutex<Vec<PathBuf>>>,
}

impl Harness {
    fn progress(&self) -> Vec<VrModProgress> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                PlayOutEvent::VrModsProgress(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    async fn wait_idle(&self, id: &str) {
        for _ in 0..200 {
            if self.progress().last().is_some_and(|last| {
                last.id == id
                    && matches!(
                        last.phase,
                        VrModProgressPhase::Done | VrModProgressPhase::Failed
                    )
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("download never finished");
    }

    async fn installed_tag(&self, id: &str) -> Option<String> {
        let view = self.svc.get_vr_mods().await.unwrap();
        view.installed.get(id).map(|rec| rec.tag.clone())
    }
}

type Releases = Arc<Mutex<Vec<GhRelease>>>;

fn service(fx: &Fixture, releases: Vec<GhRelease>) -> (Harness, Releases) {
    let catalog_file = fx.tmp().join("vr-mods.json");
    let nexus = VrModEntry {
        id: "nexus-mod".to_string(),
        title: "Nexus mod".to_string(),
        page: Some("https://www.nexusmods.com/x".to_string()),
        github: None,
        ..mod_()
    };
    std::fs::write(
        &catalog_file,
        json!({ "source": "list", "updated": "2026-10-29", "mods": [mod_(), nexus] }).to_string(),
    )
    .unwrap();
    let releases: Releases = Arc::new(Mutex::new(releases));
    let events: Arc<Mutex<Vec<PlayOutEvent>>> = Arc::default();
    let opened: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let bus = {
        let events = events.clone();
        EventBus::with_broadcast(move |_: &str, event: &PlayOutEvent| {
            events.lock().unwrap().push(event.clone())
        })
    };
    let svc = create_vr_mods_service(VrModsServiceDeps {
        user_data: fx.tmp().join("userData"),
        root: {
            let root = fx.root.clone();
            Arc::new(move || {
                let root = root.clone();
                async move { root }.boxed()
            })
        },
        catalog_file,
        events: Arc::new(bus),
        open_path: {
            let opened = opened.clone();
            Arc::new(move |path: &Path| {
                opened.lock().unwrap().push(path.to_path_buf());
                async { Ok(()) }.boxed()
            })
        },
        log: Logger::silent(),
        fetch: Some(fx.fetch()),
        fetch_releases: Some({
            let releases = releases.clone();
            Arc::new(
                move |_: RecompHost, _: String, _: CachedFetchDeps, _: bool| {
                    let releases = releases.lock().unwrap().clone();
                    async move { Ok(releases) }.boxed()
                },
            )
        }),
        fetch_readme: Some(Arc::new(|_: RecompHost, _: String, _: CachedFetchDeps| {
            async { "# README".to_string() }.boxed()
        })),
        install: None,
        remove: None,
        run: None,
        now: None,
    });
    (
        Harness {
            svc,
            events,
            opened,
        },
        releases,
    )
}

#[tokio::test]
async fn downloads_remembers_checks_for_updates_and_removes_a_github_mod() {
    let fx = Fixture::new();
    let zip = fx.zip_of(&[("mod.dll", "v1")]).await;
    let (h, rels) = service(
        &fx,
        vec![release("v1", vec![fx.serve("m.zip", zip, "v1", true)])],
    );

    let before = h.svc.get_vr_mods().await.unwrap();
    assert_eq!(Path::new(&before.root), fx.root);
    let ids: Vec<&str> = before.mods.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, [EOE, "nexus-mod"]);
    assert!(before.installed.is_empty());

    h.svc.download_vr_mod(EOE, None).await.unwrap();
    h.wait_idle(EOE).await;
    assert_eq!(h.installed_tag(EOE).await.as_deref(), Some("v1"));
    let state: Value =
        serde_json::from_str(&read(fx.tmp().join("userData").join("vr-mods.json"))).unwrap();
    assert!(state["installed"].get(EOE).is_some());

    // A newer release shows up.
    let zip2 = fx.zip_of(&[("mod.dll", "v2")]).await;
    rels.lock()
        .unwrap()
        .insert(0, release("v2", vec![fx.serve("m.zip", zip2, "v2", true)]));
    assert_eq!(
        h.svc.check_vr_mod_updates().await.unwrap(),
        IndexMap::from([(EOE.to_string(), "v2".to_string())])
    );
    h.svc.update_vr_mod(EOE).await.unwrap();
    h.wait_idle(EOE).await;
    assert_eq!(h.installed_tag(EOE).await.as_deref(), Some("v2"));
    assert!(h.svc.get_vr_mods().await.unwrap().updates.is_empty());

    h.svc.open_vr_mod_folder(Some(EOE)).await.unwrap();
    h.svc.open_vr_mod_folder(None).await.unwrap();
    assert_eq!(
        *h.opened.lock().unwrap(),
        [fx.root.join(EOE_FOLDER), fx.root.clone()]
    );

    h.svc.remove_vr_mod(EOE).await.unwrap();
    assert!(h.svc.get_vr_mods().await.unwrap().installed.is_empty());
    assert!(!fx.root.join(EOE_FOLDER).exists());
    h.svc.dispose();
}

#[tokio::test]
async fn counts_a_mod_as_busy_while_it_is_removed_so_no_download_of_it_overlaps() {
    let fx = Fixture::new();
    let zip = fx.zip_of(&[("mod.dll", "v1")]).await;
    let (h, _) = service(
        &fx,
        vec![release("v1", vec![fx.serve("m.zip", zip, "v1", true)])],
    );
    h.svc.download_vr_mod(EOE, None).await.unwrap();
    h.wait_idle(EOE).await;
    // (A JS async function runs up to its first await when called; a Rust future when first polled.)
    let mut removing = Box::pin(h.svc.remove_vr_mod(EOE));
    assert!(futures::poll!(removing.as_mut()).is_pending());
    for refused in [
        h.svc.download_vr_mod(EOE, Some("v1")).await,
        h.svc.update_vr_mod(EOE).await,
        h.svc.remove_vr_mod(EOE).await,
    ] {
        let err = refused.unwrap_err().to_string();
        assert!(err.contains("being removed"), "{err}");
    }
    removing.await.unwrap();
    let phases: Vec<VrModProgressPhase> = h.progress().iter().map(|p| p.phase).collect();
    assert_eq!(
        phases[phases.len() - 2..],
        [VrModProgressPhase::Removing, VrModProgressPhase::Done]
    );
    assert!(h.svc.get_vr_mods().await.unwrap().installed.is_empty());
    // Free again: it downloads.
    h.svc.download_vr_mod(EOE, None).await.unwrap();
    h.wait_idle(EOE).await;
    assert_eq!(h.installed_tag(EOE).await.as_deref(), Some("v1"));
    h.svc.dispose();
}

#[tokio::test]
async fn refuses_to_download_a_mod_that_is_not_on_github() {
    let fx = Fixture::new();
    let (h, _) = service(&fx, vec![]);
    let err = h.svc.download_vr_mod("nexus-mod", None).await.unwrap_err();
    assert!(err.to_string().contains("not on GitHub"), "{err}");
    let err = h.svc.get_vr_mod_releases("nexus-mod").await.unwrap_err();
    assert!(err.to_string().contains("not on GitHub"), "{err}");
    h.svc.dispose();
}

#[tokio::test]
async fn reports_a_release_with_nothing_to_keep_a_quest_apk_as_failed_and_lists_it_without_a_file()
{
    let fx = Fixture::new();
    let (h, _) = service(&fx, vec![release("v1", vec![asset("Mod-v1.apk")])]);
    let listed = h.svc.get_vr_mod_releases(EOE).await.unwrap();
    assert_eq!(listed[0].asset, None);
    h.svc.download_vr_mod(EOE, None).await.unwrap();
    h.wait_idle(EOE).await;
    let last = h.progress().last().cloned().unwrap();
    assert_eq!(last.phase, VrModProgressPhase::Failed);
    let message = last.message.unwrap();
    assert!(
        message.contains("no release PlayOut can download"),
        "{message}"
    );
    h.svc.dispose();
}

#[tokio::test]
async fn offers_a_pre_release_when_the_mod_has_nothing_else() {
    let fx = Fixture::new();
    let zip = fx.zip_of(&[("mod.dll", "pre")]).await;
    let (h, _) = service(
        &fx,
        vec![GhRelease {
            prerelease: true,
            ..release(
                "v0.1-alpha",
                vec![fx.serve("m.zip", zip, "v0.1-alpha", true)],
            )
        }],
    );
    h.svc.download_vr_mod(EOE, None).await.unwrap();
    h.wait_idle(EOE).await;
    assert_eq!(h.installed_tag(EOE).await.as_deref(), Some("v0.1-alpha"));
    h.svc.dispose();
}

/// Not in the TypeScript: the state file's records are kept as they are (here: a field another version wrote), and
/// one whose folder moved along with the PlayOut folder is pointed at it.
#[tokio::test]
async fn follows_a_moved_folder_and_keeps_fields_it_does_not_know() {
    let fx = Fixture::new();
    let here = fx.root.join("Old mod (old-mod)");
    std::fs::create_dir_all(&here).unwrap();
    let state_file = fx.tmp().join("userData").join("vr-mods.json");
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    let gone = fx.tmp().join("before").join("Old mod (old-mod)");
    std::fs::write(
        &state_file,
        json!({ "version": 1, "installed": {
            "old-mod": { "dir": gone, "tag": "v1", "repo": "o/r", "later": { "a": 1 } },
            "junk": { "tag": "v1" }
        } })
        .to_string(),
    )
    .unwrap();
    let (h, _) = service(&fx, vec![]);
    let view = h.svc.get_vr_mods().await.unwrap();
    assert_eq!(view.installed.len(), 1);
    assert_eq!(Path::new(&view.installed["old-mod"].dir), here);
    // The list does not have it: shown from what was remembered.
    let stub = view.mods.last().unwrap();
    assert_eq!((stub.id.as_str(), stub.author.as_str()), ("old-mod", "o"));
    assert_eq!(stub.page.as_deref(), Some("https://github.com/o/r"));
    let kept: Value = serde_json::from_str(&read(&state_file)).unwrap();
    assert_eq!(kept["installed"]["old-mod"]["dir"], json!(here));
    assert_eq!(kept["installed"]["old-mod"]["later"], json!({ "a": 1 }));
    h.svc.dispose();
}
