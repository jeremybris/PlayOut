// Port of src/main/recomp/executables.test.ts.

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use playout_shared::recomp::{
    InstalledRecomp, RecompEntry, RecompExeChosen, RecompExecutable, RecompExecutableSource,
    RecompExecutables,
};
use serde_json::json;
use tempfile::TempDir;

use super::executables::{
    automatic_exe, carry_exe_choice, check_exe_choice, choose_exe, confirm_exe, exe_unclear,
    list_executables, program_of, ProgramOf, WarnLog, EXE_LIST_MAX,
};

struct Fixture {
    /// Removes the folder when the test ends (the TS `afterEach`).
    _tmp: TempDir,
    tmp: PathBuf,
    dir: PathBuf,
}

fn fixture() -> Fixture {
    let holder = tempfile::Builder::new()
        .prefix("playout-recomp-exes-")
        .tempdir()
        .expect("a temp folder");
    // The folder's real name (a temp folder may be reached through a link, or a short Windows name).
    let tmp = std::fs::canonicalize(holder.path())
        .map(|p| {
            let text = p.to_string_lossy().into_owned();
            PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
        })
        .unwrap_or_else(|_| holder.path().to_path_buf());
    let dir = tmp.join("Recompilations").join("Burnout");
    std::fs::create_dir_all(&dir).expect("the install folder");
    Fixture {
        _tmp: holder,
        tmp,
        dir,
    }
}

fn touch(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("the file's folder");
    }
    std::fs::write(path, "MZ").expect("the file");
    path.to_path_buf()
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// `join(...)` as the text the TS compared with.
fn joined(parts: &[&str]) -> String {
    text(parts.iter().collect::<PathBuf>())
}

/// The TS `record(over)`: `over` changes the record after it is made.
fn record_with(dir: &Path, over: impl FnOnce(&mut InstalledRecomp)) -> InstalledRecomp {
    let mut rec: InstalledRecomp = serde_json::from_value(json!({
        "id": "github:x/burnout",
        "dir": text(dir),
        "tag": "v1",
        "asset": "Burnout.zip",
        "downloadBytes": 1,
        "diskBytes": 1,
        "sha256": "",
        "verified": "unverified",
        "exe": "Burnout.exe",
        "installedAt": "2026-01-01T00:00:00Z",
        "updatedAt": "2026-01-01T00:00:00Z",
        "releaseFiles": ["burnout.exe"],
        "autoUpdate": false,
        "gameFiles": {},
        "savePaths": [],
        "saveSource": null,
        // state.ts defaultCloudState()
        "cloud": {
            "enabled": true,
            "syncedHash": null,
            "localHash": null,
            "syncedAt": null,
            "pending": false,
            "error": null,
            "conflict": null
        },
        "prevTag": null
    }))
    .expect("an installed recompilation");
    over(&mut rec);
    rec
}

fn record(dir: &Path) -> InstalledRecomp {
    record_with(dir, |_| {})
}

fn user_choice(exe: &str, auto_exe: Option<&str>) -> impl FnOnce(&mut InstalledRecomp) {
    let (exe, auto_exe) = (exe.to_string(), auto_exe.map(str::to_string));
    move |rec| {
        rec.exe = Some(exe);
        rec.exe_chosen = Some(RecompExeChosen::User);
        rec.auto_exe = auto_exe.map(Some);
    }
}

/// `{ name: 'Burnout Recompiled', game: 'Burnout Revenge', repo: 'x/burnout' }`, as a whole catalog entry.
fn entry() -> RecompEntry {
    serde_json::from_value(json!({
        "id": "github:x/burnout",
        "name": "Burnout Recompiled",
        "game": "Burnout Revenge",
        "systemId": "xbox360",
        "console": "Xbox 360",
        "host": "github",
        "repo": "x/burnout",
        "repoUrl": "https://github.com/x/burnout",
        "author": "x",
        "blurb": "",
        "description": "",
        "features": [],
        "tags": [],
        "latestTag": null,
        "released": null,
        "downloadBytes": null,
        "stars": null,
        "downloads": null,
        "license": null,
        "completeness": null,
        "recommended": false,
        "assetPattern": null,
        "exe": null,
        "installer": false,
        "scannedSha256": null,
        "needs": [],
        "setupNotes": [],
        "savePaths": [],
        "iconUrl": null,
        "coverUrl": null,
        "heroUrl": null,
        "archived": false,
        "sources": []
    }))
    .expect("a catalog entry")
}

