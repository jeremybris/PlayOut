use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::upgrades::{FoundUpscalerDll, UpscalerDllKind};
use regex::Regex;
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::dlls::{
    compare_versions, dll_file_name, ensure_vendor_dll, fsr_display_version, git_blob_sha1,
    is_newer_dll, latest_vendor_dlls, read_pe_file_version, restore_dlls, scan_upscaler_dlls,
    swap_dlls, DllFileReason, DllIo, DllReplacement, DownloadVendorDll, FetchJson,
    LatestVendorDllsDeps, NodeDllIo, RestoreDllsResult, ScannedUpscalerDll, SwapDllsResult,
    VendorDll, VendorDllDeps, VendorDllSigner, VerifySigner, BACKUP_SUFFIX, DLL_MANIFEST,
};
use crate::emulator_setup::junction::symlink_junction;
use crate::util::fs::{io_error_from_code, Dirent};

/// A tiny fake Windows program file carrying a version resource with the given file version.
fn make_pe(version: &str) -> Vec<u8> {
    make_pe_with(version, false, 0)
}

fn make_pe_with(version: &str, bare: bool, filler: usize) -> Vec<u8> {
    let parts: Vec<u32> = version.split('.').map(|n| n.parse().unwrap()).collect();
    let mut out = vec![0x11u8; 64 + filler];
    out[..2].copy_from_slice(b"MZ");
    if !bare {
        out.extend("VS_VERSION_INFO".encode_utf16().flat_map(u16::to_le_bytes));
        out.extend([0, 0]);
    }
    let mut fixed = [0u8; 52];
    for (at, value) in [
        (0, 0xfeef_04bd),
        (4, 0x0001_0000),
        (8, (parts[0] << 16) | parts[1]),
        (12, (parts[2] << 16) | parts[3]),
    ] {
        fixed[at..at + 4].copy_from_slice(&u32::to_le_bytes(value));
    }
    out.extend(fixed);
    out.extend([0u8; 16]);
    out
}

fn temp_root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-dlls-")
        .tempdir()
        .unwrap()
}

