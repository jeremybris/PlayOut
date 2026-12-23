//! service.test.ts: "defects fixed".

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use chrono::DateTime;
use parking_lot::Mutex;
use playout_shared::api::{RecompFolderKind, SaveConflictKeep};
use playout_shared::recomp::{RecompBrowseEntry, RecompCloudState, RecompSaves};
use serde_json::json;

use super::*;
use crate::recomp::cloud::{
    old_cloud_save_dir, read_copy_meta, sync_saves, CloudSyncDeps, SyncDirection,
};
use crate::recomp::state::create_recomp_state;

fn empty_catalog() -> RecompCatalog {
    RecompCatalog {
        entries: IndexMap::new(),
        titles: IndexMap::new(),
        by_repo: IndexMap::new(),
        by_rl: None,
        fetched_at: fetched_at(None),
        offline: vec!["decomp-buddy".to_string(), "recomplauncher".to_string()],
    }
}

/// The fixture with these catalogs offline.
fn offline_catalog(offline: &[&str]) -> RecompCatalog {
    RecompCatalog {
        offline: offline.iter().map(|o| o.to_string()).collect(),
        ..catalog_fixture()
    }
}

/// Whether each catalog load was forced, in order.
type Calls = Arc<Mutex<Vec<bool>>>;

/// A `loadCatalog` that notes `!!d.force` and answers the fixture with `offline` catalogs offline.
fn noting_loads(
    calls: &Calls,
    offline: &'static [&'static str],
) -> crate::recomp::service::LoadCatalogFn {
    let calls = calls.clone();
    Arc::new(move |d| {
        calls.lock().push(d.force.unwrap_or(false));
        async move { Ok(offline_catalog(offline)) }.boxed()
    })
}

#[tokio::test]
async fn checks_the_catalogs_for_new_recompilations_at_start_when_online_then_every_cycle() {
    let env = Env::new();
    let calls = Calls::default();
    let load = noting_loads(&calls, &["recomplauncher"]);
    let h = harness(
        &env,
        over(move |d, _| {
            d.start_delay_ms = Some(5);
            d.refresh_every_ms = Some(30);
            d.is_online = Some(Arc::new(|| true));
            d.load_catalog = Some(load);
        }),
    );
    h.service.start();
    until("three checks", || async { calls.lock().len() >= 3 }).await;
    assert!(calls.lock().iter().all(|force| *force));
}

#[tokio::test]
async fn offline_at_start_uses_the_cached_catalogs_and_checks_again_once_online() {
    let env = Env::new();
    let calls = Calls::default();
    let load = noting_loads(&calls, &[]);
    let online = Arc::new(AtomicBool::new(false));
    let is_online = online.clone();
    let h = harness(
        &env,
        over(move |d, _| {
            d.start_delay_ms = Some(5);
            d.online_retry_ms = Some(10);
            d.is_online = Some(Arc::new(move || is_online.load(Ordering::SeqCst)));
            d.load_catalog = Some(load);
        }),
    );
    h.service.start();
    until_eq(vec![false], || async { calls.lock().clone() }).await;
    sleep_ms(50).await;
    assert_eq!(*calls.lock(), [false]);
    online.store(true, Ordering::SeqCst);
    until_eq(vec![false, true], || async { calls.lock().clone() }).await;
    // A check that reached every catalog ends the retries.
    sleep_ms(60).await;
    assert_eq!(*calls.lock(), [false, true]);
}

#[tokio::test]
async fn gives_up_the_start_up_retries_after_six_checks_that_reach_no_catalog() {
    let env = Env::new();
    let calls = Calls::default();
    let load = noting_loads(&calls, &["decomp-buddy", "recomplauncher"]);
    let h = harness(
        &env,
        over(move |d, _| {
            d.start_delay_ms = Some(5);
            d.online_retry_ms = Some(2);
            d.is_online = Some(Arc::new(|| true));
            d.load_catalog = Some(load);
        }),
    );
    h.service.start();
    // 1 start-up check + 6 retries (2, 4, 8, ... ms), then nothing until the daily check.
    until_eq(7, || async { calls.lock().len() }).await;
    sleep_ms(400).await;
    assert_eq!(calls.lock().len(), 7);
}

