use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use flate2::write::DeflateEncoder;
use flate2::Compression;
use futures::FutureExt;
use indexmap::IndexMap;

use super::bios::{sync_bios_with, BiosContext, SetIni};
use super::ini::{IniStyle, SetIniValuesOptions};
use super::types::{Runner, RunnerOptions, RunnerResult};
use crate::logger::Logger;

/// A minimal zip writer for tests: deflated entries.
fn make_zip(files: &[(&str, &str)]) -> Vec<u8> {
    let mut locals: Vec<u8> = Vec::new();
    let mut centrals: Vec<u8> = Vec::new();
    let mut offset: u32 = 0;
    for (name, text) in files {
        let name_buf = name.as_bytes();
        let raw = text.as_bytes();
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(raw).unwrap();
        let data = encoder.finish().unwrap();
        let mut local = [0u8; 30];
        local[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        local[4..6].copy_from_slice(&20u16.to_le_bytes());
        local[8..10].copy_from_slice(&8u16.to_le_bytes());
        local[18..22].copy_from_slice(&(data.len() as u32).to_le_bytes());
        local[22..26].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        local[26..28].copy_from_slice(&(name_buf.len() as u16).to_le_bytes());
        let mut central = [0u8; 46];
        central[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        central[4..6].copy_from_slice(&20u16.to_le_bytes());
        central[6..8].copy_from_slice(&20u16.to_le_bytes());
        central[10..12].copy_from_slice(&8u16.to_le_bytes());
        central[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
        central[24..28].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        central[28..30].copy_from_slice(&(name_buf.len() as u16).to_le_bytes());
        central[42..46].copy_from_slice(&offset.to_le_bytes());
        locals.extend_from_slice(&local);
        locals.extend_from_slice(name_buf);
        locals.extend_from_slice(&data);
        centrals.extend_from_slice(&central);
        centrals.extend_from_slice(name_buf);
        offset += 30 + name_buf.len() as u32 + data.len() as u32;
    }
    let mut end = [0u8; 22];
    end[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    end[8..10].copy_from_slice(&(files.len() as u16).to_le_bytes());
    end[10..12].copy_from_slice(&(files.len() as u16).to_le_bytes());
    end[12..16].copy_from_slice(&(centrals.len() as u32).to_le_bytes());
    end[16..20].copy_from_slice(&offset.to_le_bytes());
    let mut out = locals;
    out.extend_from_slice(&centrals);
    out.extend_from_slice(&end);
    out
}

fn put(path: &Path, content: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn readdir(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// One call of the runner: file, args, options.
type RunCall = (String, Vec<String>, Option<RunnerOptions>);

/// One call of the INI writer: file, section, values, options.
type IniCall = (
    PathBuf,
    String,
    IndexMap<String, String>,
    SetIniValuesOptions,
);

type RunBody = Arc<dyn Fn(&str, &[String], Option<&RunnerOptions>) -> RunnerResult + Send + Sync>;

fn result(code: i32, stderr: &str) -> RunnerResult {
    RunnerResult {
        code: Some(code),
        stdout: String::new(),
        stderr: stderr.to_string(),
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    emus: Arc<Mutex<HashMap<String, PathBuf>>>,
    run_calls: Arc<Mutex<Vec<RunCall>>>,
    ini_calls: Arc<Mutex<Vec<IniCall>>>,
    /// Errors the INI writer answers with, one per call (then it succeeds).
    ini_failures: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-bios-")
            .tempdir()
            .unwrap();
        let root = tmp.path().to_path_buf();
        let data = root.join("data");
        std::fs::create_dir_all(data.join("bios")).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            data,
            emus: Arc::new(Mutex::new(HashMap::new())),
            run_calls: Arc::new(Mutex::new(Vec::new())),
            ini_calls: Arc::new(Mutex::new(Vec::new())),
            ini_failures: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn emu(&self, id: &str, folder: &str) -> PathBuf {
        let dir = self.root.join(folder);
        self.emus
            .lock()
            .unwrap()
            .insert(id.to_string(), dir.clone());
        dir
    }

    /// The context, with a runner that records its calls and answers with `body`.
    fn context_with(&self, body: RunBody) -> BiosContext {
        let emus = self.emus.clone();
        let calls = self.run_calls.clone();
        let run: Runner = Arc::new(
            move |file: &str, args: &[String], options: Option<RunnerOptions>| {
                let answer = body(file, args, options.as_ref());
                calls
                    .lock()
                    .unwrap()
                    .push((file.to_string(), args.to_vec(), options));
                async move { Ok(answer) }.boxed()
            },
        );
        BiosContext {
            emu_dir_of: Arc::new(move |id: &str| emus.lock().unwrap().get(id).cloned()),
            data_dir: self.data.clone(),
            run,
            log: Logger::silent(),
        }
    }

    fn context(&self) -> BiosContext {
        self.context_with(Arc::new(
            |_: &str, _: &[String], _: Option<&RunnerOptions>| result(0, ""),
        ))
    }

    /// The mocked `set_ini_values`.
    fn set_ini(&self) -> SetIni {
        let calls = self.ini_calls.clone();
        let failures = self.ini_failures.clone();
        Arc::new(
            move |file: PathBuf,
                  section: String,
                  values: IndexMap<String, String>,
                  options: SetIniValuesOptions| {
                calls.lock().unwrap().push((file, section, values, options));
                let failure = {
                    let mut failures = failures.lock().unwrap();
                    if failures.is_empty() {
                        None
                    } else {
                        Some(failures.remove(0))
                    }
                };
                async move {
                    match failure {
                        Some(message) => Err(anyhow::anyhow!(message)),
                        None => Ok(()),
                    }
                }
                .boxed()
            },
        )
    }

    async fn sync(&self, ctx: &BiosContext) -> Vec<String> {
        sync_bios_with(ctx, &self.set_ini()).await
    }
}

#[tokio::test]
async fn sync_bios_does_nothing_and_reports_nothing_when_no_emulator_or_bios_file_is_there() {
    let f = Fixture::new();
    assert_eq!(f.sync(&f.context()).await, Vec::<String>::new());
    f.emu("RPCS3", "RPCS3");
    f.emu("RYUJINX", "Ryujinx");
    f.emu("DOLPHIN", "Dolphin");
    f.emu("MGBA", "mGBA");
    assert_eq!(f.sync(&f.context()).await, Vec::<String>::new());
    assert!(f.run_calls.lock().unwrap().is_empty());
    assert!(f.ini_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sync_bios_rpcs3_installs_the_firmware_headless_and_verifies_vsh_self() {
    let f = Fixture::new();
    let rpcs3 = f.emu("RPCS3", "RPCS3");
    let pup = f.data.join("bios").join("ps3").join("PS3UPDAT.PUP");
    put(&pup, "x");
    let ctx = f.context_with(Arc::new(
        |_file: &str, _args: &[String], options: Option<&RunnerOptions>| {
            let cwd = options.unwrap().cwd.clone().unwrap();
            put(
                &cwd.join("dev_flash")
                    .join("vsh")
                    .join("module")
                    .join("vsh.self"),
                "x",
            );
            result(0, "")
        },
    ));
    assert_eq!(f.sync(&ctx).await, Vec::<String>::new());
    {
        let calls = f.run_calls.lock().unwrap();
        let (file, args, options) = &calls[0];
        assert_eq!(file, &s(&rpcs3.join("rpcs3.exe")));
        assert_eq!(args, &["--headless", "--installfw", &s(&pup)]);
        let options = options.as_ref().unwrap();
        assert_eq!(options.cwd.as_deref(), Some(rpcs3.as_path()));
        assert_eq!(options.timeout_ms, Some(600_000));
    }
    // Installed: not run again.
    assert_eq!(f.sync(&ctx).await, Vec::<String>::new());
    assert_eq!(f.run_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sync_bios_rpcs3_prefers_bios_ps3updat_pup_and_reports_a_failed_install() {
    let f = Fixture::new();
    f.emu("RPCS3", "RPCS3");
    put(&f.data.join("bios").join("PS3UPDAT.PUP"), "x");
    put(&f.data.join("bios").join("ps3").join("PS3UPDAT.PUP"), "x");
    let ctx = f.context_with(Arc::new(
        |_: &str, _: &[String], _: Option<&RunnerOptions>| result(1, "bad"),
    ));
    let expected = format!(
        "RPCS3: the PS3 firmware could not be installed from {}.",
        s(&Path::new("bios").join("PS3UPDAT.PUP"))
    );
    assert_eq!(f.sync(&ctx).await, [expected]);
    assert_eq!(
        f.run_calls.lock().unwrap()[0].1[2],
        s(&f.data.join("bios").join("PS3UPDAT.PUP"))
    );
}

fn ryujinx(f: &Fixture) -> (PathBuf, PathBuf) {
    let emu = f.emu("RYUJINX", "Ryujinx");
    let system = emu.join("portable").join("system");
    let registered = emu
        .join("portable")
        .join("bis")
        .join("system")
        .join("Contents")
        .join("registered");
    (system, registered)
}

#[tokio::test]
async fn sync_bios_ryujinx_copies_the_keys_from_the_first_folder_with_prod_keys_only_when_different(
) {
    let f = Fixture::new();
    let (system, _registered) = ryujinx(&f);
    let bios = f.data.join("bios");
    put(&bios.join("prod.keys"), "root");
    put(&bios.join("switch").join("prod.keys"), "prod");
    put(&bios.join("switch").join("title.keys"), "title");
    assert_eq!(f.sync(&f.context()).await, Vec::<String>::new());
    assert_eq!(read(&system.join("prod.keys")).as_deref(), Some("prod"));
    assert_eq!(read(&system.join("title.keys")).as_deref(), Some("title"));

    // 2020-01-01T00:00:00Z
    let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_800);
    std::fs::File::options()
        .write(true)
        .open(system.join("prod.keys"))
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    f.sync(&f.context()).await;
    assert_eq!(
        std::fs::metadata(system.join("prod.keys"))
            .unwrap()
            .modified()
            .unwrap(),
        stamp
    );

    put(&bios.join("switch").join("prod.keys"), "prod2");
    f.sync(&f.context()).await;
    assert_eq!(read(&system.join("prod.keys")).as_deref(), Some("prod2"));
}

#[tokio::test]
async fn sync_bios_ryujinx_installs_loose_nca_firmware_as_registered_id_nca_00() {
    let f = Fixture::new();
    let (_system, registered) = ryujinx(&f);
    let fw = f.data.join("bios").join("switch").join("firmware");
    put(&fw.join("aaa111.nca"), "A");
    put(&fw.join("bbb222.cnmt.nca"), "B");
    put(&fw.join("readme.txt"), "ignored");
    assert_eq!(f.sync(&f.context()).await, Vec::<String>::new());
    assert_eq!(
        read(&registered.join("aaa111.nca").join("00")).as_deref(),
        Some("A")
    );
    assert_eq!(
        read(&registered.join("bbb222.nca").join("00")).as_deref(),
        Some("B")
    );
    assert_eq!(readdir(&registered), ["aaa111.nca", "bbb222.nca"]);
    assert!(!PathBuf::from(format!("{}.playout-tmp", s(&registered))).exists());
}

#[tokio::test]
async fn sync_bios_ryujinx_installs_firmware_from_a_zip_of_nca_files_when_the_folder_has_no_loose_ones(
) {
    let f = Fixture::new();
    let (_system, registered) = ryujinx(&f);
    let fw = f.data.join("bios").join("ryujinx").join("firmware");
    put(
        &fw.join("Firmware 19.0.1.zip"),
        make_zip(&[
            ("Firmware/ccc333.nca", "C"),
            ("Firmware/ddd444.cnmt.nca", "D"),
            ("notes.txt", "n"),
        ]),
    );
    assert_eq!(f.sync(&f.context()).await, Vec::<String>::new());
    assert_eq!(
        read(&registered.join("ccc333.nca").join("00")).as_deref(),
        Some("C")
    );
    assert_eq!(
        read(&registered.join("ddd444.nca").join("00")).as_deref(),
        Some("D")
    );
}

#[tokio::test]
async fn sync_bios_ryujinx_replaces_an_empty_registered_folder_but_never_touches_a_non_empty_one() {
    let f = Fixture::new();
    let (_system, registered) = ryujinx(&f);
    let fw = f.data.join("bios").join("switch").join("firmware");
    put(&fw.join("aaa111.nca"), "A");
    std::fs::create_dir_all(&registered).unwrap();
    f.sync(&f.context()).await;
    assert_eq!(
        read(&registered.join("aaa111.nca").join("00")).as_deref(),
        Some("A")
    );

    std::fs::remove_dir_all(&registered).unwrap();
    put(&registered.join("existing.nca").join("00"), "E");
    f.sync(&f.context()).await;
    assert_eq!(readdir(&registered), ["existing.nca"]);
}

#[tokio::test]
async fn sync_bios_ryujinx_reports_a_firmware_folder_that_cannot_be_installed_and_cleans_up_the_staging_folder(
) {
    let f = Fixture::new();
    let (_system, _registered) = ryujinx(&f);
    let emu = f.root.join("Ryujinx");
    let fw = f.data.join("bios").join("switch").join("firmware");
    put(&fw.join("aaa111.nca"), "A");
    // A file where Contents should be: the staging folder cannot be made.
    put(
        &emu.join("portable")
            .join("bis")
            .join("system")
            .join("Contents"),
        "blocker",
    );
    let expected = format!(
        "Ryujinx: the Switch firmware could not be installed from {}.",
        s(&Path::new("bios").join("switch").join("firmware"))
    );
    assert_eq!(f.sync(&f.context()).await, [expected]);
}

#[tokio::test]
async fn sync_bios_copies_the_dolphin_ipl_per_region_when_missing() {
    let f = Fixture::new();
    let dolphin = f.emu("DOLPHIN", "Dolphin");
    let gc = f.data.join("bios").join("GC");
    put(&gc.join("USA").join("IPL.bin"), "usa");
    put(&gc.join("EUR").join("IPL.bin"), "eur");
    let user_gc = dolphin.join("User").join("GC");
    put(&user_gc.join("EUR").join("IPL.bin"), "mine");
    assert_eq!(f.sync(&f.context()).await, Vec::<String>::new());
    assert_eq!(
        read(&user_gc.join("USA").join("IPL.bin")).as_deref(),
        Some("usa")
    );
    assert_eq!(
        read(&user_gc.join("EUR").join("IPL.bin")).as_deref(),
        Some("mine")
    );
    assert_eq!(read(&user_gc.join("JAP").join("IPL.bin")), None);
}

#[tokio::test]
async fn sync_bios_sets_the_mgba_bios_keys_for_the_files_that_exist() {
    let f = Fixture::new();
    let mgba = f.emu("MGBA", "mGBA");
    let bios = f.data.join("bios");
    put(&bios.join("gba_bios.bin"), "x");
    put(&bios.join("gbc_bios.bin"), "x");
    assert_eq!(f.sync(&f.context()).await, Vec::<String>::new());
    let calls = f.ini_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let (file, section, values, options) = &calls[0];
    assert_eq!(file, &mgba.join("config.ini"));
    assert_eq!(section, "ports.qt");
    let expected: IndexMap<String, String> = IndexMap::from([
        ("gba.bios".to_string(), s(&bios.join("gba_bios.bin"))),
        ("gbc.bios".to_string(), s(&bios.join("gbc_bios.bin"))),
    ]);
    assert_eq!(values, &expected);
    assert!(options.style == Some(IniStyle::Tight));
    assert!(options.encoding.is_none());
}

#[tokio::test]
async fn sync_bios_keeps_going_when_one_emulator_fails() {
    let f = Fixture::new();
    f.emu("MGBA", "mGBA");
    let dolphin = f.emu("DOLPHIN", "Dolphin");
    put(&f.data.join("bios").join("gba_bios.bin"), "x");
    put(
        &f.data.join("bios").join("GC").join("JAP").join("IPL.bin"),
        "jap",
    );
    f.ini_failures.lock().unwrap().push("locked".to_string());
    assert_eq!(
        f.sync(&f.context()).await,
        ["mGBA: the BIOS paths could not be written to config.ini."]
    );
    assert_eq!(
        read(&dolphin.join("User").join("GC").join("JAP").join("IPL.bin")).as_deref(),
        Some("jap")
    );
}
