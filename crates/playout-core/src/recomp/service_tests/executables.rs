//! service.test.ts: "the program it starts".

use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::RecompFolderKind;
use playout_shared::recomp::{RecompExeChosen, RecompExecutableSource, RecompExecutables};
use serde_json::json;

use super::*;
use crate::recomp::state::create_recomp_state;

fn write_exe(path: PathBuf) -> String {
    write(&path, "MZ");
    s(path)
}

/// `join('bin', 'Other.exe')`.
fn bin_other() -> String {
    s(Path::new("bin").join("Other.exe"))
}

async fn set_exe(h: &Harness, id: &str, path: Option<&str>) -> anyhow::Result<RecompExecutables> {
    h.service.set_recomp_executable(id, path).await
}

async fn list(h: &Harness, id: &str) -> RecompExecutables {
    h.service.list_recomp_executables(id).await.unwrap()
}

/// The candidates' paths and notes.
fn candidates(view: &RecompExecutables) -> Vec<(&str, Option<&str>)> {
    let all = view.candidates.iter();
    all.map(|c| (c.path.as_str(), c.note.as_deref())).collect()
}

#[tokio::test]
async fn lists_the_programs_and_starts_one_chosen_in_the_folder_in_its_own_folder() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let dir = h.dir_of(ZELDA).await;
    write_exe(dir.join("bin").join("Other.exe"));
    write_exe(dir.join("unins000.exe"));
    let before = list(&h, ZELDA).await;
    assert_matches(&before, json!({ "current": ZELDA_EXE, "source": "auto" }));
    assert_eq!(
        candidates(&before),
        [
            (ZELDA_EXE, None),
            (bin_other().as_str(), None),
            ("unins000.exe", Some("Uninstaller"))
        ]
    );
    let view = set_exe(&h, ZELDA, Some(&bin_other())).await.unwrap();
    assert_matches(
        &view,
        json!({ "current": bin_other(), "source": "user", "auto": ZELDA_EXE, "outside": false }),
    );
    assert_eq!(
        serde_json::to_value(h.events().last()).unwrap(),
        json!({ "event": "recomp:changed", "payload": { "ids": [ZELDA] } })
    );
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    let run = h.spawned().remove(0);
    assert_eq!(run.file, s(dir.join("bin").join("Other.exe")));
    assert_eq!(run.args, ["--rom".to_string(), s(&h.rom)]);
    // A program in a subfolder still runs in the install folder (game files are placed relative to it).
    assert_eq!(run.options.cwd, dir);
    assert_eq!(h.tracked(), 1);
}

#[tokio::test]
async fn opens_the_folder_of_the_program_in_use_and_finds_a_folder_renamed_by_hand() {
    let env = Env::new();
    let opened: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = opened.clone();
    let h = harness(
        &env,
        over(move |d, _| d.open_path = recording_path_action(&seen)),
    );
    let open = || async {
        let install = RecompFolderKind::Install;
        let done = h.service.open_recomp_folder(ZELDA, install).await;
        done.unwrap();
        opened.lock().last().cloned().expect("an opened folder")
    };
    install_and_wait(&h, ZELDA).await;
    let dir = h.dir_of(ZELDA).await;
    assert_eq!(open().await, s(&dir));
    write_exe(dir.join("bin").join("Other.exe"));
    set_exe(&h, ZELDA, Some(&bin_other())).await.unwrap();
    assert_eq!(open().await, s(dir.join("bin")));
    // Renamed by hand: the record follows it (the folder holding its program) and the program's folder opens.
    let renamed = dir.parent().unwrap().join("Renamed by hand");
    std::fs::rename(&dir, &renamed).unwrap();
    assert_eq!(open().await, s(renamed.join("bin")));
}

#[tokio::test]
async fn starts_a_program_chosen_outside_the_folder_and_refuses_one_that_went() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let games = env.tmp().join("Games").join("MM");
    let outside = write_exe(games.join("MM.exe"));
    assert_matches(
        &set_exe(&h, ZELDA, Some(&outside)).await.unwrap(),
        json!({ "current": outside, "outside": true, "source": "user" }),
    );
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    assert_eq!(h.spawned()[0].file, outside);
    assert_eq!(h.spawned()[0].options.cwd, games);
    std::fs::remove_file(&outside).unwrap();
    h.child(0).emit_exit(Some(0), None);
    until("the start to be refused", || async {
        let result = h.launch_id(ZELDA).await;
        matches(&result, json!({ "ok": false, "reason": "failed" }))
            && matches!(&result, RecompLaunchResult::Failed { message, .. }
                if message.contains("no longer there"))
    })
    .await;
    assert_eq!(h.spawned().len(), 1);
}

