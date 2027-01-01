// Port of src/main/convert/convert-service.test.ts, and the fixture the other convert-service test files share
// (each of the original's files had a `setup` of its own; they differ in defaults only, which `Options` names).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::convert::{
    ConvertDirectionRequest, ConvertItem, ConvertItemState, ConvertNeed, ConvertRequest,
    ConvertStatus,
};
use playout_shared::types::Game;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::convert_service::{
    create_convert_service, parse_verdict, ConvertEnsure, ConvertImageCache, ConvertLibrary,
    ConvertRun, ConvertService, ConvertServiceDeps, ConvertUnpackPs4, MediaUrl, OnLine, Verdict,
};
use super::converter_tool::ConverterInstall;
use super::xbox_helper::HelperRun;
use crate::logger::Logger;

// ---------------------------------------------------------------------------------------------------------------
// The shared fixture
// ---------------------------------------------------------------------------------------------------------------

pub(super) type TrashFn =
    Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
pub(super) type RomExtensionsFn = Arc<dyn Fn(&str) -> Option<Vec<String>> + Send + Sync>;

/// A path as the text the service holds.
pub(super) fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `join(dir, ...parts)` as text.
pub(super) fn join(dir: impl AsRef<Path>, parts: &[&str]) -> String {
    let mut path = dir.as_ref().to_path_buf();
    for part in parts {
        path.push(part);
    }
    text(path)
}

pub(super) fn request(
    platform_id: &str,
    pair_id: &str,
    reversed: bool,
    paths: &[&str],
) -> ConvertRequest {
    ConvertRequest {
        platform_id: platform_id.to_string(),
        pair_id: pair_id.to_string(),
        reversed,
        paths: paths.iter().map(|p| p.to_string()).collect(),
    }
}