#[derive(Default)]
struct SpyLog {
    warned: Mutex<Vec<String>>,
}

impl WarnLog for SpyLog {
    fn warn(&self, message: &str) {
        self.warned.lock().push(message.to_string());
    }
}

async fn refusal(rec: &InstalledRecomp, path: &str) -> String {
    check_exe_choice(rec, path)
        .await
        .expect_err("the choice is refused")
        .to_string()
}

// ---- checkExeChoice ----

#[tokio::test]
async fn check_exe_choice_stores_a_program_in_the_folder_relative_and_one_elsewhere_in_full() {
    let fx = fixture();
    let dir = &fx.dir;
    touch(dir.join("bin").join("Burnout.exe"));
    let outside = touch(
        fx.tmp
            .join("Games")
            .join("Burnout Revenge")
            .join("BurnoutRevenge.exe"),
    );
    let rec = record(dir);
    assert_eq!(
        check_exe_choice(&rec, &text(dir.join("bin").join("Burnout.exe")))
            .await
            .unwrap(),
        joined(&["bin", "Burnout.exe"])
    );
    assert_eq!(
        check_exe_choice(&rec, &joined(&["bin", "Burnout.exe"]))
            .await
            .unwrap(),
        joined(&["bin", "Burnout.exe"])
    );
    assert_eq!(
        check_exe_choice(&rec, &text(&outside)).await.unwrap(),
        text(&outside)
    );
}

#[tokio::test]
async fn check_exe_choice_refuses_what_is_not_an_existing_exe_file_and_a_relative_path_out_of_the_folder(
) {
    let fx = fixture();
    let dir = &fx.dir;
    touch(dir.join("readme.txt"));
    touch(fx.tmp.join("Other.exe"));
    std::fs::create_dir(dir.join("folder.exe")).unwrap();
    let rec = record(dir);
    assert!(refusal(&rec, "  ").await.contains("Choose a program"));
    assert!(refusal(&rec, &text(dir.join("readme.txt")))
        .await
        .contains("is not a program"));
    assert!(refusal(&rec, &text(dir.join("Missing.exe")))
        .await
        .contains("was not found"));
    assert!(refusal(&rec, &text(dir.join("folder.exe")))
        .await
        .contains("was not found"));
    assert!(refusal(&rec, &joined(&["..", "..", "Other.exe"]))
        .await
        .contains("is not in the recompilation's folder"));
}

// ---- choosing and Automatic ----

#[test]
fn choosing_keeps_playouts_pick_aside_and_goes_back_to_it() {
    let fx = fixture();
    let mut rec = record_with(&fx.dir, |r| {
        r.exe = Some("Burnout_Installer-win-amd64.exe".to_string())
    });
    choose_exe(&mut rec, "D:\\Games\\Burnout\\Burnout.exe");
    assert_eq!(rec.exe.as_deref(), Some("D:\\Games\\Burnout\\Burnout.exe"));
    assert_eq!(rec.exe_chosen, Some(RecompExeChosen::User));
    assert_eq!(
        rec.auto_exe.clone().flatten().as_deref(),
        Some("Burnout_Installer-win-amd64.exe")
    );
    // A second choice keeps the first pick aside, not the first choice.
    choose_exe(&mut rec, "bin\\Other.exe");
    assert_eq!(
        rec.auto_exe.clone().flatten().as_deref(),
        Some("Burnout_Installer-win-amd64.exe")
    );
    automatic_exe(&mut rec, None);
    assert_eq!(rec.exe.as_deref(), Some("Burnout_Installer-win-amd64.exe"));
    // Automatic: the player accepted PlayOut's pick.
    assert_eq!(rec.exe_chosen, Some(RecompExeChosen::Confirmed));
    assert_eq!(rec.auto_exe, None);
    assert_eq!(
        program_of(&rec, None),
        ProgramOf {
            program: Some("Burnout_Installer-win-amd64.exe".to_string()),
            source: RecompExecutableSource::Auto,
        }
    );
}

