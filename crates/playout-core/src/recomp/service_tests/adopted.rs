//! Recompilation folders no record lists (adopt.rs): listed as installed again when the catalog loads.

use playout_shared::recomp::{RecompExeChosen, RecompImportLauncher, RecompImportedFrom};

use super::*;
use crate::recomp::service::is_installer_record;

fn folder_of(h: &Harness, id: &str, name: &str) -> PathBuf {
    h.root
        .join(safe_recomp_folder(RecompFolderRef { id, name }))
}

async fn rows(h: &Harness) -> Vec<RecompRow> {
    h.service.get_recomp_settings().await.unwrap().rows
}

#[tokio::test]
async fn a_folder_moved_in_from_another_playout_is_installed_after_the_start() {
    let env = Env::new();
    let started_soon = Box::new(|d: &mut RecompServiceDeps, _: &Recorded| {
        d.start_delay_ms = Some(1);
    });
    let h = harness(
        &env,
        Opts {
            over: Some(started_soon),
            ..Opts::default()
        },
    );
    let zelda = folder_of(&h, ZELDA, "Zelda 64: Recompiled");
    write(zelda.join(ZELDA_EXE), "MZ");
    let port = folder_of(&h, OTHER, "MM Port");
    write(port.join("mm.exe"), "MZ");
    write(port.join("play.exe"), "MZ");
    write(h.root.join("Unknown (no-body)").join("x.exe"), "MZ");
    write(
        env.tmp().join("userData").join("logs").join("main.log"),
        &format!(
            "[2026-12-01 20:33:23.272] [info]  (recomp)                 recomp: {ZELDA} installed at v1.0 in C:\\Old\\Zelda\n[2026-12-01 20:34:23.272] [info]  (recomp)                 recomp: launching Majora with {OTHER}: C:\\Old\\MM Port\\play.exe  (cwd C:\\Old\\MM Port, chosen by the user)\n"
        ),
    );
    h.service.start();
    until("both folders to be listed", || async {
        let rows = rows(&h).await;
        rows.len() == 2 && rows.iter().all(|r| r.installed.disk_bytes.is_some())
    })
    .await;
    let rows = rows(&h).await;
    let of = |id: &str| rows.iter().find(|r| r.installed.id == id).unwrap();
    let rec = &of(ZELDA).installed;
    assert_eq!(rec.dir, s(&zelda));
    assert_eq!(rec.exe.as_deref(), Some(ZELDA_EXE));
    // Its version is in PlayOut's log.
    assert_eq!(rec.tag, "v1.0");
    assert_eq!(rec.imported, None);
    assert!(rec
        .published_at
        .as_deref()
        .is_some_and(|at| at.starts_with("2026-12-0")));
    // Nothing says this one's: the newest release is offered.
    let rec = &of(OTHER).installed;
    // The program the player had chosen for it (the log says so) is still the one to start.
    assert_eq!(rec.exe.as_deref(), Some("play.exe"));
    assert_eq!(rec.exe_chosen, Some(RecompExeChosen::User));
    assert_matches(
        &rec.imported,
        json!({ "from": "playout", "versionKnown": false }),
    );
    until("the library's game to have both", || async {
        h.recomp().is_some_and(|r| r.installed.len() == 2)
    })
    .await;
    // Kept in the manifest, and played like any other.
    let manifest = read(h.root.join(".playout").join("recomps.json"));
    assert_contains(&manifest, ZELDA);
    assert_eq!(h.launch_id(ZELDA).await, started_ok());
}

#[tokio::test]
async fn an_uninstalled_recompilation_does_not_come_back() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    write(
        folder_of(&h, ZELDA, "Zelda 64: Recompiled").join(ZELDA_EXE),
        "MZ",
    );
    h.service.refresh_recomp_catalog().await.unwrap();
    assert_eq!(rows(&h).await.len(), 1);
    h.service.uninstall_recomp(ZELDA).await.unwrap();
    h.service.refresh_recomp_catalog().await.unwrap();
    assert!(rows(&h).await.is_empty());
}

#[tokio::test]
async fn an_install_with_a_record_is_left_as_it_is() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let before = rows(&h).await[0].installed.clone();
    // A second folder of it, by hand.
    write(
        h.root.join("Copy (zelda64-zelda64recomp)").join(ZELDA_EXE),
        "MZ",
    );
    h.service.refresh_recomp_catalog().await.unwrap();
    let after = rows(&h).await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].installed.dir, before.dir);
    assert_eq!(after[0].installed.tag, before.tag);
}

#[tokio::test]
async fn the_game_a_setup_program_installed_here_is_played_as_the_game() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let dir = folder_of(&h, SETUP, "Setup Game");
    write(dir.join("Played.exe"), "MZ");
    write(dir.join("setup-game.msi"), "MSI");
    h.service.refresh_recomp_catalog().await.unwrap();
    let rec = rows(&h).await[0].installed.clone();
    assert_eq!(rec.exe.as_deref(), Some("Played.exe"));
    let entry = RecompEntry {
        installer: true,
        ..entry(SETUP)
    };
    assert!(!is_installer_record(&entry, &rec));
}

#[tokio::test]
async fn a_folder_with_only_a_setup_program_starts_that() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    write(
        folder_of(&h, SETUP, "Setup Game").join("Game Setup.exe"),
        "MZ",
    );
    h.service.refresh_recomp_catalog().await.unwrap();
    let rec = rows(&h).await[0].installed.clone();
    assert_eq!(rec.exe.as_deref(), Some("Game Setup.exe"));
    assert_eq!(rec.exe_chosen, None);
}

