// Port of src/main/convert/convert-service.xbox.test.ts.
//
// Temporary files only: a fake helper process for the routing, and the real helper only on synthetic images it makes
// itself from a made-up game folder.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::convert::{
    convert_pair, ConvertBuiltIn, ConvertItem, ConvertItemState, ConvertNoteId, XboxCommand,
};
use playout_shared::types::Game;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::convert_service_tests::{
    game_of, helper_run, join, read_dir_sorted, request, text, wait_for, Harness, Options,
};
use super::xbox_helper::{
    helper_output, parse_helper_line, xbox_image_info, HelperLine, HelperRun, XboxImageAnswer,
};

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-convert-xbox-")
        .tempdir()
        .expect("a temporary folder")
}

/// `basename(path)`.
fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

fn game(platform_id: &str, rom_path: &str) -> Game {
    let name = basename(rom_path);
    game_of(json!({
        "id": format!("rom:{platform_id}:{name}"),
        "source": "rom",
        "externalId": name,
        "platformId": platform_id,
        "title": name,
        "installed": true,
        "romPath": rom_path
    }))
}

/// What a test changes of the service's dependencies (the original's `over`).
#[derive(Default)]
struct Over {
    run_helper: Option<HelperRun>,
    xbox_helper: Option<PathBuf>,
}

struct Setup {
    t: Harness,
    exe: String,
}

fn setup(dir: &Path, over: Over, games: Vec<Game>) -> Setup {
    let exe = dir.join("helper").join("PlayOutXbox.exe");
    let t = Harness::new(
        dir,
        Options {
            games,
            trash_removes: true,
            rekey_result: Some("moved".to_string()),
            rom_extensions: Some(Arc::new(|id: &str| {
                let exts: &[&str] = if id == "xbox360" {
                    &[".iso", ".zar", ".xex"]
                } else {
                    &[".iso", ".xbe"]
                };
                Some(exts.iter().map(|e| e.to_string()).collect())
            })),
            xbox_helper: Some(over.xbox_helper.unwrap_or_else(|| exe.clone())),
            run_helper: over.run_helper,
            ..Options::default()
        },
    );
    Setup { t, exe: text(exe) }
}

/// Prints one object as a line of the helper's output.
type Print = Arc<dyn Fn(Value) + Send + Sync>;

