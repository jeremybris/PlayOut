//! Tests of adopt.rs.

use std::collections::HashSet;
use std::path::Path;

use super::adopt::{
    find_unlisted_installs, logged_installs, program_now, LoggedInstall, UnlistedInstalls,
};
use super::catalog::{repo_key, RecompCatalog};
use super::service::stub_entry;

fn file(path: impl AsRef<Path>) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "x").unwrap();
}

/// A catalog of (id, name, the setup program's file name).
fn catalog(entries: &[(&str, &str, Option<&str>)]) -> RecompCatalog {
    let mut c = RecompCatalog {
        entries: Default::default(),
        titles: Default::default(),
        by_repo: Default::default(),
        by_rl: None,
        fetched_at: playout_shared::recomp::RecompCatalogFetchedAt {
            decomp_buddy: None,
            recomplauncher: None,
        },
        offline: Vec::new(),
    };
    for (id, name, setup) in entries {
        let mut e = stub_entry(id, None);
        e.name = name.to_string();
        e.installer = setup.is_some();
        e.asset_pattern = setup.map(str::to_string);
        let repo = c.by_repo.entry(repo_key(e.host, &e.repo)).or_default();
        repo.push(id.to_string());
        c.entries.insert(id.to_string(), e);
    }
    c
}

const XERENGE: &str = "github:shipa-2/xerenge";
const RED_TWO: &str = "github:gminustwo/red_two";
const CRISIS: &str = "github:projectedan/crisislauncher#time-crisis-ii";
const SETUP: &str = "Burnout_Revenge_Installer-win-amd64.exe";

fn known() -> RecompCatalog {
    catalog(&[
        (XERENGE, "Xerenge", Some(SETUP)),
        (RED_TWO, "Red Two", None),
        (CRISIS, "CrisisLauncher", None),
    ])
}

async fn look(root: &Path) -> UnlistedInstalls {
    find_unlisted_installs(root, &known(), &[], &HashSet::new(), &[]).await
}

fn ids(found: &UnlistedInstalls) -> Vec<&str> {
    found.found.iter().map(|f| f.id.as_str()).collect()
}

#[tokio::test]
async fn recognizes_folders_by_the_id_in_their_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    file(root.join("Red Two (gminustwo-red_two)").join("red2.exe"));
    // Another name before the id, a game of a multi-game repository.
    let crisis = "My Crisis (2) (projectedan-crisislauncher-time-crisis-ii)";
    file(root.join(crisis).join("bin").join("CrisisLauncher.exe"));
    let looked = look(root).await;
    assert_eq!(ids(&looked), [CRISIS, RED_TWO]);
    assert!(looked.found[0].dir.ends_with(crisis));
    assert!(looked.left_out.is_empty());
}

#[tokio::test]
async fn recognizes_a_renamed_folder_by_its_setup_program() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("Burnout Revenge");
    file(dir.join(SETUP));
    file(dir.join("Burnout Revenge.exe"));
    let looked = look(tmp.path()).await;
    assert_eq!(ids(&looked), [XERENGE]);
    assert_eq!(looked.found[0].setup.as_deref(), Some(SETUP));
    // Two recompilations that come as a setup program of that name: which one it is cannot be told.
    let two = catalog(&[
        (XERENGE, "Xerenge", Some(SETUP)),
        ("github:a/fork", "Fork", Some(SETUP)),
    ]);
    let looked = find_unlisted_installs(tmp.path(), &two, &[], &HashSet::new(), &[]).await;
    assert!(looked.found.is_empty());
    assert_eq!(looked.left_out, ["Burnout Revenge"]);
}

#[tokio::test]
async fn recognizes_a_renamed_folder_by_the_repository_its_project_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("Spy game");
    file(dir.join("red2.exe"));
    let profile = r#"{ "name": "Red Two", "repo": "GminusTwo/Red_Two", "version": "1.5.4" }"#;
    std::fs::write(dir.join("recomplauncher.json"), profile).unwrap();
    let looked = look(tmp.path()).await;
    assert_eq!(ids(&looked), [RED_TWO]);
    assert_eq!(looked.found[0].told_tag.as_deref(), Some("1.5.4"));
}

#[tokio::test]
async fn leaves_out_what_it_does_not_recognize() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Not in the catalogs, no id in the name, no program in it.
    file(root.join("Some Game (nobody-nothing)").join("game.exe"));
    file(root.join("Red Two").join("red2.exe"));
    file(root.join("Red Two (gminustwo-red_two)").join("saves.dat"));
    // PlayOut's own folder and an install under way are not even looked at, nor is a file.
    file(root.join(".playout").join("7zr.exe"));
    file(
        root.join("Red Two (gminustwo-red_two).staging")
            .join("red2.exe"),
    );
    file(root.join("setup.exe"));
    let looked = look(root).await;
    assert!(looked.found.is_empty());
    assert_eq!(
        looked.left_out,
        [
            "Red Two",
            "Red Two (gminustwo-red_two)",
            "Some Game (nobody-nothing)"
        ]
    );
}