#[tokio::test]
async fn ends_the_start_up_retries_once_a_check_reaches_one_catalog() {
    let env = Env::new();
    let calls = Calls::default();
    let load = noting_loads(&calls, &["recomplauncher"]);
    let h = harness(
        &env,
        over(move |d, _| {
            d.start_delay_ms = Some(5);
            d.online_retry_ms = Some(2);
            d.is_online = Some(Arc::new(|| true));
            d.load_catalog = Some(load);
        }),
    );
    h.service.start();
    until_eq(1, || async { calls.lock().len() }).await;
    sleep_ms(100).await;
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn marks_recompilations_that_appear_in_a_later_check_as_new_in_the_browser() {
    let env = Env::new();
    let first = catalog_fixture().entries.keys().next().cloned().unwrap();
    let without_first = {
        let mut c = offline_catalog(&[]);
        c.entries.shift_remove(&first);
        c
    };
    let c = Arc::new(Mutex::new(without_first.clone()));
    let served = c.clone();
    let start = DateTime::parse_from_rfc3339("2026-11-10T00:00:00Z").unwrap();
    let clock = AtomicI64::new(start.timestamp_millis());
    let h = harness(
        &env,
        over(move |d, _| {
            d.load_catalog = Some(catalog_fn(move || served.lock().clone()));
            d.now = Some(Arc::new(move || {
                let ms = clock.fetch_add(60_000, Ordering::SeqCst) + 60_000;
                DateTime::from_timestamp_millis(ms).unwrap()
            }));
        }),
    );
    let refresh = |catalog: RecompCatalog| {
        *c.lock() = catalog;
        let service = h.service.clone();
        async move {
            service.refresh_recomp_catalog().await.unwrap();
            service.browse_recomps().await.unwrap()
        }
    };
    h.service.refresh_recomp_catalog().await.unwrap();
    // A check with a catalog offline records nothing.
    let view = refresh(offline_catalog(&["recomplauncher"])).await;
    assert_eq!(view.new_count, 0);
    let view = refresh(without_first).await;
    assert_eq!(view.new_count, 0);
    let view = refresh(offline_catalog(&[])).await;
    assert_eq!(view.new_count, 1);
    let new: Vec<&RecompBrowseEntry> = view
        .titles
        .iter()
        .flat_map(|t| &t.entries)
        .filter(|e| e.is_new)
        .collect();
    assert_eq!(new.len(), 1);
    assert_eq!(new[0].id, first);
}

#[tokio::test]
async fn does_not_keep_an_empty_catalog_from_an_offline_start() {
    let env = Env::new();
    let online = Arc::new(AtomicBool::new(false));
    let reached = online.clone();
    let h = harness(
        &env,
        over(move |d, _| {
            d.load_catalog = Some(catalog_fn(move || {
                if reached.load(Ordering::SeqCst) {
                    catalog_fixture()
                } else {
                    empty_catalog()
                }
            }))
        }),
    );
    assert_eq!(h.service.get_game_recomps(&h.game_id).await.unwrap(), None);
    online.store(true, Ordering::SeqCst);
    let view = h.service.get_game_recomps(&h.game_id).await.unwrap();
    let entries = view.expect("recompilations").entries;
    let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, [ZELDA, OTHER]);
}

// PORT-NOTE: TS held the start by not emitting the child's 'spawn' event. Here a spawn answers at once, so the fake
// itself waits (on a runtime with several threads) while the start is still being prepared.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reserves_a_recompilation_while_its_start_is_prepared() {
    let env = Env::new();
    let children: Arc<Mutex<Vec<ChildProcess>>> = Arc::default();
    let made = children.clone();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(held);
    let h = harness(
        &env,
        over(move |d, _| {
            d.spawn = Some(Arc::new(move |_, _, _| {
                let child = ChildProcess::new(Some(4242));
                made.lock().push(child.clone());
                tokio::task::block_in_place(|| {
                    let _ = held.lock().recv();
                });
                Ok(child)
            }))
        }),
    );
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    let first = h.launch_task(ZELDA);
    until_eq(1, || async { children.lock().len() }).await;
    assert_matches(
        &h.launch().await,
        json!({ "ok": false, "reason": "running" }),
    );
    assert_contains(&err_of(h.service.uninstall_recomp(ZELDA).await), "running");
    assert_contains(&err_of(h.service.update_recomp(ZELDA).await), "running");
    release.send(()).unwrap();
    assert_eq!(first.await.unwrap(), started_ok());
    assert_eq!(children.lock().len(), 1);
    assert_eq!(h.tracked(), 1);
}