#[test]
fn starts_the_users_choice_over_the_developers_program_else_the_developers_over_playouts_pick() {
    let fx = fixture();
    assert_eq!(
        program_of(&record(&fx.dir), None),
        ProgramOf {
            program: Some("Burnout.exe".to_string()),
            source: RecompExecutableSource::Auto,
        }
    );
    assert_eq!(
        program_of(&record(&fx.dir), Some("game/Dev.exe")),
        ProgramOf {
            program: Some("game/Dev.exe".to_string()),
            source: RecompExecutableSource::Developer,
        }
    );
    assert_eq!(
        program_of(
            &record_with(&fx.dir, user_choice("Mine.exe", Some("Burnout.exe"))),
            Some("Dev.exe")
        ),
        ProgramOf {
            program: Some("Mine.exe".to_string()),
            source: RecompExecutableSource::User,
        }
    );
}

// ---- carryExeChoice ----

#[tokio::test]
async fn carry_exe_choice_keeps_a_choice_whose_file_is_still_there_inside_at_the_same_path_or_outside(
) {
    let fx = fixture();
    let log = SpyLog::default();
    touch(fx.dir.join("bin").join("Game.exe"));
    let outside = touch(fx.tmp.join("Games").join("Game.exe"));
    for chosen in [joined(&["bin", "Game.exe"]), text(&outside)] {
        let mut next = record_with(&fx.dir, |r| r.exe = Some("Burnout.exe".to_string()));
        let prior = record_with(&fx.dir, user_choice(&chosen, Some("Old.exe")));
        carry_exe_choice(&mut next, Some(&prior), &log).await;
        assert_eq!(next.exe.as_deref(), Some(chosen.as_str()));
        assert_eq!(next.exe_chosen, Some(RecompExeChosen::User));
        assert_eq!(
            next.auto_exe.clone().flatten().as_deref(),
            Some("Burnout.exe")
        );
    }
    assert!(log.warned.lock().is_empty());
}

#[tokio::test]
async fn carry_exe_choice_drops_a_choice_whose_file_went_and_logs_it() {
    let fx = fixture();
    let log = SpyLog::default();
    let mut next = record_with(&fx.dir, |r| r.exe = Some("Burnout.exe".to_string()));
    let prior = record_with(&fx.dir, user_choice(&joined(&["bin", "Gone.exe"]), None));
    carry_exe_choice(&mut next, Some(&prior), &log).await;
    assert_eq!(next.exe.as_deref(), Some("Burnout.exe"));
    assert_eq!(next.exe_chosen, None);
    let warned = log.warned.lock();
    assert_eq!(warned.len(), 1);
    assert!(warned[0].contains("Gone.exe"));
}

#[tokio::test]
async fn carry_exe_choice_leaves_playouts_pick_alone_when_nothing_was_chosen() {
    let fx = fixture();
    let log = SpyLog::default();
    let mut next = record_with(&fx.dir, |r| r.exe = Some("New.exe".to_string()));
    let prior = record_with(&fx.dir, |r| r.exe = Some("Burnout.exe".to_string()));
    carry_exe_choice(&mut next, Some(&prior), &log).await;
    assert_eq!(
        next,
        record_with(&fx.dir, |r| r.exe = Some("New.exe".to_string()))
    );
}

// ---- listExecutables ----

