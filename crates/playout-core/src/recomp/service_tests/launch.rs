//! service.test.ts: "launch" and, in it, "a setup program that takes the game unpacked".

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::SaveConflictKeep;
use playout_shared::recomp::{RecompCloudConflict, RecompLaunchFailure, RecompSaveSource};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::recomp::cloud::read_copy_meta;
use crate::recomp::game_folder::{ExtractImage, OnPercent, UnpackedGameSetup};
use crate::recomp::state::create_recomp_state;

/// The saves copied to the Emulation folder: `current/0/mm.sav`.
fn copied_save(env: &Env) -> String {
    let copy = env.zelda_copy().join("current").join("0");
    read(copy.join("mm.sav"))
}

async fn wait_synced(h: &Harness) {
    until("the saves to be copied", || async {
        let hash = h.row().await.installed.cloud.synced_hash;
        hash.is_some_and(|hash| !hash.is_empty())
    })
    .await;
}

/// The save folder was detected after play: `<dir>/saves`.
async fn wait_detected(h: &Harness, dir: &Path) {
    let saves = vec![s(dir.join("saves"))];
    until_eq((Some(RecompSaveSource::Detected), saves), || async {
        let row = h.row().await;
        (row.installed.save_source, row.resolved_save_paths)
    })
    .await;
}

#[tokio::test]
async fn says_the_recompilation_is_not_installed() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    assert_matches(
        &h.launch().await,
        json!({ "ok": false, "reason": "not-installed" }),
    );
}

#[tokio::test]
async fn asks_for_game_files_when_the_library_has_none() {
    let env = Env::new();
    let h = harness(&env, with_game(json!({ "romPath": null })));
    install_and_wait(&h, ZELDA).await;
    let result = h.launch().await;
    let RecompLaunchResult::NeedsFiles { needs } = &result else {
        panic!("expected needs-files, got {result:?}");
    };
    assert_matches(&needs[0], json!({ "id": "game", "ready": false }));
    assert_eq!(h.spawned().len(), 0);
}

// PORT-NOTE: TS also checked `detached: true, stdio: 'ignore'`; the service's spawn options have no such fields, every
// program it starts is detached with its streams going nowhere (RecompSpawnOptions).
#[tokio::test]
async fn starts_the_program_detached_in_its_folder_with_the_rom_tracks_it_and_detects_saves_after()
{
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    assert_eq!(h.launch().await, started_ok());
    let run = h.spawned().remove(0);
    let dir = PathBuf::from(h.row().await.installed.dir);
    assert_eq!(run.file, s(dir.join(ZELDA_EXE)));
    assert_eq!(run.args, ["--rom".to_string(), s(&h.rom)]);
    assert_eq!(run.options.cwd, dir);
    assert_eq!(h.rec.tracked.lock()[0].0.id, h.game_id);
    // The library ROM is remembered as the game file.
    assert_eq!(
        serde_json::to_value(h.row().await.installed.game_files).unwrap(),
        json!({ "game": { "path": s(&h.rom), "source": "library" } })
    );
    // A second start while it runs is refused.
    assert_matches(
        &h.launch().await,
        json!({ "ok": false, "reason": "running" }),
    );
    // The game writes a save, then exits: the folder becomes the save folder.
    write(dir.join("saves").join("mm.sav"), "save 1");
    run.child.emit_exit(Some(0), None);
    wait_detected(&h, &dir).await;
}

/// How a program that closes right away does it (see the tests below).
#[derive(Clone, Copy, PartialEq)]
enum Closes {
    Event,
    Code,
}

