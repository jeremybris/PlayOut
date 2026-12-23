//! Port of `src/main/upgrades/optiscaler.test.ts`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::FutureExt;
use parking_lot::Mutex;
use playout_shared::upgrades::{GpuInfoVendor, OptiScalerStateInstalled};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{Notify, Semaphore};

use super::optiscaler::*;

fn temp_root() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-optiscaler-")
        .tempdir()
        .unwrap()
}

/// `join(dir, ...parts)`.
fn at(dir: &Path, parts: &[&str]) -> PathBuf {
    parts.iter().fold(dir.to_path_buf(), |p, part| p.join(part))
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// A buffer holding a version-information String block "OriginalFilename" = `value`, padded like a dll.
fn version_blob(value: &str) -> Vec<u8> {
    let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let key = utf16("OriginalFilename\0");
    let val = utf16(&format!("{value}\0"));
    let mut out = b"MZ fake program....\0".to_vec();
    out.extend(((6 + key.len() + val.len()) as u16).to_le_bytes());
    out.extend((value.len() as u16 + 1).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(key);
    out.extend(val);
    out
}

fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn read(path: impl AsRef<Path>) -> String {
    String::from_utf8(std::fs::read(path).unwrap()).unwrap()
}

/// Every file under `dir` with its content (None: a folder), relative with forward slashes.
fn snapshot(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    walkdir::WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .map(|e| {
            let e = e.unwrap();
            let rel = text(e.path().strip_prefix(dir).unwrap()).replace('\\', "/");
            let data = (!e.file_type().is_dir()).then(|| std::fs::read(e.path()).unwrap());
            (rel, data)
        })
        .collect()
}

fn names_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| text(e.unwrap().file_name()))
        .collect()
}

const INI: &str = "[Upscalers]\r\n; comment\r\nDx11Upscaler=auto\r\nDx12Upscaler=auto\r\n\
                   VulkanUpscaler=auto\r\n\r\n[Spoofing]\r\nDxgi=auto\r\n";

/// A fake extracted release.
fn make_package(root: &Path) -> PathBuf {
    let pkg = root.join("pkg");
    write(pkg.join("OptiScaler.dll"), version_blob("OptiScaler.dll"));
    write(pkg.join("OptiScaler.ini"), INI);
    write(pkg.join("fakenvapi.dll"), "fakenvapi");
    write(pkg.join("fakenvapi.ini"), "enable_logs=1");
    write(pkg.join("dlssg_to_fsr3_amd_is_better.dll"), "nukem");
    write(pkg.join("libxess.dll"), "new xess");
    write(pkg.join("amd_fidelityfx_dx12.dll"), "new ffx");
    write(at(&pkg, &["D3D12_Optiscaler", "D3D12Core.dll"]), "agility");
    write(at(&pkg, &["Licenses", "XeSS_LICENSE.txt"]), "license");
    write(pkg.join("setup_windows.bat"), "bat");
    write(pkg.join("setup_linux.sh"), "sh");
    write(
        pkg.join("!! README_EXTRACT ALL FILES TO GAME FOLDER !!.txt"),
        "readme",
    );
    pkg
}

struct Game {
    install_dir: PathBuf,
    exe_dir: PathBuf,
}

/// A fake game: an exe plus a libxess.dll of its own.
fn make_game(root: &Path) -> Game {
    let install_dir = root.join("Game");
    let exe_dir = at(&install_dir, &["Sandfall", "Binaries", "Win64"]);
    write(exe_dir.join("Sandfall-Win64-Shipping.exe"), "exe");
    write(exe_dir.join("libxess.dll"), "game xess");
    Game {
        install_dir,
        exe_dir,
    }
}

fn options(gpu_vendor: GpuInfoVendor, version: &str) -> InstallOptiScalerOptions {
    InstallOptiScalerOptions {
        gpu_vendor,
        version: version.to_string(),
        install_dir: None,
    }
}

fn amd(version: &str) -> InstallOptiScalerOptions {
    options(GpuInfoVendor::Amd, version)
}

async fn install(exe_dir: &Path, pkg: &Path, options: InstallOptiScalerOptions) -> String {
    install_opti_scaler(exe_dir, pkg, options, None)
        .await
        .unwrap()
        .as_name
}

/// The message an install fails with.
async fn install_error(exe_dir: &Path, pkg: &Path, options: InstallOptiScalerOptions) -> String {
    install_opti_scaler(exe_dir, pkg, options, None)
        .await
        .unwrap_err()
        .to_string()
}

fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "{part:?} not in {text:?}");
}

/// The real file operations, with the copy of number `fail_at` failing.
struct FailingCopy {
    copies: AtomicUsize,
    fail_at: usize,
    message: &'static str,
}