#[tokio::test]
async fn frees_the_reservation_when_a_start_stops_early() {
    let env = Env::new();
    let h = harness(&env, with_game(json!({ "romPath": null })));
    install_and_wait(&h, ZELDA).await;
    assert_matches(&h.launch().await, json!({ "reason": "needs-files" }));
    h.service.uninstall_recomp(ZELDA).await.unwrap();
    assert_eq!(h.uninstalls(), [ZELDA]);
}

/// `%APPDATA%\Zelda64Recompiled\saves`.
fn app_data_saves(h: &Harness) -> PathBuf {
    h.folders.app_data.join("Zelda64Recompiled").join("saves")
}

async fn use_saves(h: &Harness, saves: &Path) {
    let paths = [s(saves)];
    let set = h.service.set_recomp_save_paths(ZELDA, Some(&paths)).await;
    set.unwrap();
}

async fn sync(h: &Harness) -> RecompCloudState {
    h.service.sync_recomp_saves(ZELDA).await.unwrap()
}

/// Zelda's saves copied once, with "save 1": the save file, and the copy's folder.
async fn cloud_saves(env: &Env, h: &Harness) -> (PathBuf, PathBuf) {
    let saves = app_data_saves(h);
    let file = saves.join("mm.sav");
    write(&file, "save 1");
    use_saves(h, &saves).await;
    assert_matches(&sync(h).await, json!({ "conflict": null, "error": null }));
    (file, env.zelda_copy())
}

#[tokio::test]
async fn refuses_a_manual_sync_a_conflict_pick_and_the_first_sync_of_cloud_saves_while_the_game_runs(
) {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let (file, cloud) = cloud_saves(&env, &h).await;
    let snapshot = env.tmp().join("snapshot");
    copy_dir(&cloud, &snapshot);
    write(&file, "save 2");
    sync(&h).await;
    assert_eq!(h.launch().await, started_ok());
    // Another PC's (older) copy arrives while playing: nothing may be restored under the game.
    std::fs::remove_dir_all(&cloud).unwrap();
    copy_dir(&snapshot, &cloud);
    let refused = err_of(h.service.sync_recomp_saves(ZELDA).await);
    assert_contains(&refused, "running");
    let answer = SaveConflictKeep::Cloud;
    let refused = err_of(h.service.resolve_recomp_conflict(ZELDA, answer).await);
    assert_contains(&refused, "running");
    h.service.set_recomp_cloud(ZELDA, false).await.unwrap();
    h.service.set_recomp_cloud(ZELDA, true).await.unwrap();
    sleep_ms(50).await;
    assert_eq!(read(&file), "save 2");
}

#[tokio::test]
async fn treats_a_copy_in_a_newly_chosen_emulation_folder_as_a_conflict_not_as_newer_saves() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let (file, cloud) = cloud_saves(&env, &h).await;
    // Emulation folder B holds an old copy (save 1); folder A then gets save 2.
    let other = env.tmp().join("Emulation B");
    copy_dir(&cloud, &env.zelda_copy_in(&other));
    write(&file, "save 2");
    assert_eq!(sync(&h).await.conflict, None);
    *env.emu.lock() = other;
    assert!(sync(&h).await.conflict.is_some());
    assert_eq!(read(&file), "save 2");
    assert_eq!(h.row().await.installed.cloud.synced_hash, None);
}