fn put(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn read(path: impl AsRef<Path>) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

/// The names in a folder, sorted.
fn names(dir: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `join(...parts)` as text.
fn rel(parts: &[&str]) -> String {
    parts
        .iter()
        .collect::<PathBuf>()
        .to_string_lossy()
        .into_owned()
}

fn backup_of(path: impl AsRef<Path>) -> PathBuf {
    PathBuf::from(format!("{}{BACKUP_SUFFIX}", path.as_ref().display()))
}

// readPeFileVersion

#[test]
fn reads_the_numeric_file_version_after_the_vs_version_info_key() {
    assert_eq!(
        read_pe_file_version(&make_pe("310.9.16.0")).as_deref(),
        Some("310.9.16.0")
    );
}

#[test]
fn falls_back_to_the_bare_fixed_info_signature() {
    assert_eq!(
        read_pe_file_version(&make_pe_with("1.0.1.41314", true, 0)).as_deref(),
        Some("1.0.1.41314")
    );
}

#[test]
fn rejects_non_program_files_and_files_without_a_version() {
    assert_eq!(
        read_pe_file_version(b"not a dll at all, just some text in a file...."),
        None
    );
    let mut no_version = vec![0u8; 200];
    no_version[..2].copy_from_slice(b"MZ");
    assert_eq!(read_pe_file_version(&no_version), None);
}

// compareVersions / isNewerDll

#[test]
fn compares_numeric_dotted_parts_missing_parts_as_0() {
    assert_eq!(compare_versions("310.9.16", "310.9.16.0"), 0);
    assert_eq!(compare_versions("3.5.10.0", "310.9.16.0"), -1);
    assert_eq!(compare_versions("2.0.10", "2.0.9"), 1);
    assert_eq!(compare_versions("v3.0.2", "3.0.1"), 1);
}

#[test]
fn compares_fsr_3_1_files_by_their_fsr_version() {
    use UpscalerDllKind::{Dlss, FsrDx12, FsrVk};
    assert_eq!(fsr_display_version("1.0.2.38022").as_deref(), Some("3.1.2"));
    // 1.0.2.38022 is FSR 3.1.2: older than 1.0.1.41314 (FSR 3.1.4) despite the bigger file version.
    assert!(is_newer_dll(FsrDx12, "1.0.2.38022", "1.0.1.41314"));
    // Same FSR version: not an update.
    assert!(!is_newer_dll(FsrVk, "1.0.1.42386", "1.0.1.41314"));
    // Unknown build: compared by build number.
    assert!(!is_newer_dll(FsrDx12, "1.0.1.45000", "1.0.1.41314"));
    // An unknown file with a higher version but a lower build is newer, not older: never replaced.
    assert!(!is_newer_dll(FsrDx12, "2.0.0.5000", "1.0.1.41314"));
    assert!(!is_newer_dll(FsrVk, "1.0.3.100", "1.0.1.41314"));
    assert!(!is_newer_dll(FsrDx12, "1.1.0.40000", "1.0.1.41314"));
    // An unknown older file (lower version and lower build) still gets the update.
    assert!(is_newer_dll(FsrDx12, "1.0.0.30000", "1.0.1.41314"));
    assert!(is_newer_dll(Dlss, "3.5.10.0", "310.9.16.0"));
    assert!(!is_newer_dll(Dlss, "310.9.16.0", "310.9.16.0"));
}

// scanUpscalerDlls

async fn scan(dir: &Path) -> Vec<ScannedUpscalerDll> {
    scan_upscaler_dlls(dir, None).await
}

fn swapped_paths(scanned: &[ScannedUpscalerDll]) -> Vec<String> {
    scanned
        .iter()
        .filter(|f| f.swapped)
        .map(|f| f.rel_path.clone())
        .collect()
}

#[tokio::test]
async fn finds_the_files_by_name_in_any_case_with_versions_an_unlisted_backup_is_not_ours() {
    let temp = temp_root();
    let root = temp.path();
    let dlss = root.join("Engine").join("NVNGX_DLSS.dll");
    put(&dlss, make_pe("3.5.10.0"));
    put(backup_of(&dlss), make_pe("3.5.0.0"));
    put(root.join("bin").join("libxess.dll"), "garbage");
    put(root.join("bin").join("other.dll"), make_pe("1.0.0.0"));
    assert_eq!(
        scan(root).await,
        [
            ScannedUpscalerDll {
                dll: FoundUpscalerDll {
                    kind: UpscalerDllKind::Xess,
                    rel_path: rel(&["bin", "libxess.dll"]),
                    version: None,
                    swapped: false,
                },
                path: root.join("bin").join("libxess.dll"),
            },
            ScannedUpscalerDll {
                dll: FoundUpscalerDll {
                    kind: UpscalerDllKind::Dlss,
                    rel_path: rel(&["Engine", "NVNGX_DLSS.dll"]),
                    version: Some("3.5.10.0".to_string()),
                    // The backup is not in PlayOut's list (another upgrade's, such as OptiScaler's).
                    swapped: false,
                },
                path: dlss,
            },
        ]
    );
}

#[tokio::test]
async fn stops_8_folders_deep_and_skips_windows_apps_folders() {
    let temp = temp_root();
    let root = temp.path();
    let deep8 = root.join(rel(&["a", "b", "c", "d", "e", "f", "g", "h"]));
    put(deep8.join("nvngx_dlssg.dll"), make_pe("3.7.0.0"));
    put(deep8.join("i").join("nvngx_dlssd.dll"), make_pe("3.7.0.0"));
    put(
        root.join("WindowsApps").join("libxell.dll"),
        make_pe("1.0.0.0"),
    );
    let kinds: Vec<UpscalerDllKind> = scan(root).await.iter().map(|f| f.kind).collect();
    assert_eq!(kinds, [UpscalerDllKind::Dlssg]);
}

#[tokio::test]
async fn never_follows_junctions() {
    let temp = temp_root();
    let outside = temp_root();
    put(outside.path().join("nvngx_dlss.dll"), make_pe("3.5.0.0"));
    let link = temp.path().join("link");
    symlink_junction(outside.path(), &link).await.unwrap();
    let found = scan(temp.path()).await;
    // The link itself, never what it points at.
    let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
    assert_eq!(found, []);
}

#[tokio::test]
async fn answers_nothing_for_a_missing_folder() {
    let temp = temp_root();
    assert_eq!(scan(&temp.path().join("missing")).await, []);
}

// latestVendorDlls

fn nvidia_files() -> Value {
    json!([
        {
            "name": "nvngx_dlss.dll",
            "type": "file",
            "size": 58956912,
            "sha": "23C4672E4A31EF303E8F98FF4F0D146BD1718CCF",
            "download_url":
                "https://raw.githubusercontent.com/NVIDIA/DLSS/v310.9.16/lib/Windows_x86_64/rel/nvngx_dlss.dll"
        },
        {
            "name": "nvngx_dlssg.dll",
            "type": "file",
            "size": 7506544,
            "sha": "71b8070cdced79e8df3414060337c84d91e38422",
            "download_url": "https://evil.example.com/nvngx_dlssg.dll"
        }
    ])
}

fn intel_files() -> Value {
    json!([
        { "name": "libxess.dll", "type": "file", "size": 77795704, "sha": "a".repeat(40) },
        { "name": "libxell.dll", "type": "file", "size": 415368, "sha": "b".repeat(40) },
        // A size PlayOut does not know yet: left out.
        { "name": "libxess_fg.dll", "type": "file", "size": 123, "sha": "c".repeat(40) }
    ])
}

fn amd_files() -> Value {
    json!([
        { "name": "amd_fidelityfx_dx12.dll", "type": "file", "size": 6675664, "sha": "d".repeat(40) },
        { "name": "amd_fidelityfx_vk.dll", "type": "file", "size": 9332432, "sha": "e".repeat(40) }
    ])
}

const AMD_LIST: &str = "https://api.github.com/repos/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/contents/PrebuiltSignedDLL?ref=v1.1.4";

fn answer(url: &str) -> anyhow::Result<Value> {
    Ok(match url {
        "https://api.github.com/repos/NVIDIA/DLSS/releases/latest" => {
            json!({ "tag_name": "v310.9.16" })
        }
        "https://api.github.com/repos/NVIDIA/DLSS/contents/lib/Windows_x86_64/rel?ref=v310.9.16" => {
            nvidia_files()
        }
        "https://api.github.com/repos/intel/xess/releases/latest" => json!({ "tag_name": "v3.0.2" }),
        "https://api.github.com/repos/intel/xess/contents/bin?ref=v3.0.2" => intel_files(),
        AMD_LIST => amd_files(),
        _ => return Err(anyhow!("unexpected {url}")),
    })
}

fn fetcher(f: impl Fn(&str) -> anyhow::Result<Value> + Send + Sync + 'static) -> FetchJson {
    Arc::new(move |url| futures::future::ready(f(url)).boxed())
}

async fn latest(fetch_json: FetchJson) -> IndexMap<UpscalerDllKind, VendorDll> {
    latest_vendor_dlls(LatestVendorDllsDeps {
        fetch_json,
        on_vendor_failed: None,
    })
    .await
}

#[tokio::test]
async fn lists_the_newest_file_of_each_kind_from_the_vendors() {
    let latest = latest(fetcher(answer)).await;
    let mut kinds: Vec<&str> = latest.keys().map(|k| k.as_str()).collect();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        ["dlss", "dlssg", "fsr-dx12", "fsr-vk", "xell", "xess"]
    );
    assert_eq!(
        latest[&UpscalerDllKind::Dlss],
        VendorDll {
            kind: UpscalerDllKind::Dlss,
            version: "310.9.16.0".into(),
            file_name: "nvngx_dlss.dll".into(),
            url: "https://raw.githubusercontent.com/NVIDIA/DLSS/v310.9.16/lib/Windows_x86_64/rel/nvngx_dlss.dll".into(),
            size: 58_956_912,
            git_blob_sha: Some("23c4672e4a31ef303e8f98ff4f0d146bd1718ccf".into()),
            sha256: None,
            signer: VendorDllSigner::Nvidia,
        }
    );
    // A download address outside the vendor's repository is never used.
    assert_eq!(
        latest[&UpscalerDllKind::Dlssg].url,
        "https://raw.githubusercontent.com/NVIDIA/DLSS/v310.9.16/lib/Windows_x86_64/rel/nvngx_dlssg.dll"
    );
    assert_eq!(latest[&UpscalerDllKind::Xess].version, "2.0.2.68");
    assert_eq!(
        latest[&UpscalerDllKind::Xell].signer.as_str(),
        "Microsoft Windows Hardware Compatibility Publisher"
    );
    let fsr = &latest[&UpscalerDllKind::FsrDx12];
    assert_eq!(fsr.version, "1.0.1.41314");
    assert_eq!(fsr.signer.as_str(), "Advanced Micro Devices, Inc.");
    assert_eq!(
        fsr.url,
        "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v1.1.4/PrebuiltSignedDLL/amd_fidelityfx_dx12.dll"
    );
}

#[tokio::test]
async fn still_answers_the_other_vendors_when_one_cannot_be_reached() {
    let failed: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = failed.clone();
    let latest = latest_vendor_dlls(LatestVendorDllsDeps {
        fetch_json: fetcher(|url| {
            if url.contains("NVIDIA") {
                return Err(anyhow!("rate limited"));
            }
            answer(url)
        }),
        on_vendor_failed: Some(Arc::new(move |vendor, _| {
            seen.lock().push(vendor.to_string());
        })),
    })
    .await;
    assert!(!latest.contains_key(&UpscalerDllKind::Dlss));
    assert!(latest.contains_key(&UpscalerDllKind::Xess));
    assert!(latest.contains_key(&UpscalerDllKind::FsrVk));
    // The caller learns the answer is partial (so it does not keep it as complete).
    assert_eq!(*failed.lock(), ["NVIDIA"]);
}

#[tokio::test]
async fn leaves_out_a_file_the_api_gives_no_git_blob_sha_1_for() {
    let latest = latest(fetcher(|url| {
        let mut files = answer(url)?;
        if url == AMD_LIST {
            files[1].as_object_mut().unwrap().remove("sha");
        }
        Ok(files)
    }))
    .await;
    assert!(!latest.contains_key(&UpscalerDllKind::FsrVk));
    assert!(latest.contains_key(&UpscalerDllKind::FsrDx12));
}

#[tokio::test]
async fn ignores_a_release_tag_that_is_not_a_version() {
    let latest = latest(fetcher(|url| {
        if url.ends_with("NVIDIA/DLSS/releases/latest") {
            return Ok(json!({ "tag_name": "v1/../../x" }));
        }
        answer(url)
    }))
    .await;
    assert!(!latest.contains_key(&UpscalerDllKind::Dlss));
}

// ensureVendorDll

fn dlss_bytes() -> Vec<u8> {
    make_pe_with("310.9.16.0", false, 1000)
}

fn dlss_file() -> VendorDll {
    let bytes = dlss_bytes();
    VendorDll {
        kind: UpscalerDllKind::Dlss,
        version: "310.9.16.0".into(),
        file_name: "nvngx_dlss.dll".into(),
        url: "https://raw.githubusercontent.com/NVIDIA/DLSS/v310.9.16/lib/Windows_x86_64/rel/nvngx_dlss.dll".into(),
        size: bytes.len() as u64,
        git_blob_sha: Some(git_blob_sha1(&bytes)),
        sha256: None,
        signer: VendorDllSigner::Nvidia,
    }
}

type Count = Arc<AtomicUsize>;

/// A download that saves `body`, and how many times it was asked.
fn fake_download(body: Vec<u8>) -> (DownloadVendorDll, Count) {
    let calls = Count::default();
    let count = calls.clone();
    let download: DownloadVendorDll = Arc::new(move |d, dir| {
        count.fetch_add(1, Ordering::SeqCst);
        let path = dir.join(&d.file_name);
        let body = body.clone();
        async move {
            tokio::fs::write(&path, body).await?;
            Ok(path)
        }
        .boxed()
    });
    (download, calls)
}

/// The arguments of each signer check.
type SignerCalls = Arc<Mutex<Vec<(PathBuf, String, Option<String>)>>>;

fn signer_check(
    valid: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> (VerifySigner, SignerCalls) {
    let calls = SignerCalls::default();
    let seen = calls.clone();
    let verify: VerifySigner = Arc::new(move |path, signer, company| {
        seen.lock().push((
            path.to_path_buf(),
            signer.to_string(),
            company.map(str::to_string),
        ));
        futures::future::ready(valid(path)).boxed()
    });
    (verify, calls)
}

fn vendor_deps(download: DownloadVendorDll, signed: bool) -> VendorDllDeps {
    VendorDllDeps {
        download,
        verify_signer: signer_check(move |_| signed).0,
    }
}

async fn ensure(file: &VendorDll, root: &Path, deps: &VendorDllDeps) -> anyhow::Result<PathBuf> {
    ensure_vendor_dll(file, root, deps, None).await
}

fn cache_folder(root: &Path) -> PathBuf {
    root.join("dlss").join("310.9.16.0")
}

#[track_caller]
fn assert_error(result: anyhow::Result<PathBuf>, part: &str) {
    let err = result.expect_err("an error").to_string();
    assert!(err.contains(part), "{err:?} has no {part:?}");
}

#[test]
fn matches_git_hash_object() {
    // `printf 'hello' | git hash-object --stdin`
    assert_eq!(
        git_blob_sha1(b"hello"),
        "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
    );
}

#[tokio::test]
async fn downloads_checks_and_caches_the_file_then_reuses_it() {
    let temp = temp_root();
    let root = temp.path();
    let (download, downloads) = fake_download(dlss_bytes());
    let (verify_signer, checks) = signer_check(|_| true);
    let deps = VendorDllDeps {
        download,
        verify_signer,
    };
    let path = ensure(&dlss_file(), root, &deps).await.unwrap();
    assert_eq!(path, cache_folder(root).join("nvngx_dlss.dll"));
    assert_eq!(read(&path), dlss_bytes());
    assert!(checks
        .lock()
        .iter()
        .any(|(_, signer, company)| signer == "NVIDIA Corporation" && company.is_none()));
    assert_eq!(names(cache_folder(root)), ["nvngx_dlss.dll"]);
    assert_eq!(ensure(&dlss_file(), root, &deps).await.unwrap(), path);
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refuses_a_file_with_the_wrong_checksum_version_or_signer_keeping_nothing() {
    let temp = temp_root();
    let root = temp.path();
    let file = dlss_file();
    let mut other = dlss_bytes();
    other[100] ^= 1;
    let deps = vendor_deps(fake_download(other).0, true);
    assert_error(ensure(&file, root, &deps).await, "checksum");
    let older = make_pe_with("310.9.1.0", false, 1000);
    let older_file = VendorDll {
        git_blob_sha: Some(git_blob_sha1(&older)),
        ..file.clone()
    };
    let deps = vendor_deps(fake_download(older).0, true);
    assert_error(ensure(&older_file, root, &deps).await, "version 310.9.1.0");
    let deps = vendor_deps(fake_download(dlss_bytes()).0, false);
    assert_error(
        ensure(&file, root, &deps).await,
        "not signed by NVIDIA Corporation",
    );
    assert!(names(cache_folder(root)).is_empty());
}

#[tokio::test]
async fn asks_for_the_intel_company_name_on_xe_ll_signed_by_microsoft() {
    let temp = temp_root();
    let xell = make_pe("1.3.2.10");
    let file = VendorDll {
        kind: UpscalerDllKind::Xell,
        version: "1.3.2.10".into(),
        file_name: "libxell.dll".into(),
        url: "https://raw.githubusercontent.com/intel/xess/v3.0.2/bin/libxell.dll".into(),
        size: xell.len() as u64,
        git_blob_sha: Some(git_blob_sha1(&xell)),
        sha256: None,
        signer: VendorDllSigner::MicrosoftHardware,
    };
    let (verify_signer, checks) = signer_check(|_| true);
    let deps = VendorDllDeps {
        download: fake_download(xell).0,
        verify_signer,
    };
    ensure(&file, temp.path(), &deps).await.unwrap();
    assert!(checks.lock().iter().any(|(_, signer, company)| signer
        == "Microsoft Windows Hardware Compatibility Publisher"
        && company.as_deref() == Some("Intel Corporation")));
}

#[tokio::test]
async fn checks_the_signer_of_a_cached_file_again_before_reusing_it() {
    let temp = temp_root();
    let root = temp.path();
    let cached = cache_folder(root).join("nvngx_dlss.dll");
    put(&cached, dlss_bytes());
    let (download, downloads) = fake_download(dlss_bytes());
    // The cached copy (same size, version and hash) fails the signer check; the fresh download passes.
    let bad = cached.clone();
    let (verify_signer, checks) = signer_check(move |path| path != bad);
    let deps = VendorDllDeps {
        download,
        verify_signer,
    };
    assert_eq!(ensure(&dlss_file(), root, &deps).await.unwrap(), cached);
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    assert_eq!(checks.lock()[0].0, cached);
}

#[tokio::test]
async fn refuses_a_file_with_no_checksum_to_check() {
    let temp = temp_root();
    let (download, downloads) = fake_download(dlss_bytes());
    let file = VendorDll {
        git_blob_sha: None,
        sha256: None,
        ..dlss_file()
    };
    assert_error(
        ensure(&file, temp.path(), &vendor_deps(download, true)).await,
        "no checksum",
    );
    assert_eq!(downloads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn shares_one_download_between_calls_for_the_same_file_at_once() {
    let temp = temp_root();
    let root = temp.path();
    let gate = Arc::new(Notify::new());
    let (inner, downloads) = fake_download(dlss_bytes());
    let wait = gate.clone();
    let download: DownloadVendorDll = Arc::new(move |d, dir| {
        let saved = inner(d, dir);
        let wait = wait.clone();
        async move {
            wait.notified().await;
            saved.await
        }
        .boxed()
    });
    let deps = vendor_deps(download, true);
    let file = dlss_file();
    let (a, b, ()) = tokio::join!(
        ensure(&file, root, &deps),
        ensure(&file, root, &deps),
        async { gate.notify_one() }
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a, b);
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    assert_eq!(read(&a), dlss_bytes());
    // The temporary download folder is gone.
    assert_eq!(names(cache_folder(root)), ["nvngx_dlss.dll"]);
}

#[tokio::test]
async fn does_not_fail_a_caller_that_joined_a_download_the_first_caller_stopped() {
    let temp = temp_root();
    let root = temp.path();
    // The first caller's download is stopped (its job's Stop) while the second waits on it.
    let (called, stopped) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let aborted: DownloadVendorDll = {
        let (called, stopped) = (called.clone(), stopped.clone());
        Arc::new(move |_, _| {
            let (called, stopped) = (called.clone(), stopped.clone());
            async move {
                called.notify_one();
                stopped.notified().await;
                Err(anyhow!("This operation was aborted"))
            }
            .boxed()
        })
    };
    let (own, own_downloads) = fake_download(dlss_bytes());
    let (first, second) = (vendor_deps(aborted, true), vendor_deps(own, true));
    let file = dlss_file();
    let (a, b, ()) = tokio::join!(
        ensure(&file, root, &first),
        ensure(&file, root, &second),
        async {
            called.notified().await;
            stopped.notify_one();
        }
    );
    assert_error(a, "aborted");
    assert_eq!(b.unwrap(), cache_folder(root).join("nvngx_dlss.dll"));
    assert_eq!(own_downloads.load(Ordering::SeqCst), 1);
    assert_eq!(names(cache_folder(root)), ["nvngx_dlss.dll"]);
}

#[tokio::test]
async fn downloads_into_a_folder_of_its_own_and_keeps_a_checked_file_that_appeared_meanwhile() {
    let temp = temp_root();
    let root = temp.path();
    let cached = cache_folder(root).join("nvngx_dlss.dll");
    // A folder left by an older run is not touched (another call may be using it).
    put(cache_folder(root).join("download").join("keep.txt"), "x");
    let dirs: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let (inner, _) = fake_download(dlss_bytes());
    let download: DownloadVendorDll = {
        let (dirs, cached) = (dirs.clone(), cached.clone());
        Arc::new(move |d, dir| {
            dirs.lock().push(dir.to_path_buf());
            let saved = inner(d, dir);
            let cached = cached.clone();
            async move {
                let path = saved.await?;
                // Another process finishes the same file first.
                tokio::fs::write(&cached, dlss_bytes()).await?;
                Ok(path)
            }
            .boxed()
        })
    };
    let deps = vendor_deps(download, true);
    assert_eq!(ensure(&dlss_file(), root, &deps).await.unwrap(), cached);
    let own_folder = Regex::new(r"download-[0-9a-f]{12}$").unwrap();
    assert!(own_folder.is_match(&dirs.lock()[0].to_string_lossy()));
    assert_eq!(names(cache_folder(root)), ["download", "nvngx_dlss.dll"]);
}

#[tokio::test]
async fn refuses_addresses_outside_raw_githubusercontent_com() {
    let temp = temp_root();
    let file = VendorDll {
        url: "https://example.com/x.dll".into(),
        ..dlss_file()
    };
    let deps = vendor_deps(fake_download(dlss_bytes()).0, true);
    assert_error(ensure(&file, temp.path(), &deps).await, "GitHub");
}

// swapDlls / restoreDlls

struct Fixture {
    root: tempfile::TempDir,
    game: PathBuf,
    new_dlss: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = temp_root();
        let game = root.path().join("game");
        let new_dlss = root
            .path()
            .join("cache")
            .join(dll_file_name(UpscalerDllKind::Dlss));
        put(&new_dlss, make_pe("310.9.16.0"));
        Fixture {
            root,
            game,
            new_dlss,
        }
    }

    /// The game's `nvngx_dlss.dll`.
    fn target(&self) -> PathBuf {
        self.game.join("nvngx_dlss.dll")
    }

    /// The new DLSS file of the cache, as version 310.9.16.0.
    fn newest(&self) -> IndexMap<UpscalerDllKind, DllReplacement> {
        swap_to("310.9.16.0", &self.new_dlss)
    }

    async fn swap(&self, found: &[FoundUpscalerDll]) -> SwapDllsResult {
        swap_dlls(&self.game, found, &self.newest(), None).await
    }

    async fn swap_with(&self, found: &[FoundUpscalerDll], io: FakeIo) -> SwapDllsResult {
        swap_dlls(&self.game, found, &self.newest(), Some(Arc::new(io))).await
    }

    /// Restore, with what a scan finds now.
    async fn restore(&self) -> RestoreDllsResult {
        restore_dlls(&self.game, &scan(&self.game).await, None).await
    }
}

fn swap_to(version: &str, path: &Path) -> IndexMap<UpscalerDllKind, DllReplacement> {
    IndexMap::from([(
        UpscalerDllKind::Dlss,
        DllReplacement {
            path: path.to_path_buf(),
            version: version.to_string(),
        },
    )])
}

fn dll(kind: UpscalerDllKind, rel_path: &str, version: Option<&str>) -> FoundUpscalerDll {
    FoundUpscalerDll {
        kind,
        rel_path: rel_path.to_string(),
        version: version.map(str::to_string),
        swapped: false,
    }
}

fn dlss(rel_path: &str, version: &str) -> FoundUpscalerDll {
    dll(UpscalerDllKind::Dlss, rel_path, Some(version))
}

fn reasons(rel_path: &str, reason: &str) -> Vec<DllFileReason> {
    vec![DllFileReason {
        rel_path: rel_path.to_string(),
        reason: reason.to_string(),
    }]
}

fn restored(paths: &[String]) -> RestoreDllsResult {
    RestoreDllsResult {
        restored: paths.to_vec(),
        failed: Vec::new(),
    }
}

/// Stands in for a call: Some(result) instead of the real one.
type Hook = Box<dyn Fn(&Path, &Path) -> Option<io::Result<()>> + Send + Sync>;

/// The real file system with a rename or a copy replaced.
#[derive(Default)]
struct FakeIo {
    on_rename: Option<Hook>,
    on_copy: Option<Hook>,
}

impl FakeIo {
    fn rename(
        hook: impl Fn(&Path, &Path) -> Option<io::Result<()>> + Send + Sync + 'static,
    ) -> Self {
        FakeIo {
            on_rename: Some(Box::new(hook)),
            ..Default::default()
        }
    }

    fn copy(hook: impl Fn(&Path, &Path) -> Option<io::Result<()>> + Send + Sync + 'static) -> Self {
        FakeIo {
            on_copy: Some(Box::new(hook)),
            ..Default::default()
        }
    }
}

#[async_trait]
impl DllIo for FakeIo {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<Dirent>> {
        NodeDllIo.readdir(dir).await
    }

    async fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        NodeDllIo.read_file(path).await
    }

    async fn exists(&self, path: &Path) -> bool {
        NodeDllIo.exists(path).await
    }

    async fn copy_file(&self, from: &Path, to: &Path, exclusive: bool) -> io::Result<()> {
        match self.on_copy.as_ref().and_then(|hook| hook(from, to)) {
            Some(result) => result,
            None => NodeDllIo.copy_file(from, to, exclusive).await,
        }
    }

    async fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        match self.on_rename.as_ref().and_then(|hook| hook(from, to)) {
            Some(result) => result,
            None => NodeDllIo.rename(from, to).await,
        }
    }

    async fn rm(&self, path: &Path) -> io::Result<()> {
        NodeDllIo.rm(path).await
    }

    async fn mkdir(&self, dir: &Path) -> io::Result<()> {
        NodeDllIo.mkdir(dir).await
    }

    async fn write_file(&self, path: &Path, data: &str) -> io::Result<()> {
        NodeDllIo.write_file(path, data).await
    }
}

#[tokio::test]
async fn replaces_older_files_of_the_same_kind_keeping_the_originals_and_restores_them() {
    let f = Fixture::new();
    let original = make_pe("3.5.10.0");
    let (a, b) = (rel(&["a", "nvngx_dlss.dll"]), rel(&["b", "nvngx_dlss.dll"]));
    let ag = rel(&["a", "nvngx_dlssg.dll"]);
    put(f.game.join(&a), &original);
    put(f.game.join(&b), make_pe("2.4.0.0"));
    put(f.game.join(&ag), make_pe("3.5.0.0"));
    let found = [
        dlss(&a, "3.5.10.0"),
        dlss(&b, "2.4.0.0"),
        dll(UpscalerDllKind::Dlssg, &ag, Some("3.5.0.0")),
    ];
    assert_eq!(
        f.swap(&found).await,
        SwapDllsResult {
            replaced: vec![a.clone(), b.clone()],
            skipped: Vec::new(),
        }
    );
    assert_eq!(
        read_pe_file_version(&read(f.game.join(&a))).as_deref(),
        Some("310.9.16.0")
    );
    assert_eq!(read(backup_of(f.game.join(&a))), original);
    assert_eq!(
        read_pe_file_version(&read(f.game.join(&ag))).as_deref(),
        Some("3.5.0.0")
    );
    let scanned = scan(&f.game).await;
    assert_eq!(swapped_paths(&scanned), [a.clone(), b.clone()]);

    let back = restore_dlls(&f.game, &scanned, None).await;
    assert_eq!(back.restored, [a.clone(), b]);
    assert_eq!(read(f.game.join(&a)), original);
    assert!(swapped_paths(&scan(&f.game).await).is_empty());
}

#[tokio::test]
async fn never_overwrites_its_own_backup_when_swapping_again() {
    let f = Fixture::new();
    let first = make_pe("3.1.0.0");
    put(f.target(), &first);
    f.swap(&[dlss("nvngx_dlss.dll", "3.1.0.0")]).await;
    let newer = f.root.path().join("cache2").join("nvngx_dlss.dll");
    put(&newer, make_pe("310.10.0.0"));
    let again = swap_dlls(
        &f.game,
        &scan(&f.game).await,
        &swap_to("310.10.0.0", &newer),
        None,
    )
    .await;
    assert_eq!(again.replaced, ["nvngx_dlss.dll"]);
    assert_eq!(read(backup_of(f.target())), first);
    assert!(scan(&f.game).await[0].swapped);
}

#[tokio::test]
async fn leaves_alone_a_file_whose_backup_belongs_to_another_upgrade() {
    let f = Fixture::new();
    let theirs = make_pe("3.1.0.0");
    put(f.target(), make_pe("3.5.0.0"));
    put(backup_of(f.target()), &theirs);
    let result = f.swap(&[dlss("nvngx_dlss.dll", "3.5.0.0")]).await;
    assert!(result.replaced.is_empty());
    assert!(result.skipped[0].reason.contains("another upgrade"));
    assert_eq!(f.restore().await, restored(&[]));
    assert_eq!(read(backup_of(f.target())), theirs);
    assert_eq!(
        read_pe_file_version(&read(f.target())).as_deref(),
        Some("3.5.0.0")
    );
}

#[tokio::test]
async fn never_downgrades_and_leaves_dlss_1_and_unreadable_files_alone() {
    let f = Fixture::new();
    let [new, old, odd] = ["new", "old", "odd"].map(|dir| rel(&[dir, "nvngx_dlss.dll"]));
    put(f.game.join(&new), make_pe("310.10.0.0"));
    put(f.game.join(&old), make_pe("1.0.13.0"));
    put(f.game.join(&odd), "garbage");
    let result = f
        .swap(&[
            dlss(&new, "310.10.0.0"),
            dlss(&old, "1.0.13.0"),
            dll(UpscalerDllKind::Dlss, &odd, None),
        ])
        .await;
    assert!(result.replaced.is_empty());
    let why: Vec<&str> = result.skipped.iter().map(|s| s.reason.as_str()).collect();
    assert_eq!(
        why,
        [
            "it is already the newest version",
            "DLSS 1 games cannot use newer DLSS files",
            "its version could not be read"
        ]
    );
    assert_eq!(names(f.game.join("new")), ["nvngx_dlss.dll"]);
    assert!(!names(&f.game).contains(&DLL_MANIFEST.to_string()));
}

#[tokio::test]
async fn reports_protected_files_and_goes_on_with_the_rest() {
    let f = Fixture::new();
    let [locked, free] = ["locked", "free"].map(|dir| rel(&[dir, "nvngx_dlss.dll"]));
    put(f.game.join(&locked), make_pe("3.5.0.0"));
    put(f.game.join(&free), make_pe("3.5.0.0"));
    let locked_path = f.game.join(&locked);
    let io =
        FakeIo::rename(move |_, to| (to == locked_path).then(|| Err(io_error_from_code("EPERM"))));
    let result = f
        .swap_with(&[dlss(&locked, "3.5.0.0"), dlss(&free, "3.5.0.0")], io)
        .await;
    assert_eq!(
        result,
        SwapDllsResult {
            replaced: vec![free.clone()],
            skipped: reasons(&locked, "the folder is protected"),
        }
    );
    // No backup and no temporary file are left for the file that was not replaced, and it is not listed.
    assert_eq!(names(f.game.join("locked")), ["nvngx_dlss.dll"]);
    assert_eq!(swapped_paths(&scan(&f.game).await), [free]);
}

#[tokio::test]
async fn leaves_the_game_file_untouched_and_drops_the_new_backup_when_copying_the_new_file_fails() {
    let f = Fixture::new();
    let original = make_pe("3.5.0.0");
    put(f.target(), &original);
    let new_dlss = f.new_dlss.clone();
    let io = FakeIo::copy(move |from, to| {
        (from == new_dlss).then(|| {
            std::fs::write(to, [0u8; 10])?;
            Err(io::Error::other("disk full"))
        })
    });
    let result = f.swap_with(&[dlss("nvngx_dlss.dll", "3.5.0.0")], io).await;
    assert_eq!(
        result,
        SwapDllsResult {
            replaced: Vec::new(),
            skipped: reasons("nvngx_dlss.dll", "disk full"),
        }
    );
    assert_eq!(read(f.target()), original);
    assert_eq!(names(&f.game), ["nvngx_dlss.dll"]);
}

#[tokio::test]
async fn keeps_the_backup_and_offers_restore_when_a_failure_damaged_the_game_file() {
    let f = Fixture::new();
    let original = make_pe("3.5.0.0");
    put(f.target(), &original);
    let target = f.target();
    let io = FakeIo::rename(move |_, to| {
        (to == target).then(|| {
            // Truncates the game's file, then fails.
            std::fs::write(&target, [])?;
            Err(io::Error::other("disk full"))
        })
    });
    let result = f.swap_with(&[dlss("nvngx_dlss.dll", "3.5.0.0")], io).await;
    assert!(result.replaced.is_empty());
    let reason = &result.skipped[0].reason;
    assert!(
        Regex::new("disk full.*Restore").unwrap().is_match(reason),
        "{reason}"
    );
    assert_eq!(read(backup_of(f.target())), original);
    let scanned = scan(&f.game).await;
    assert!(scanned[0].swapped);
    let back = restore_dlls(&f.game, &scanned, None).await;
    assert_eq!(back.restored, ["nvngx_dlss.dll"]);
    assert_eq!(read(f.target()), original);
}

#[tokio::test]
async fn keeps_the_backup_when_the_game_file_is_gone_after_a_failure() {
    let f = Fixture::new();
    let original = make_pe("3.5.0.0");
    put(f.target(), &original);
    let target = f.target();
    let io = FakeIo::rename(move |_, to| {
        (to == target).then(|| {
            std::fs::remove_file(&target)?;
            Err(io::Error::other("interrupted"))
        })
    });
    f.swap_with(&[dlss("nvngx_dlss.dll", "3.5.0.0")], io).await;
    let scanned = scan(&f.game).await;
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].rel_path, "nvngx_dlss.dll");
    assert_eq!(scanned[0].version, None);
    assert!(scanned[0].swapped);
    let back = restore_dlls(&f.game, &scanned, None).await;
    assert_eq!(back.restored, ["nvngx_dlss.dll"]);
    assert_eq!(read(f.target()), original);
}