impl FailingCopy {
    fn new(fail_at: usize, message: &'static str) -> Self {
        Self {
            copies: AtomicUsize::new(0),
            fail_at,
            message,
        }
    }
}

#[async_trait]
impl OptiScalerIo for FailingCopy {
    async fn copy_file(&self, from: &str, to: &str) -> io::Result<()> {
        if self.copies.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_at {
            return Err(io::Error::other(self.message));
        }
        NODE_OPTI_SCALER_IO.copy_file(from, to).await
    }
}

// latestOptiScaler

const ASSET_NAME: &str = "Optiscaler_0.9.5-final.20261116.7z";
const ASSET_URL: &str = "https://github.com/optiscaler/OptiScaler/releases/download/v0.9.5/Optiscaler_0.9.5-final.20261116.7z";

fn asset() -> Value {
    json!({
        "name": ASSET_NAME,
        "browser_download_url": ASSET_URL,
        "size": 70418897,
        "digest": format!("sha256:{}", "ab".repeat(32))
    })
}

fn asset_with(key: &str, value: Value) -> Value {
    let mut a = asset();
    a[key] = value;
    a
}

async fn latest_of(release: Value) -> Option<OptiScalerRelease> {
    latest_opti_scaler(&LatestOptiScalerDeps {
        fetch_json: Arc::new(move |_| {
            let release = release.clone();
            async move { Ok(release) }.boxed()
        }),
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn reads_the_release_and_its_archive() {
    let urls: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = urls.clone();
    let r = latest_opti_scaler(&LatestOptiScalerDeps {
        fetch_json: Arc::new(move |url| {
            seen.lock().push(url.to_string());
            async {
                Ok(json!({ "tag_name": "v0.9.5", "assets": [{ "name": "notes.txt" }, asset()] }))
            }
            .boxed()
        }),
    })
    .await
    .unwrap();
    assert_eq!(*urls.lock(), vec![OPTISCALER_RELEASE_API.to_string()]);
    assert_eq!(
        r,
        Some(OptiScalerRelease {
            version: "0.9.5".to_string(),
            url: ASSET_URL.to_string(),
            size: 70418897,
            sha256: Some("ab".repeat(32)),
            file_name: ASSET_NAME.to_string(),
        })
    );
}

#[tokio::test]
async fn gives_null_for_nightlies_prereleases_missing_archives_and_foreign_hosts() {
    let none = [
        json!({ "tag_name": "nightly", "assets": [asset()] }),
        json!({ "tag_name": "v1.0", "prerelease": true, "assets": [asset()] }),
        json!({ "tag_name": "v1.0", "assets": [] }),
        json!({
            "tag_name": "v1.0",
            "assets": [asset_with("browser_download_url", json!("https://example.com/Optiscaler_1.7z"))]
        }),
        Value::Null,
    ];
    for release in none {
        assert_eq!(latest_of(release.clone()).await, None, "{release}");
    }
    let no_digest = json!({ "tag_name": "v1.0", "assets": [asset_with("digest", Value::Null)] });
    assert_eq!(latest_of(no_digest).await.unwrap().sha256, None);
}

// ensureOptiScaler

fn release() -> OptiScalerRelease {
    OptiScalerRelease {
        version: "0.9.5".to_string(),
        url:
            "https://github.com/optiscaler/OptiScaler/releases/download/v0.9.5/Optiscaler_0.9.5.7z"
                .to_string(),
        size: 10,
        sha256: Some("cd".repeat(32)),
        file_name: "Optiscaler_0.9.5.7z".to_string(),
    }
}

/// Fake download / extract steps that write `files` as the release's content; the count is of the downloads.
fn fake_deps(files: &[(&str, &str)]) -> (EnsureOptiScalerDeps, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let files: Vec<(String, String)> = files
        .iter()
        .map(|(name, data)| (name.to_string(), data.to_string()))
        .collect();
    let deps = EnsureOptiScalerDeps {
        download: Arc::new(move |file, dir| {
            counter.fetch_add(1, Ordering::SeqCst);
            let path = dir.join(file.file_name);
            async move {
                tokio::fs::write(&path, "archive").await?;
                Ok(path)
            }
            .boxed()
        }),
        extract7z: Arc::new(move |_archive, dest| {
            for (name, data) in &files {
                write(dest.join(name), data);
            }
            async { Ok(()) }.boxed()
        }),
        verify_signer: None,
    };
    (deps, count)
}

const DLL_AND_INI: [(&str, &str); 2] = [("OptiScaler.dll", "dll"), ("OptiScaler.ini", INI)];

#[tokio::test]
async fn refuses_a_release_without_a_checksum_unless_the_user_agreed() {
    let root = temp_root();
    let cache = root.path().join("cache");
    let (deps, downloads) = fake_deps(&DLL_AND_INI);
    let unchecked = OptiScalerRelease {
        sha256: None,
        ..release()
    };
    let err = ensure_opti_scaler(&unchecked, &cache, &deps, None)
        .await
        .unwrap_err();
    assert_contains(&err.to_string(), "no checksum");
    assert_eq!(downloads.load(Ordering::SeqCst), 0);
    let agreed = Some(EnsureOptiScalerOptions {
        allow_unverified: true,
    });
    assert_eq!(
        ensure_opti_scaler(&unchecked, &cache, &deps, agreed)
            .await
            .unwrap(),
        cache.join("OptiScaler-0.9.5")
    );
}

#[tokio::test]
async fn checks_the_amd_and_intel_dlls_against_their_signers_before_keeping_the_release() {
    let root = temp_root();
    let cache = root.path().join("cache");
    let checked: Arc<Mutex<Vec<(String, String, Option<String>)>>> = Arc::default();
    let (mut deps, _) = fake_deps(&[
        DLL_AND_INI[0],
        DLL_AND_INI[1],
        ("amd_fidelityfx_upscaler_dx12.dll", "amd"),
        ("libxess.dll", "xess"),
        ("libxell.dll", "xell"),
        ("fakenvapi.dll", "community"),
    ]);
    let seen = checked.clone();
    deps.verify_signer = Some(Arc::new(move |path, signer, company| {
        seen.lock().push((
            text(path.file_name().unwrap()),
            signer.to_string(),
            company.map(str::to_string),
        ));
        async { Ok(true) }.boxed()
    }));
    let dir = ensure_opti_scaler(&release(), &cache, &deps, None)
        .await
        .unwrap();
    let mut checked = checked.lock().clone();
    checked.sort();
    let row = |name: &str, signer: &str, company: Option<&str>| {
        (
            name.to_string(),
            signer.to_string(),
            company.map(str::to_string),
        )
    };
    assert_eq!(
        checked,
        vec![
            row(
                "amd_fidelityfx_upscaler_dx12.dll",
                "Advanced Micro Devices, Inc.",
                None
            ),
            row(
                "libxell.dll",
                "Microsoft Windows Hardware Compatibility Publisher",
                Some("Intel Corporation")
            ),
            row("libxess.dll", "Intel Corporation", None),
        ]
    );
    assert!(dir.join(".playout-complete").exists());

    std::fs::remove_dir_all(&cache).unwrap();
    deps.verify_signer = Some(Arc::new(|path, _, _| {
        let ok = !path.ends_with("libxess.dll");
        async move { Ok(ok) }.boxed()
    }));
    let err = ensure_opti_scaler(&release(), &cache, &deps, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("libxess.dll "), "{err}");
    assert_contains(&err, " not signed by Intel Corporation");
    assert_eq!(names_in(&cache), Vec::<String>::new());
}

/// The real file operations, with every copy held until the gate is closed.
struct GatedCopy {
    copying: Arc<Notify>,
    gate: Arc<Semaphore>,
}

#[async_trait]
impl OptiScalerIo for GatedCopy {
    async fn copy_file(&self, from: &str, to: &str) -> io::Result<()> {
        self.copying.notify_one();
        // The semaphore never has a permit: this waits until it is closed.
        let _ = self.gate.acquire().await;
        NODE_OPTI_SCALER_IO.copy_file(from, to).await
    }
}

#[tokio::test]
async fn runs_one_at_a_time_and_keeps_a_cached_release_an_install_is_copying_from() {
    let root = temp_root();
    let cache = root.path().join("cache");
    let (deps, downloads) = fake_deps(&DLL_AND_INI);
    // Two games asking at once download once.
    let first = release();
    let (a, b) = tokio::join!(
        ensure_opti_scaler(&first, &cache, &deps, None),
        ensure_opti_scaler(&first, &cache, &deps, None)
    );
    let a = a.unwrap();
    assert_eq!(a, b.unwrap());
    assert_eq!(downloads.load(Ordering::SeqCst), 1);

    // A game installs from 0.9.5 while another game's ensure fetches 0.9.6.
    let Game { exe_dir, .. } = make_game(root.path());
    let copying = Arc::new(Notify::new());
    let gate = Arc::new(Semaphore::new(0));
    let io = GatedCopy {
        copying: copying.clone(),
        gate: gate.clone(),
    };
    let (to, from) = (exe_dir.clone(), a.clone());
    let install =
        tokio::spawn(async move { install_opti_scaler(to, from, amd("0.9.5"), Some(&io)).await });
    copying.notified().await;
    let second = OptiScalerRelease {
        version: "0.9.6".to_string(),
        ..release()
    };
    let newer = ensure_opti_scaler(&second, &cache, &deps, None)
        .await
        .unwrap();
    assert!(a.exists());
    gate.close();
    install.await.unwrap().unwrap();
    assert_eq!(read(exe_dir.join("dxgi.dll")), "dll");
    // Once nothing uses it, the next clean-up removes it.
    std::fs::remove_file(newer.join(".playout-complete")).unwrap();
    ensure_opti_scaler(&second, &cache, &deps, None)
        .await
        .unwrap();
    assert!(!a.exists());
}

#[tokio::test]
async fn downloads_extracts_once_then_reuses_the_cache_and_drops_older_versions() {
    let root = temp_root();
    let cache = root.path().join("cache");
    write(at(&cache, &["OptiScaler-0.9.4", "OptiScaler.dll"]), "old");
    let (deps, downloads) = fake_deps(&[
        ("Optiscaler/OptiScaler.dll", "dll"),
        ("Optiscaler/OptiScaler.ini", INI),
    ]);
    let release = release();
    let dir = ensure_opti_scaler(&release, &cache, &deps, None)
        .await
        .unwrap();
    assert_eq!(dir, cache.join("OptiScaler-0.9.5"));
    assert_eq!(read(dir.join("OptiScaler.dll")), "dll");
    assert!(!cache.join(&release.file_name).exists());
    assert!(!cache.join("OptiScaler-0.9.4").exists());
    assert_eq!(
        ensure_opti_scaler(&release, &cache, &deps, None)
            .await
            .unwrap(),
        dir
    );
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refuses_a_source_code_download_and_leaves_nothing_behind() {
    let root = temp_root();
    let cache = root.path().join("cache");
    let (deps, _) = fake_deps(&[("OptiScaler.sln", "sln"), ("OptiScaler.dll", "dll")]);
    let err = ensure_opti_scaler(&release(), &cache, &deps, None)
        .await
        .unwrap_err();
    assert_contains(&err.to_string(), "source code");
    assert_eq!(names_in(&cache), Vec::<String>::new());
}

#[tokio::test]
async fn refuses_a_download_from_elsewhere() {
    let root = temp_root();
    let deps = EnsureOptiScalerDeps {
        download: Arc::new(|_, _| async { anyhow::bail!("not called") }.boxed()),
        extract7z: Arc::new(|_, _| async { Ok(()) }.boxed()),
        verify_signer: None,
    };
    let elsewhere = OptiScalerRelease {
        url: "https://example.com/x.7z".to_string(),
        ..release()
    };
    let err = ensure_opti_scaler(&elsewhere, root.path(), &deps, None)
        .await
        .unwrap_err();
    assert_contains(&err.to_string(), "own GitHub");
}

// pickExeDir

async fn exe_dir_of(game: &Path, exe: Option<&Path>) -> Option<PathBuf> {
    pick_exe_dir(game, exe.map(text).as_deref(), None)
        .await
        .map(PathBuf::from)
}

#[tokio::test]
async fn prefers_the_unreal_shipping_exe_under_binaries_ignoring_engine() {
    let root = temp_root();
    let game = root.path().join("Game");
    write(game.join("Sandfall.exe"), "stub");
    write(
        at(
            &game,
            &["Engine", "Binaries", "Win64", "Foo-Win64-Shipping.exe"],
        ),
        "x",
    );
    write(
        at(
            &game,
            &[
                "Sandfall",
                "Binaries",
                "WinGDK",
                "Sandfall-WinGDK-Shipping.exe",
            ],
        ),
        "x",
    );
    write(
        at(
            &game,
            &[
                "Sandfall",
                "Binaries",
                "Win64",
                "Sandfall-Win64-Shipping.exe",
            ],
        ),
        "x",
    );
    assert_eq!(
        exe_dir_of(&game, Some(&game.join("Sandfall.exe"))).await,
        Some(at(&game, &["Sandfall", "Binaries", "Win64"]))
    );
}

#[tokio::test]
async fn uses_the_games_known_exe_unless_it_is_a_launcher() {
    let root = temp_root();
    let game = root.path().join("Game");
    let bin = at(&game, &["bin", "x64"]);
    write(bin.join("Cyberpunk2077.exe"), "x".repeat(10));
    write(game.join("REDprelauncher.exe"), "x".repeat(100));
    assert_eq!(
        exe_dir_of(&game, Some(&bin.join("Cyberpunk2077.exe"))).await,
        Some(bin.clone())
    );
    // The launcher is skipped; the largest other exe near the top wins.
    assert_eq!(
        exe_dir_of(&game, Some(&game.join("REDprelauncher.exe"))).await,
        Some(bin)
    );
}

#[tokio::test]
async fn ignores_a_known_exe_outside_the_games_folder() {
    let root = temp_root();
    let game = root.path().join("Game");
    let retail = game.join("Retail");
    write(retail.join("Game.exe"), "x".repeat(50));
    let shared = at(root.path(), &["Ubisoft", "Shared", "GameRunner.exe"]);
    write(&shared, "x");
    assert_eq!(exe_dir_of(&game, Some(&shared)).await, Some(retail.clone()));
    // A sibling folder whose name starts the same is outside too.
    let sibling = at(root.path(), &["Game2", "Other.exe"]);
    write(&sibling, "x");
    assert_eq!(
        exe_dir_of(&game, Some(&sibling)).await,
        Some(retail.clone())
    );
    // Different letter case is still inside on Windows.
    if cfg!(windows) {
        let upper = PathBuf::from(text(&game).to_uppercase());
        assert_eq!(
            exe_dir_of(&upper, Some(&retail.join("Game.exe"))).await,
            Some(retail)
        );
    }
}

#[tokio::test]
async fn takes_the_largest_exe_that_is_not_a_launcher_or_redistributable() {
    let root = temp_root();
    let game = root.path().join("Game");
    write(game.join("UnityCrashHandler64.exe"), "x".repeat(500));
    write(at(&game, &["_CommonRedist", "vc_big.exe"]), "x".repeat(900));
    write(game.join("Small.exe"), "x".repeat(5));
    write(at(&game, &["Retail", "Big.exe"]), "x".repeat(50));
    assert_eq!(exe_dir_of(&game, None).await, Some(game.join("Retail")));
}

#[tokio::test]
async fn gives_null_without_an_exe_or_in_windows_apps() {
    let root = temp_root();
    let game = root.path().join("Game");
    write(game.join("readme.txt"), "x");
    assert_eq!(exe_dir_of(&game, None).await, None);
    assert_eq!(
        exe_dir_of(Path::new("C:\\Program Files\\WindowsApps\\Game"), None).await,
        None
    );
}

// readOriginalFilename

#[test]
fn reads_the_version_information_name() {
    assert_eq!(
        read_original_filename(&version_blob("OptiScaler.dll")).as_deref(),
        Some("OptiScaler.dll")
    );
    assert_eq!(
        read_original_filename(&version_blob("ReShade64.dll")).as_deref(),
        Some("ReShade64.dll")
    );
    assert_eq!(read_original_filename(b"no version here"), None);
}

// setIniValue

#[test]
fn edits_in_place_keeping_comments_and_line_endings() {
    assert_eq!(
        set_ini_value(INI, "upscalers", "Dx12Upscaler", "fsr31"),
        INI.replace("Dx12Upscaler=auto", "Dx12Upscaler=fsr31")
    );
}

#[test]
fn only_touches_the_named_section_and_adds_missing_keys_and_sections() {
    let text = "[A]\nKey=1\n\n[B]\nKey=2\n";
    assert_eq!(
        set_ini_value(text, "B", "Key", "3"),
        "[A]\nKey=1\n\n[B]\nKey=3\n"
    );
    assert_eq!(
        set_ini_value(text, "A", "New", "x"),
        "[A]\nKey=1\nNew=x\n\n[B]\nKey=2\n"
    );
    assert_eq!(
        set_ini_value(text, "C", "K", "v"),
        "[A]\nKey=1\n\n[B]\nKey=2\n[C]\nK=v\n"
    );
    assert_eq!(
        set_ini_value("[A]\n;Key=1\n", "A", "Key", "2"),
        "[A]\n;Key=1\nKey=2\n"
    );
}

// carryIniValues

#[test]
fn carries_the_users_values_into_keys_the_new_ini_still_has() {
    let old_ini = "[Upscalers]\nDx12Upscaler=xess\nGone=1\n[FrameGen]\nFGType=optifg\n";
    let new_ini =
        "[Upscalers]\r\n; note\r\nDx12Upscaler=auto\r\nNew=auto\r\n[FrameGen]\r\nFGType=auto\r\n";
    assert_eq!(
        carry_ini_values(new_ini, old_ini, &[]),
        "[Upscalers]\r\n; note\r\nDx12Upscaler=xess\r\nNew=auto\r\n[FrameGen]\r\nFGType=optifg\r\n"
    );
    let except = [IniKey {
        section: "upscalers",
        key: "dx12upscaler",
    }];
    assert_contains(
        &carry_ini_values(new_ini, old_ini, &except),
        "Dx12Upscaler=auto",
    );
}

// installOptiScaler / removeOptiScaler

#[tokio::test]
async fn refuses_a_folder_outside_the_games_folder() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game { install_dir, .. } = make_game(root.path());
    let outside = root.path().join("Launcher");
    std::fs::create_dir(&outside).unwrap();
    let options = InstallOptiScalerOptions {
        install_dir: Some(install_dir),
        ..amd("0.9.5")
    };
    assert_contains(
        &install_error(&outside, &pkg, options).await,
        "inside the game's folder",
    );
    assert_eq!(names_in(&outside), Vec::<String>::new());
}

#[tokio::test]
async fn refuses_an_older_optiscaler_installed_by_hand_as_nvngx_dll_or_nvapi64_dll() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game { exe_dir, .. } = make_game(root.path());
    for name in ["nvngx.dll", "nvapi64.dll"] {
        write(exe_dir.join(name), version_blob("OptiScaler.dll"));
        assert_contains(
            &install_error(&exe_dir, &pkg, amd("0.9.5")).await,
            &format!("by hand ({name})"),
        );
        // The game's own NVIDIA dll is fine.
        write(exe_dir.join(name), version_blob("nvngx.dll"));
    }
    install(&exe_dir, &pkg, amd("0.9.5")).await;
    assert!(exe_dir.join("dxgi.dll").exists());
}

#[tokio::test]
async fn keeps_the_users_ini_settings_across_an_update() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game { exe_dir, .. } = make_game(root.path());
    install(&exe_dir, &pkg, amd("0.9.4")).await;
    let ini = exe_dir.join("OptiScaler.ini");
    // The user picks other settings in OptiScaler's overlay.
    let chosen = read(&ini)
        .replacen("Dx12Upscaler=fsr31", "Dx12Upscaler=xess", 1)
        .replacen("Dxgi=auto", "Dxgi=false", 1);
    write(&ini, chosen);
    install(&exe_dir, &pkg, amd("0.9.5")).await;
    let after = read(&ini);
    assert_contains(&after, "Dx12Upscaler=xess");
    assert_contains(&after, "Dxgi=false");
    assert_contains(&after, "VulkanUpscaler=fsr31_12");
    assert!(!exe_dir.join(".playout-optiscaler-previous").exists());
}

#[tokio::test]
async fn keeps_the_previous_version_installed_when_an_update_fails() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    let before = snapshot(&install_dir);
    install(&exe_dir, &pkg, amd("0.9.4")).await;
    write(exe_dir.join("OptiScaler.log"), "log");
    let installed = snapshot(&install_dir);
    let io = FailingCopy::new(5, "file locked");
    let err = install_opti_scaler(&exe_dir, &pkg, amd("0.9.5"), Some(&io))
        .await
        .unwrap_err();
    assert_contains(&err.to_string(), "file locked");
    assert_eq!(snapshot(&install_dir), installed);
    assert_eq!(
        find_opti_scaler_install(&install_dir, None)
            .await
            .unwrap()
            .version,
        "0.9.4"
    );
    remove_opti_scaler(&install_dir, None).await.unwrap();
    assert_eq!(snapshot(&install_dir), before);
}