#[tokio::test]
async fn switches_every_recompilation_on_once_and_forgets_what_was_synced_with_the_old_cloud_folder(
) {
    let env = Env::new();
    let root = env.root();
    let dir = root.join("Zelda");
    write(dir.join(ZELDA_EXE), "MZ");
    let text = json!({
        "version": 1,
        "installed": {
            (ZELDA): {
                "dir": s(&dir),
                "tag": "v2.0.0",
                "cloud": {
                    "enabled": false,
                    "syncedHash": "abc",
                    "conflict": { "localAt": "", "cloudAt": "", "cloudDevice": "" }
                }
            }
        },
        "preferred": {},
        "cloudDir": s(env.tmp().join("Old Drive"))
    });
    write(
        root.join(".playout").join("recomps.json"),
        &text.to_string(),
    );
    let h = harness(&env, Opts::default());
    assert_matches(
        &h.row().await.installed.cloud,
        json!({ "enabled": true, "syncedHash": null, "conflict": null }),
    );
    // Once only: switched off afterwards, it stays off.
    h.service.set_recomp_cloud(ZELDA, false).await.unwrap();
    env.dispose_all();
    let again = harness(&env, Opts::default());
    assert!(!again.row().await.installed.cloud.enabled);
}

/// Another PC's copy of Zelda's saves (its `saves` folder holding `text`), made by the same sync code in `dir`.
async fn copy_from_pc(
    env: &Env,
    machine: &str,
    saves: PathBuf,
    text: &str,
    root_dir: PathBuf,
    dir: PathBuf,
    templates: Vec<String>,
) {
    write(saves.join("mm.sav"), text);
    mkdir(&root_dir);
    let deps = CloudSyncDeps {
        root_dir,
        dir,
        machine: machine.to_string(),
        machine_id: None,
        log: Logger::silent(),
        now: None,
        backups_dir: env.tmp().join(format!("{machine}-backups")),
        templates: Some(templates),
        log_tag: None,
        extra_meta: None,
        roots_by_position: None,
    };
    let state = default_cloud_state();
    sync_saves(ZELDA, &[saves], &state, &deps, SyncDirection::AfterPlay).await;
}

/// The old cloud copy (written by the same sync code into the old place) with `text` from LAPTOP, and a manifest from
/// an older PlayOut that had chosen that cloud folder. Answers the old copy's folder.
async fn old_laptop_copy(env: &Env, text: &str) -> PathBuf {
    let drive = env.tmp().join("Old Drive");
    let old = old_cloud_save_dir(&drive, ZELDA);
    let laptop = env.tmp().join("laptop").join("saves");
    let templates = vec!["{config}/Zelda64Recompiled/saves".to_string()];
    copy_from_pc(
        env,
        "LAPTOP",
        laptop,
        text,
        drive.clone(),
        old.clone(),
        templates,
    )
    .await;
    create_recomp_state(env.root())
        .update(move |m| m.cloud_dir = Some(s(drive)))
        .await
        .unwrap();
    old
}

/// A copy folder's `current/0/mm.sav`.
fn copied(copy: &Path) -> String {
    read(copy.join("current").join("0").join("mm.sav"))
}

#[tokio::test]
async fn adopts_the_copy_an_older_playout_kept_in_the_cloud_folder_once_leaving_it_as_it_was() {
    let env = Env::new();
    let old = old_laptop_copy(&env, "save from laptop").await;
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let saves = app_data_saves(&h);
    mkdir(&saves);
    use_saves(&h, &saves).await;
    // Nothing here yet: the adopted copy comes back to this PC.
    let clean = json!({ "conflict": null, "error": null });
    assert_matches(&sync(&h).await, clean.clone());
    assert_eq!(read(saves.join("mm.sav")), "save from laptop");
    let meta = read_copy_meta(env.zelda_copy()).await.unwrap();
    assert_eq!(meta.machine, "LAPTOP");
    // The old copy is left as it was, and never adopted again (the Emulation folder's copy wins from now on).
    write(saves.join("mm.sav"), "played here");
    assert_matches(&sync(&h).await, clean);
    assert_eq!(copied(&env.zelda_copy()), "played here");
    assert_eq!(copied(&old), "save from laptop");
}

#[tokio::test]
async fn looks_for_the_old_cloud_copy_only_once_a_new_empty_emulation_folder_gets_this_pcs_saves() {
    let env = Env::new();
    old_laptop_copy(&env, "old save from laptop").await;
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let saves = app_data_saves(&h);
    mkdir(&saves);
    use_saves(&h, &saves).await;
    sync(&h).await;
    assert_eq!(read(saves.join("mm.sav")), "old save from laptop");
    write(saves.join("mm.sav"), "played here");
    // A new, empty Emulation folder: the months-old copy is not adopted again (no bogus conflict).
    let new = env.tmp().join("Emulation New");
    mkdir(&new);
    *env.emu.lock() = new;
    assert_matches(&sync(&h).await, json!({ "conflict": null, "error": null }));
    assert_eq!(copied(&env.zelda_copy()), "played here");
    assert_eq!(read(saves.join("mm.sav")), "played here");
}

