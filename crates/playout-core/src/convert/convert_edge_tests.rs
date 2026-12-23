// Convert runs, edge cases
//
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use playout_shared::convert::{ConvertItemState, ConvertRequest, ConvertStatus};
use playout_shared::types::Game;

use super::convert_service::{
    create_convert_service, ConvertEnsure as Ensure, ConvertImageCache, ConvertLibrary,
    ConvertRun as Run, ConvertService, ConvertServiceDeps, MediaUrl, OnLine,
};
use super::converter_tool::ConverterInstall;
use crate::logger::Logger;

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-convert-edge-")
        .tempdir()
        .unwrap()
}

fn text_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn file_with(dir: &Path, name: &str, text: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    text_of(&path)
}

fn file(dir: &Path, name: &str) -> String {
    file_with(dir, name, "data")
}

/// `basename(path)`.
fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

/// `readdir(dir)`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The value after `flag` in the converter's arguments.
fn arg_after(args: &[String], flag: &str) -> String {
    let at = args.iter().position(|a| a == flag).map_or(0, |i| i + 1);
    args[at].clone()
}

/// A converter stand-in: `write` makes the result in -o, `verdict_for` is the line it prints.
struct Converter {
    run: Run,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

fn converter_with(
    write: impl Fn(&Path, &str, &str) + Send + Sync + 'static,
    verdict_for: impl Fn(&str, &str) -> String + Send + Sync + 'static,
) -> Converter {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let run: Run = {
        let calls = calls.clone();
        Arc::new(
            move |_exe: PathBuf, args: Vec<String>, on_line: OnLine, _signal: CancellationToken| {
                calls.lock().push(args.clone());
                let input = args[1].clone();
                let target = arg_after(&args, "--to");
                let out = arg_after(&args, "-o");
                let line = verdict_for(&input, &target);
                if line.starts_with("OK") {
                    write(Path::new(&out), &input, &target);
                }
                on_line(&line);
                let code = if line.starts_with("OK") { 0 } else { 1 };
                async move { anyhow::Ok(code) }.boxed()
            },
        )
    };
    Converter { run, calls }
}

fn converter(write: impl Fn(&Path, &str, &str) + Send + Sync + 'static) -> Converter {
    converter_with(write, |input, _target| {
        format!("OK   {}: done", basename(input))
    })
}

struct Library {
    games: Vec<Game>,
    rekeyed: Arc<Mutex<Vec<Vec<String>>>>,
}

impl ConvertLibrary for Library {
    fn games(&self) -> Vec<Game> {
        self.games.clone()
    }