struct FakeHelper {
    run_helper: HelperRun,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

/// A stand-in helper: writes its partial, then its result, printing progress and done as the real one does.
fn fake_helper(
    behave: impl Fn(Vec<String>, Print, CancellationToken) -> BoxFuture<'static, i32>
        + Send
        + Sync
        + 'static,
) -> FakeHelper {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let run_helper = helper_run({
        let calls = calls.clone();
        move |args, on_line, signal| {
            calls.lock().push(args.clone());
            let print: Print = Arc::new(move |value: Value| on_line(&value.to_string()));
            behave(args, print, signal)
        }
    });
    FakeHelper { run_helper, calls }
}

async fn put(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> String {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.unwrap();
    }
    tokio::fs::write(path, data).await.unwrap();
    text(path)
}

/// `out.replace(/(\.[^.\\/]+)$/, '.playout-partial$1')`.
fn partial_of(out: &str) -> String {
    match out.rfind('.') {
        Some(at) if at + 1 < out.len() && !out[at + 1..].contains(['\\', '/']) => {
            format!("{}.playout-partial{}", &out[..at], &out[at..])
        }
        _ => out.to_string(),
    }
}

fn rekeyed(t: &Harness) -> Vec<(String, String, String, bool)> {
    t.rekeyed.lock().clone()
}

fn was_trashed(t: &Harness, path: &str) -> bool {
    t.trashed.lock().iter().any(|p| p == path)
}

// --- Xbox and Xbox 360 directions run on the Xbox helper ---

#[test]
fn routes_every_xbox_xbox_360_direction_to_a_helper_command_with_no_converter() {
    let expected: [(&str, &str, &str, Option<&str>); 8] = [
        ("xbox", "xbox-iso-xiso", "trim", None),
        ("xbox", "xbox-iso-folder", "extract", Some("pack")),
        ("xbox", "xbox-iso-chd", "chd", Some("toiso")),
        ("xbox360", "x360-iso-xiso", "trim", None),
        ("xbox360", "x360-iso-zar", "zar", Some("toiso")),
        ("xbox360", "x360-iso-folder", "extract", Some("pack")),
        ("xbox360", "x360-folder-zar", "zar", Some("extract")),
        ("xbox360", "x360-iso-chd", "chd", Some("toiso")),
    ];
    for (platform, id, forward, backward) in expected {
        let pair = convert_pair(platform, id).expect("the pair");
        assert_eq!(pair.forward.built_in, Some(ConvertBuiltIn::Xbox), "{id}");
        assert_eq!(pair.forward.steps, vec![forward.to_string()], "{id}");
        assert_eq!(pair.forward.unverified, None, "{id}");
        match backward {
            Some(backward) => {
                let back = pair.backward.as_ref().expect("a way back");
                assert_eq!(back.built_in, Some(ConvertBuiltIn::Xbox), "{id}");
                assert_eq!(back.steps, vec![backward.to_string()], "{id}");
            }
            None => assert!(pair.backward.is_none(), "{id}"),
        }
    }
    assert_eq!(
        convert_pair("xbox360", "x360-iso-xiso")
            .expect("the pair")
            .forward
            .note,
        Some(ConvertNoteId::X360Xiso)
    );
}

#[test]
fn names_results_after_the_original_next_to_it() {
    let d = Path::new("D:").join("Roms").join("xbox360");
    assert_eq!(
        helper_output(XboxCommand::Trim, d.join("Halo 3.iso"), None),
        d.join("Halo 3.xiso.iso")
    );
    assert_eq!(
        helper_output(XboxCommand::Trim, d.join("Halo 3.xiso.iso"), None),
        d.join("Halo 3 (trimmed).xiso.iso")
    );
    assert_eq!(
        helper_output(XboxCommand::Extract, d.join("Halo 3.xiso.iso"), None),
        d.join("Halo 3")
    );
    assert_eq!(
        helper_output(XboxCommand::Pack, d.join("Halo v1.0"), None),
        d.join("Halo v1.0.iso")
    );
    assert_eq!(
        helper_output(XboxCommand::Zar, d.join("Halo v1.0"), Some(true)),
        d.join("Halo v1.0.zar")
    );
    assert_eq!(
        helper_output(XboxCommand::Zar, d.join("Halo.iso"), None),
        d.join("Halo.zar")
    );
    assert_eq!(
        helper_output(XboxCommand::Chd, d.join("Halo.iso"), None),
        d.join("Halo.chd")
    );
    assert_eq!(
        helper_output(XboxCommand::Toiso, d.join("Halo.chd"), None),
        d.join("Halo.iso")
    );
    assert_eq!(
        parse_helper_line(r#"{"type":"progress","phase":"trim","percent":5}"#),
        Some(HelperLine::Progress {
            phase: "trim".to_string(),
            percent: 5.0,
            stage: None,
            stages: None,
            overall: None,
        })
    );
    assert_eq!(
        parse_helper_line("   at XISOSharp.XisoReader.Rewrite()"),
        None
    );
    assert_eq!(parse_helper_line(r#"{"type":"other"}"#), None);
}

#[tokio::test]
async fn trims_a_360_dump_verified_result_original_to_the_recycle_bin_the_library_record_moves() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "full dump").await;
    let out = join(dir, &["roms", "Game.xiso.iso"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal| {
            let out = out.clone();
            async move {
                print(json!({ "type": "progress", "phase": "trim", "percent": 50 }));
                put(partial_of(&out), "half").await;
                tokio::fs::rename(partial_of(&out), &out).await.unwrap();
                print(json!({ "type": "progress", "phase": "verify", "percent": 100 }));
                print(json!({ "type": "done", "output": out, "inputBytes": 9, "outputBytes": 4 }));
                0
            }
            .boxed()
        }
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        vec![game("xbox360", &iso)],
    );
    put(&s.exe, "helper").await;
    s.t.service
        .start(request("xbox360", "x360-iso-xiso", false, &[&iso]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(
        *helper.calls.lock(),
        vec![vec!["trim".to_string(), iso.clone(), out.clone()]]
    );
    assert_eq!(
        done.items,
        vec![ConvertItem {
            path: iso.clone(),
            state: ConvertItemState::Done,
            detail: Some("→ Game.xiso.iso (verified)".to_string()),
            output: Some(out.clone()),
            progress: None,
        }]
    );
    assert!(was_trashed(&s.t, &iso));
    assert!(rekeyed(&s.t).contains(&(
        "rom:xbox360:Game.iso".to_string(),
        "Game.xiso.iso".to_string(),
        out.clone(),
        true,
    )));
    assert_eq!(s.t.ensures.load(Ordering::SeqCst), 0);
    assert_eq!(s.t.runs.load(Ordering::SeqCst), 0);
    assert_eq!(s.t.rescans.load(Ordering::SeqCst), 1);
    // Progress was shown while it ran (work 80 %, verify 20 %).
    assert!(s
        .t
        .statuses
        .lock()
        .iter()
        .any(|status| status.items.first().and_then(|i| i.progress) == Some(0.4)));
}

#[tokio::test]
async fn an_image_that_is_already_trimmed_is_skipped_and_kept() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "x").await;
    let helper = fake_helper(|_args, print, _signal| {
        async move {
            print(json!({ "type": "done", "skipped": "already optimized", "platform": "xbox" }));
            0
        }
        .boxed()
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        Vec::new(),
    );
    put(&s.exe, "x").await;
    s.t.service
        .start(request("xbox", "xbox-iso-xiso", false, &[&iso]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Skipped);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("already a trimmed XISO")
    );
    assert!(s.t.trashed.lock().is_empty());
}

#[tokio::test]
async fn a_failed_check_keeps_the_original_says_why_and_removes_the_partial_result() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "x").await;
    let out = join(dir, &["roms", "Game.chd"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal| {
            let out = out.clone();
            async move {
                put(partial_of(&out), "half").await;
                put(format!("{out}.playout-partial-source.iso"), "temp").await;
                print(json!({
                    "type": "error",
                    "message": "the CHD failed verification: Decompression failed"
                }));
                1
            }
            .boxed()
        }
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        Vec::new(),
    );
    put(&s.exe, "x").await;
    s.t.service
        .start(request("xbox", "xbox-iso-chd", false, &[&iso]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Failed);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("the CHD failed verification: Decompression failed")
    );
    assert!(s.t.trashed.lock().is_empty());
    assert_eq!(read_dir_sorted(dir.join("roms")), vec!["Game.iso"]);
}

#[tokio::test]
async fn exit_0_without_a_result_it_names_is_not_a_success() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "x").await;
    let other = join(dir, &["roms", "Else.zar"]);
    let helper = fake_helper(move |_args, print, _signal| {
        let other = other.clone();
        async move {
            print(json!({ "type": "done", "output": other }));
            0
        }
        .boxed()
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        Vec::new(),
    );
    put(&s.exe, "x").await;
    s.t.service
        .start(request("xbox360", "x360-iso-zar", false, &[&iso]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Failed);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("the Xbox helper reported success but its result was not found")
    );
    assert!(s.t.trashed.lock().is_empty());
}

#[tokio::test]
async fn an_extracted_360_game_folder_the_original_goes_and_the_record_moves_onto_its_default_xex()
{
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "image").await;
    let out = join(dir, &["roms", "Game"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal| {
            let out = out.clone();
            async move {
                let partial = PathBuf::from(format!("{out}.playout-partial"));
                tokio::fs::create_dir_all(&partial).await.unwrap();
                put(partial.join("default.xex"), "xex").await;
                put(partial.join("media").join("other.xex"), "xex").await;
                tokio::fs::rename(&partial, &out).await.unwrap();
                print(json!({ "type": "done", "output": out }));
                0
            }
            .boxed()
        }
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        vec![game("xbox360", &iso)],
    );
    put(&s.exe, "helper").await;
    s.t.service
        .start(request("xbox360", "x360-iso-folder", false, &[&iso]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(out.clone()));
    assert!(was_trashed(&s.t, &iso));
    assert!(rekeyed(&s.t).contains(&(
        "rom:xbox360:Game.iso".to_string(),
        "Game/default.xex".to_string(),
        join(&out, &["default.xex"]),
        true,
    )));
}

#[tokio::test]
async fn a_folder_game_packed_back_to_an_iso_the_folder_goes_and_the_record_moves_onto_the_iso_beside_it(
) {
    let tmp = temp_dir();
    let dir = tmp.path();
    let folder_path = join(dir, &["roms", "xbox360", "Racing", "Game"]);
    let xex = put(Path::new(&folder_path).join("default.xex"), "xex").await;
    put(Path::new(&folder_path).join("data.bin"), "data").await;
    let out = join(dir, &["roms", "xbox360", "Racing", "Game.iso"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal| {
            let out = out.clone();
            async move {
                put(partial_of(&out), "iso").await;
                tokio::fs::rename(partial_of(&out), &out).await.unwrap();
                print(json!({ "type": "done", "output": out }));
                0
            }
            .boxed()
        }
    });
    let record = game_of(json!({
        "id": "rom:xbox360:folder",
        "source": "rom",
        "externalId": "xbox360/Racing/Game/default.xex",
        "platformId": "xbox360",
        "title": basename(&xex),
        "installed": true,
        "romPath": xex,
        "extra": { "gameFolder": folder_path }
    }));
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        vec![record],
    );
    put(&s.exe, "helper").await;
    s.t.service
        .start(request("xbox360", "x360-iso-folder", true, &[&folder_path]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(out.clone()));
    assert!(was_trashed(&s.t, &folder_path));
    assert!(rekeyed(&s.t).contains(&(
        "rom:xbox360:folder".to_string(),
        "xbox360/Racing/Game.iso".to_string(),
        out.clone(),
        true,
    )));
}

#[tokio::test]
async fn a_result_the_system_does_not_play_the_original_still_goes_to_the_recycle_bin_the_record_stays(
) {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "image").await;
    let out = join(dir, &["roms", "Game.chd"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal| {
            let out = out.clone();
            async move {
                put(partial_of(&out), "chd").await;
                tokio::fs::rename(partial_of(&out), &out).await.unwrap();
                print(json!({ "type": "done", "output": out }));
                0
            }
            .boxed()
        }
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        vec![game("xbox360", &iso)],
    );
    put(&s.exe, "helper").await;
    s.t.service
        .start(request("xbox360", "x360-iso-chd", false, &[&iso]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(out.clone()));
    assert!(was_trashed(&s.t, &iso));
    assert!(rekeyed(&s.t).is_empty());
}

#[tokio::test]
async fn stop_kills_the_helper_and_removes_what_it_wrote_the_original_stays() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "x").await;
    let out = join(dir, &["roms", "Game"]);
    let partial = PathBuf::from(format!("{out}.playout-partial"));
    let helper = fake_helper({
        let partial = partial.clone();
        move |_args, print, signal| {
            let partial = partial.clone();
            async move {
                tokio::fs::create_dir_all(&partial).await.unwrap();
                put(partial.join("default.xex"), "x").await;
                print(json!({ "type": "progress", "phase": "extract", "percent": 10 }));
                signal.cancelled().await;
                3
            }
            .boxed()
        }
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        Vec::new(),
    );
    put(&s.exe, "x").await;
    s.t.service
        .start(request("xbox360", "x360-iso-folder", false, &[&iso]))
        .await
        .expect("a started run");
    wait_for("the helper to be run", Duration::from_secs(10), || {
        helper.calls.lock().len() == 1
    })
    .await;
    wait_for("the partial folder", Duration::from_secs(10), || {
        partial.exists()
    })
    .await;
    drop(s.t.service.stop());
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Stopped);
    assert_eq!(read_dir_sorted(dir.join("roms")), vec!["Game.iso"]);
    assert!(s.t.trashed.lock().is_empty());
}

#[tokio::test]
async fn a_result_already_there_is_left_alone_and_a_missing_helper_is_said() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = put(dir.join("roms").join("Game.iso"), "x").await;
    put(dir.join("roms").join("Game.zar"), "mine").await;
    let helper = fake_helper(|_args, _print, _signal| async { 0 }.boxed());
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        Vec::new(),
    );
    put(&s.exe, "x").await;
    s.t.service
        .start(request("xbox360", "x360-iso-zar", false, &[&iso]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Skipped);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("already converted: Game.zar is there")
    );
    assert!(helper.calls.lock().is_empty());