#[tokio::test]
async fn drops_an_outdated_backup_after_a_game_update_and_keeps_the_updated_file_on_restore() {
    let f = Fixture::new();
    put(f.target(), make_pe("2.4.0.0"));
    f.swap(&[dlss("nvngx_dlss.dll", "2.4.0.0")]).await;
    // The game's own update puts in its newer (but still older than PlayOut's) file.
    let updated = make_pe("3.7.0.0");
    put(f.target(), &updated);
    let scanned = scan(&f.game).await;
    assert!(!scanned[0].swapped);
    assert_eq!(
        restore_dlls(&f.game, &scanned, None).await,
        RestoreDllsResult::default()
    );
    assert_eq!(read(f.target()), updated);
    assert_eq!(names(&f.game), ["nvngx_dlss.dll"]);
}

#[tokio::test]
async fn keeps_the_updated_game_file_as_the_new_original_when_swapping_after_a_game_update() {
    let f = Fixture::new();
    put(f.target(), make_pe("2.4.0.0"));
    f.swap(&[dlss("nvngx_dlss.dll", "2.4.0.0")]).await;
    let updated = make_pe("3.7.0.0");
    put(f.target(), &updated);
    let result = swap_dlls(&f.game, &scan(&f.game).await, &f.newest(), None).await;
    assert_eq!(result.replaced, ["nvngx_dlss.dll"]);
    assert_eq!(read(backup_of(f.target())), updated);
    f.restore().await;
    assert_eq!(read(f.target()), updated);
}