#[tokio::test]
async fn refuses_what_is_not_an_existing_program_and_keeps_the_choice_as_it_was() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let dir = h.dir_of(ZELDA).await;
    write(dir.join("readme.txt"), "x");
    write_exe(env.tmp().join("Elsewhere.exe"));
    let refused = |id: &'static str, path: PathBuf| {
        let h = &h;
        async move { err_of(set_exe(h, id, Some(&s(path))).await) }
    };
    assert_contains(
        &refused(ZELDA, dir.join("readme.txt")).await,
        "not a program",
    );
    assert_contains(&refused(ZELDA, dir.join("Gone.exe")).await, "was not found");
    assert_contains(
        &refused(ZELDA, Path::new("..").join("..").join("Elsewhere.exe")).await,
        "not in the recompilation's folder",
    );
    assert_contains(&refused(OTHER, dir.join("x.exe")).await, "not installed");
    assert_matches(
        &list(&h, ZELDA).await,
        json!({ "current": ZELDA_EXE, "source": "auto" }),
    );
}

#[tokio::test]
async fn turns_a_setup_program_port_into_a_tracked_game_once_its_game_program_is_chosen() {
    const INSTALLER: &str = "Setup_Game_Installer-win-amd64.exe";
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
            releases: with_releases(vec![release_of("v1", "2026-01-01T00:00:00Z", INSTALLER)]),
            ..Opts::default()
        },
    );
    install_and_wait(&h, SETUP).await;
    assert_eq!(h.launch().await, started_ok());
    assert!(h.spawned()[0].file.ends_with(INSTALLER));
    assert_eq!(h.tracked(), 0);
    // The setup put the game in the user's Games folder: the user chooses it.
    let games = env.tmp().join("profile").join("Games").join("Setup Game");
    let game = write_exe(games.join("SetupGame.exe"));
    set_exe(&h, SETUP, Some(&game)).await.unwrap();
    assert_eq!(h.launch().await, started_ok());
    assert_eq!(h.spawned()[1].file, game);
    assert_eq!(h.spawned()[1].options.cwd, games);
    assert_eq!(h.tracked(), 1);
    // Automatic: the setup program again (not tracked).
    h.child(1).emit_exit(Some(0), None);
    until("Automatic", || async {
        set_exe(&h, SETUP, None)
            .await
            .is_ok_and(|view| view.source == RecompExecutableSource::Auto)
    })
    .await;
    assert_eq!(list(&h, SETUP).await.current.as_deref(), Some(INSTALLER));
}

#[tokio::test]
async fn chooses_through_the_file_picker_programs_only_opening_in_the_folder() {
    let env = Env::new();
    let outside = env.tmp().join("Games").join("MM").join("MM.exe");
    let dialogs = Arc::new(FakeDialogs {
        file: Mutex::new(Some(outside.clone())),
        ..FakeDialogs::default()
    });
    let given = dialogs.clone();
    let h = harness(&env, over(move |d, _| d.dialog = given));
    install_and_wait(&h, ZELDA).await;
    write_exe(outside.clone());
    let picked = h.service.pick_recomp_executable(ZELDA).await.unwrap();
    assert_matches(&picked, json!({ "current": s(&outside), "source": "user" }));
    {
        let asked = dialogs.asked.lock();
        let filters = asked[0].filters.as_deref().expect("filters");
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].name, "Programs");
        assert_eq!(filters[0].extensions, ["exe"]);
    }
    let opened_on = dialogs.asked.lock()[0].default_path.clone();
    assert_eq!(opened_on, Some(s(h.dir_of(ZELDA).await)));
    // Cancelled: nothing changes.
    *dialogs.file.lock() = None;
    let picked = h.service.pick_recomp_executable(ZELDA).await.unwrap();
    assert_eq!(picked.current, Some(s(&outside)));
}

