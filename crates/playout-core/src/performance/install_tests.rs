use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use futures::FutureExt;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::install::{
    current_helper_script, find_pawn_io, helper_install_state, install_helper,
    parse_install_location, pick_asset, remove_helper, resolve_helper_dir, HelperInstallState,
    HelperModule, InstallDeps, InstallResult, RemoveHelperDeps, RunElevatedFn, PAWNIO_MODULES_API,
    PAWNIO_SETUP_API,
};
use crate::emulator_setup::download::{Fetch, FetchRequest, FetchResponse, HttpDeps};
use crate::emulator_setup::types::ResolvedDownload;
use crate::logger::Logger;
use crate::system::power::{CommandResult, CommandRunner};
use crate::system::ps_worker::{PsRunOptions, PsRunner};

const SID: &str = "S-1-5-21-3656239912-250964603-1012508381-1001";

fn sha(b: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(b.as_ref()))
}

const ZIP: &[u8] = b"PK fake modules zip";
const SETUP: &[u8] = b"MZ fake setup";
const PM: &[u8] = b"MZ fake presentmon";

const MODULES_URL: &str =
    "https://github.com/namazso/PawnIO.Modules/releases/download/0.2.11/release_0_2_11.zip";
const SETUP_URL: &str =
    "https://github.com/namazso/PawnIO.Setup/releases/download/2.2.0/PawnIO_setup.exe";

fn pm_download() -> ResolvedDownload {
    ResolvedDownload {
        version: "v2.6.0".to_string(),
        url: "https://github.com/GameTechDev/PresentMon/releases/download/v2.6.0/PresentMon-test-x64.exe"
            .to_string(),
        file_name: "PresentMon-test-x64.exe".to_string(),
        sha256: Some(sha(PM)),
        size: None,
    }
}

fn modules_release() -> Value {
    json!({
        "tag_name": "0.2.11",
        "assets": [
            {
                "name": "release_0_2_11.zip",
                "browser_download_url": MODULES_URL,
                "digest": format!("sha256:{}", sha(ZIP)),
                "size": ZIP.len()
            }
        ]
    })
}

fn setup_release() -> Value {
    json!({
        "tag_name": "2.2.0",
        "assets": [
            {
                "name": "PawnIO_setup.exe",
                "browser_download_url": SETUP_URL,
                "digest": format!("sha256:{}", sha(SETUP))
            }
        ]
    })
}

/// The script inside run_elevated's `powershell.exe -EncodedCommand`.
fn decode(args: &[String]) -> String {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(args.last().expect("the encoded command"))
        .expect("base64");
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).tempdir().unwrap()
}

fn command_runner(code: i32, stdout: String) -> CommandRunner {
    Arc::new(move |_file: &str, _args: &[String], _timeout_ms: u64| {
        let stdout = stdout.clone();
        async move {
            CommandResult {
                code,
                stdout,
                stderr: String::new(),
            }
        }
        .boxed()
    })
}

fn no_pawn_io() -> CommandRunner {
    command_runner(1, String::new())
}

fn program_files(dir: &Path) -> HashMap<String, String> {
    HashMap::from([(
        "ProgramFiles".to_string(),
        dir.to_string_lossy().into_owned(),
    )])
}

/// A runElevated that answers `code` (and records what it was asked to run).
fn elevated(code: Option<i32>, calls: Arc<Mutex<Vec<Vec<String>>>>) -> RunElevatedFn {
    Arc::new(move |file: &str, args: &[String]| {
        let mut call = vec![file.to_string()];
        call.extend(args.iter().cloned());
        calls.lock().unwrap().push(call);
        async move { code }.boxed()
    })
}

fn no_calls() -> Arc<Mutex<Vec<Vec<String>>>> {
    Arc::new(Mutex::new(Vec::new()))
}

// pickAsset

#[test]
fn takes_the_matching_asset_with_its_sha_256_digest() {
    assert_eq!(
        pick_asset(
            &modules_release(),
            &Regex::new(r"(?i)^release_[0-9A-Za-z_.]+\.zip$").unwrap()
        ),
        Some(ResolvedDownload {
            version: "0.2.11".to_string(),
            url: MODULES_URL.to_string(),
            file_name: "release_0_2_11.zip".to_string(),
            sha256: Some(sha(ZIP)),
            size: Some(ZIP.len() as u64),
        })
    );
}