#[tokio::test]
async fn list_executables_lists_every_program_the_likely_game_first_and_the_others_marked_last() {
    let fx = fixture();
    let dir = &fx.dir;
    touch(dir.join("Burnout.exe"));
    touch(dir.join("tools").join("shadercompiler.exe"));
    touch(dir.join("unins000.exe"));
    touch(dir.join("crashpad_handler.exe"));
    touch(dir.join("redist").join("vc_redist.x64.exe"));
    touch(dir.join("Burnout_Installer-win-amd64.exe"));
    touch(dir.join("a").join("b").join("c").join("Deep.exe"));
    touch(dir.join("data.pak"));
    let view = list_executables(&record(dir), &entry(), None).await;
    assert_eq!(
        view.candidates
            .iter()
            .map(|c| c.path.clone())
            .collect::<Vec<_>>(),
        vec![
            "Burnout.exe".to_string(),
            joined(&["a", "b", "c", "Deep.exe"]),
            "unins000.exe".to_string(),
            "crashpad_handler.exe".to_string(),
            "Burnout_Installer-win-amd64.exe".to_string(),
            joined(&["redist", "vc_redist.x64.exe"]),
            joined(&["tools", "shadercompiler.exe"]),
        ]
    );
    assert_eq!(
        view.candidates
            .iter()
            .map(|c| c.note.as_deref())
            .collect::<Vec<_>>(),
        vec![
            None,
            None,
            Some("Uninstaller"),
            Some("Crash reporter"),
            Some("Setup program"),
            Some("Runtime installer"),
            Some("Helper program"),
        ]
    );
    assert_eq!(view.current.as_deref(), Some("Burnout.exe"));
    assert_eq!(
        view.current_full.as_deref(),
        Some(text(dir.join("Burnout.exe")).as_str())
    );
    assert_eq!(view.source, RecompExecutableSource::Auto);
    assert_eq!(view.auto.as_deref(), Some("Burnout.exe"));
    assert!(!view.outside);
    assert!(!view.missing);
    assert!(!view.truncated);
    assert!(view.candidates[0].current);
    assert!(view.candidates[0].auto);
}

#[tokio::test]
async fn list_executables_shows_a_chosen_program_outside_the_folder_and_a_missing_one() {
    let fx = fixture();
    touch(fx.dir.join("Burnout_Installer-win-amd64.exe"));
    let outside = fx
        .tmp
        .join("Games")
        .join("Burnout Revenge")
        .join("BurnoutRevenge.exe");
    let rec = record_with(
        &fx.dir,
        user_choice(&text(&outside), Some("Burnout_Installer-win-amd64.exe")),
    );
    let view = list_executables(&rec, &entry(), None).await;
    assert_eq!(view.current.as_deref(), Some(text(&outside).as_str()));
    assert_eq!(view.source, RecompExecutableSource::User);
    assert_eq!(
        view.auto.as_deref(),
        Some("Burnout_Installer-win-amd64.exe")
    );
    assert!(view.outside);
    assert!(view.missing);
    assert_eq!(view.candidates.len(), 1);
    let only = &view.candidates[0];
    assert_eq!(only.path, "Burnout_Installer-win-amd64.exe");
    assert_eq!(only.note.as_deref(), Some("Setup program"));
    assert!(!only.current);
    assert!(only.auto);
    touch(&outside);
    let view = list_executables(&rec, &entry(), None).await;
    assert!(!view.missing);
}

#[tokio::test]
async fn list_executables_caps_the_list_but_always_keeps_the_program_in_use() {
    let fx = fixture();
    for i in 0..EXE_LIST_MAX + 5 {
        touch(fx.dir.join(format!("Burnout{i:03}.exe")));
    }
    touch(fx.dir.join("unins000.exe"));
    let rec = record_with(&fx.dir, |r| r.exe = Some("unins000.exe".to_string()));
    let view = list_executables(&rec, &entry(), None).await;
    assert!(view.truncated);
    assert_eq!(view.candidates.len(), EXE_LIST_MAX + 1);
    let last = view.candidates.last().expect("the program in use");
    assert_eq!(last.path, "unins000.exe");
    assert!(last.current);
}

// ---- exeUnclear (UP asks which program starts the game) ----

fn exe(path: &str, note: Option<&str>) -> RecompExecutable {
    RecompExecutable {
        path: path.to_string(),
        full: path.to_string(),
        note: note.map(str::to_string),
        current: false,
        auto: false,
    }
}

/// `{ source, candidates }`, as a whole view.
fn view(source: RecompExecutableSource, candidates: Vec<RecompExecutable>) -> RecompExecutables {
    RecompExecutables {
        id: "github:x/burnout".to_string(),
        dir: String::new(),
        current: None,
        current_full: None,
        source,
        auto: None,
        outside: false,
        missing: false,
        candidates,
        truncated: false,
    }
}

fn several() -> Vec<RecompExecutable> {
    vec![
        exe("Game.exe", None),
        exe("Editor.exe", None),
        exe("unins000.exe", Some("Uninstaller")),
    ]
}