#[tokio::test]
async fn keeps_the_choice_over_an_update_while_its_file_is_there_else_goes_back_to_playouts_pick() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    let dir = h.dir_of(ZELDA).await;
    write_exe(dir.join("bin").join("Other.exe"));
    set_exe(&h, ZELDA, Some(&bin_other())).await.unwrap();
    install_and_wait(&h, ZELDA).await;
    assert_eq!(h.install_tags().last().unwrap(), "v2.0.0");
    assert_matches(
        &list(&h, ZELDA).await,
        json!({ "current": bin_other(), "source": "user", "auto": ZELDA_EXE }),
    );
    std::fs::remove_file(dir.join("bin").join("Other.exe")).unwrap();
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    assert_matches(
        &list(&h, ZELDA).await,
        json!({ "current": ZELDA_EXE, "source": "auto" }),
    );
}

#[tokio::test]
async fn goes_back_to_playouts_pick_with_automatic_and_an_uninstall_forgets_the_choice() {
    let env = Env::new();
    let h = harness(
        &env,
        Opts {
            shipped: Some(|_| vec!["Other.exe"]),
            ..Opts::default()
        },
    );
    install_and_wait(&h, ZELDA).await;
    let dir = h.dir_of(ZELDA).await;
    // Two programs the release shipped could be the game: UP asks.
    let asks = json!({ "reason": "choose-exe" });
    assert_matches(&h.launch_id(ZELDA).await, asks.clone());
    set_exe(&h, ZELDA, Some("Other.exe")).await.unwrap();
    assert_matches(
        &set_exe(&h, ZELDA, None).await.unwrap(),
        json!({ "current": ZELDA_EXE, "source": "auto" }),
    );
    // Automatic is the player accepting PlayOut's pick: UP starts it without asking.
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    assert_eq!(h.spawned()[0].file, s(dir.join(ZELDA_EXE)));
    assert_eq!(h.spawned()[0].options.cwd, dir);
    h.child(0).emit_exit(Some(0), None);
    until("the other program to be chosen", || async {
        set_exe(&h, ZELDA, Some("Other.exe"))
            .await
            .is_ok_and(|view| view.source == RecompExecutableSource::User)
    })
    .await;
    // PORT-NOTE: added wait. Node had the after-play work of the closed game done by here; it is what frees the
    // recompilation for the uninstall.
    until("the uninstall", || async {
        h.service.uninstall_recomp(ZELDA).await.is_ok()
    })
    .await;
    install_and_wait(&h, ZELDA).await;
    assert_eq!(list(&h, ZELDA).await.source, RecompExecutableSource::Auto);
    // ...and the confirmation: UP asks again.
    assert_matches(&h.launch_id(ZELDA).await, asks);
}

#[tokio::test]
async fn asks_which_program_starts_the_game_when_several_could_then_starts_the_one_picked_without_asking_again(
) {
    let env = Env::new();
    let h = harness(
        &env,
        Opts {
            shipped: Some(|_| vec!["Editor.exe", "unins000.exe"]),
            ..Opts::default()
        },
    );
    install_and_wait(&h, ZELDA).await;
    let dir = h.dir_of(ZELDA).await;
    let result = h.launch_id(ZELDA).await;
    let RecompLaunchResult::ChooseExe {
        recomp_id,
        executables,
    } = &result
    else {
        panic!("expected choose-exe, got {result:?}");
    };
    assert_eq!(recomp_id, ZELDA);
    assert_eq!(executables.source, RecompExecutableSource::Auto);
    assert_eq!(
        candidates(executables),
        [
            (ZELDA_EXE, None),
            ("Editor.exe", None),
            ("unins000.exe", Some("Uninstaller"))
        ]
    );
    let auto: Vec<bool> = executables.candidates.iter().map(|c| c.auto).collect();
    assert_eq!(auto, [true, false, false]);
    // Nothing started, no game files placed, and the start is not left reserved.
    assert_eq!(h.spawned().len(), 0);
    assert_eq!(h.tracked(), 0);
    assert_matches(&h.launch_id(ZELDA).await, json!({ "reason": "choose-exe" }));
    set_exe(&h, ZELDA, Some("Editor.exe")).await.unwrap();
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    assert_eq!(h.spawned()[0].file, s(dir.join("Editor.exe")));
    h.child(0).emit_exit(Some(0), None);
    // Later starts use the pick without asking.
    until("a second start", || async {
        h.launch_id(ZELDA).await == started_ok()
    })
    .await;
    assert_eq!(h.spawned()[1].file, s(dir.join("Editor.exe")));
}