#[tokio::test]
async fn drops_an_outdated_backup_when_the_updated_game_file_is_already_the_newest() {
    let f = Fixture::new();
    put(f.target(), make_pe("2.4.0.0"));
    f.swap(&[dlss("nvngx_dlss.dll", "2.4.0.0")]).await;
    put(f.target(), make_pe("310.20.0.0"));
    let result = swap_dlls(&f.game, &scan(&f.game).await, &f.newest(), None).await;
    assert_eq!(result.skipped[0].reason, "it is already the newest version");
    assert_eq!(names(&f.game), ["nvngx_dlss.dll"]);
}

#[tokio::test]
async fn restores_listed_files_the_scan_did_not_give_and_files_that_are_gone() {
    let f = Fixture::new();
    let original = make_pe("3.5.0.0");
    let [a, b] = ["a", "b"].map(|dir| rel(&[dir, "nvngx_dlss.dll"]));
    put(f.game.join(&a), &original);
    put(f.game.join(&b), &original);
    f.swap(&[dlss(&a, "3.5.0.0"), dlss(&b, "3.5.0.0")]).await;
    // A mod manager deletes one; the caller passes an empty (stale or cut short) list.
    std::fs::remove_file(f.game.join(&b)).unwrap();
    let none: &[FoundUpscalerDll] = &[];
    assert_eq!(
        restore_dlls(&f.game, none, None).await,
        restored(&[a.clone(), b.clone()])
    );
    assert_eq!(read(f.game.join(&a)), original);
    assert_eq!(read(f.game.join(&b)), original);
    assert!(!names(&f.game).contains(&DLL_MANIFEST.to_string()));
}

