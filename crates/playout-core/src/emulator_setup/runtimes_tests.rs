// Port of src/main/emulator-setup/runtimes.test.ts.
//
// The TypeScript mocked the `./download` module; here the fake download goes in through `RuntimeDeps::download_file`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::FutureExt;

use super::runtimes::{
    directx_script, ensure_runtimes, parse_registry_number, runtimes_missing, RuntimeDeps,
    DIRECTX_DOWNLOAD, VCREDIST_DOWNLOAD,
};
use super::types::{ResolvedDownload, RuntimeId};
use crate::logger::Logger;
use crate::system::registry::RegistryHive;

const VC: &str = "SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64";
const VC_WOW: &str = "SOFTWARE\\WOW6432Node\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64";

#[derive(Debug, Clone, PartialEq)]
struct Elevated {
    file: String,
    args: Vec<String>,
    script: Option<String>,
}

/// What the next download does (`mockRejectedValueOnce` / `mockImplementationOnce`); then back to the default.
enum DownloadOnce {
    Fail(&'static str),
    Short,
}

type ElevatedCode = Box<dyn Fn(&T, &str) -> Option<i32> + Send + Sync>;

/// The `beforeEach` state.
#[derive(Clone)]
struct T {
    _root: Arc<tempfile::TempDir>,
    work_dir: PathBuf,
    registry: Arc<Mutex<HashMap<String, String>>>,
    files: Arc<Mutex<HashSet<PathBuf>>>,
    elevated: Arc<Mutex<Vec<Elevated>>>,
    elevated_code: Arc<Mutex<ElevatedCode>>,
    downloads: Arc<Mutex<Vec<(ResolvedDownload, PathBuf)>>>,
    download_once: Arc<Mutex<Option<DownloadOnce>>>,
}

fn hive_name(hive: RegistryHive) -> &'static str {
    match hive {
        RegistryHive::Hklm => "HKLM",
        RegistryHive::Hkcu => "HKCU",
        #[allow(unreachable_patterns)]
        _ => "other",
    }
}

impl T {
    fn new() -> T {
        let root = tempfile::Builder::new()
            .prefix("playout-runtimes-")
            .tempdir()
            .unwrap();
        let work_dir = root.path().join("downloads");
        T {
            _root: Arc::new(root),
            work_dir,
            registry: Arc::new(Mutex::new(HashMap::new())),
            files: Arc::new(Mutex::new(HashSet::new())),
            elevated: Arc::new(Mutex::new(Vec::new())),
            elevated_code: Arc::new(Mutex::new(Box::new(|_, _| Some(0)))),
            downloads: Arc::new(Mutex::new(Vec::new())),
            download_once: Arc::new(Mutex::new(None)),
        }
    }

    fn set_elevated_code(&self, f: impl Fn(&T, &str) -> Option<i32> + Send + Sync + 'static) {
        *self.elevated_code.lock().unwrap() = Box::new(f);
    }

    fn set_vc(&self, key: &str, installed: &str, major: &str, minor: &str) {
        let mut registry = self.registry.lock().unwrap();
        registry.insert(format!("HKLM\\{key}\\Installed"), installed.to_string());
        registry.insert(format!("HKLM\\{key}\\Major"), major.to_string());
        registry.insert(format!("HKLM\\{key}\\Minor"), minor.to_string());
    }

    fn add_file(&self, path: PathBuf) {
        self.files.lock().unwrap().insert(path);
    }