/// The list of a PlayOut whose Recompilations folder was `old`, as it was before the move.
async fn list_from(h: &Harness, old: &Path) -> Value {
    let file = h.root.join(".playout").join("recomps.json");
    let mut list: Value = serde_json::from_str(&read(&file)).unwrap();
    let rec = &mut list["installed"][ZELDA];
    let at = old.join(Path::new(rec["dir"].as_str().unwrap()).file_name().unwrap());
    rec["dir"] = json!(s(&at));
    rec["gameFiles"] = json!({ "rom": { "path": s(at.join("rom.z64")), "source": "picked" } });
    list["favorites"] = json!([ZELDA]);
    list
}

#[tokio::test]
async fn a_folder_moved_in_with_its_list_keeps_its_record() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let before = rows(&h).await[0].installed.clone();
    let old = env.tmp().join("Old").join("Recompilations");
    let list = list_from(&h, &old).await;
    // Another PlayOut, started with the folder and the list there.
    let env2 = Env::new();
    let h2 = harness(&env2, Opts::default());
    let dir = folder_of(&h2, ZELDA, "Zelda 64: Recompiled");
    write(dir.join(ZELDA_EXE), "MZ");
    write(
        h2.root.join(".playout").join("recomps.json"),
        &list.to_string(),
    );
    h2.service.refresh_recomp_catalog().await.unwrap();
    let rec = rows(&h2).await[0].installed.clone();
    assert_eq!(rec.dir, s(&dir));
    assert_eq!(rec.game_files["rom"].path, s(dir.join("rom.z64")));
    assert_eq!(rec.tag, before.tag);
    assert_eq!(rec.release_files, before.release_files);
}

#[tokio::test]
async fn a_list_moved_in_while_playout_is_open_is_taken_over() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let before = rows(&h).await[0].installed.clone();
    let old = env.tmp().join("Old").join("Recompilations");
    let mut list = list_from(&h, &old).await;
    // Copied, not moved: the old folder is still there. One whose folder was not brought over is not taken.
    write(
        Path::new(list["installed"][ZELDA]["dir"].as_str().unwrap()).join(ZELDA_EXE),
        "MZ",
    );
    list["installed"][OTHER] = list["installed"][ZELDA].clone();
    list["installed"][OTHER]["id"] = json!(OTHER);
    list["installed"][OTHER]["dir"] = json!(s(old.join("MM Port (someone-mmport)")));
    let env2 = Env::new();
    let h2 = harness(&env2, Opts::default());
    h2.service.refresh_recomp_catalog().await.unwrap();
    assert!(rows(&h2).await.is_empty());
    let dir = folder_of(&h2, ZELDA, "Zelda 64: Recompiled");
    write(dir.join(ZELDA_EXE), "MZ");
    let file = h2.root.join(".playout").join("recomps.json");
    write(file.clone(), &list.to_string());
    h2.service.refresh_recomp_catalog().await.unwrap();
    assert_eq!(rows(&h2).await.len(), 1);
    let rec = rows(&h2).await[0].installed.clone();
    assert_eq!(rec.dir, s(&dir));
    assert_eq!(rec.sha256, before.sha256);
    assert_eq!(rec.release_files, before.release_files);
    let kept: Value = serde_json::from_str(&read(&file)).unwrap();
    assert_eq!(kept["favorites"], json!([ZELDA]));
}

#[tokio::test]
async fn a_game_a_setup_program_installed_elsewhere_is_kept() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    write(
        folder_of(&h, SETUP, "Setup Game").join("game-setup-1.0.msi"),
        "MSI",
    );
    let game = env.tmp().join("Games").join("Played.exe");
    write(game.clone(), "MZ");
    write(
        env.tmp().join("userData").join("logs").join("main.log"),
        &format!(
            "[2026-12-01 20:34:23.272] [info]  (recomp)                 recomp: launching Setup Game with {SETUP}: {}  (cwd C:\\X, chosen by the user)\n",
            s(&game)
        ),
    );
    h.service.refresh_recomp_catalog().await.unwrap();
    let rec = rows(&h).await[0].installed.clone();
    assert_eq!(rec.exe, Some(s(&game)));
    assert_eq!(rec.exe_chosen, Some(RecompExeChosen::User));
    assert_eq!(rec.auto_exe, Some(Some("game-setup-1.0.msi".to_string())));
}

#[tokio::test]
async fn an_unfinished_import_is_left_to_its_recovery_and_holds_nothing_up() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    write(folder_of(&h, OTHER, "MM Port").join("mm.exe"), "MZ");
    let to = folder_of(&h, ZELDA, "Zelda 64: Recompiled");
    write(to.join(ZELDA_EXE), "MZ");
    // Moved but not recorded, and something else is at its old place: the recovery needs the catalog.
    let from = env.tmp().join("Old").join("Zelda");
    write(from.join("other.txt"), "x");
    let journal = json!({ "entries": [{
        "from": s(&from), "to": s(&to), "recompId": ZELDA, "phase": "renamed", "since": 1
    }] });
    write(
        h.root.join(".playout").join("import-journal.json"),
        &journal.to_string(),
    );
    h.service.start();
    let refresh = h.service.refresh_recomp_catalog();
    tokio::time::timeout(std::time::Duration::from_secs(20), refresh)
        .await
        .expect("the catalog to load")
        .unwrap();
    let rows = rows(&h).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].installed.id, OTHER);
}

#[test]
fn the_record_of_a_folder_with_an_unknown_version_is_read_back() {
    let from = RecompImportedFrom {
        from: RecompImportLauncher::Playout,
        at: "2026-12-23T00:00:00.000Z".to_string(),
        from_dir: "C:\\R".to_string(),
        version_known: false,
    };
    let text = serde_json::to_string(&from).unwrap();
    assert_eq!(
        serde_json::from_str::<RecompImportedFrom>(&text).unwrap(),
        from
    );
}
