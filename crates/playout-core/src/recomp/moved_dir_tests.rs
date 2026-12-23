//! Port of `src/main/recomp/moved-dir.test.ts`.

use std::path::{Path, PathBuf};

use super::moved_dir::{find_moved_recomp_dir, MovedRecompRef};

fn temp_root(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).tempdir().unwrap()
}

fn file(path: impl AsRef<Path>) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "x").unwrap();
}

fn s(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn rec<'a>(id: &'a str, dir: &'a str, exe: &'a str) -> MovedRecompRef<'a> {
    MovedRecompRef {
        id,
        dir,
        exe: Some(exe),
    }
}

/// The folder a test expects, as `find_moved_recomp_dir` names it (under the resolved root).
fn under(root: &Path, name: &str) -> Option<String> {
    Some(s(crate::util::paths::resolve(root).join(name)))
}

#[tokio::test]
async fn leaves_a_folder_that_is_still_there() {
    let tmp = temp_root("moved-dir-");
    let root = tmp.path();
    let dir = root.join("Xerenge (shipa-2-xerenge)");
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(
        find_moved_recomp_dir(rec("github:shipa-2/xerenge", &s(&dir), "a.exe"), root, &[]).await,
        None
    );
}

#[tokio::test]
async fn follows_the_program_the_user_chose_into_a_renamed_folder_burnout_revenge() {
    let tmp = temp_root("moved-dir-");
    let root = tmp.path();
    let exe = root.join("Burnout Revenge").join("Burnout Revenge.exe");
    file(&exe);
    std::fs::create_dir(root.join("Other (a-b)")).unwrap();
    let (dir, exe) = (s(root.join("Xerenge (shipa-2-xerenge)")), s(&exe));
    let r = rec("github:shipa-2/xerenge", &dir, &exe);
    assert_eq!(
        find_moved_recomp_dir(r, root, &[]).await,
        under(root, "Burnout Revenge")
    );
}

#[tokio::test]
async fn finds_a_folder_renamed_but_still_ending_in_its_id() {
    let tmp = temp_root("moved-dir-");
    let root = tmp.path();
    std::fs::create_dir(root.join("My Game (shipa-2-xerenge)")).unwrap();
    let dir = s(root.join("Xerenge (shipa-2-xerenge)"));
    let r = rec("github:shipa-2/xerenge", &dir, "x.exe");
    assert_eq!(
        find_moved_recomp_dir(r, root, &[]).await,
        under(root, "My Game (shipa-2-xerenge)")
    );
}

#[tokio::test]
async fn finds_the_folder_by_its_name_when_the_recompilations_folder_moved() {
    let tmp = temp_root("moved-dir-");
    let root = tmp.path();
    std::fs::create_dir(root.join("Xerenge (shipa-2-xerenge)")).unwrap();
    let r = rec(
        "github:shipa-2/xerenge",
        "D:\\Old\\Recompilations\\Xerenge (shipa-2-xerenge)",
        "x.exe",
    );
    assert_eq!(
        find_moved_recomp_dir(r, root, &[]).await,
        under(root, "Xerenge (shipa-2-xerenge)")
    );
}

#[tokio::test]
async fn finds_the_one_folder_holding_its_program() {
    let tmp = temp_root("moved-dir-");
    let root = tmp.path();
    file(root.join("Renamed").join("bin").join("game.exe"));
    std::fs::create_dir(root.join("Unrelated")).unwrap();
    let dir = s(root.join("B (a-b)"));
    let r = rec("github:a/b", &dir, "bin\\game.exe");
    assert_eq!(
        find_moved_recomp_dir(r, root, &[]).await,
        under(root, "Renamed")
    );
}

#[tokio::test]
async fn never_takes_a_folder_another_recompilation_owns_or_guesses_between_two() {
    let tmp = temp_root("moved-dir-");
    let root = tmp.path();
    file(root.join("One").join("game.exe"));
    file(root.join("Two").join("game.exe"));
    let dir = s(root.join("B (a-b)"));
    let r = rec("github:a/b", &dir, "game.exe");
    assert_eq!(find_moved_recomp_dir(r, root, &[]).await, None);
    assert_eq!(
        find_moved_recomp_dir(r, root, &[s(root.join("Two"))]).await,
        under(root, "One")
    );
    let exe = s(root.join("One").join("game.exe"));
    let chosen = MovedRecompRef {
        exe: Some(&exe),
        ..r
    };
    assert_eq!(
        find_moved_recomp_dir(chosen, root, &[s(root.join("One")), s(root.join("Two"))]).await,
        None
    );
}

#[tokio::test]
async fn ignores_a_chosen_program_outside_the_recompilations_folder() {
    let tmp = temp_root("moved-dir-");
    let root = tmp.path();
    let outside = temp_root("moved-out-");
    let exe: PathBuf = outside.path().join("game.exe");
    file(&exe);
    let (dir, exe) = (s(root.join("B (a-b)")), s(&exe));
    let r = rec("github:a/b", &dir, &exe);
    assert_eq!(find_moved_recomp_dir(r, root, &[]).await, None);
}