// A program that closes right away (it cannot find its game, a launcher that hands over) may do so while PlayOut is
// still noting the start: it must still be seen closing. 'event': it exits while the start is noted (the launcher is
// told about it between the two state writes). 'code': it had exited before anyone could listen.
async fn sees_a_program_that_closed_while_its_start_was_still_being_noted(how: Closes) {
    let env = Env::new();
    let dir: Arc<Mutex<PathBuf>> = Arc::default();
    let early = Arc::new(AtomicBool::new(true));
    // The game writes a save and closes: once, for the first program started.
    let close: Arc<dyn Fn(&ChildProcess) + Send + Sync> = {
        let dir = dir.clone();
        Arc::new(move |child| {
            if early.swap(false, Ordering::SeqCst) {
                write(dir.lock().join("saves").join("mm.sav"), "save 1");
                child.emit_exit(Some(0), None);
            }
        })
    };
    let spawned: Arc<Mutex<Vec<ChildProcess>>> = Arc::default();
    let children = spawned.clone();
    let h = harness(
        &env,
        over(move |d, rec| {
            let tracked = rec.tracked.clone();
            let close_tracked = close.clone();
            d.launcher = Arc::new(FakeLauncher {
                on_track: Box::new(move |game, child| {
                    tracked.lock().push((game.clone(), child.clone()));
                    if how == Closes::Event {
                        close_tracked(child);
                    }
                }),
                running: Box::new(|| None),
            });
            d.spawn = Some(Arc::new(move |_, _, _| {
                let child = ChildProcess::new(Some(4242));
                children.lock().push(child.clone());
                if how == Closes::Code {
                    close(&child);
                }
                Ok(child)
            }));
        }),
    );
    install_and_wait(&h, ZELDA).await;
    let install = PathBuf::from(h.row().await.installed.dir);
    *dir.lock() = install.clone();
    assert_eq!(h.launch().await, started_ok());
    assert_eq!(h.tracked(), 1);
    assert!(h.rec.tracked.lock()[0].1.same(&spawned.lock()[0]));
    // The after-play work ran: the save folder was found and copied to the Emulation folder.
    wait_detected(&h, &install).await;
    wait_synced(&h).await;
    assert_eq!(copied_save(&env), "save 1");
    // And it no longer counts as running: it starts again (and that one does run: an update is refused).
    assert_eq!(h.launch().await, started_ok());
    assert_eq!(spawned.lock().len(), 2);
    assert_contains(&err_of(h.service.update_recomp(ZELDA).await), "running");
}

#[tokio::test]
async fn sees_a_program_that_closed_while_its_start_was_still_being_noted_event() {
    sees_a_program_that_closed_while_its_start_was_still_being_noted(Closes::Event).await;
}

#[tokio::test]
async fn sees_a_program_that_closed_while_its_start_was_still_being_noted_code() {
    sees_a_program_that_closed_while_its_start_was_still_being_noted(Closes::Code).await;
}

#[tokio::test]
async fn copies_the_saves_to_the_emulation_folder_after_play_on_by_default() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let row = h.row().await;
    assert!(row.installed.cloud.enabled);
    assert_eq!(row.saves_dir, s(env.zelda_copy()));
    let view = h.service.get_recomp_settings().await.unwrap();
    assert_eq!(view.saves_dir, s(env.emu().join(RECOMP_SAVES_FOLDER)));
    assert_eq!(h.launch().await, started_ok());
    let dir = PathBuf::from(&row.installed.dir);
    write(dir.join("saves").join("mm.sav"), "save 1");
    h.child(0).emit_exit(Some(0), None);
    until("the copy", || async {
        read_copy_meta(env.zelda_copy()).await.is_some()
    })
    .await;
    wait_synced(&h).await;
    let meta = read_copy_meta(env.zelda_copy()).await.unwrap();
    assert_eq!(meta.machine, "TEST-PC");
    assert_eq!(copied_save(&env), "save 1");
    // Manual sync with nothing changed: still in step.
    let state = h.service.sync_recomp_saves(ZELDA).await.unwrap();
    assert_matches(
        &state,
        json!({ "pending": false, "error": null, "conflict": null }),
    );
}

#[tokio::test]
async fn asks_before_copying_back_saves_deleted_from_this_pc_and_restores_them_when_told_to() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let save = h.dir_of(ZELDA).await.join("saves").join("mm.sav");
    assert_eq!(h.launch().await, started_ok());
    write(&save, "save 1");
    h.child(0).emit_exit(Some(0), None);
    wait_synced(&h).await;
    std::fs::remove_file(&save).unwrap();
    assert_matches(
        &h.launch().await,
        json!({ "ok": false, "reason": "save-conflict", "conflict": { "gone": true } }),
    );
    assert_eq!(h.spawned().len(), 1);
    assert!(!exists(&save));
    // Asked again (stored) until answered.
    assert_matches(&h.launch().await, json!({ "reason": "save-conflict" }));
    let restored = h
        .service
        .resolve_recomp_conflict(ZELDA, SaveConflictKeep::Cloud)
        .await;
    assert_matches(
        &restored.unwrap(),
        json!({ "conflict": null, "error": null }),
    );
    assert_eq!(read(&save), "save 1");
    assert_eq!(h.launch().await, started_ok());
}

#[tokio::test]
async fn stops_for_a_save_conflict_that_is_waiting_on_the_user() {
    let env = Env::new();
    let root = env.root();
    let dir = root.join("Zelda");
    write(dir.join(ZELDA_EXE), "MZ");
    let conflict = RecompCloudConflict {
        local_at: "2026-11-01T00:00:00Z".to_string(),
        cloud_at: "2026-11-02T00:00:00Z".to_string(),
        cloud_device: "LAPTOP".to_string(),
        gone: None,
    };
    let mut record = installed_record(ZELDA, &dir, "v2.0.0");
    record.cloud.conflict = Some(conflict.clone());
    let emu = s(env.emu());
    create_recomp_state(&root)
        .update(move |m| {
            m.saves_migrated = true;
            m.saves_root = Some(emu);
            m.installed.insert(ZELDA.to_string(), record);
        })
        .await
        .unwrap();
    let h = harness(&env, Opts::default());
    assert_eq!(
        h.launch().await,
        RecompLaunchResult::SaveConflict { conflict }
    );
    assert_eq!(h.spawned().len(), 0);
}