#[tokio::test]
async fn keeps_its_copy_folder_whatever_the_catalog_says_and_a_switched_copy_folder_is_a_conflict()
{
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let (file, _) = cloud_saves(&env, &h).await;
    let roots = read_copy_meta(env.zelda_copy()).await.unwrap().roots;
    env.dispose_all();
    // Another PC (catalog not loaded there) made a copy named after the repository, with other saves.
    let folder = safe_recomp_folder(RecompFolderRef {
        id: ZELDA,
        name: "Zelda64Recomp",
    });
    let stub_copy = env.emu().join(RECOMP_SAVES_FOLDER).join(folder);
    assert_ne!(stub_copy, env.zelda_copy());
    let pc_b = env.tmp().join("pcB").join("saves");
    copy_from_pc(&env, "PC-B", pc_b, "from PC-B", env.emu(), stub_copy, roots).await;
    // This PC starts without the catalog: the folder chosen before is still used.
    let offline = harness(
        &env,
        over(|d, _| d.load_catalog = Some(Arc::new(|_| async { Err(anyhow!("offline")) }.boxed()))),
    );
    assert_eq!(sync(&offline).await.conflict, None);
    assert_eq!(read(&file), "save 1");
    // Its folder is deleted: the other folder is used, as a conflict (never copied back over the saves).
    std::fs::remove_dir_all(env.zelda_copy()).unwrap();
    let state = sync(&offline).await;
    assert_eq!(state.conflict.expect("a conflict").cloud_device, "PC-B");
    assert_eq!(read(&file), "save 1");
}

async fn saves_of(h: &Harness) -> RecompSaves {
    h.service.get_recomp_saves(ZELDA).await.unwrap()
}

async fn add_saves(h: &Harness, folder: &Path) -> anyhow::Result<Vec<String>> {
    let folder = s(folder);
    h.service.add_recomp_save_folder(ZELDA, Some(&folder)).await
}

#[tokio::test]
async fn only_suggests_a_folder_that_just_shares_a_word_with_the_game_after_install() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let loose = h.folders.app_data.join("MajorasMaskFanRemake");
    write(loose.join("slot.sav"), "another game");
    install_and_wait(&h, ZELDA).await;
    assert_matches(
        &saves_of(&h).await,
        json!({ "resolved": [], "suggestions": [s(loose)] }),
    );
}

#[tokio::test]
async fn adds_a_save_folder_inside_its_own_install_never_playouts_or_another_install() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let install = h.root.join("Zelda 64 Recompiled");
    let in_install = install.join("saves");
    mkdir(&in_install);
    assert_eq!(add_saves(&h, &in_install).await.unwrap(), [s(&in_install)]);
    let other = h.root.join("Other Recomp").join("saves");
    mkdir(&other);
    assert_contains(&err_of(add_saves(&h, &other).await), "PlayOut");
    err_of(add_saves(&h, &h.root).await);
    err_of(add_saves(&h, &install).await);
}

#[tokio::test]
async fn adds_a_save_folder_beside_the_chosen_game_program_outside_the_install_a_setup_program_port(
) {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    // Like Xerenge: its setup put the game in a folder of its own beside it in the Recompilations folder.
    let game_dir = h.root.join("Burnout Revenge");
    let saves = game_dir.join("saves");
    mkdir(&saves);
    let program = game_dir.join("Burnout Revenge.exe");
    write(&program, "MZ");
    let program = s(program);
    let chosen = h.service.set_recomp_executable(ZELDA, Some(&program)).await;
    chosen.unwrap();
    assert_eq!(add_saves(&h, &saves).await.unwrap(), [s(&saves)]);
    // The game folder itself, another recompilation's folder and the Recompilations folder stay refused.
    err_of(add_saves(&h, &game_dir).await);
    let other = h.root.join("Other Recomp").join("saves");
    mkdir(&other);
    assert_contains(&err_of(add_saves(&h, &other).await), "PlayOut");
    err_of(add_saves(&h, &h.root).await);
}