/// `{ releaseFiles }` (and nothing chosen), as a whole record.
fn shipped(release_files: &[&str]) -> InstalledRecomp {
    record_with(Path::new("."), |r| {
        r.release_files = release_files.iter().map(|f| f.to_string()).collect();
    })
}

fn fresh() -> InstalledRecomp {
    shipped(&[])
}

#[test]
fn exe_unclear_asks_when_nobody_chose_and_several_programs_could_be_the_game() {
    assert!(exe_unclear(
        &view(RecompExecutableSource::Auto, several()),
        &fresh(),
        false
    ));
}

#[test]
fn exe_unclear_does_not_ask_once_the_user_chose_or_when_the_developer_names_the_program() {
    assert!(!exe_unclear(
        &view(RecompExecutableSource::User, several()),
        &fresh(),
        false
    ));
    assert!(!exe_unclear(
        &view(RecompExecutableSource::Developer, several()),
        &fresh(),
        false
    ));
}

#[test]
fn exe_unclear_does_not_ask_once_the_player_accepted_playouts_pick() {
    let mut confirmed = fresh();
    confirmed.exe_chosen = Some(RecompExeChosen::Confirmed);
    assert!(!exe_unclear(
        &view(RecompExecutableSource::Auto, several()),
        &confirmed,
        false
    ));
}

#[test]
fn exe_unclear_does_not_ask_with_one_program_that_could_be_the_game() {
    let one = vec![
        exe("Game.exe", None),
        exe("unins000.exe", Some("Uninstaller")),
        exe("crashpad_handler.exe", Some("Crash reporter")),
        exe("vc_redist.x64.exe", Some("Runtime installer")),
        exe("Updater.exe", Some("Updater")),
        exe("setup.exe", Some("Setup program")),
        exe(&joined(&["tools", "wadgen.exe"]), Some("Helper program")),
    ];
    assert!(!exe_unclear(
        &view(RecompExecutableSource::Auto, one),
        &fresh(),
        false
    ));
    assert!(!exe_unclear(
        &view(RecompExecutableSource::Auto, Vec::new()),
        &fresh(),
        false
    ));
}

#[test]
fn exe_unclear_counts_only_programs_the_release_shipped_when_that_is_known() {
    let v = view(
        RecompExecutableSource::Auto,
        vec![exe("Game.exe", None), exe("Original.exe", None)],
    );
    assert!(!exe_unclear(
        &v,
        &shipped(&["game.exe", "readme.txt"]),
        false
    ));
    assert!(exe_unclear(
        &v,
        &shipped(&["game.exe", "original.exe"]),
        false
    ));
}

#[test]
fn exe_unclear_does_not_count_programs_deeper_than_playout_looks_for_its_pick() {
    let v = view(
        RecompExecutableSource::Auto,
        vec![
            exe("Game.exe", None),
            exe(&joined(&["a", "b", "c", "d", "Other.exe"]), None),
        ],
    );
    assert!(!exe_unclear(&v, &fresh(), false));
}

#[test]
fn exe_unclear_does_not_ask_for_a_setup_program() {
    assert!(!exe_unclear(
        &view(RecompExecutableSource::Auto, several()),
        &fresh(),
        true
    ));
}

#[test]
fn confirm_exe_marks_playouts_pick_only_never_over_a_users_choice() {
    let fx = fixture();
    let mut rec = record(&fx.dir);
    confirm_exe(&mut rec);
    assert_eq!(rec.exe_chosen, Some(RecompExeChosen::Confirmed));
    let mut chosen = record_with(&fx.dir, user_choice("Other.exe", Some("Burnout.exe")));
    confirm_exe(&mut chosen);
    assert_eq!(chosen.exe_chosen, Some(RecompExeChosen::User));
}

// Port-only: a pick that was none is `null`, not missing.
#[test]
fn a_choice_made_while_playout_had_no_pick_goes_back_to_none() {
    let fx = fixture();
    let mut rec = record_with(&fx.dir, |r| r.exe = None);
    choose_exe(&mut rec, "bin\\Other.exe");
    assert_eq!(rec.auto_exe, Some(None));
    automatic_exe(&mut rec, None);
    assert_eq!(rec.exe, None);
    assert_eq!(rec.auto_exe, None);
}