    let missing = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            xbox_helper: Some(dir.join("none.exe")),
        },
        Vec::new(),
    );
    missing
        .t
        .service
        .start(request("xbox", "xbox-iso-xiso", false, &[&iso]))
        .await
        .expect("a started run");
    let said = missing.t.finished().await;
    assert!(
        said.items[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("Xbox helper is missing")),
        "{:?}",
        said.items[0].detail
    );
    assert!(helper.calls.lock().is_empty());
}

#[tokio::test]
async fn a_folder_goes_to_zar_under_the_folders_own_name() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let folder = join(dir, &["roms", "Game v1.0"]);
    put(Path::new(&folder).join("default.xex"), "x").await;
    let out = join(dir, &["roms", "Game v1.0.zar"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal| {
            let out = out.clone();
            async move {
                put(&out, "zar").await;
                print(json!({ "type": "done", "output": out }));
                0
            }
            .boxed()
        }
    });
    let s = setup(
        dir,
        Over {
            run_helper: Some(helper.run_helper.clone()),
            ..Over::default()
        },
        Vec::new(),
    );
    put(&s.exe, "x").await;
    s.t.service
        .start(request("xbox360", "x360-folder-zar", false, &[&folder]))
        .await
        .expect("a started run");
    let done = s.t.finished().await;
    assert_eq!(
        *helper.calls.lock(),
        vec![vec!["zar".to_string(), folder.clone(), out.clone()]]
    );
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(out.clone()));
    assert!(was_trashed(&s.t, &folder));
}