#[tokio::test]
async fn does_not_ask_for_programs_the_release_did_not_ship_game_files_copied_in_the_players_own() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let dir = h.dir_of(ZELDA).await;
    write_exe(dir.join("OriginalGame.exe"));
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    assert_eq!(h.spawned()[0].file, s(dir.join(ZELDA_EXE)));
}

#[tokio::test]
async fn does_not_ask_after_playouts_pick_has_started_the_game_also_after_an_update_that_keeps_it()
{
    let env = Env::new();
    let h = harness(
        &env,
        Opts {
            shipped: Some(|tag| match tag {
                "v2.0.0" => vec!["Editor.exe"],
                _ => vec![],
            }),
            ..Opts::default()
        },
    );
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    let changes = h.changes();
    h.child(0).emit_exit(Some(0), None);
    until_eq(Some(RecompExeChosen::Confirmed), || async {
        h.row().await.installed.exe_chosen
    })
    .await;
    // PORT-NOTE: added wait. The program is confirmed at its start; the update below needs its session ended too.
    changed_since(&h, changes).await;
    install_and_wait(&h, ZELDA).await;
    assert_eq!(h.install_tags().last().unwrap(), "v2.0.0");
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    let dir = h.dir_of(ZELDA).await;
    assert_eq!(h.spawned()[1].file, s(dir.join(ZELDA_EXE)));
}

#[tokio::test]
async fn does_not_ask_when_the_only_other_programs_are_helpers() {
    let env = Env::new();
    let h = harness(
        &env,
        Opts {
            shipped: Some(|_| {
                vec![
                    "unins000.exe",
                    "crashpad_handler.exe",
                    "assets/extractor/ZAPD.exe",
                    "tools/wadgen.exe",
                    "oalinst.exe",
                    "windowsdesktop-runtime-8.0.0-win-x64.exe",
                ]
            }),
            ..Opts::default()
        },
    );
    install_and_wait(&h, ZELDA).await;
    let dir = h.dir_of(ZELDA).await;
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
    assert_eq!(h.spawned()[0].file, s(dir.join(ZELDA_EXE)));
}

#[tokio::test]
async fn starts_an_installed_version_when_the_chosen_one_is_not_installed() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, OTHER).await;
    let set = h.service.set_preferred_recomp(&h.game_id, ZELDA).await;
    set.unwrap();
    assert_matches(
        &h.recomp(),
        json!({ "preferred": ZELDA, "installed": [OTHER] }),
    );
    assert_eq!(h.launch().await, started_ok());
    let dir = h.dir_of(OTHER).await;
    assert_eq!(h.spawned()[0].file, s(dir.join(ZELDA_EXE)));
}

// Port-only: TS looked the program up again only when the pick was not in the record (`=== undefined`), not when
// PlayOut had none (`null`). A record read from the file always has it: parseRecompManifest gives `str(v.autoExe)`,
// `null` for a missing field too, so only a record this run made itself can lack it.
#[tokio::test]
async fn automatic_looks_for_the_program_only_when_the_pick_before_the_choice_is_not_known() {
    let found = Some(ZELDA_EXE.to_string());
    for (from_file, auto_exe, expected) in [
        (false, None, found),
        (false, Some(None), None),
        (true, None, None),
        (true, Some(None), None),
    ] {
        let env = Env::new();
        let root = env.root();
        let dir = root.join("Zelda 64 Recompiled");
        write_exe(dir.join(ZELDA_EXE));
        write_exe(dir.join("bin").join("Other.exe"));
        let mut record = installed_record(ZELDA, &dir, "v1.0.0");
        record.exe = Some(bin_other());
        record.exe_chosen = Some(RecompExeChosen::User);
        record.auto_exe = auto_exe;
        let state = create_recomp_state(&root);
        state
            .update(move |m| {
                m.saves_migrated = true;
                m.installed.insert(ZELDA.to_string(), record);
            })
            .await
            .unwrap();
        let h = harness(&env, Opts::default());
        if !from_file {
            // The state that made the record still has it as it was made.
            h.service.set_state(state);
        }
        set_exe(&h, ZELDA, None).await.unwrap();
        let saved = create_recomp_state(&h.root).read().await.unwrap();
        let record = &saved.installed[ZELDA];
        assert_eq!(record.exe, expected);
        assert_eq!(record.exe_chosen, Some(RecompExeChosen::Confirmed));
    }
}