    fn read_work_dir(&self) -> Vec<String> {
        std::fs::read_dir(&self.work_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn deps(&self) -> RuntimeDeps {
        let (registry, files) = (self.registry.clone(), self.files.clone());
        let (t, d) = (self.clone(), self.clone());
        RuntimeDeps {
            fetch: None,
            signal: None,
            log: Logger::silent(),
            retry_delay_ms: None,
            work_dir: self.work_dir.clone(),
            windows_dir: Some(PathBuf::from("C:\\Win")),
            read_registry: Arc::new(move |hive, key, name| {
                let value = registry
                    .lock()
                    .unwrap()
                    .get(&format!("{}\\{key}\\{name}", hive_name(hive)))
                    .cloned();
                async move { Ok(value) }.boxed()
            }),
            exists: Arc::new(move |path: &Path| {
                let has = files.lock().unwrap().contains(path);
                async move { Ok(has) }.boxed()
            }),
            run_elevated: Arc::new(move |file: &str, args: &[String]| {
                let (t, file, args) = (t.clone(), file.to_string(), args.to_vec());
                async move {
                    let script = match args.iter().position(|a| a == "-File") {
                        Some(i) => Some(tokio::fs::read_to_string(&args[i + 1]).await.unwrap()),
                        None => None,
                    };
                    t.elevated.lock().unwrap().push(Elevated {
                        file: file.clone(),
                        args,
                        script,
                    });
                    let code = t.elevated_code.lock().unwrap()(&t, &file);
                    code
                }
                .boxed()
            }),
            on_bytes: None,
            download_file: Some(Arc::new(move |download, dir, _http, _on_bytes| {
                let t = d.clone();
                async move {
                    t.downloads
                        .lock()
                        .unwrap()
                        .push((download.clone(), dir.clone()));
                    let once = t.download_once.lock().unwrap().take();
                    let path = dir.join(&download.file_name);
                    match once {
                        Some(DownloadOnce::Fail(message)) => Err(anyhow::anyhow!(message)),
                        Some(DownloadOnce::Short) => {
                            tokio::fs::create_dir_all(&dir).await?;
                            tokio::fs::write(&path, "short").await?;
                            Ok(path)
                        }
                        None => {
                            tokio::fs::create_dir_all(&dir).await?;
                            let file = tokio::fs::File::create(&path).await?;
                            if let Some(size) = download.size.filter(|size| *size > 0) {
                                file.set_len(size).await?;
                            }
                            Ok(path)
                        }
                    }
                }
                .boxed()
            })),
        }
    }
}

fn d3dx() -> PathBuf {
    Path::new("C:\\Win").join("SysWOW64").join("d3dx9_42.dll")
}
fn xinput() -> PathBuf {
    Path::new("C:\\Win").join("SysWOW64").join("xinput1_3.dll")
}

const VCREDIST: RuntimeId = RuntimeId::Vcredist;
const DIRECTX9: RuntimeId = RuntimeId::Directx9;

// --- parseRegistryNumber ---

#[test]
fn reads_decimal_and_0x_hex() {
    assert_eq!(parse_registry_number(Some("14")), Some(14.0));
    assert_eq!(parse_registry_number(Some("0x1")), Some(1.0));
    assert_eq!(parse_registry_number(Some("0x2A")), Some(42.0));
    assert_eq!(parse_registry_number(Some("")), None);
    assert_eq!(parse_registry_number(Some("abc")), None);
    assert_eq!(parse_registry_number(None), None);
}

// --- runtimesMissing ---

#[tokio::test]
async fn detects_the_visual_c_runtime_from_either_registry_view() {
    let t = T::new();
    assert_eq!(
        runtimes_missing(&[VCREDIST], &t.deps()).await,
        vec![VCREDIST]
    );
    t.set_vc(VC, "1", "14", "38");
    assert_eq!(
        runtimes_missing(&[VCREDIST], &t.deps()).await,
        vec![VCREDIST]
    );
    t.set_vc(VC_WOW, "0x1", "0xe", "44");
    assert_eq!(
        runtimes_missing(&[VCREDIST, VCREDIST], &t.deps()).await,
        vec![]
    );
    t.registry.lock().unwrap().clear();
    t.set_vc(VC, "1", "15", "40");
    assert_eq!(runtimes_missing(&[VCREDIST], &t.deps()).await, vec![]);
    t.set_vc(VC, "0", "15", "40");
    assert_eq!(
        runtimes_missing(&[VCREDIST], &t.deps()).await,
        vec![VCREDIST]
    );
}

#[tokio::test]
async fn detects_directx_9_from_both_dlls_in_sys_wow64() {
    let t = T::new();
    t.add_file(d3dx());
    assert_eq!(
        runtimes_missing(&[DIRECTX9], &t.deps()).await,
        vec![DIRECTX9]
    );
    t.add_file(xinput());
    assert_eq!(runtimes_missing(&[DIRECTX9], &t.deps()).await, vec![]);
}

// --- ensureRuntimes ---

#[tokio::test]
async fn does_nothing_when_everything_is_installed() {
    let t = T::new();
    t.set_vc(VC, "1", "14", "44");
    t.add_file(d3dx());
    t.add_file(xinput());
    assert_eq!(
        ensure_runtimes(&[VCREDIST, DIRECTX9], &t.deps()).await,
        Vec::<String>::new()
    );
    assert!(t.downloads.lock().unwrap().is_empty());
    assert_eq!(*t.elevated.lock().unwrap(), vec![]);
}

#[tokio::test]
async fn installs_the_visual_c_runtime_elevated_and_deletes_the_installer() {
    let t = T::new();
    t.set_elevated_code(|t, _| {
        t.set_vc(VC, "1", "14", "44");
        Some(3010)
    });
    assert_eq!(
        ensure_runtimes(&[VCREDIST], &t.deps()).await,
        Vec::<String>::new()
    );
    {
        let downloads = t.downloads.lock().unwrap();
        assert_eq!(downloads[0].0, *VCREDIST_DOWNLOAD);
        assert_eq!(downloads[0].1, t.work_dir);
    }
    assert_eq!(
        *t.elevated.lock().unwrap(),
        vec![Elevated {
            file: t
                .work_dir
                .join("vc_redist.x64.exe")
                .to_string_lossy()
                .into_owned(),
            args: vec![
                "/install".to_string(),
                "/passive".to_string(),
                "/norestart".to_string()
            ],
            script: None,
        }]
    );
    assert_eq!(t.read_work_dir(), Vec::<String>::new());
}

#[tokio::test]
async fn reports_a_declined_failed_or_ineffective_visual_c_install() {
    let t = T::new();
    t.set_elevated_code(|_, _| Some(1223));
    assert!(ensure_runtimes(&[VCREDIST], &t.deps()).await[0]
        .starts_with("Visual C++ runtime install was declined; "));
    t.set_elevated_code(|_, _| Some(1603));
    assert_eq!(
        ensure_runtimes(&[VCREDIST], &t.deps()).await,
        vec!["The Visual C++ runtime install failed (code 1603).".to_string()]
    );
    t.set_elevated_code(|_, _| Some(0));
    assert!(ensure_runtimes(&[VCREDIST], &t.deps()).await[0].contains("still looks missing"));
}

/// PORT-NOTE: not in the TypeScript. Node reads a Windows exit code as unsigned (MSI's 0x80070642), Rust as an i32.
#[tokio::test]
async fn shows_an_exit_code_as_node_does() {
    let t = T::new();
    t.set_elevated_code(|_, _| Some(0x8007_0642_u32 as i32));
    assert_eq!(
        ensure_runtimes(&[VCREDIST], &t.deps()).await,
        vec!["The Visual C++ runtime install failed (code 2147944002).".to_string()]
    );
    t.set_elevated_code(|_, _| None);
    assert_eq!(
        ensure_runtimes(&[VCREDIST], &t.deps()).await,
        vec!["The Visual C++ runtime install failed (code none).".to_string()]
    );
}

#[tokio::test]
async fn turns_a_download_failure_into_a_notice() {
    let t = T::new();
    *t.download_once.lock().unwrap() = Some(DownloadOnce::Fail("offline"));
    assert_eq!(
        ensure_runtimes(&[VCREDIST], &t.deps()).await,
        vec!["The Visual C++ runtime could not be installed: offline".to_string()]
    );
}

#[tokio::test]
async fn extracts_and_installs_directx_in_one_elevated_power_shell_script() {
    let t = T::new();
    t.set_elevated_code(|t, _| {
        t.add_file(d3dx());
        t.add_file(xinput());
        Some(0)
    });
    assert_eq!(
        ensure_runtimes(&[DIRECTX9], &t.deps()).await,
        Vec::<String>::new()
    );
    assert_eq!(t.downloads.lock().unwrap()[0].0, *DIRECTX_DOWNLOAD);
    let elevated = t.elevated.lock().unwrap().clone();
    assert_eq!(elevated.len(), 1);
    assert_eq!(elevated[0].file, "powershell.exe");
    assert!(elevated[0].args.contains(&"-File".to_string()));
    let redist = t.work_dir.join("directx_Jun2010_redist.exe");
    let extract = t.work_dir.join("directx");
    let script = elevated[0].script.clone().unwrap();
    assert_eq!(
        script,
        format!("\u{feff}{}", directx_script(&redist, &extract))
    );
    assert!(script.contains(&format!("'/Q /T:{}'", extract.display())));
    assert!(script.contains(&format!(
        "'{}' -ArgumentList '/silent'",
        extract.join("DXSETUP.exe").display()
    )));
    assert_eq!(t.read_work_dir(), Vec::<String>::new());
}

#[tokio::test]
async fn quotes_an_extract_folder_with_spaces_and_rejects_an_incomplete_directx_download() {
    let t = T::new();
    assert!(directx_script("C:\\a b\\dx.exe", "C:\\a b\\directx")
        .contains("-FilePath 'C:\\a b\\dx.exe' -ArgumentList '/Q /T:\"C:\\a b\\directx\"'"));
    *t.download_once.lock().unwrap() = Some(DownloadOnce::Short);
    assert_eq!(
        ensure_runtimes(&[DIRECTX9], &t.deps()).await,
        vec!["The DirectX 9 runtime download was incomplete (5 of 100275120 bytes).".to_string()]
    );
    assert_eq!(*t.elevated.lock().unwrap(), vec![]);
    assert_eq!(t.read_work_dir(), Vec::<String>::new());
}

#[tokio::test]
async fn reports_a_declined_directx_install() {
    let t = T::new();
    t.set_elevated_code(|_, _| Some(1223));
    assert!(ensure_runtimes(&[DIRECTX9], &t.deps()).await[0]
        .starts_with("DirectX 9 runtime install was declined; "));
}