#[tokio::test]
async fn keeps_the_previous_version_when_the_update_stops_at_a_check() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    install(&exe_dir, &pkg, amd("0.9.4")).await;
    let installed = snapshot(&install_dir);
    write(exe_dir.join("Remove_OptiScaler.bat"), "bat");
    assert_contains(
        &install_error(&exe_dir, &pkg, amd("0.9.5")).await,
        "by hand",
    );
    std::fs::remove_file(exe_dir.join("Remove_OptiScaler.bat")).unwrap();
    assert_eq!(snapshot(&install_dir), installed);
}

#[tokio::test]
async fn leaves_files_a_game_update_put_back_in_place_when_removing() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    install(&exe_dir, &pkg, amd("0.9.5")).await;
    // A game patch ships a newer libxess.dll and its own amd_fidelityfx_dx12.dll.
    write(exe_dir.join("libxess.dll"), "patched game xess");
    write(exe_dir.join("amd_fidelityfx_dx12.dll"), "patched game ffx");
    let mut left = remove_opti_scaler(&install_dir, None).await.unwrap();
    left.sort();
    assert_eq!(
        left,
        vec![
            "Sandfall/Binaries/Win64/amd_fidelityfx_dx12.dll",
            "Sandfall/Binaries/Win64/libxess.dll"
        ]
    );
    assert_eq!(read(exe_dir.join("libxess.dll")), "patched game xess");
    assert!(!exe_dir.join(format!("libxess.dll{BACKUP_SUFFIX}")).exists());
    assert_eq!(
        read(exe_dir.join("amd_fidelityfx_dx12.dll")),
        "patched game ffx"
    );
    assert!(!exe_dir.join("dxgi.dll").exists());
    assert!(!exe_dir.join(OPTISCALER_MANIFEST).exists());
}