#[tokio::test]
async fn never_opens_the_recompilations_folder_through_a_program_chosen_right_inside_it() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let program = h.root.join("Loose.exe");
    write(&program, "MZ");
    let program = s(program);
    let chosen = h.service.set_recomp_executable(ZELDA, Some(&program)).await;
    chosen.unwrap();
    let other = h.root.join("Other Recomp").join("saves");
    mkdir(&other);
    assert_contains(&err_of(add_saves(&h, &other).await), "PlayOut");
}

#[tokio::test]
async fn finds_a_save_folder_inside_the_install_under_the_excluded_recompilations_folder() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let in_install = h.root.join("Zelda 64 Recompiled").join("saves");
    write(in_install.join("slot1.sav"), "x");
    install_and_wait(&h, ZELDA).await;
    assert_matches(
        &saves_of(&h).await,
        json!({ "resolved": [s(in_install)], "source": "detected" }),
    );
}

#[tokio::test]
async fn finds_the_save_folder_after_install_one_is_used_several_are_suggested() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let only = h.folders.local_app_data.join("Zelda64Recompiled");
    write(only.join("mm.sav"), "x");
    install_and_wait(&h, ZELDA).await;
    let saves = saves_of(&h).await;
    assert_matches(
        &saves,
        json!({ "resolved": [s(&only)], "source": "detected", "suggestions": [] }),
    );
    assert_eq!(saves.saves_dir, s(env.zelda_copy()));
    // A second candidate appears: Find automatically keeps the one in use and suggests the other.
    let second = h.folders.user_profile.join("Saved Games").join("Zelda64");
    write(second.join("b.sav"), "x");
    let saves = h.service.find_recomp_save_folders(ZELDA).await.unwrap();
    assert_matches(
        &saves,
        json!({ "resolved": [s(&only)], "suggestions": [s(&second)] }),
    );
    assert_eq!(h.row().await.save_suggestions, [s(&second)]);
    // Adding the suggestion uses it and stops suggesting it.
    let both = [s(&only), s(&second)];
    assert_eq!(add_saves(&h, &second).await.unwrap(), both);
    assert_matches(
        &saves_of(&h).await,
        json!({ "resolved": both, "source": "user", "suggestions": [] }),
    );
}

#[tokio::test]
async fn refuses_to_add_broad_folders_or_playouts_own_as_save_folders_and_opens_the_copies_folder()
{
    let env = Env::new();
    let opened: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = opened.clone();
    let h = harness(
        &env,
        over(move |d, _| d.open_path = recording_path_action(&seen)),
    );
    install_and_wait(&h, ZELDA).await;
    let refused = err_of(add_saves(&h, &h.folders.app_data).await);
    assert_contains(&refused, "too broad");
    let refused = err_of(add_saves(&h, &env.emu().join("saves")).await);
    assert_contains(&refused, "PlayOut");
    let copies = RecompFolderKind::Copies;
    h.service.open_recomp_folder(ZELDA, copies).await.unwrap();
    assert_eq!(*opened.lock(), [s(env.zelda_copy())]);
    assert!(env.zelda_copy().is_dir());
}

#[tokio::test]
async fn keeps_settings_changed_while_an_update_downloads() {
    let env = Env::new();
    let gate = Gate::new(true);
    let h = harness(
        &env,
        Opts {
            install_gate: Some(gate.clone()),
            ..Opts::default()
        },
    );
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    gate.close();
    h.service.update_recomp(ZELDA).await.unwrap();
    until_eq(2, || async { h.installs().len() }).await;
    h.service.set_recomp_auto_update(ZELDA, true).await.unwrap();
    let saves = app_data_saves(&h);
    mkdir(&saves);
    use_saves(&h, &saves).await;
    h.service.set_recomp_cloud(ZELDA, false).await.unwrap();
    gate.open();
    until_eq("v2.0.0".to_string(), || async {
        h.row().await.installed.tag
    })
    .await;
    let row = h.row().await;
    assert_matches(
        &row.installed,
        json!({ "autoUpdate": true, "saveSource": "user", "prevTag": "v1.0.0" }),
    );
    assert!(!row.installed.cloud.enabled);
    assert_eq!(row.resolved_save_paths, [s(saves)]);
}
