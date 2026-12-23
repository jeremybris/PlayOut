use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use regex::Regex;

use super::archive::{
    detect_archive, extract_archive, flatten_single_root, ArchiveKind, ExtractArchiveDeps,
    ExtractArchiveOptions, SevenZipFn, REMOVE_FOR_TESTS,
};
use super::types::{Runner, RunnerOptions, RunnerResult};
use crate::logger::Logger;
use crate::util::hash::crc32_update;

/// A stored (uncompressed) zip built in memory. Names are written exactly as given (backslashes included).
fn make_zip(files: &[(&str, &str)]) -> Vec<u8> {
    let mut locals: Vec<u8> = Vec::new();
    let mut centrals: Vec<u8> = Vec::new();
    let mut offset: u32 = 0;
    for (name, text) in files {
        let data = text.as_bytes();
        let name_buf = name.as_bytes();
        let crc = crc32_update(0, data);
        let mut local = [0u8; 30];
        local[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        local[4..6].copy_from_slice(&20u16.to_le_bytes());
        local[14..18].copy_from_slice(&crc.to_le_bytes());
        local[18..22].copy_from_slice(&(data.len() as u32).to_le_bytes());
        local[22..26].copy_from_slice(&(data.len() as u32).to_le_bytes());
        local[26..28].copy_from_slice(&(name_buf.len() as u16).to_le_bytes());
        locals.extend_from_slice(&local);
        locals.extend_from_slice(name_buf);
        locals.extend_from_slice(data);
        let mut central = [0u8; 46];
        central[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        central[4..6].copy_from_slice(&20u16.to_le_bytes());
        central[6..8].copy_from_slice(&20u16.to_le_bytes());
        central[16..20].copy_from_slice(&crc.to_le_bytes());
        central[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
        central[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
        central[28..30].copy_from_slice(&(name_buf.len() as u16).to_le_bytes());
        central[42..46].copy_from_slice(&offset.to_le_bytes());
        centrals.extend_from_slice(&central);
        centrals.extend_from_slice(name_buf);
        offset += 30 + name_buf.len() as u32 + data.len() as u32;
    }
    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd[8..10].copy_from_slice(&(files.len() as u16).to_le_bytes());
    eocd[10..12].copy_from_slice(&(files.len() as u16).to_le_bytes());
    eocd[12..16].copy_from_slice(&(centrals.len() as u32).to_le_bytes());
    eocd[16..20].copy_from_slice(&offset.to_le_bytes());
    let mut out = locals;
    out.extend_from_slice(&centrals);
    out.extend_from_slice(&eocd);
    out
}

/// A zip whose directory claims zip64 (0xffff entries).
fn zip64_claiming() -> Vec<u8> {
    let mut zip = make_zip(&[("a.txt", "a")]);
    let at = zip.len() - 22 + 10;
    zip[at..at + 2].copy_from_slice(&0xffffu16.to_le_bytes());
    zip
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunCall {
    file: String,
    args: Vec<String>,
}

type Effect = Arc<dyn Fn(&[String]) + Send + Sync>;

struct FakeResult {
    code: Option<i32>,
    effect: Option<Effect>,
}

fn code(code: i32) -> FakeResult {
    FakeResult {
        code: Some(code),
        effect: None,
    }
}

fn code_with(code: i32, effect: impl Fn(&[String]) + Send + Sync + 'static) -> FakeResult {
    FakeResult {
        code: Some(code),
        effect: Some(Arc::new(effect)),
    }
}

/// A Runner answering each call in turn (the last repeats); `effect` may write files like the real tool would.
fn fake_runner(results: Vec<FakeResult>) -> (Runner, Arc<Mutex<Vec<RunCall>>>) {
    let calls: Arc<Mutex<Vec<RunCall>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let results = Arc::new(results);
    let run: Runner = Arc::new(
        move |file: &str, args: &[String], _options: Option<RunnerOptions>| {
            let index = {
                let mut calls = recorded.lock().unwrap();
                calls.push(RunCall {
                    file: file.to_string(),
                    args: args.to_vec(),
                });
                calls.len() - 1
            };
            let results = results.clone();
            let args = args.to_vec();
            async move {
                // As the original: a runner with no results to give fails when it is called.
                let r = results
                    .get(index.min(results.len().saturating_sub(1)))
                    .ok_or_else(|| anyhow::anyhow!("no result for this call"))?;
                if let Some(effect) = &r.effect {
                    effect(&args);
                }
                Ok(RunnerResult {
                    code: r.code,
                    stdout: String::new(),
                    stderr: if r.code.is_some_and(|c| c != 0) {
                        "boom".to_string()
                    } else {
                        String::new()
                    },
                })
            }
            .boxed()
        },
    );
    (run, calls)
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    dest: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-archive-")
            .tempdir()
            .unwrap();
        let root = tmp.path().to_path_buf();
        let dest = root.join("out");
        Fixture {
            _tmp: tmp,
            root,
            dest,
        }
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, data).unwrap();
        path
    }
}

/// `fs.readdir`, sorted.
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

const SEVEN_Z_MAGIC: [u8; 8] = [0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0, 4];

fn no_seven_zip() -> SevenZipFn {
    Arc::new(|| async { Err(anyhow::anyhow!("7zr should not be needed")) }.boxed())
}

fn seven_zip_at(path: &'static str) -> SevenZipFn {
    Arc::new(move || async move { Ok(PathBuf::from(path)) }.boxed())
}

fn deps(seven_zip: SevenZipFn, run: Runner) -> ExtractArchiveDeps {
    ExtractArchiveDeps {
        seven_zip,
        run,
        log: Logger::silent(),
        remove_timeout_ms: None,
    }
}

#[tokio::test]
async fn detect_archive_recognises_zip_7z_sfx_and_unknown_by_content() {
    let f = Fixture::new();
    assert_eq!(
        detect_archive(f.write("a.bin", make_zip(&[("a", "a")])))
            .await
            .unwrap(),
        ArchiveKind::Zip
    );
    assert_eq!(
        detect_archive(f.write("e.bin", make_zip(&[])))
            .await
            .unwrap(),
        ArchiveKind::Zip
    );
    assert_eq!(
        detect_archive(f.write("b.zip", SEVEN_Z_MAGIC))
            .await
            .unwrap(),
        ArchiveKind::SevenZ
    );
    assert_eq!(
        detect_archive(f.write("c.7z", b"MZ\x90\x00"))
            .await
            .unwrap(),
        ArchiveKind::Sfx
    );
    assert_eq!(
        detect_archive(f.write("d.zip", "hello")).await.unwrap(),
        ArchiveKind::Unknown
    );
    assert_eq!(
        detect_archive(f.write("f.zip", "")).await.unwrap(),
        ArchiveKind::Unknown
    );
}

#[tokio::test]
async fn extract_archive_zip_extracts_and_removes_the_single_root_folder() {
    let f = Fixture::new();
    let zip = f.write(
        "scummvm.zip",
        make_zip(&[
            ("scummvm-2026.4.0-win32-x86_64/", ""),
            ("scummvm-2026.4.0-win32-x86_64/scummvm.exe", "exe"),
            ("scummvm-2026.4.0-win32-x86_64/doc/README.txt", "doc"),
        ]),
    );
    extract_archive(
        &zip,
        &f.dest,
        &deps(no_seven_zip(), fake_runner(vec![]).0),
        None,
    )
    .await
    .unwrap();
    assert_eq!(readdir(&f.dest), ["doc", "scummvm.exe"]);
    assert_eq!(
        std::fs::read_to_string(f.dest.join("doc").join("README.txt")).unwrap(),
        "doc"
    );
}

#[tokio::test]
async fn extract_archive_zip_handles_azahar_style_backslash_names_and_backslash_folder_entries() {
    let f = Fixture::new();
    let zip = f.write(
        "azahar.zip",
        make_zip(&[
            ("azahar-windows-msys2-2126.2\\", ""),
            ("azahar-windows-msys2-2126.2\\azahar.exe", "exe"),
            ("azahar-windows-msys2-2126.2\\plugins\\", ""),
            ("azahar-windows-msys2-2126.2\\plugins\\qwindows.dll", "dll"),
        ]),
    );
    extract_archive(
        &zip,
        &f.dest,
        &deps(no_seven_zip(), fake_runner(vec![]).0),
        None,
    )
    .await
    .unwrap();
    assert_eq!(readdir(&f.dest), ["azahar.exe", "plugins"]);
    assert_eq!(
        std::fs::read_to_string(f.dest.join("plugins").join("qwindows.dll")).unwrap(),
        "dll"
    );
}

#[tokio::test]
async fn extract_archive_zip_keeps_a_zip_with_several_top_level_entries_as_is() {
    let f = Fixture::new();
    let zip = f.write(
        "m.zip",
        make_zip(&[("mame.exe", "exe"), ("ini/mame.ini", "x")]),
    );
    extract_archive(
        &zip,
        &f.dest,
        &deps(no_seven_zip(), fake_runner(vec![]).0),
        None,
    )
    .await
    .unwrap();
    assert_eq!(readdir(&f.dest), ["ini", "mame.exe"]);
}

#[tokio::test]
async fn extract_archive_zip_falls_back_to_tar_exe_when_the_built_in_reader_cannot_read_it() {
    let f = Fixture::new();
    let file = f.write("big.zip", zip64_claiming());
    let dest = f.dest.clone();
    let (run, calls) = fake_runner(vec![code_with(0, move |_| {
        std::fs::write(dest.join("a.txt"), "a").unwrap();
    })]);
    extract_archive(&file, &f.dest, &deps(no_seven_zip(), run), None)
        .await
        .unwrap();
    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(Regex::new(r"(?i)System32[\\/]tar\.exe$")
        .unwrap()
        .is_match(&calls[0].file));
    assert_eq!(calls[0].args, ["-xf", &s(&file), "-C", &s(&f.dest)]);
    assert_eq!(readdir(&f.dest), ["a.txt"]);
}

#[tokio::test]
async fn extract_archive_zip_fails_naming_the_folder_without_running_tar_when_the_partial_output_cannot_be_cleared(
) {
    let f = Fixture::new();
    let file = f.write("big.zip", zip64_claiming());
    // A file in it held open: the removal retries for as long as it stays open (here, for ever).
    REMOVE_FOR_TESTS.with(|cell| {
        *cell.borrow_mut() = Some(Arc::new(|_path: PathBuf| {
            futures::future::pending().boxed()
        }));
    });
    let (run, calls) = fake_runner(vec![code(0)]);
    let result = extract_archive(
        &file,
        &f.dest,
        &ExtractArchiveDeps {
            seven_zip: no_seven_zip(),
            run,
            log: Logger::silent(),
            remove_timeout_ms: Some(50),
        },
        None,
    )
    .await;
    REMOVE_FOR_TESTS.with(|cell| *cell.borrow_mut() = None);
    let err = result.unwrap_err();
    assert!(err.to_string().contains(&s(&f.dest)), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn extract_archive_zip_reports_a_tar_failure() {
    let f = Fixture::new();
    let file = f.write("big.zip", zip64_claiming());
    let err = extract_archive(
        &file,
        &f.dest,
        &deps(no_seven_zip(), fake_runner(vec![code(1)]).0),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("tar exit 1"), "{err}");
}

#[tokio::test]
async fn extract_archive_7z_and_sfx_runs_7zr_x_with_the_output_folder_and_flattens() {
    let f = Fixture::new();
    let file = f.write("dolphin.7z", SEVEN_Z_MAGIC);
    let dest = f.dest.clone();
    let (run, calls) = fake_runner(vec![code_with(0, move |_| {
        std::fs::create_dir_all(dest.join("Dolphin-x64")).unwrap();
        std::fs::write(dest.join("Dolphin-x64").join("Dolphin.exe"), "exe").unwrap();
    })]);
    extract_archive(
        &file,
        &f.dest,
        &deps(seven_zip_at("C:\\tools\\7zr.exe"), run),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [RunCall {
            file: "C:\\tools\\7zr.exe".to_string(),
            args: vec![
                "x".to_string(),
                "-y".to_string(),
                "-bd".to_string(),
                format!("-o{}", s(&f.dest)),
                s(&file),
            ],
        }]
    );
    assert_eq!(readdir(&f.dest), ["Dolphin.exe"]);
}

#[tokio::test]
async fn extract_archive_7z_and_sfx_passes_flatten_levels_on_retroarch_cores_7z_keeps_cores() {
    let f = Fixture::new();
    let file = f.write("RetroArch_cores.7z", SEVEN_Z_MAGIC);
    let dest = f.dest.clone();
    let (run, _calls) = fake_runner(vec![code_with(0, move |_| {
        std::fs::create_dir_all(dest.join("RetroArch-Win64").join("cores")).unwrap();
        std::fs::write(
            dest.join("RetroArch-Win64")
                .join("cores")
                .join("a_libretro.dll"),
            "dll",
        )
        .unwrap();
    })]);
    extract_archive(
        &file,
        &f.dest,
        &deps(seven_zip_at("7zr.exe"), run),
        Some(ExtractArchiveOptions {
            flatten_levels: Some(1),
        }),
    )
    .await
    .unwrap();
    assert_eq!(readdir(&f.dest), ["cores"]);
}

#[tokio::test]
async fn extract_archive_7z_and_sfx_accepts_7_zip_warnings_exit_1_and_rejects_errors_exit_2() {
    let f = Fixture::new();
    let file = f.write("a.7z", SEVEN_Z_MAGIC);
    extract_archive(
        &file,
        &f.dest,
        &deps(seven_zip_at("7zr.exe"), fake_runner(vec![code(1)]).0),
        None,
    )
    .await
    .unwrap();
    let err = extract_archive(
        &file,
        &f.dest,
        &deps(seven_zip_at("7zr.exe"), fake_runner(vec![code(2)]).0),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("7-Zip exit 2"), "{err}");
}

#[tokio::test]
async fn extract_archive_7z_and_sfx_sfx_7zr_first() {
    let f = Fixture::new();
    let file = f.write("mame.exe", "MZ....");
    let (run, calls) = fake_runner(vec![code(0)]);
    extract_archive(&file, &f.dest, &deps(seven_zip_at("7zr.exe"), run), None)
        .await
        .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [RunCall {
            file: "7zr.exe".to_string(),
            args: vec![
                "x".to_string(),
                "-y".to_string(),
                "-bd".to_string(),
                format!("-o{}", s(&f.dest)),
                s(&file),
            ],
        }]
    );
}

#[tokio::test]
async fn extract_archive_7z_and_sfx_sfx_runs_the_self_extractor_when_7zr_fails() {
    let f = Fixture::new();
    let file = f.write("mame.exe", "MZ....");
    let dest = f.dest.clone();
    let (run, calls) = fake_runner(vec![
        code(2),
        code_with(0, move |_| {
            std::fs::write(dest.join("mame.exe"), "exe").unwrap();
        }),
    ]);
    extract_archive(&file, &f.dest, &deps(seven_zip_at("7zr.exe"), run), None)
        .await
        .unwrap();
    assert_eq!(
        calls.lock().unwrap()[1],
        RunCall {
            file: s(&file),
            args: vec![format!("-o{}", s(&f.dest)), "-y".to_string()],
        }
    );
    assert_eq!(readdir(&f.dest), ["mame.exe"]);
}

#[tokio::test]
async fn extract_archive_7z_and_sfx_sfx_runs_the_self_extractor_when_7zr_cannot_be_obtained() {
    let f = Fixture::new();
    let file = f.write("mame.exe", "MZ....");
    let (run, calls) = fake_runner(vec![code(0)]);
    extract_archive(&file, &f.dest, &deps(no_seven_zip(), run), None)
        .await
        .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [RunCall {
            file: s(&file),
            args: vec![format!("-o{}", s(&f.dest)), "-y".to_string()],
        }]
    );
}

#[tokio::test]
async fn extract_archive_7z_and_sfx_rejects_an_unknown_file() {
    let f = Fixture::new();
    let file = f.write("x.zip", "not an archive");
    let err = extract_archive(
        &file,
        &f.dest,
        &deps(no_seven_zip(), fake_runner(vec![]).0),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not a zip, 7z"), "{err}");
}

#[tokio::test]
async fn flatten_single_root_handles_a_child_named_like_the_root_folder() {
    let f = Fixture::new();
    let dest = &f.dest;
    std::fs::create_dir_all(dest.join("RPCS3").join("RPCS3")).unwrap();
    std::fs::write(dest.join("RPCS3").join("RPCS3").join("inner.txt"), "i").unwrap();
    std::fs::write(dest.join("RPCS3").join("rpcs3.exe"), "exe").unwrap();
    flatten_single_root(dest, None).await.unwrap();
    assert_eq!(readdir(dest), ["RPCS3", "rpcs3.exe"]);
    assert_eq!(
        std::fs::read_to_string(dest.join("RPCS3").join("inner.txt")).unwrap(),
        "i"
    );
}

#[tokio::test]
async fn flatten_single_root_stops_after_two_levels_and_leaves_a_single_file_alone() {
    let f = Fixture::new();
    let dest = &f.dest;
    std::fs::create_dir_all(dest.join("a").join("b").join("c")).unwrap();
    std::fs::write(dest.join("a").join("b").join("c").join("f.txt"), "f").unwrap();
    flatten_single_root(dest, None).await.unwrap();
    assert_eq!(readdir(dest), ["c"]);

    let single = f.root.join("single");
    std::fs::create_dir(&single).unwrap();
    std::fs::write(single.join("only.exe"), "x").unwrap();
    flatten_single_root(&single, None).await.unwrap();
    assert_eq!(readdir(&single), ["only.exe"]);
}

#[tokio::test]
async fn flatten_single_root_removes_only_one_level_when_asked_retroarch_cores_7z_keeps_its_cores_folder(
) {
    let f = Fixture::new();
    let dest = &f.dest;
    std::fs::create_dir_all(dest.join("RetroArch-Win64").join("cores")).unwrap();
    std::fs::write(
        dest.join("RetroArch-Win64")
            .join("cores")
            .join("snes9x_libretro.dll"),
        "dll",
    )
    .unwrap();
    flatten_single_root(dest, Some(1)).await.unwrap();
    assert_eq!(readdir(dest), ["cores"]);
    assert_eq!(readdir(&dest.join("cores")), ["snes9x_libretro.dll"]);
}