#[tokio::test]
async fn an_update_takes_a_game_patched_file_as_the_game_file_to_back_up() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    install(&exe_dir, &pkg, amd("0.9.4")).await;
    write(exe_dir.join("libxess.dll"), "patched game xess");
    install(&exe_dir, &pkg, amd("0.9.5")).await;
    assert_eq!(
        read(exe_dir.join(format!("libxess.dll{BACKUP_SUFFIX}"))),
        "patched game xess"
    );
    assert_eq!(
        remove_opti_scaler(&install_dir, None).await.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(read(exe_dir.join("libxess.dll")), "patched game xess");
}

#[tokio::test]
async fn installs_as_dxgi_dll_on_amd_with_the_ini_edits_then_removes_exactly() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    let before = snapshot(&install_dir);

    let options = InstallOptiScalerOptions {
        install_dir: Some(install_dir.clone()),
        ..amd("0.9.5")
    };
    let result = install_opti_scaler(&exe_dir, &pkg, options, Some(&NODE_OPTI_SCALER_IO))
        .await
        .unwrap();
    assert_eq!(
        result,
        OptiScalerStateInstalled {
            rel_dir: text(at(Path::new("Sandfall"), &["Binaries", "Win64"])),
            as_name: "dxgi.dll".to_string(),
            version: "0.9.5".to_string(),
        }
    );
    assert_eq!(
        read_original_filename(&std::fs::read(exe_dir.join("dxgi.dll")).unwrap()).as_deref(),
        Some("OptiScaler.dll")
    );
    assert!(!exe_dir.join("OptiScaler.dll").exists());
    assert!(!exe_dir.join("setup_windows.bat").exists());
    assert!(!exe_dir.join("setup_linux.sh").exists());
    assert!(exe_dir.join("fakenvapi.dll").exists());
    assert!(exe_dir.join("dlssg_to_fsr3_amd_is_better.dll").exists());
    assert!(at(&exe_dir, &["D3D12_Optiscaler", "D3D12Core.dll"]).exists());
    // The game's own libxess.dll is kept to put back.
    assert_eq!(read(exe_dir.join("libxess.dll")), "new xess");
    assert_eq!(
        read(exe_dir.join(format!("libxess.dll{BACKUP_SUFFIX}"))),
        "game xess"
    );
    let ini = read(exe_dir.join("OptiScaler.ini"));
    assert_contains(&ini, "Dx12Upscaler=fsr31\r\n");
    assert_contains(&ini, "Dx11Upscaler=fsr31_12\r\n");
    assert_contains(&ini, "VulkanUpscaler=fsr31_12\r\n");
    assert_contains(&ini, "Dxgi=auto");

    let manifest: Value = serde_json::from_str(&read(exe_dir.join(OPTISCALER_MANIFEST))).unwrap();
    assert_eq!(manifest["replaced"], json!(["libxess.dll"]));
    let has = |key: &str, item: &str| manifest[key].as_array().unwrap().contains(&json!(item));
    assert!(has("added", "dxgi.dll"));
    assert!(has("dirs", "D3D12_Optiscaler") && has("dirs", "Licenses"));

    assert_eq!(
        find_opti_scaler_install(&install_dir, None).await,
        Some(result)
    );

    // Logs OptiScaler writes while the game runs go too.
    write(exe_dir.join("OptiScaler.log"), "log");
    write(at(&exe_dir, &["DlssOverrides", "x.json"]), "{}");

    remove_opti_scaler(&install_dir, None).await.unwrap();
    assert_eq!(snapshot(&install_dir), before);
    assert_eq!(find_opti_scaler_install(&install_dir, None).await, None);
}