    fn rekey_rom(
        &self,
        from_id: &str,
        external_id: &str,
        rom_path: &str,
        _media_url: Option<MediaUrl>,
    ) -> Option<String> {
        self.rekeyed.lock().push(vec![
            from_id.to_string(),
            external_id.to_string(),
            rom_path.to_string(),
        ]);
        Some("new".to_string())
    }
}

struct ImageCache;

#[async_trait]
impl ConvertImageCache for ImageCache {
    async fn move_game(&self, _from_id: &str, _to_id: &str) -> anyhow::Result<MediaUrl> {
        Ok(Arc::new(|url: &str| url.to_string()))
    }
}

/// The service once it is made: what a `run` stand-in calls back into (TS `t.service`).
type ServiceSlot = Arc<Mutex<Option<Arc<ConvertService>>>>;

struct Setup {
    service: Arc<ConvertService>,
    statuses: Arc<Mutex<Vec<ConvertStatus>>>,
    trashed: Arc<Mutex<Vec<String>>>,
    rekeyed: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Setup {
    /// The last status, once the run has ended.
    async fn finished(&self) -> ConvertStatus {
        for _ in 0..1000 {
            if let Some(last) = self.statuses.lock().last() {
                if !last.running {
                    return last.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the run did not end");
    }
}

#[derive(Default)]
struct SetupOptions {
    run: Option<Run>,
    games: Vec<Game>,
    ensure: Option<Ensure>,
    /// Filled with the service (for a `run` that stops it).
    slot: Option<ServiceSlot>,
}

fn setup(dir: &Path, options: SetupOptions) -> Setup {
    let statuses: Arc<Mutex<Vec<ConvertStatus>>> = Arc::new(Mutex::new(Vec::new()));
    let trashed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rekeyed: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let emulation = dir.join("Emulation");
    let ensure: Ensure = options.ensure.unwrap_or_else(|| {
        Arc::new(|| {
            async {
                anyhow::Ok(ConverterInstall {
                    version: "2.1.0".into(),
                    exe: "gfc.exe".into(),
                })
            }
            .boxed()
        })
    });
    let run = options
        .run
        .unwrap_or_else(|| converter(|_out, _input, _target| {}).run);
    let service = Arc::new(create_convert_service(ConvertServiceDeps {
        tool_root: dir.join("tool"),
        work_dir: dir.join("work"),
        emulation_dir: Arc::new(move || emulation.clone()),
        emulator_path: Arc::new(|_id: &str| async { None::<PathBuf> }.boxed()),
        library: Arc::new(Library {
            games: options.games,
            rekeyed: rekeyed.clone(),
        }),
        rom_extensions: Arc::new(|_system_id: &str| {
            Some(
                [".iso", ".chd", ".cue", ".ps3"]
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<String>>(),
            )
        }),
        image_cache: Arc::new(ImageCache),
        trash: {
            let trashed = trashed.clone();
            Arc::new(move |path: &Path| {
                trashed.lock().push(text_of(path));
                let path = path.to_path_buf();
                async move {
                    if path.is_dir() {
                        let _ = std::fs::remove_dir_all(&path);
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                    anyhow::Ok(())
                }
                .boxed()
            })
        },
        rescan_roms: Arc::new(|| async { anyhow::Ok(()) }.boxed()),
        emit: {
            let statuses = statuses.clone();
            Arc::new(move |status: ConvertStatus| statuses.lock().push(status))
        },
        xbox_helper: None,
        ps5_helper: None,
        log: Logger::silent(),
        run: Some(run),
        ensure: Some(ensure),
        unpack_ps4: None,
        run_helper: None,
    }));
    if let Some(slot) = options.slot {
        *slot.lock() = Some(service.clone());
    }
    Setup {
        service,
        statuses,
        trashed,
        rekeyed,
    }
}

fn setup_run(dir: &Path, converter: &Converter) -> Setup {
    setup(
        dir,
        SetupOptions {
            run: Some(converter.run.clone()),
            ..Default::default()
        },
    )
}

/// A converter's `write` that makes these files in -o.
fn made(names: &'static [&'static str]) -> impl Fn(&Path, &str, &str) + Send + Sync + 'static {
    move |out, _input, _target| {
        for n in names {
            std::fs::write(out.join(n), "x").unwrap();
        }
    }
}

fn request(platform_id: &str, pair_id: &str, reversed: bool, paths: Vec<String>) -> ConvertRequest {
    ConvertRequest {
        platform_id: platform_id.into(),
        pair_id: pair_id.into(),
        reversed,
        paths,
    }
}

/// The ROM game of the record tests (TS `{ .. } as unknown as Game`).
fn ps3_game(rom_path: &str) -> Game {
    serde_json::from_value(json!({
        "id": "rom:ps3:old",
        "source": "rom",
        "externalId": "ps3/Game.iso",
        "platformId": "ps3",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "romPath": rom_path,
        "launch": { "kind": "emulator", "systemId": "ps3", "romPath": rom_path },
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
    }))
    .expect("a valid game")
}

#[tokio::test]
async fn tries_the_next_target_when_the_converter_refuses_one_a_cd_with_audio_tracks_becomes_one_bin(
) {
    let tmp = temp();
    let dir = tmp.path();
    let chd = file(dir, "Game.chd");
    let r = converter_with(made(&["Game.cue", "Game.bin"]), |input, target| {
        if target == "cue" {
            format!(
                "FAIL {}: can't become 'cue' (it can become: cue_split, cue_single)",
                basename(input)
            )
        } else {
            format!("OK   {}: → Game.cue", basename(input))
        }
    });
    let t = setup_run(dir, &r);
    t.service
        .start(request("psx", "psx-cue-chd", true, vec![chd]))
        .await
        .unwrap();
    let done = t.finished().await;
    assert_eq!(
        r.calls
            .lock()
            .iter()
            .map(|c| arg_after(c, "--to"))
            .collect::<Vec<_>>(),
        vec!["cue", "cue_single"]
    );
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(text_of(&dir.join("Game.cue"))));
}

#[tokio::test]
async fn moves_a_result_the_converter_put_in_a_folder_of_its_own_up_next_to_the_original() {
    let tmp = temp();
    let dir = tmp.path();
    let ecm = file(dir, "Game.ecm");
    let r = converter(|out, _input, _target| {
        std::fs::create_dir(out.join("Game")).unwrap();
        std::fs::write(out.join("Game").join("Game.cue"), "x").unwrap();
        std::fs::write(out.join("Game").join("Game.bin"), "x").unwrap();
    });
    let t = setup_run(dir, &r);
    t.service
        .start(request("psx", "psx-cue-ecm", true, vec![ecm]))
        .await
        .unwrap();
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(text_of(&dir.join("Game.cue"))));
    assert_eq!(names(dir), vec!["Game.bin", "Game.cue"]);
}

#[tokio::test]
async fn keeps_the_original_of_a_result_the_converter_does_not_check() {
    let tmp = temp();
    let dir = tmp.path();
    let rvz = file(dir, "Game.rvz");
    let t = setup_run(dir, &converter(made(&["Game.iso"])));
    t.service
        .start(request("gc", "gc-iso-rvz", true, vec![rvz]))
        .await
        .unwrap();
    let done = t.finished().await;
    assert!(done.items[0]
        .detail
        .as_deref()
        .unwrap_or("")
        .contains("original kept"));
    assert_eq!(*t.trashed.lock(), Vec::<String>::new());
}

#[tokio::test]
async fn keeps_the_original_when_some_results_were_already_there() {
    let tmp = temp();
    let dir = tmp.path();
    let pbp = file(dir, "Multi.pbp");
    let t = setup_run(
        dir,
        &converter_with(made(&["Multi (Disc 1).chd"]), |input, _target| {
            format!("OK   {}: → 2 CHDs (1 already existed)", basename(input))
        }),
    );
    t.service
        .start(request("psx", "psx-chd-pbp", true, vec![pbp]))
        .await
        .unwrap();
    let done = t.finished().await;
    assert!(done.items[0]
        .detail
        .as_deref()
        .unwrap_or("")
        .contains("some results were already there"));
    assert_eq!(*t.trashed.lock(), Vec::<String>::new());
}

#[tokio::test]
async fn makes_a_playlist_that_named_a_converted_disc_name_its_result() {
    let tmp = temp();
    let dir = tmp.path();
    let cue = file_with(dir, "Game (Disc 1).cue", "FILE \"d1.bin\" BINARY");
    file(dir, "d1.bin");
    let m3u = file_with(
        dir,
        "Game.m3u",
        "Game (Disc 1).cue\r\nGame (Disc 2).cue\r\n",
    );
    let t = setup_run(dir, &converter(made(&["Game (Disc 1).chd"])));
    t.service
        .start(request("psx", "psx-cue-chd", false, vec![cue]))
        .await
        .unwrap();
    t.finished().await;
    assert_eq!(
        std::fs::read_to_string(&m3u).unwrap(),
        "Game (Disc 1).chd\r\nGame (Disc 2).cue\r\n"
    );
}

#[tokio::test]
async fn refuses_a_folder_that_holds_other_games_taking_away_what_was_made_of_them() {
    let tmp = temp();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("Games")).unwrap();
    let t = setup_run(
        dir,
        &converter_with(made(&["Inner.iso"]), |_input, _target| {
            "OK   Inner: → Inner.iso".to_string()
        }),
    );
    t.service
        .start(request(
            "ps3",
            "ps3-folder-iso",
            false,
            vec![text_of(&dir.join("Games"))],
        ))
        .await
        .unwrap();
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Failed);
    assert!(done.items[0]
        .detail
        .as_deref()
        .unwrap_or("")
        .contains("not one game"));
    assert_eq!(names(dir), vec!["Games"]);
    assert_eq!(*t.trashed.lock(), Vec::<String>::new());
}