#[tokio::test]
async fn never_takes_a_listed_recompilation_or_a_folder_a_record_owns() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("Red Two (gminustwo-red_two)");
    file(dir.join("red2.exe"));
    let listed = HashSet::from([RED_TWO.to_string()]);
    let looked = find_unlisted_installs(tmp.path(), &known(), &[], &listed, &[]).await;
    assert!(looked.found.is_empty());
    let claimed = [dir.to_string_lossy().to_uppercase()];
    let claimed = if cfg!(windows) {
        claimed
    } else {
        [dir.to_string_lossy().into_owned()]
    };
    let looked = find_unlisted_installs(tmp.path(), &known(), &[], &HashSet::new(), &claimed).await;
    assert_eq!(looked, UnlistedInstalls::default());
}

#[tokio::test]
async fn of_two_folders_of_one_recompilation_takes_the_one_playout_named() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    file(root.join("Copy (gminustwo-red_two)").join("red2.exe"));
    file(root.join("Other copy (gminustwo-red_two)").join("red2.exe"));
    assert!(look(root).await.found.is_empty());
    file(root.join("Red Two (gminustwo-red_two)").join("red2.exe"));
    let looked = look(root).await;
    assert_eq!(ids(&looked), [RED_TWO]);
    assert!(looked.found[0].dir.ends_with("Red Two (gminustwo-red_two)"));
    assert_eq!(looked.left_out.len(), 2);
}

#[test]
fn reads_the_last_version_of_each_from_the_log() {
    let log = r"
[2026-12-01 20:33:23.272] [info]  (recomp)                 recomp: github:a/one installed at v1.18 in C:\Games\PlayOut\Recompilations\One (a-one)
[2026-12-02 07:13:46.689] [info] (recomp)                 recomp: github:b/two#x updated at 1.9 in C:\Rec in\Two (b-two-x) (pinned)
[2026-12-03 17:21:19.759] [info]  (recomp)                 recomp: github:a/one updated at v1.19 in C:\Games\PlayOut\Recompilations\One (a-one)
[2026-12-03 17:21:19.760] [info]  (recomp)                 recomp: github:c/three installed at v3 in C:\R\Three (c-three)
[2026-12-03 17:21:19.761] [info]  (recomp)                 github:c/three: uninstalled from C:\R\Three (c-three)
[2026-12-03 17:21:19.762] [warn]  (recomp)                 recomp: update check of github:a/one failed (no net in here)
[2026-12-03 17:21:19.763] [info]  (launcher)               recomp: github:a/one updated at v9 in C:\R\x
";
    let found = logged_installs(log);
    let version = |tag: &str, pinned| LoggedInstall {
        tag: Some(tag.to_string()),
        at: found
            .values()
            .find(|i| i.tag.as_deref() == Some(tag))
            .unwrap()
            .at
            .clone(),
        pinned,
        ..Default::default()
    };
    assert_eq!(found.len(), 2);
    assert_eq!(found["github:a/one"], version("v1.19", false));
    assert_eq!(found["github:b/two#x"], version("1.9", true));
}

#[tokio::test]
async fn finds_the_program_last_started_from_the_log() {
    let log = r"
[t] [info]  (recomp)                 recomp: launching Gravity with me with github:a/one: C:\Old\One (a-one)\bin\Game 2.exe --rom C:\x.exe (cwd C:\Old\One (a-one), chosen by the user)
[t] [info]  (recomp)                 recomp: launching Two: The Game with github:b/two#x: C:\Old\Two\two.exe  (cwd C:\Old\Two)
";
    let found = logged_installs(log);
    let one = &found["github:a/one"];
    assert_eq!(
        one.program.as_deref(),
        Some(r"C:\Old\One (a-one)\bin\Game 2.exe")
    );
    assert!(one.chosen);
    let two = &found["github:b/two#x"];
    assert_eq!(two.program.as_deref(), Some(r"C:\Old\Two\two.exe"));
    assert!(!two.chosen);

    let tmp = tempfile::tempdir().unwrap();
    file(tmp.path().join("Game 2.exe"));
    let was = one.program.as_deref().unwrap();
    assert_eq!(
        program_now(tmp.path(), was).await.as_deref(),
        Some("Game 2.exe")
    );
    file(tmp.path().join("bin").join("Game 2.exe"));
    let now = program_now(tmp.path(), was).await.unwrap();
    assert_eq!(now.replace('\\', "/"), "bin/Game 2.exe");
    assert_eq!(program_now(tmp.path(), "C:/gone.exe").await, None);
}

#[tokio::test]
async fn recognizes_one_the_catalogs_dropped_since() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("Athelas (shagg88-athelas-the-return)");
    file(dir.join("Athelas.exe"));
    assert!(look(tmp.path()).await.found.is_empty());
    let past = ["github:shagg88/athelas#the-return".to_string()];
    let looked = find_unlisted_installs(tmp.path(), &known(), &past, &HashSet::new(), &[]).await;
    assert_eq!(ids(&looked), [past[0].as_str()]);
}

#[test]
fn reads_when_each_was_installed_as_utc() {
    let line = |head: &str| {
        let log = format!("{head} [info]  (recomp)                 recomp: github:a/one installed at nightly in C:\\One");
        logged_installs(&log)["github:a/one"].at.clone()
    };
    let at = line("[2026-12-01 20:33:23.272]").unwrap();
    let local = chrono::DateTime::parse_from_rfc3339(&at)
        .unwrap()
        .with_timezone(&chrono::Local);
    assert!(at.ends_with('Z'), "{at}");
    assert_eq!(
        local.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        "2026-12-01 20:33:23.272"
    );
    assert_eq!(line("[no time]"), None);
}
