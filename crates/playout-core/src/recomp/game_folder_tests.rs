use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::Game;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::game_folder::{
    copy_folder, find_setup_image, helper_extractor, marker_present, setup_game_folder,
    unpack_setup_game, unpacked_setup_for, ExtractImage, OnPercent, UnpackDeps, UnpackResult,
    UnpackedGameSetup,
};
use crate::convert::xbox_helper::HelperRun;
use crate::logger::Logger;

fn tmp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-game-folder-")
        .tempdir()
        .unwrap()
}

fn xerenge() -> &'static UnpackedGameSetup {
    unpacked_setup_for("github:shipa-2/xerenge", None).unwrap()
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn rom(id: &str, rom_path: &str, over: Value) -> Game {
    let platform_id = id.split(':').nth(1).unwrap_or("");
    let mut game = json!({
        "id": id,
        "source": "rom",
        "externalId": "",
        "platformId": platform_id,
        "title": "Burnout Revenge",
        "sortTitle": "burnout revenge",
        "installed": true,
        "romPath": rom_path,
        "launch": { "kind": "emulator", "systemId": platform_id, "romPath": rom_path },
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
    if let (Value::Object(game), Value::Object(over)) = (&mut game, over) {
        for (key, value) in over {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

fn pc_game() -> Game {
    let mut game = serde_json::to_value(rom("manual:br", "", json!({}))).unwrap();
    if let Value::Object(game) = &mut game {
        game.insert("source".to_string(), json!("manual"));
        game.insert("platformId".to_string(), json!("pc"));
        game.insert("title".to_string(), json!("BR"));
        game.remove("romPath");
        game.insert(
            "launch".to_string(),
            json!({ "kind": "exec", "file": "br.exe", "args": [] }),
        );
    }
    serde_json::from_value(game).expect("a valid game")
}

type Calls = Arc<Mutex<Vec<(String, PathBuf)>>>;

/// An extractor that writes `files` into the output folder like the helper (whole folder at once).
fn fake_extract(files: &[(&str, &str)], calls: Calls) -> ExtractImage {
    let files: Vec<(String, String)> = files
        .iter()
        .map(|(name, data)| (name.to_string(), data.to_string()))
        .collect();
    Arc::new(move |image, out_dir, on_percent, _signal| {
        let files = files.clone();
        let calls = calls.clone();
        async move {
            calls.lock().push((image, out_dir.clone()));
            on_percent(50.0);
            tokio::fs::create_dir_all(&out_dir).await?;
            for (name, data) in files {
                tokio::fs::write(out_dir.join(name), data).await?;
            }
            on_percent(100.0);
            Ok(())
        }
        .boxed()
    })
}

fn deps(home: &Path, extract: ExtractImage) -> UnpackDeps {
    UnpackDeps {
        home: home.to_path_buf(),
        extract,
        log: Logger::silent(),
        on_percent: None,
        signal: None,
    }
}

fn no_calls() -> Calls {
    Arc::new(Mutex::new(Vec::new()))
}

// --- unpacked game setups table ---

#[test]
fn knows_xerenge_without_regard_to_case() {
    assert_eq!(
        unpacked_setup_for("GitHub:Shipa-2/Xerenge", None).map(|s| s.game.as_str()),
        Some("Burnout Revenge")
    );
    assert!(unpacked_setup_for("github:shipa-2/xerenge#win", None).is_some());
    assert!(unpacked_setup_for("github:shipa-2/xerenge2", None).is_none());
    assert_eq!(
        setup_game_folder(xerenge(), "C:\\Users\\me"),
        Path::new("C:\\Users\\me")
            .join("Games")
            .join("Burnout Revenge")
            .join("game")
    );
}

// --- find_setup_image ---

#[tokio::test]
async fn prefers_the_launched_xbox_360_game_then_a_matched_library_game_whose_file_exists() {
    let tmp = tmp_dir();
    let a = text(tmp.path().join("a.xiso.iso"));
    let b = text(tmp.path().join("b.iso"));
    std::fs::write(&a, "x").unwrap();
    std::fs::write(&b, "x").unwrap();
    let launched = rom("rom:xbox360:a", &a, json!({}));
    let other = rom("rom:xbox360:b", &b, json!({}));
    assert_eq!(
        find_setup_image(
            xerenge(),
            &launched,
            &[launched.clone(), other.clone()],
            |_| true
        )
        .await,
        Some(a.clone())
    );

    let pc = pc_game();
    assert_eq!(
        find_setup_image(xerenge(), &pc, &[pc.clone(), other.clone()], |_| true).await,
        Some(b.clone())
    );
    assert_eq!(
        find_setup_image(xerenge(), &pc, &[pc.clone(), other.clone()], |_| false).await,
        None
    );
    // Missing files, other platforms and remote games are skipped.
    let gone = rom(
        "rom:xbox360:c",
        &text(tmp.path().join("gone.iso")),
        json!({}),
    );
    let ps2 = rom("rom:ps2:d", &b, json!({}));
    let remote = rom(
        "rom:xbox360:e",
        &b,
        json!({
            "remote": {
                "hostId": "h",
                "hostName": "Host",
                "hostGameId": "rom:xbox360:e",
                "streamable": true,
                "downloadable": true
            }
        }),
    );
    assert_eq!(
        find_setup_image(xerenge(), &gone, &[gone.clone(), ps2, remote], |_| true).await,
        None
    );
}

// --- an extracted game folder in the library ---

#[tokio::test]
async fn is_the_setup_image_its_folder_and_is_copied_where_the_setup_looks_the_folder_kept() {
    let tmp = tmp_dir();
    let folder_path = tmp
        .path()
        .join("roms")
        .join("xbox360")
        .join("Burnout Revenge");
    std::fs::create_dir_all(folder_path.join("media")).unwrap();
    std::fs::write(folder_path.join("default.xex"), "xex").unwrap();
    std::fs::write(folder_path.join("media").join("a.bin"), "a").unwrap();
    let launched = rom(
        "rom:xbox360:br",
        &text(folder_path.join("default.xex")),
        json!({
            "externalId": "xbox360/Burnout Revenge/default.xex",
            "extra": { "gameFolder": text(&folder_path) }
        }),
    );
    let image = find_setup_image(xerenge(), &launched, &[launched.clone()], |_| true).await;
    assert_eq!(image, Some(text(&folder_path)));
    let home = tmp.path().join("home");
    let result = unpack_setup_game(
        xerenge(),
        &image.unwrap(),
        deps(&home, Arc::new(copy_folder)),
    )
    .await;
    assert!(result.ok(), "{result:?}");
    let target = setup_game_folder(xerenge(), &home);
    assert_eq!(
        std::fs::read_to_string(target.join("media").join("a.bin")).unwrap(),
        "a"
    );
    assert_eq!(
        std::fs::read_to_string(folder_path.join("default.xex")).unwrap(),
        "xex"
    );
}

#[tokio::test]
async fn an_extracted_game_folder_that_holds_the_setups_folder_is_not_copied_into_itself() {
    let tmp = tmp_dir();
    let home = tmp.path().join("home");
    // The library's copy lies in the very install folder: <install>/default.xex, the setup reads <install>/game.
    let install = home.join("Games").join("Burnout Revenge");
    std::fs::create_dir_all(&install).unwrap();
    std::fs::write(install.join("default.xex"), "xex").unwrap();
    let result = unpack_setup_game(
        xerenge(),
        &text(&install),
        deps(&home, Arc::new(copy_folder)),
    )
    .await;
    assert!(
        result
            .message()
            .is_some_and(|m| m.contains("subdirectory of self")),
        "{result:?}"
    );
    let names: Vec<String> = std::fs::read_dir(&install)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["default.xex".to_string()]);
}

// --- unpack_setup_game ---

#[tokio::test]
async fn unpacks_the_image_into_the_folder_the_setup_reads() {
    let tmp = tmp_dir();
    let calls = no_calls();
    let percents: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
    let on_percent: OnPercent = {
        let percents = percents.clone();
        Arc::new(move |p| percents.lock().push(p))
    };
    let mut unpack_deps = deps(
        tmp.path(),
        fake_extract(&[("default.xex", "xex"), ("data.bin", "d")], calls.clone()),
    );
    unpack_deps.on_percent = Some(on_percent);
    let result = unpack_setup_game(xerenge(), "D:\\roms\\br.xiso.iso", unpack_deps).await;
    let folder = tmp
        .path()
        .join("Games")
        .join("Burnout Revenge")
        .join("game");
    assert_eq!(
        result,
        UnpackResult::Ok {
            folder: folder.clone()
        }
    );
    assert_eq!(
        *calls.lock(),
        vec![("D:\\roms\\br.xiso.iso".to_string(), folder)]
    );
    assert_eq!(*percents.lock(), vec![50.0, 100.0]);
    assert!(marker_present(xerenge(), tmp.path()).await);
}

#[tokio::test]
async fn never_touches_a_folder_that_already_holds_files() {
    let tmp = tmp_dir();
    let folder = tmp
        .path()
        .join("Games")
        .join("Burnout Revenge")
        .join("game");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("mine.txt"), "keep").unwrap();
    let calls = no_calls();
    let result = unpack_setup_game(
        xerenge(),
        "img",
        deps(
            tmp.path(),
            fake_extract(&[("default.xex", "x")], calls.clone()),
        ),
    )
    .await;
    assert!(!result.ok());
    assert_eq!(calls.lock().len(), 0);
    let names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["mine.txt".to_string()]);
}

#[tokio::test]
async fn removes_a_folder_unpacked_without_the_marker_not_this_game() {
    let tmp = tmp_dir();
    let result = unpack_setup_game(
        xerenge(),
        "img",
        deps(tmp.path(), fake_extract(&[("other.xex", "x")], no_calls())),
    )
    .await;
    assert!(!result.ok());
    assert!(result
        .message()
        .is_some_and(|m| m.contains("not Burnout Revenge")));
    assert!(std::fs::metadata(setup_game_folder(xerenge(), tmp.path())).is_err());
}

#[tokio::test]
async fn tells_why_when_the_unpacking_fails() {
    let tmp = tmp_dir();
    let extract: ExtractImage = Arc::new(|_image, _out_dir, _on_percent, _signal| {
        async { Err(anyhow!("not an Xbox image")) }.boxed()
    });
    let result = unpack_setup_game(xerenge(), "img", deps(tmp.path(), extract)).await;
    assert!(!result.ok());
    assert!(result
        .message()
        .is_some_and(|m| m.contains("not an Xbox image")));
}

// --- helper_extractor ---

#[tokio::test]
async fn runs_the_helpers_extract_and_reports_its_overall_progress() {
    let tmp = tmp_dir();
    let exe = tmp.path().join("PlayOutXbox.exe");
    std::fs::write(&exe, "MZ").unwrap();
    let runs: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let run: HelperRun = {
        let runs = runs.clone();
        Arc::new(move |_exe, args, on_line, _signal| {
            let runs = runs.clone();
            async move {
                runs.lock().push(args);
                on_line(r#"{"type":"progress","phase":"extract","percent":80,"overall":40}"#);
                on_line(r#"{"type":"done","output":"x"}"#);
                Ok(0)
            }
            .boxed()
        })
    };
    let percents: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
    let on_percent: OnPercent = {
        let percents = percents.clone();
        Arc::new(move |p| percents.lock().push(p))
    };
    helper_extractor(&exe, Some(run))(
        "in.iso".to_string(),
        PathBuf::from("out"),
        on_percent,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        *runs.lock(),
        vec![vec![
            "extract".to_string(),
            "in.iso".to_string(),
            "out".to_string()
        ]]
    );
    assert_eq!(*percents.lock(), vec![40.0]);
}

#[tokio::test]
async fn rejects_with_the_helpers_error_or_when_the_helper_is_missing() {
    let tmp = tmp_dir();
    let exe = tmp.path().join("PlayOutXbox.exe");
    let signal = CancellationToken::new();
    let nothing: OnPercent = Arc::new(|_| {});
    let err = helper_extractor(&exe, None)(
        "a".to_string(),
        PathBuf::from("b"),
        nothing.clone(),
        signal.clone(),
    )
    .await
    .expect_err("the helper is missing");
    assert!(err.to_string().contains("missing"), "{err}");
    std::fs::write(&exe, "MZ").unwrap();
    let run: HelperRun = Arc::new(|_exe, _args, on_line, _signal| {
        async move {
            on_line(r#"{"type":"error","message":"damaged image"}"#);
            Ok(1)
        }
        .boxed()
    });
    let err =
        helper_extractor(&exe, Some(run))("a".to_string(), PathBuf::from("b"), nothing, signal)
            .await
            .expect_err("the helper failed");
    assert!(err.to_string().contains("damaged image"), "{err}");
}