#[tokio::test]
async fn removes_what_a_stopped_conversion_wrote() {
    let tmp = temp();
    let dir = tmp.path();
    let a = file(dir, "A.iso");
    let slot: ServiceSlot = Arc::new(Mutex::new(None));
    let run: Run = {
        let slot = slot.clone();
        Arc::new(
            move |_exe: PathBuf,
                  args: Vec<String>,
                  _on_line: OnLine,
                  _signal: CancellationToken| {
                let out = PathBuf::from(arg_after(&args, "-o"));
                let slot = slot.clone();
                async move {
                    std::fs::write(out.join("A.chd"), "half").unwrap();
                    let service = slot.lock().clone().unwrap();
                    // Not awaited (it would wait for this very run): the stop is asked for as it is called.
                    drop(service.stop());
                    anyhow::Ok(130)
                }
                .boxed()
            },
        )
    };
    let t = setup(
        dir,
        SetupOptions {
            run: Some(run),
            slot: Some(slot),
            ..Default::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-iso-chd", false, vec![a]))
        .await
        .unwrap();
    assert_eq!(t.finished().await.items[0].state, ConvertItemState::Stopped);
    assert_eq!(names(dir), vec!["A.iso"]);
}

#[tokio::test]
async fn stops_during_the_first_run_download_converting_nothing() {
    let tmp = temp();
    let dir = tmp.path();
    let a = file(dir, "A.iso");
    let finish = Arc::new(tokio::sync::Notify::new());
    let r = converter(made(&["A.chd"]));
    let ensure: Ensure = {
        let finish = finish.clone();
        Arc::new(move || {
            let finish = finish.clone();
            async move {
                finish.notified().await;
                anyhow::Ok(ConverterInstall {
                    version: "2.1.0".into(),
                    exe: "gfc.exe".into(),
                })
            }
            .boxed()
        })
    };
    let t = setup(
        dir,
        SetupOptions {
            run: Some(r.run.clone()),
            ensure: Some(ensure),
            ..Default::default()
        },
    );
    t.service
        .start(request("ps2", "ps2-iso-chd", false, vec![a]))
        .await
        .unwrap();
    drop(t.service.stop());
    finish.notify_one();
    assert_eq!(t.finished().await.items[0].state, ConvertItemState::Stopped);
    assert_eq!(*r.calls.lock(), Vec::<Vec<String>>::new());
}

#[tokio::test]
async fn refuses_a_second_start_made_while_the_first_is_still_being_checked() {
    let tmp = temp();
    let dir = tmp.path();
    let a = file(dir, "A.iso");
    let t = setup_run(dir, &converter(made(&["A.chd"])));
    let request = request("ps2", "ps2-iso-chd", false, vec![a]);
    // Polled in this order: the first start is being checked when the second one comes.
    let (first, second) = tokio::join!(
        t.service.start(request.clone()),
        t.service.start(request.clone())
    );
    let refusal = second.expect_err("the second start is refused");
    assert!(refusal.to_string().contains("already running"));
    first.unwrap();
    t.finished().await;
}

#[tokio::test]
async fn converts_a_games_packages_together_recycling_them_only_when_everything_was_made() {
    let tmp = temp();
    let dir = tmp.path();
    let base = file(dir, "Game.pkg");
    let update = file(dir, "Game-Update.pkg");
    let r = converter_with(
        |out, _input, _target| {
            std::fs::create_dir(out.join("BLUS00001")).unwrap();
        },
        |_input, _target| "OK   Game.pkg: → BLUS00001".to_string(),
    );
    let bios = dir.join("Emulation").join("bios").join("ps3");
    std::fs::create_dir_all(&bios).unwrap();
    std::fs::write(bios.join("pkg-key.txt"), "00112233445566778899aabbccddeeff").unwrap();
    let t = setup_run(dir, &r);
    t.service
        .start(request(
            "ps3",
            "ps3-pkg-folder",
            false,
            vec![base.clone(), update.clone()],
        ))
        .await
        .unwrap();
    let done = t.finished().await;
    let calls = r.calls.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0][..3].to_vec(),
        vec!["cli".to_string(), base.clone(), update.clone()]
    );
    assert_eq!(
        done.items.iter().map(|i| i.state).collect::<Vec<_>>(),
        vec![ConvertItemState::Done, ConvertItemState::Done]
    );
    assert_eq!(done.items[0].output, Some(text_of(&dir.join("BLUS00001"))));
    let mut trashed = t.trashed.lock().clone();
    trashed.sort();
    let mut expected = vec![base, update];
    expected.sort();
    assert_eq!(trashed, expected);
}