#[test]
fn refuses_downloads_from_anywhere_but_namazso_on_github() {
    let evil = json!({
        "tag_name": "1",
        "assets": [
            { "name": "PawnIO_setup.exe", "browser_download_url": "https://example.com/PawnIO_setup.exe" }
        ]
    });
    assert_eq!(
        pick_asset(&evil, &Regex::new(r"^PawnIO_setup\.exe$").unwrap()),
        None
    );
    assert_eq!(
        pick_asset(
            &json!({ "message": "Not Found" }),
            &Regex::new("x").unwrap()
        ),
        None
    );
}

// PawnIO detection

#[test]
fn reads_installlocation_from_reg_query() {
    let out = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\PawnIO\r\n    InstallLocation    REG_SZ    C:\\Program Files\\PawnIO\r\n\r\n";
    assert_eq!(
        parse_install_location(out),
        Some("C:\\Program Files\\PawnIO".to_string())
    );
    assert_eq!(parse_install_location("ERROR: not found"), None);
}

#[tokio::test]
async fn needs_pawniolib_dll_in_the_folder_found() {
    let dir = temp_dir("playout-pawnio-");
    let pawn = dir.path().join("PawnIO");
    let run = command_runner(
        0,
        format!(
            "    InstallLocation    REG_SZ    {}\r\n",
            pawn.to_string_lossy()
        ),
    );
    let env = program_files(dir.path());
    assert_eq!(find_pawn_io(Some(&run), Some(&env)).await, None);
    std::fs::create_dir(&pawn).unwrap();
    std::fs::write(pawn.join("PawnIOLib.dll"), "x").unwrap();
    assert_eq!(
        find_pawn_io(Some(&run), Some(&env)).await,
        Some(pawn.clone())
    );
    let missing_key = command_runner(1, String::new());
    assert_eq!(
        find_pawn_io(Some(&missing_key), Some(&env)).await,
        Some(pawn)
    );
}

// helperInstallState

#[tokio::test]
async fn is_installed_only_with_this_version_of_helper_ps1_the_module_and_user_sid() {
    let tmp = temp_dir("playout-helperdir-");
    let dir = tmp.path();
    let module = HelperModule::IntelMsr;
    assert_eq!(
        helper_install_state(dir, module, None).await,
        HelperInstallState::Missing
    );
    std::fs::write(dir.join("helper.ps1"), current_helper_script()).unwrap();
    assert_eq!(
        helper_install_state(dir, module, None).await,
        HelperInstallState::Missing
    );
    std::fs::write(dir.join("IntelMSR.bin"), "module").unwrap();
    // An install from before the SYSTEM task has no user.sid.
    assert_eq!(
        helper_install_state(dir, module, None).await,
        HelperInstallState::Missing
    );
    std::fs::write(dir.join("user.sid"), SID).unwrap();
    // An install from before Dynamic TDP has no PresentMon.exe: outdated (Update), not missing (Install).
    assert_eq!(
        helper_install_state(dir, module, None).await,
        HelperInstallState::Outdated
    );
    assert_eq!(
        helper_install_state(dir, module, Some(SID)).await,
        HelperInstallState::Outdated
    );
    std::fs::write(dir.join("PresentMon.exe"), "pm").unwrap();
    assert_eq!(
        helper_install_state(dir, module, None).await,
        HelperInstallState::Installed
    );
    assert_eq!(
        helper_install_state(dir, module, Some(SID)).await,
        HelperInstallState::Installed
    );
    // Installed for another Windows user: its pipe is not this user's.
    assert_eq!(
        helper_install_state(dir, module, Some("S-1-5-21-9-9-9-1002")).await,
        HelperInstallState::Outdated
    );
    std::fs::write(dir.join("helper.ps1"), "# an older helper").unwrap();
    assert_eq!(
        helper_install_state(dir, module, None).await,
        HelperInstallState::Outdated
    );
}

#[tokio::test]
async fn reports_a_protocol_1_install_an_older_helper_ps1_no_presentmon_exe_as_outdated_not_missing(
) {
    let tmp = temp_dir("playout-helperdir-");
    let dir = tmp.path();
    std::fs::write(
        dir.join("helper.ps1"),
        "# the protocol 1 helper, before Dynamic TDP",
    )
    .unwrap();
    std::fs::write(dir.join("IntelMSR.bin"), "module").unwrap();
    std::fs::write(dir.join("user.sid"), SID).unwrap();
    assert_eq!(
        helper_install_state(dir, HelperModule::IntelMsr, Some(SID)).await,
        HelperInstallState::Outdated
    );
}

// installHelper