#[tokio::test]
async fn never_overwrites_another_mod_falls_back_to_winmm_dll_when_dxgi_dll_is_taken() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    write(exe_dir.join("dxgi.dll"), version_blob("ReShade64.dll"));
    let before = snapshot(&install_dir);
    let r = install_opti_scaler(&exe_dir, &pkg, options(GpuInfoVendor::Intel, "0.9.5"), None)
        .await
        .unwrap();
    assert_eq!(r.as_name, "winmm.dll");
    assert_eq!(r.rel_dir, "");
    assert_eq!(
        read_original_filename(&std::fs::read(exe_dir.join("dxgi.dll")).unwrap()).as_deref(),
        Some("ReShade64.dll")
    );
    assert_contains(&read(exe_dir.join("OptiScaler.ini")), "Dx12Upscaler=xess");
    remove_opti_scaler(&install_dir, None).await.unwrap();
    assert_eq!(snapshot(&install_dir), before);
}

#[tokio::test]
async fn on_nvidia_leaves_the_ini_alone_and_skips_the_amd_intel_extras() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game { exe_dir, .. } = make_game(root.path());
    install(&exe_dir, &pkg, options(GpuInfoVendor::Nvidia, "0.9.5")).await;
    assert_eq!(read(exe_dir.join("OptiScaler.ini")), INI);
    assert!(!exe_dir.join("fakenvapi.dll").exists());
    assert!(!exe_dir.join("fakenvapi.ini").exists());
    assert!(!exe_dir.join("dlssg_to_fsr3_amd_is_better.dll").exists());
}