// --- the real Xbox helper on a synthetic image ---

/// The real helper (resources\xbox) on a synthetic game folder only: packed, read, extracted, archived and back.
fn real_helper() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("xbox")
        .join("PlayOutXbox.exe")
}

/// Every file under `root`, by its path from there, sorted.
fn files(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("a readable folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                out.push(text(path.strip_prefix(root).expect("under the root")));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

async fn go(s: &Setup, pair_id: &str, reversed: bool, path: &str) -> String {
    s.t.service
        .start(request("xbox360", pair_id, reversed, &[path]))
        .await
        .expect("a started run");
    let item = s.t.finished().await.items[0].clone();
    assert_eq!(item.state, ConvertItemState::Done, "{:?}", item.detail);
    item.output.expect("a result")
}

// `describe.runIf(process.platform === 'win32' && existsSync(REAL_HELPER))`: elsewhere the test returns at once.
#[tokio::test]
async fn folder_to_xiso_to_folder_and_to_zar_to_iso_each_verified_through_convert() {
    let helper = real_helper();
    if !cfg!(windows) || !helper.exists() {
        return;
    }
    let tmp = temp_dir();
    let dir = tmp.path();
    let roms = dir.join("roms");
    let tree = roms.join("Synthetic");
    let mut xex = vec![0_u8; 4096];
    xex[..4].copy_from_slice(b"XEX2");
    put(tree.join("default.xex"), &xex).await;
    put(tree.join("media").join("data.bin"), vec![7_u8; 300_000]).await;
    put(tree.join("media").join("empty.txt"), "").await;
    let before = files(&tree);

    let s = setup(
        dir,
        Over {
            xbox_helper: Some(helper.clone()),
            ..Over::default()
        },
        Vec::new(),
    );
    // Folder → ISO (the folder goes to the "Recycle Bin", here deleted).
    let iso = go(&s, "x360-iso-folder", true, &text(&tree)).await;
    assert_eq!(iso, text(roms.join("Synthetic.iso")));
    match xbox_image_info(&helper, &iso, None, None, None).await {
        Some(XboxImageAnswer::Info(info)) => {
            assert_eq!(info.format, "xiso");
            assert!(info.optimized);
            assert_eq!(info.platform.as_deref(), Some("xbox360"));
        }
        other => panic!("the helper's info on the image: {other:?}"),
    }
    // An optimized image is not trimmed again.
    s.t.service
        .start(request("xbox360", "x360-iso-xiso", false, &[&iso]))
        .await
        .expect("a started run");
    assert_eq!(
        s.t.finished().await.items[0].state,
        ConvertItemState::Skipped
    );
    // ISO → ZAR → ISO → folder: the same files.
    let zar = go(&s, "x360-iso-zar", false, &iso).await;
    let back = go(&s, "x360-iso-zar", true, &zar).await;
    let folder = go(&s, "x360-iso-folder", false, &back).await;
    assert_eq!(folder, text(&tree));
    assert_eq!(files(Path::new(&folder)), before);
    assert_eq!(
        tokio::fs::read(Path::new(&folder).join("media").join("data.bin"))
            .await
            .unwrap(),
        vec![7_u8; 300_000]
    );
    assert_eq!(
        read_dir_sorted(&roms)
            .into_iter()
            .filter(|n| n.contains("playout-partial"))
            .collect::<Vec<String>>(),
        Vec::<String>::new()
    );
}