fn fake_fetch(log: Arc<Mutex<Vec<String>>>) -> Fetch {
    Arc::new(move |request: FetchRequest| {
        let url = request.url;
        log.lock().unwrap().push(url.clone());
        let answer = if url == PAWNIO_MODULES_API {
            FetchResponse::from_bytes(200, modules_release().to_string())
        } else if url == PAWNIO_SETUP_API {
            FetchResponse::from_bytes(200, setup_release().to_string())
        } else if url == pm_download().url {
            FetchResponse::from_bytes(200, PM)
        } else if url.ends_with(".zip") {
            FetchResponse::from_bytes(200, ZIP)
        } else if url.ends_with(".exe") {
            FetchResponse::from_bytes(200, SETUP)
        } else {
            FetchResponse::from_bytes(404, "not found")
        };
        async move { Ok(answer) }.boxed()
    })
}

fn http(fetch: Fetch) -> HttpDeps {
    HttpDeps {
        fetch: Some(fetch),
        signal: None,
        log: Logger::silent(),
        retry_delay_ms: Some(0),
    }
}

fn no_log() -> Arc<Mutex<Vec<String>>> {
    Arc::new(Mutex::new(Vec::new()))
}

fn cache_of(dir: &Path) -> PathBuf {
    dir.join("cache")
}

fn install_deps(
    dir: &Path,
    fetched: Arc<Mutex<Vec<String>>>,
    run_elevated: RunElevatedFn,
) -> InstallDeps {
    InstallDeps {
        http: http(fake_fetch(fetched)),
        cache_dir: cache_of(dir),
        user_sid: SID.to_string(),
        run: Some(no_pawn_io()),
        env: Some(program_files(&dir.join("pf"))),
        run_elevated: Some(run_elevated),
        presentmon: Some(pm_download()),
    }
}

#[tokio::test]
async fn downloads_then_runs_one_elevated_script_that_installs_pawnio_copies_and_checks_the_files_and_registers_the_task(
) {
    let tmp = temp_dir("playout-install-");
    let dir = tmp.path();
    let fetched = no_log();
    let calls = no_calls();
    let result = install_helper(
        &install_deps(dir, fetched.clone(), elevated(Some(0), calls.clone())),
        HelperModule::IntelMsr,
    )
    .await;
    assert_eq!(result, InstallResult::Ok);
    assert_eq!(
        *fetched.lock().unwrap(),
        vec![
            PAWNIO_MODULES_API.to_string(),
            MODULES_URL.to_string(),
            PAWNIO_SETUP_API.to_string(),
            SETUP_URL.to_string(),
            pm_download().url
        ]
    );
    let elevated_calls = calls.lock().unwrap().clone();
    assert_eq!(elevated_calls.len(), 1);
    assert_eq!(elevated_calls[0][0], "powershell.exe");
    let script = decode(&elevated_calls[0]);
    let helper_text = std::fs::read_to_string(cache_of(dir).join("helper.ps1")).unwrap();
    assert_eq!(helper_text, current_helper_script());
    assert!(script.contains(&format!("'{}'", sha(&helper_text))));
    assert!(script.contains(&format!("'{}'", sha(ZIP))));
    assert!(script.contains(&format!("'{}'", sha(SETUP))));
    assert!(script.contains(SID));
    assert!(script.contains("'IntelMSR.bin'"));
    // PresentMon waits next to helper.ps1 (the helper checks its pinned hash before every start).
    assert_eq!(
        std::fs::read(cache_of(dir).join("PresentMon.exe")).unwrap(),
        PM
    );
    assert!(script.contains("Copy-Item -LiteralPath (Join-Path $cd PresentMon.exe)"));
}

#[tokio::test]
async fn reuses_cached_downloads_and_skips_pawnio_when_it_is_installed() {
    let tmp = temp_dir("playout-install-");
    let dir = tmp.path();
    install_helper(
        &install_deps(dir, no_log(), elevated(Some(0), no_calls())),
        HelperModule::RyzenSmu,
    )
    .await;
    let second = no_log();
    let calls = no_calls();
    let pawn = dir.join("pf").join("PawnIO");
    std::fs::create_dir_all(&pawn).unwrap();
    std::fs::write(pawn.join("PawnIOLib.dll"), "x").unwrap();
    let r = install_helper(
        &install_deps(dir, second.clone(), elevated(Some(0), calls.clone())),
        HelperModule::RyzenSmu,
    )
    .await;
    assert!(r.ok());
    // The zip came from the cache, no setup lookup.
    assert_eq!(
        *second.lock().unwrap(),
        vec![PAWNIO_MODULES_API.to_string()]
    );
    let script = decode(&calls.lock().unwrap()[0]);
    assert!(!script.contains("Start-Process"));
}