#[tokio::test]
async fn refuses_when_every_proxy_name_is_taken() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game { exe_dir, .. } = make_game(root.path());
    for name in [
        "dxgi.dll",
        "winmm.dll",
        "version.dll",
        "dbghelp.dll",
        "d3d12.dll",
        "wininet.dll",
        "winhttp.dll",
    ] {
        write(exe_dir.join(name), "other mod");
    }
    assert_contains(
        &install_error(&exe_dir, &pkg, amd("0.9.5")).await,
        "taken by other mods",
    );
    assert!(!exe_dir.join(OPTISCALER_MANIFEST).exists());
}

#[tokio::test]
async fn refuses_an_optiscaler_installed_by_hand() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game { exe_dir, .. } = make_game(root.path());
    write(exe_dir.join("version.dll"), version_blob("OptiScaler.dll"));
    assert_contains(
        &install_error(&exe_dir, &pkg, amd("0.9.5")).await,
        "by hand (version.dll)",
    );
    std::fs::remove_file(exe_dir.join("version.dll")).unwrap();
    write(exe_dir.join("OptiScaler.ini"), "x");
    assert_contains(
        &install_error(&exe_dir, &pkg, amd("0.9.5")).await,
        "by hand (OptiScaler.ini)",
    );
}

#[tokio::test]
async fn updates_over_its_own_earlier_install_and_still_restores_the_original_game_files() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    let before = snapshot(&install_dir);
    install(&exe_dir, &pkg, amd("0.9.4")).await;
    assert_eq!(install(&exe_dir, &pkg, amd("0.9.5")).await, "dxgi.dll");
    assert_eq!(
        find_opti_scaler_install(&install_dir, None)
            .await
            .unwrap()
            .version,
        "0.9.5"
    );
    assert_eq!(
        read(exe_dir.join(format!("libxess.dll{BACKUP_SUFFIX}"))),
        "game xess"
    );
    remove_opti_scaler(&install_dir, None).await.unwrap();
    assert_eq!(snapshot(&install_dir), before);
}