#[tokio::test]
async fn runs_the_setup_program_of_an_installer_type_recompilation_instead_of_tracking_it() {
    let env = Env::new();
    let h = harness(
        &env,
        Opts {
            game: Some(json!({
                "id": "manual:setup",
                "source": "manual",
                "platformId": "pc",
                "title": "Setup Game",
                "romPath": null
            })),
            releases: with_releases(vec![release_of(
                "v1",
                "2026-01-01T00:00:00Z",
                "game-setup.msi",
            )]),
            ..Opts::default()
        },
    );
    install_and_wait(&h, SETUP).await;
    assert_eq!(h.launch().await, started_ok());
    assert_eq!(h.spawned()[0].file, "msiexec.exe");
    assert_eq!(h.spawned()[0].args[0], "/i");
    assert_eq!(h.tracked(), 0);
}

// --- a setup program that takes the game unpacked ----------------------------------------------------------------

fn home(env: &Env) -> PathBuf {
    env.tmp().join("home")
}

fn game_dir(env: &Env) -> PathBuf {
    home(env).join("Games").join("Setup Game").join("game")
}

/// The image unpacker of a test, from an async function.
fn extractor<F, Fut>(extract: F) -> ExtractImage
where
    F: Fn(String, PathBuf, OnPercent, CancellationToken) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
{
    Arc::new(move |image, out, on_percent, signal| extract(image, out, on_percent, signal).boxed())
}

async fn setup_harness(env: &Env, extract: ExtractImage, game: Value) -> Harness {
    let image = env.tmp().join("roms").join("Setup Game.xiso.iso");
    write(&image, "xiso");
    let mut fields = json!({
        "id": "rom:xbox360:setup",
        "source": "rom",
        "platformId": "xbox360",
        "title": "Setup Game",
        "romPath": s(&image)
    });
    if let (Value::Object(fields), Value::Object(game)) = (&mut fields, game) {
        fields.extend(game);
    }
    let home = home(env);
    let h = harness(
        env,
        Opts {
            game: Some(fields),
            releases: with_releases(vec![release_of(
                "v1",
                "2026-01-01T00:00:00Z",
                "game-setup.msi",
            )]),
            over: Some(Box::new(move |d, _| {
                d.homedir = Some(Arc::new(move || home.clone()));
                d.extract_xbox_image = Some(extract);
                d.unpacked_game_setups = Some(vec![UnpackedGameSetup {
                    recomp_id: SETUP.to_uppercase(),
                    game: "Setup Game".to_string(),
                    platform: "xbox360".to_string(),
                    home_relative: ["Games", "Setup Game", "game"].map(str::to_string).to_vec(),
                    marker: "default.xex".to_string(),
                    known_marker_sha256: None,
                }]);
            })),
            ..Opts::default()
        },
    );
    install_and_wait(&h, SETUP).await;
    h
}

/// The setup recompilation's reports.
fn mine(h: &Harness) -> Vec<RecompProgress> {
    let all = h.progress().into_iter();
    all.filter(|p| p.id == SETUP).collect()
}

/// An unpacker that only notes it was called.
fn never_called() -> (Arc<AtomicBool>, ExtractImage) {
    let called = Arc::new(AtomicBool::new(false));
    let seen = called.clone();
    let extract = extractor(move |_, _, _, _| {
        seen.store(true, Ordering::SeqCst);
        async { Ok(()) }
    });
    (called, extract)
}

#[tokio::test]
async fn unpacks_the_library_image_where_the_setup_reads_it_then_runs_the_setup() {
    let env = Env::new();
    let calls: Arc<Mutex<Vec<(String, PathBuf)>>> = Arc::default();
    let seen = calls.clone();
    let extract = extractor(move |image, out: PathBuf, on_percent, _| {
        seen.lock().push((image, out.clone()));
        async move {
            on_percent(50.0);
            write(out.join("default.xex"), "xex");
            Ok(())
        }
    });
    let h = setup_harness(&env, extract, json!({})).await;
    assert_eq!(h.launch_id(SETUP).await, started_ok());
    assert_eq!(
        *calls.lock(),
        [(h.game().rom_path.unwrap(), game_dir(&env))]
    );
    assert_eq!(h.spawned()[0].file, "msiexec.exe");
    let mine = mine(&h);
    assert!(mine
        .iter()
        .any(|p| p.phase == RecompProgressPhase::Extracting && p.progress == Some(0.5)));
    assert_eq!(mine.last().unwrap().phase, RecompProgressPhase::Done);
}