#[tokio::test]
async fn changes_nothing_and_reports_a_damaged_list() {
    let f = Fixture::new();
    put(f.target(), make_pe("3.5.0.0"));
    put(f.game.join(DLL_MANIFEST), "{ not json");
    let swap = f.swap(&[dlss("nvngx_dlss.dll", "3.5.0.0")]).await;
    assert!(swap.replaced.is_empty());
    assert!(swap.skipped[0].reason.contains("cannot be read"));
    let none: &[FoundUpscalerDll] = &[];
    let back = restore_dlls(&f.game, none, None).await;
    assert!(back.restored.is_empty());
    assert_eq!(back.failed.len(), 1);
    assert_eq!(back.failed[0].rel_path, DLL_MANIFEST);
    assert!(back.failed[0].reason.contains("cannot be read"));
}

#[tokio::test]
async fn skips_games_in_windows_apps_and_paths_outside_the_game() {
    let f = Fixture::new();
    let store = f.root.path().join("WindowsApps").join("Game");
    put(store.join("nvngx_dlss.dll"), make_pe("3.5.0.0"));
    let result = swap_dlls(
        &store,
        &[dlss("nvngx_dlss.dll", "3.5.0.0")],
        &f.newest(),
        None,
    )
    .await;
    assert_eq!(
        result.skipped,
        reasons("nvngx_dlss.dll", "the folder is protected")
    );
    let outside = f.swap(&[dlss(&rel(&["..", "x.dll"]), "3.5.0.0")]).await;
    assert_eq!(
        outside.skipped[0].reason,
        "the file is outside the game folder"
    );
}

#[tokio::test]
async fn reports_a_restore_that_is_refused() {
    let f = Fixture::new();
    put(f.target(), make_pe("3.5.0.0"));
    f.swap(&[dlss("nvngx_dlss.dll", "3.5.0.0")]).await;
    let io = FakeIo::rename(|_, _| Some(Err(io_error_from_code("EACCES"))));
    let none: &[FoundUpscalerDll] = &[];
    assert_eq!(
        restore_dlls(&f.game, none, Some(Arc::new(io))).await,
        RestoreDllsResult {
            restored: Vec::new(),
            failed: reasons("nvngx_dlss.dll", "the folder is protected"),
        }
    );
    // Still listed, so a later Restore can try again.
    assert!(scan(&f.game).await[0].swapped);
}