#[tokio::test]
async fn keeps_a_game_file_whose_backup_slot_is_already_used_by_another_upgrade() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    let backup = exe_dir.join(format!("libxess.dll{BACKUP_SUFFIX}"));
    write(&backup, "older xess");
    let before = snapshot(&install_dir);
    install(&exe_dir, &pkg, amd("0.9.5")).await;
    assert_eq!(read(exe_dir.join("libxess.dll")), "game xess");
    assert_eq!(read(&backup), "older xess");
    remove_opti_scaler(&install_dir, None).await.unwrap();
    assert_eq!(snapshot(&install_dir), before);
}

#[tokio::test]
async fn puts_the_folder_back_when_a_copy_fails_part_way() {
    let root = temp_root();
    let pkg = make_package(root.path());
    let Game {
        install_dir,
        exe_dir,
    } = make_game(root.path());
    let before = snapshot(&install_dir);
    let io = FailingCopy::new(4, "disk full");
    let err = install_opti_scaler(&exe_dir, &pkg, amd("0.9.5"), Some(&io))
        .await
        .unwrap_err();
    assert_contains(&err.to_string(), "disk full");
    assert_eq!(snapshot(&install_dir), before);
}

#[tokio::test]
async fn refuses_windows_apps_and_a_package_without_optiscaler_dll() {
    let root = temp_root();
    assert_contains(
        &install_error(
            Path::new("C:\\Program Files\\WindowsApps\\Game"),
            root.path(),
            amd("1"),
        )
        .await,
        "protected folder",
    );
    let Game { exe_dir, .. } = make_game(root.path());
    let empty = root.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_contains(
        &install_error(&exe_dir, &empty, amd("1")).await,
        "no OptiScaler.dll",
    );
}

#[tokio::test]
async fn removing_does_nothing_when_playout_did_not_install_it() {
    let root = temp_root();
    let Game { install_dir, .. } = make_game(root.path());
    let before = snapshot(&install_dir);
    remove_opti_scaler(&install_dir, None).await.unwrap();
    assert_eq!(snapshot(&install_dir), before);
}