#[tokio::test]
async fn does_not_move_the_record_to_a_folder_the_rom_scan_will_not_know_as_a_game() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = file(dir, "Game.iso");
    let r = converter(|out, _input, _target| {
        std::fs::create_dir(out.join("Game")).unwrap();
    });
    let t = setup(
        dir,
        SetupOptions {
            games: vec![ps3_game(&iso)],
            run: Some(r.run.clone()),
            ..Default::default()
        },
    );
    t.service
        .start(request("ps3", "ps3-folder-iso", true, vec![iso]))
        .await
        .unwrap();
    assert_eq!(t.finished().await.items[0].state, ConvertItemState::Done);
    assert_eq!(*t.rekeyed.lock(), Vec::<Vec<String>>::new());
}

#[tokio::test]
async fn moves_the_record_onto_an_unpacked_ps3_disc_folder_ps3_game_which_the_rom_scan_lists_as_the_game(
) {
    let tmp = temp();
    let dir = tmp.path();
    let iso = file(dir, "Game.iso");
    let r = converter(|out, _input, _target| {
        std::fs::create_dir_all(out.join("Game").join("PS3_GAME").join("USRDIR")).unwrap();
        std::fs::write(out.join("Game").join("PS3_DISC.SFB"), "sfb").unwrap();
    });
    let t = setup(
        dir,
        SetupOptions {
            games: vec![ps3_game(&iso)],
            run: Some(r.run.clone()),
            ..Default::default()
        },
    );
    t.service
        .start(request("ps3", "ps3-folder-iso", true, vec![iso.clone()]))
        .await
        .unwrap();
    assert_eq!(t.finished().await.items[0].state, ConvertItemState::Done);
    let landing: Value = json!([[
        "rom:ps3:old",
        "ps3/Game",
        text_of(&Path::new(&iso).parent().unwrap().join("Game"))
    ]]);
    assert_eq!(json!(*t.rekeyed.lock()), landing);
}