/// The names in a folder, sorted (`(await fs.readdir(dir)).sort()`).
pub(super) fn read_dir_sorted(dir: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("a readable folder")
        .map(|e| {
            e.expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// A whole game record as library.json holds it, with `overrides` laid over it (the original cast a partial object).
pub(super) fn game_of(overrides: Value) -> Game {
    let mut game = json!({
        "id": "g",
        "source": "rom",
        "externalId": "g",
        "platformId": "ps2",
        "title": "g",
        "sortTitle": "g",
        "installed": true,
        "launch": { "kind": "uri", "uri": "playout://test" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Value::Object(game), Value::Object(overrides)) = (&mut game, overrides) {
        for (key, value) in overrides {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

/// `vi.waitFor`: until `check` holds, or the time is up.
pub(super) async fn wait_for(what: &str, timeout: Duration, mut check: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !check() {
        assert!(started.elapsed() < timeout, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What a test's `setup` may change; everything else is the stand-in the original's fixtures used.
#[derive(Default)]
pub(super) struct Options {
    /// The converter; a stand-in that prints nothing and exits 0 when left out (its calls are counted in `runs`).
    pub run: Option<ConvertRun>,
    /// No stand-in converter at all: PlayOut's own runner starts the program `ensure` names.
    pub real_run: bool,
    /// The converter's download; a stand-in answering 2.1.0 / gfc.exe when left out (counted in `ensures`).
    pub ensure: Option<ConvertEnsure>,
    pub games: Vec<Game>,
    /// The Recycle Bin; when left out every path is noted in `trashed`, and removed when `trash_removes`.
    pub trash: Option<TrashFn>,
    pub trash_removes: bool,
    /// What the library's rekeyRom answers.
    pub rekey_result: Option<String>,
    /// `None`: no system is known.
    pub rom_extensions: Option<RomExtensionsFn>,
    pub unpack_ps4: Option<ConvertUnpackPs4>,
    pub run_helper: Option<HelperRun>,
    pub xbox_helper: Option<PathBuf>,
    pub ps5_helper: Option<PathBuf>,
}

struct FakeLibrary {
    games: Vec<Game>,
    rekeyed: Arc<Mutex<Vec<(String, String, String, bool)>>>,
    result: Option<String>,
}

impl ConvertLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.clone()
    }

    fn rekey_rom(
        &self,
        from_id: &str,
        external_id: &str,
        rom_path: &str,
        media_url: Option<MediaUrl>,
    ) -> Option<String> {
        self.rekeyed.lock().push((
            from_id.to_string(),
            external_id.to_string(),
            rom_path.to_string(),
            media_url.is_some(),
        ));
        self.result.clone()
    }
}

struct FakeImageCache;

#[async_trait::async_trait]
impl ConvertImageCache for FakeImageCache {
    async fn move_game(&self, _from_id: &str, _to_id: &str) -> anyhow::Result<MediaUrl> {
        Ok(Arc::new(|url: &str| url.to_string()))
    }
}

pub(super) struct Harness {
    pub service: ConvertService,
    pub statuses: Arc<Mutex<Vec<ConvertStatus>>>,
    /// Every path sent to the stand-in Recycle Bin, in order.
    pub trashed: Arc<Mutex<Vec<String>>>,
    /// rekeyRom's calls: from id, external id, ROM path, and whether a media URL map came with them.
    pub rekeyed: Arc<Mutex<Vec<(String, String, String, bool)>>>,
    pub rescans: Arc<AtomicUsize>,
    /// Calls of the stand-in `ensure`.
    pub ensures: Arc<AtomicUsize>,
    /// Calls of the stand-in `run`.
    pub runs: Arc<AtomicUsize>,
}

impl Harness {
    pub fn new(dir: &Path, options: Options) -> Harness {
        let statuses: Arc<Mutex<Vec<ConvertStatus>>> = Arc::default();
        let trashed: Arc<Mutex<Vec<String>>> = Arc::default();
        let rekeyed: Arc<Mutex<Vec<(String, String, String, bool)>>> = Arc::default();
        let rescans = Arc::new(AtomicUsize::new(0));
        let ensures = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));

        let run: ConvertRun = options.run.unwrap_or_else(|| {
            let runs = runs.clone();
            Arc::new(
                move |_exe: PathBuf,
                      _args: Vec<String>,
                      _on_line: OnLine,
                      _signal: CancellationToken| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    async { anyhow::Ok(0_i32) }.boxed()
                },
            )
        });
        let ensure: ConvertEnsure = options.ensure.unwrap_or_else(|| {
            let ensures = ensures.clone();
            Arc::new(move || {
                ensures.fetch_add(1, Ordering::SeqCst);
                async {
                    anyhow::Ok(ConverterInstall {
                        version: "2.1.0".to_string(),
                        exe: PathBuf::from("gfc.exe"),
                    })
                }
                .boxed()
            })
        });
        let trash: TrashFn = options.trash.unwrap_or_else(|| {
            let trashed = trashed.clone();
            let removes = options.trash_removes;
            Arc::new(move |path: &Path| {
                trashed.lock().push(text(path));
                let path = path.to_path_buf();
                async move {
                    if removes {
                        if path.is_dir() {
                            let _ = tokio::fs::remove_dir_all(&path).await;
                        } else {
                            let _ = tokio::fs::remove_file(&path).await;
                        }
                    }
                    anyhow::Ok(())
                }
                .boxed()
            })
        });
        let rom_extensions: RomExtensionsFn = options
            .rom_extensions
            .unwrap_or_else(|| Arc::new(|_: &str| None));
        let emulation_dir = dir.join("Emulation");
        let deps = ConvertServiceDeps {
            tool_root: dir.join("tool"),
            work_dir: dir.join("work"),
            emulation_dir: Arc::new(move || emulation_dir.clone()),
            emulator_path: Arc::new(|_: &str| async { None::<PathBuf> }.boxed()),
            library: Arc::new(FakeLibrary {
                games: options.games,
                rekeyed: rekeyed.clone(),
                result: options.rekey_result,
            }),
            rom_extensions,
            image_cache: Arc::new(FakeImageCache),
            trash,
            rescan_roms: {
                let rescans = rescans.clone();
                Arc::new(move || {
                    rescans.fetch_add(1, Ordering::SeqCst);
                    async { anyhow::Ok(()) }.boxed()
                })
            },
            emit: {
                let statuses = statuses.clone();
                Arc::new(move |status: ConvertStatus| statuses.lock().push(status))
            },
            log: Logger::silent(),
            run: if options.real_run { None } else { Some(run) },
            ensure: Some(ensure),
            unpack_ps4: options.unpack_ps4,
            xbox_helper: options.xbox_helper,
            run_helper: options.run_helper,
            ps5_helper: options.ps5_helper,
        };
        Harness {
            service: create_convert_service(deps),
            statuses,
            trashed,
            rekeyed,
            rescans,
            ensures,
            runs,
        }
    }

    /// The last status told.
    pub fn last(&self) -> Option<ConvertStatus> {
        self.statuses.lock().last().cloned()
    }

    /// The status once the run has ended.
    pub async fn finished(&self) -> ConvertStatus {
        self.finished_within(Duration::from_secs(60)).await
    }

    pub async fn finished_within(&self, timeout: Duration) -> ConvertStatus {
        wait_for("the run to end", timeout, || {
            self.last().is_some_and(|s| !s.running)
        })
        .await;
        self.last().expect("a status")
    }
}

/// A stand-in for a helper process, as the tests write one: it gets the arguments, a way to print a line and the stop
/// signal, and answers its exit code.
pub(super) fn helper_run(
    behave: impl Fn(Vec<String>, OnLine, CancellationToken) -> BoxFuture<'static, i32>
        + Send
        + Sync
        + 'static,
) -> HelperRun {
    Arc::new(
        move |_exe: PathBuf, args: Vec<String>, on_line: OnLine, signal: CancellationToken| {
            let ran = behave(args, on_line, signal);
            async move { anyhow::Ok(ran.await) }.boxed()
        },
    )
}

// ---------------------------------------------------------------------------------------------------------------
// convert-service.test.ts
// ---------------------------------------------------------------------------------------------------------------

fn ext_of(target: &str) -> String {
    match target {
        "chd" => ".chd".to_string(),
        "cue" => ".cue".to_string(),
        "iso" => ".iso".to_string(),
        "pkg" => ".pkg".to_string(),
        other => format!(".{other}"),
    }
}

struct FakeConverter {
    run: ConvertRun,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> &'a str {
    let at = args.iter().position(|a| a == flag).expect("the flag");
    &args[at + 1]
}

/// A stand-in converter: writes `<stem><ext>` (a .cue with its .bin) into -o and prints the converter's verdict.
fn fake_converter(
    verdict: impl Fn(&str, &str) -> &'static str + Send + Sync + 'static,
) -> FakeConverter {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let verdict = Arc::new(verdict);
    let run: ConvertRun = {
        let calls = calls.clone();
        Arc::new(
            move |_exe: PathBuf, args: Vec<String>, on_line: OnLine, _signal: CancellationToken| {
                calls.lock().push(args.clone());
                let verdict = verdict.clone();
                async move {
                    let input = args[1].clone();
                    let target = arg_after(&args, "--to").to_string();
                    let out = PathBuf::from(arg_after(&args, "-o"));
                    let name = Path::new(&input)
                        .file_name()
                        .expect("a name")
                        .to_string_lossy()
                        .into_owned();
                    let word = verdict(&input, &target);
                    on_line(&format!("[1/1] {name}"));
                    if word == "OK" {
                        let stem = Path::new(&input)
                            .file_stem()
                            .expect("a stem")
                            .to_string_lossy()
                            .into_owned();
                        tokio::fs::write(out.join(format!("{stem}{}", ext_of(&target))), "made")
                            .await?;
                        if target == "cue" {
                            tokio::fs::write(out.join(format!("{stem}.bin")), "made").await?;
                        }
                        on_line(&format!("OK   {name}: 1.2 MB → 300 KB (25%) · 0s"));
                        return anyhow::Ok(0_i32);
                    }
                    on_line(&if word == "FAIL" {
                        format!("FAIL {name}: Failed damaged image")
                    } else {
                        format!("SKIP {name}: Skipped (exists)")
                    });
                    Ok::<i32, anyhow::Error>(if word == "FAIL" { 1 } else { 0 })
                }
                .boxed()
            },
        )
    };
    FakeConverter { run, calls }
}

fn ok_converter() -> FakeConverter {
    fake_converter(|_, _| "OK")
}

fn rom_game(path: &str) -> Game {
    let name = Path::new(path)
        .file_name()
        .expect("a name")
        .to_string_lossy()
        .into_owned();
    game_of(json!({
        "id": "rom:ps2:old",
        "source": "rom",
        "externalId": format!("ps2/{name}"),
        "platformId": "ps2",
        "title": "Game",
        "romPath": path
    }))
}

#[derive(Default)]
struct SetupOptions {
    run: Option<ConvertRun>,
    games: Vec<Game>,
    trash: Option<TrashFn>,
    ensure: Option<ConvertEnsure>,
}

fn setup(dir: &Path, options: SetupOptions) -> Harness {
    Harness::new(
        dir,
        Options {
            run: Some(options.run.unwrap_or_else(|| ok_converter().run)),
            ensure: Some(options.ensure.unwrap_or_else(|| {
                Arc::new(|| {
                    async {
                        anyhow::Ok(ConverterInstall {
                            version: "2.1.1".to_string(),
                            exe: PathBuf::from("gfc.exe"),
                        })
                    }
                    .boxed()
                })
            })),
            games: options.games,
            trash: options.trash,
            trash_removes: true,
            rekey_result: Some("rom:ps2:new".to_string()),
            rom_extensions: Some(Arc::new(|_: &str| {
                Some(vec![
                    ".iso".to_string(),
                    ".chd".to_string(),
                    ".cue".to_string(),
                ])
            })),
            ..Options::default()
        },
    )
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-convert-")
        .tempdir()
        .expect("a temporary folder")
}

async fn file(dir: &Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    tokio::fs::write(&path, content)
        .await
        .expect("a written file");
    text(path)
}

// --- parseVerdict ---

#[test]
fn reads_the_converters_verdict_on_a_named_input() {
    assert_eq!(
        parse_verdict("OK   Game.iso: 1.2 MB → 326 B (0%) · 0s", "Game.iso"),
        Some(Verdict {
            state: ConvertItemState::Done,
            detail: "1.2 MB → 326 B (0%) · 0s".to_string(),
        })
    );
    assert_eq!(
        parse_verdict(
            "FAIL Game.iso: Failed (setup needed) needs a key",
            "Game.iso"
        )
        .map(|v| v.state),
        Some(ConvertItemState::Failed)
    );
    assert_eq!(
        parse_verdict("SKIP Game.iso: Skipped", "Game.iso").map(|v| v.state),
        Some(ConvertItemState::Skipped)
    );
    assert_eq!(parse_verdict("OK   Other.iso: done", "Game.iso"), None);
    assert_eq!(parse_verdict("[1/1] Game.iso", "Game.iso"), None);
}

// --- Convert runs ---

#[tokio::test]
async fn converts_next_to_the_original_recycles_it_with_its_files_moves_its_library_record_and_rescans(
) {
    let tmp = temp_dir();
    let dir = tmp.path();
    let cue = file(dir, "Game.cue", "FILE \"Game.bin\" BINARY").await;
    let bin = file(dir, "Game.bin", "data").await;
    let converter = ok_converter();
    let t = setup(
        dir,
        SetupOptions {
            run: Some(converter.run.clone()),
            games: vec![rom_game(&cue)],
            ..SetupOptions::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-cue-chd", false, &[&cue]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(
        done.items,
        vec![ConvertItem {
            path: cue.clone(),
            state: ConvertItemState::Done,
            detail: Some("1.2 MB → 300 KB (25%) · 0s".to_string()),
            output: Some(join(dir, &["Game.chd"])),
            progress: None,
        }]
    );
    let first = converter.calls.lock()[0].clone();
    for arg in [
        "cli",
        cue.as_str(),
        "--to",
        "chd",
        "-o",
        text(dir).as_str(),
        "--flat",
        "--no-m3u",
    ] {
        assert!(first.iter().any(|a| a == arg), "{arg} in {first:?}");
    }
    assert_eq!(*t.trashed.lock(), vec![cue.clone(), bin]);
    let rekeyed: Vec<(String, String, String)> = t
        .rekeyed
        .lock()
        .iter()
        .map(|(from, external, path, _)| (from.clone(), external.clone(), path.clone()))
        .collect();
    assert_eq!(
        rekeyed,
        vec![(
            "rom:ps2:old".to_string(),
            "ps2/Game.chd".to_string(),
            join(dir, &["Game.chd"]),
        )]
    );
    assert_eq!(t.rescans.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn updates_a_converter_older_than_2_1_1_at_the_next_run_even_after_the_tab_read_the_old_one()
{
    let tmp = temp_dir();
    let dir = tmp.path();
    // A 2.1.0 the user downloaded earlier: the Convert tab's status reads it first.
    let old = dir.join("tool").join("2.1.0");
    tokio::fs::create_dir_all(&old).await.unwrap();
    tokio::fs::write(old.join("Game Format Converter.exe"), "")
        .await
        .unwrap();
    tokio::fs::write(
        dir.join("tool").join("playout-converter.json"),
        json!({ "version": "2.1.0", "dir": "2.1.0" }).to_string(),
    )
    .await
    .unwrap();
    let exes: Arc<Mutex<Vec<String>>> = Arc::default();
    let fake = ok_converter();
    let run: ConvertRun = {
        let exes = exes.clone();
        let inner = fake.run.clone();
        Arc::new(
            move |exe: PathBuf, args: Vec<String>, on_line: OnLine, signal: CancellationToken| {
                exes.lock().push(text(&exe));
                inner(exe, args, on_line, signal)
            },
        )
    };
    let ensured = Arc::new(AtomicUsize::new(0));
    let ensure: ConvertEnsure = {
        let ensured = ensured.clone();
        Arc::new(move || {
            ensured.fetch_add(1, Ordering::SeqCst);
            async {
                anyhow::Ok(ConverterInstall {
                    version: "2.1.1".to_string(),
                    exe: PathBuf::from("new.exe"),
                })
            }
            .boxed()
        })
    };
    let t = setup(
        dir,
        SetupOptions {
            run: Some(run),
            ensure: Some(ensure),
            ..SetupOptions::default()
        },
    );
    assert_eq!(
        t.service.status().await.tool.map(|tool| tool.version),
        Some("2.1.0".to_string())
    );
    let rom = file(dir, "Mario.z64", "data").await;
    t.service
        .start(request("n64", "n64-z64-v64", false, &[&rom]))
        .await
        .expect("a started run");
    t.finished().await;
    assert_eq!(ensured.load(Ordering::SeqCst), 1);
    assert_eq!(*exes.lock(), vec!["new.exe".to_string()]);
    let first = fake.calls.lock()[0].clone();
    assert_eq!(arg_after(&first, "--to"), "n64_v64");
}

#[tokio::test]
async fn runs_a_two_step_direction_through_a_temporary_file_leaving_only_the_result() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = file(dir, "Game.iso", "data").await;
    let converter = ok_converter();
    let t = setup(
        dir,
        SetupOptions {
            run: Some(converter.run.clone()),
            ..SetupOptions::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-iso-bin", false, &[&iso]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    let calls = converter.calls.lock().clone();
    let targets: Vec<&str> = calls.iter().map(|c| arg_after(c, "--to")).collect();
    assert_eq!(targets, vec!["chd", "cue"]);
    assert!(arg_after(&calls[0], "-o").contains(&join(dir, &["work"])));
    assert!(calls[1][1].ends_with("Game.chd"));
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(join(dir, &["Game.cue"])));
    assert_eq!(read_dir_sorted(dir), vec!["Game.bin", "Game.cue", "work"]);
    assert_eq!(read_dir_sorted(dir.join("work")), Vec::<String>::new());
}

#[tokio::test]
async fn keeps_the_original_when_the_converter_fails_or_skips_the_file() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let a = file(dir, "A.iso", "data").await;
    let b = file(dir, "B.iso", "data").await;
    let t = setup(
        dir,
        SetupOptions {
            run: Some(
                fake_converter(|input, _| {
                    if input.ends_with("A.iso") {
                        "FAIL"
                    } else {
                        "SKIP"
                    }
                })
                .run,
            ),
            ..SetupOptions::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-iso-chd", false, &[&a, &b]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    let told: Vec<(ConvertItemState, Option<String>)> = done
        .items
        .iter()
        .map(|i| (i.state, i.detail.clone()))
        .collect();
    assert_eq!(
        told,
        vec![
            (
                ConvertItemState::Failed,
                Some("Failed damaged image".to_string())
            ),
            (
                ConvertItemState::Skipped,
                Some("Skipped (exists)".to_string())
            ),
        ]
    );
    assert!(t.trashed.lock().is_empty());
    assert_eq!(t.rescans.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn keeps_the_library_record_where_it_is_when_the_original_could_not_be_recycled() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = file(dir, "Game.iso", "data").await;
    let t = setup(
        dir,
        SetupOptions {
            games: vec![rom_game(&iso)],
            trash: Some(Arc::new(|_: &Path| {
                async { Err::<(), anyhow::Error>(anyhow::anyhow!("in use")) }.boxed()
            })),
            ..SetupOptions::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-iso-chd", false, &[&iso]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert!(done.items[0]
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("kept: Game.iso")));
    assert!(t.rekeyed.lock().is_empty());
}

#[tokio::test]
async fn refuses_files_of_the_wrong_format_and_a_direction_missing_what_it_needs_naming_where_it_goes(
) {
    let tmp = temp_dir();
    let dir = tmp.path();
    let chd = file(dir, "Game.chd", "data").await;
    let t = setup(dir, SetupOptions::default());
    let refused = t
        .service
        .start(request("ps2", "ps2-iso-chd", false, &[&chd]))
        .await
        .expect_err("a refusal");
    assert!(refused.to_string().contains("not a ISO file"), "{refused}");
    let pkg = file(dir, "Game.pkg", "data").await;
    let blocked = t
        .service
        .start(request("ps3", "ps3-pkg-folder", false, &[&pkg]))
        .await
        .expect_err("a refusal");
    assert!(
        blocked
            .to_string()
            .contains(&join(dir, &["Emulation", "bios", "ps3", "pkg-key.txt"])),
        "{blocked}"
    );
    let missing = t
        .service
        .check(&ConvertDirectionRequest {
            platform_id: "ps3".to_string(),
            pair_id: "ps3-pkg-folder".to_string(),
            reversed: false,
        })
        .await
        .expect("the direction's needs");
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].need, ConvertNeed::Ps3Unpack);
    assert!(missing[0].blocking);
}

#[tokio::test]
async fn stops_between_files_leaving_the_rest_as_they_were() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let a = file(dir, "A.iso", "data").await;
    let b = file(dir, "B.iso", "data").await;
    let inner = ok_converter();
    let service: Arc<OnceLock<ConvertService>> = Arc::default();
    let run: ConvertRun = {
        let service = service.clone();
        let inner = inner.run.clone();
        Arc::new(
            move |exe: PathBuf, args: Vec<String>, on_line: OnLine, signal: CancellationToken| {
                let service = service.clone();
                let ran = inner(exe, args, on_line, signal);
                async move {
                    let code = ran.await?;
                    // The stop is asked for as stop() is called; nobody waits for it here.
                    drop(service.get().expect("the service").stop());
                    Ok::<i32, anyhow::Error>(code)
                }
                .boxed()
            },
        )
    };
    let t = setup(
        dir,
        SetupOptions {
            run: Some(run),
            ..SetupOptions::default()
        },
    );
    let _ = service.set(t.service.clone());
    t.service
        .start(request("ps2", "ps2-iso-chd", false, &[&a, &b]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    let states: Vec<ConvertItemState> = done.items.iter().map(|i| i.state).collect();
    assert_eq!(
        states,
        vec![ConvertItemState::Stopped, ConvertItemState::Stopped]
    );
    assert!(t.trashed.lock().is_empty());
}

#[tokio::test]
async fn never_runs_two_at_once() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let a = file(dir, "A.iso", "data").await;
    let release = Arc::new(tokio::sync::Notify::new());
    let reached = Arc::new(AtomicUsize::new(0));
    let run: ConvertRun = {
        let release = release.clone();
        let reached = reached.clone();
        Arc::new(
            move |exe: PathBuf, args: Vec<String>, on_line: OnLine, signal: CancellationToken| {
                let release = release.clone();
                reached.fetch_add(1, Ordering::SeqCst);
                async move {
                    release.notified().await;
                    (ok_converter().run)(exe, args, on_line, signal).await
                }
                .boxed()
            },
        )
    };
    let t = setup(
        dir,
        SetupOptions {
            run: Some(run),
            ..SetupOptions::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-iso-chd", false, &[&a]))
        .await
        .expect("a started run");
    let second = t
        .service
        .start(request("ps2", "ps2-iso-chd", false, &[&a]))
        .await
        .expect_err("a refusal");
    assert!(second.to_string().contains("already running"), "{second}");
    wait_for("the converter to be asked", Duration::from_secs(10), || {
        reached.load(Ordering::SeqCst) > 0
    })
    .await;
    // notify_one keeps its permit for a converter that has not started waiting yet.
    release.notify_one();
    t.finished().await;
}

// --- Rust only: what the original's language gave it ---

#[test]
fn a_line_with_a_lone_carriage_return_is_no_verdict() {
    assert_eq!(parse_verdict("OK   Game.iso: 50%\r100%", "Game.iso"), None);
}

#[tokio::test]
async fn the_status_start_answers_already_shows_the_run_under_way() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let a = file(dir, "A.iso", "data").await;
    // No converter yet: it is being downloaded when start() answers.
    let t = setup(
        dir,
        SetupOptions {
            ensure: Some(Arc::new(|| {
                async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    anyhow::Ok(ConverterInstall {
                        version: "2.1.1".to_string(),
                        exe: PathBuf::from("gfc.exe"),
                    })
                }
                .boxed()
            })),
            ..SetupOptions::default()
        },
    );
    let started = t
        .service
        .start(request("ps2", "ps2-iso-chd", false, &[&a]))
        .await
        .expect("a started run");
    assert!(started.running);
    assert_eq!(started.downloading.map(|d| d.fraction), Some(None));
    t.finished().await;
}

/// Node reads a Windows exit code as an unsigned number.
#[cfg(windows)]
#[tokio::test]
async fn a_crashed_converters_exit_code_is_told_as_node_reads_it() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let a = file(dir, "A.iso", "data").await;
    let run: ConvertRun = Arc::new(
        |_exe: PathBuf, _args: Vec<String>, _on_line: OnLine, _signal: CancellationToken| {
            // 0xC0000005, an access violation.
            async { anyhow::Ok(-1_073_741_819_i32) }.boxed()
        },
    );
    let t = setup(
        dir,
        SetupOptions {
            run: Some(run),
            ..SetupOptions::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-iso-chd", false, &[&a]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Failed);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("the converter stopped (exit code 3221225477)")
    );
}

/// Node's `join` normalizes: a path given with forward slashes gets its result with backslashes only, which is what
/// the Xbox helper names in its done line.
#[cfg(windows)]
#[tokio::test]
async fn a_path_with_forward_slashes_gets_a_normalized_result() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let helper = file(dir, "PlayOutXbox.exe", "helper").await;
    let iso = file(dir, "Game.iso", "data").await.replace('\\', "/");
    let out = join(dir, &["Game.xiso.iso"]);
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let t = Harness::new(
        dir,
        Options {
            trash_removes: true,
            xbox_helper: Some(PathBuf::from(helper)),
            run_helper: Some(helper_run({
                let calls = calls.clone();
                let out = out.clone();
                move |args, on_line, _signal| {
                    calls.lock().push(args);
                    let out = out.clone();
                    async move {
                        tokio::fs::write(&out, "made").await.unwrap();
                        on_line(&json!({ "type": "done", "output": out }).to_string());
                        0
                    }
                    .boxed()
                }
            })),
            ..Options::default()
        },
    );
    t.service
        .start(request("xbox", "xbox-iso-xiso", false, &[&iso]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(
        *calls.lock(),
        vec![vec!["trim".to_string(), iso.clone(), out.clone()]]
    );
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(out));
}

#[tokio::test]
async fn a_ps3_disc_becomes_a_chd_only_once_it_is_decrypted() {
    use crate::emulation::ps3_installed_tests::iso_with_program;
    for (program, state) in [
        (b"\x91\x02\x7a\x5e".as_slice(), ConvertItemState::Failed),
        (b"SCE\0".as_slice(), ConvertItemState::Done),
    ] {
        let tmp = tempfile::tempdir().expect("temp dir");
        let iso = join(tmp.path(), &["Game.iso"]);
        std::fs::write(&iso, iso_with_program(program)).expect("write");
        let fake = ok_converter();
        let h = Harness::new(
            tmp.path(),
            Options {
                run: Some(fake.run),
                ..Default::default()
            },
        );
        h.service
            .start(request("ps3", "ps3-iso-chd", false, &[&iso]))
            .await
            .expect("started");
        let status = h.finished().await;
        assert_eq!(status.items[0].state, state);
        let done = state == ConvertItemState::Done;
        // Refused: the disc stays, and no converter ran.
        assert_eq!(h.trashed.lock().len(), usize::from(done));
        assert_eq!(fake.calls.lock().len(), usize::from(done));
        if !done {
            let detail = status.items[0].detail.clone().unwrap_or_default();
            assert!(detail.contains("encrypted"), "{detail}");
        }
    }
}

#[tokio::test]
async fn keeps_the_original_in_rpcs3s_hard_drive() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let game = tmp.path().join("dev_hdd0").join("game").join("NPUA80088");
    std::fs::create_dir_all(game.join("USRDIR")).expect("mkdir");
    let iso = join(&game, &["Extra.iso"]);
    std::fs::write(&iso, "x").expect("write");
    let h = Harness::new(
        tmp.path(),
        Options {
            run: Some(ok_converter().run),
            ..Default::default()
        },
    );
    h.service
        .start(request("ps3", "ps3-iso-chd", false, &[&iso]))
        .await
        .expect("started");
    let status = h.finished().await;
    assert_eq!(status.items[0].state, ConvertItemState::Done);
    assert!(h.trashed.lock().is_empty());
}