#[tokio::test]
async fn does_nothing_more_when_the_game_is_already_unpacked() {
    let env = Env::new();
    let (called, extract) = never_called();
    let h = setup_harness(&env, extract, json!({})).await;
    write(game_dir(&env).join("default.xex"), "xex");
    assert_eq!(h.launch_id(SETUP).await, started_ok());
    assert!(!called.load(Ordering::SeqCst));
    assert_eq!(h.spawned().len(), 1);
}

#[tokio::test]
async fn still_runs_the_setup_with_a_warning_when_the_image_cannot_be_unpacked() {
    let env = Env::new();
    let extract = extractor(|_, _, _, _| async { Err(anyhow!("damaged image")) });
    let h = setup_harness(&env, extract, json!({})).await;
    let RecompLaunchResult::Ok {
        warning: Some(warning),
    } = h.launch_id(SETUP).await
    else {
        panic!("expected a start with a warning");
    };
    // /could not unpack your Setup Game disc.*damaged image/
    let (_, rest) = warning
        .split_once("could not unpack your Setup Game disc")
        .expect("what failed");
    assert_contains(rest, "damaged image");
    assert_eq!(h.spawned().len(), 1);
}

#[tokio::test]
async fn runs_the_setup_as_before_when_the_library_has_no_image_of_the_game() {
    let env = Env::new();
    let (called, extract) = never_called();
    let game = json!({
        "id": "manual:setup",
        "source": "manual",
        "platformId": "pc",
        "romPath": null
    });
    let h = setup_harness(&env, extract, game).await;
    assert_eq!(h.launch_id(SETUP).await, started_ok());
    assert!(!called.load(Ordering::SeqCst));
    assert_eq!(h.spawned().len(), 1);
    assert!(!h
        .progress()
        .iter()
        .any(|p| p.phase == RecompProgressPhase::Extracting));
}

#[tokio::test]
async fn does_not_start_the_setup_when_playout_closes_during_the_unpack_and_removes_the_partial_folder(
) {
    let env = Env::new();
    let running = Gate::new(false);
    let begun = running.clone();
    let extract = extractor(move |_, out: PathBuf, _, signal: CancellationToken| {
        let begun = begun.clone();
        async move {
            mkdir(format!("{}.playout-partial", s(&out)));
            begun.open();
            signal.cancelled().await;
            Err(anyhow!("stopped"))
        }
    });
    let h = setup_harness(&env, extract, json!({})).await;
    let launching = h.launch_task(SETUP);
    running.wait().await;
    h.service.dispose();
    assert_matches(
        &launching.await.unwrap(),
        json!({ "ok": false, "reason": "failed" }),
    );
    assert_eq!(h.spawned().len(), 0);
    assert!(!exists(format!("{}.playout-partial", s(game_dir(&env)))));
}

#[tokio::test]
async fn says_the_game_is_being_prepared_not_installed_on_a_second_start_during_the_unpack() {
    let env = Env::new();
    let (running, done) = (Gate::new(false), Gate::new(false));
    let (begun, finish) = (running.clone(), done.clone());
    let extract = extractor(move |_, out: PathBuf, _, _| {
        let (begun, finish) = (begun.clone(), finish.clone());
        async move {
            begun.open();
            finish.wait().await;
            write(out.join("default.xex"), "xex");
            Ok(())
        }
    });
    let h = setup_harness(&env, extract, json!({})).await;
    let first = h.launch_task(SETUP);
    running.wait().await;
    let second = h.launch_id(SETUP).await;
    let RecompLaunchResult::Failed {
        reason: RecompLaunchFailure::Running,
        message,
    } = second
    else {
        panic!("expected a refusal, got {second:?}");
    };
    assert_contains(&message, "already starting");
    assert!(!message.contains("installing or updating"), "{message}");
    done.open();
    assert_eq!(first.await.unwrap(), started_ok());
    assert_eq!(h.spawned().len(), 1);
}

#[tokio::test]
async fn keeps_the_installs_last_report_and_its_warning_after_the_unpack() {
    let env = Env::new();
    let extract = extractor(|_, out: PathBuf, on_percent, _| async move {
        on_percent(10.0);
        write(out.join("default.xex"), "xex");
        Ok(())
    });
    let h = setup_harness(&env, extract, json!({})).await;
    let before = mine(&h).pop().expect("the install's report");
    let count = mine(&h).len();
    h.launch_id(SETUP).await;
    let after = mine(&h).split_off(count);
    assert!(after
        .iter()
        .filter(|p| p.phase == RecompProgressPhase::Extracting)
        .all(|p| p.warning == before.warning));
    assert_eq!(after.last(), Some(&before));
}