#[tokio::test]
async fn reports_a_declined_prompt_and_a_failed_step() {
    let tmp = temp_dir("playout-install-");
    let dir = tmp.path();
    assert_eq!(
        install_helper(
            &install_deps(dir, no_log(), elevated(Some(1223), no_calls())),
            HelperModule::IntelMsr
        )
        .await,
        InstallResult::Failed {
            cancelled: true,
            message: "The administrator prompt was declined.".to_string()
        }
    );
    match install_helper(
        &install_deps(dir, no_log(), elevated(Some(14), no_calls())),
        HelperModule::IntelMsr,
    )
    .await
    {
        InstallResult::Failed { cancelled, message } => {
            assert!(!cancelled);
            assert!(message.contains("task"), "{message}");
        }
        InstallResult::Ok => panic!("exit 14 is a failure"),
    }
}

#[tokio::test]
async fn reports_a_download_failure_without_any_prompt() {
    let tmp = temp_dir("playout-install-");
    let dir = tmp.path();
    let prompted = Arc::new(AtomicBool::new(false));
    let seen = prompted.clone();
    let empty: Fetch = Arc::new(|_request: FetchRequest| {
        async move { Ok(FetchResponse::from_bytes(200, "{}")) }.boxed()
    });
    let run_elevated: RunElevatedFn = Arc::new(move |_file: &str, _args: &[String]| {
        seen.store(true, Ordering::SeqCst);
        async move { Some(0) }.boxed()
    });
    let r = install_helper(
        &InstallDeps {
            http: http(empty),
            cache_dir: cache_of(dir),
            user_sid: SID.to_string(),
            run: Some(no_pawn_io()),
            env: None,
            run_elevated: Some(run_elevated),
            presentmon: None,
        },
        HelperModule::IntelMsr,
    )
    .await;
    match r {
        InstallResult::Failed { message, .. } => assert!(message.contains("no zip"), "{message}"),
        InstallResult::Ok => panic!("a release without assets cannot be installed"),
    }
    assert!(!prompted.load(Ordering::SeqCst));
}

// removeHelper

#[tokio::test]
async fn runs_the_elevated_removal() {
    let calls = no_calls();
    let r = remove_helper(&RemoveHelperDeps {
        log: Logger::silent(),
        run_elevated: Some(elevated(Some(0), calls.clone())),
    })
    .await;
    assert_eq!(r, InstallResult::Ok);
    let script = decode(&calls.lock().unwrap()[0]);
    assert!(script.contains("Unregister-ScheduledTask"));
    // The folder is resolved by the elevated script itself, never passed in.
    assert!(script.contains("[Environment]::GetFolderPath('CommonApplicationData')"));
    assert!(!script.contains("ProgramData\\PlayOut"));
}

// resolveHelperDir

struct FakePs {
    answer: Value,
    scripts: Mutex<Vec<String>>,
}

impl FakePs {
    fn new(answer: Value) -> Self {
        FakePs {
            answer,
            scripts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl PsRunner for FakePs {
    async fn run(&self, script: &str, _options: Option<PsRunOptions>) -> anyhow::Result<Value> {
        self.scripts.lock().unwrap().push(script.to_string());
        Ok(self.answer.clone())
    }
}

#[tokio::test]
async fn takes_programdata_from_the_known_folder_through_powershell_not_from_programdata() {
    let ps = FakePs::new(json!("D:\\ProgramData"));
    // PORT-NOTE: the TS test also pointed %ProgramData% at another folder for the call; nothing here reads the
    // environment, and changing it would race with the other tests of this process.
    assert_eq!(
        resolve_helper_dir(&ps).await.unwrap(),
        "D:\\ProgramData\\PlayOut\\PowerHelper"
    );
    assert_eq!(
        *ps.scripts.lock().unwrap(),
        vec!["[Environment]::GetFolderPath('CommonApplicationData')".to_string()]
    );
}

#[tokio::test]
async fn refuses_an_answer_that_is_not_an_absolute_local_path() {
    for answer in [
        Value::Null,
        json!(""),
        json!("ProgramData"),
        json!("\\\\server\\share"),
    ] {
        let ps = FakePs::new(answer);
        let err = resolve_helper_dir(&ps).await.expect_err("not a local path");
        assert!(err.to_string().contains("ProgramData"), "{err}");
    }
}
