use std::path::{Path, PathBuf};

use playout_shared::types::LibrarySettingsPatch;

use super::emulation_dir::{
    ensure_default_emulation_dir, set_documents_on_first_start, EmulationDirSettings,
    EnsureEmulationDirDeps, SetDocumentsOnFirstStartOptions,
};
use super::emulation_dir_tests::{settings_with as library_settings_with, TestSettings};
use super::emulation_location::{
    documents_emulation_dir, forbidden_kind_of, forbidden_kind_of_sync, forbidden_roots,
    is_same_or_inside, target_for_pick, ForbiddenKind, ForbiddenRoot, ForbiddenRootsInput,
    TargetForPickKind,
};
use crate::logger::Logger;

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-loc-")
        .tempdir()
        .unwrap()
}

// --- where the Emulation folder may be --------------------------------------

fn roots() -> Vec<ForbiddenRoot> {
    forbidden_roots(ForbiddenRootsInput {
        exe_dir: Some(PathBuf::from("C:\\Users\\Me\\Games\\PlayOut")),
        local_app_data: Some(PathBuf::from("C:\\Users\\Me\\AppData\\Local")),
        user_data: PathBuf::from("C:\\Users\\Me\\AppData\\Roaming\\playout"),
        ..Default::default()
    })
}

// The four tests below name Windows paths (C:\...), which only resolve as such on Windows (as in the TS tests).
#[test]
#[cfg_attr(not(windows), ignore)]
fn names_the_install_folder_the_old_default_install_folder_and_the_data_folder() {
    let roots = roots();
    assert_eq!(
        roots.iter().map(|r| r.kind).collect::<Vec<_>>(),
        [
            ForbiddenKind::Install,
            ForbiddenKind::Install,
            ForbiddenKind::Data
        ]
    );
    assert_eq!(
        roots[1].path.to_string_lossy().to_lowercase(),
        "c:\\users\\me\\appdata\\local\\programs\\playout"
    );
}

#[test]
#[cfg_attr(not(windows), ignore)]
fn refuses_them_and_anything_inside_them_whatever_the_letter_case_or_trailing_separators() {
    let roots = roots();
    assert_eq!(
        forbidden_kind_of_sync("c:\\users\\me\\games\\playout\\", &roots),
        Some(ForbiddenKind::Install)
    );
    assert_eq!(
        forbidden_kind_of_sync("C:/Users/Me/Games/PlayOut/Data/Emulation", &roots),
        Some(ForbiddenKind::Install)
    );
    assert_eq!(
        forbidden_kind_of_sync(
            "C:\\Users\\Me\\AppData\\Roaming\\PLAYOUT\\Emulation",
            &roots
        ),
        Some(ForbiddenKind::Data)
    );
    assert_eq!(
        forbidden_kind_of_sync(
            "C:\\Users\\Me\\AppData\\Local\\Programs\\PlayOut\\Emulation",
            &roots
        ),
        Some(ForbiddenKind::Install)
    );
}

#[test]
#[cfg_attr(not(windows), ignore)]
fn allows_folders_beside_them() {
    let roots = roots();
    assert_eq!(
        forbidden_kind_of_sync("C:\\Users\\Me\\Games\\PlayOut2\\Emulation", &roots),
        None
    );
    assert_eq!(
        forbidden_kind_of_sync("C:\\Users\\Me\\Documents\\Emulation", &roots),
        None
    );
    assert_eq!(forbidden_kind_of_sync("D:\\Emulation", &roots), None);
}

#[test]
#[cfg_attr(not(windows), ignore)]
fn is_same_or_inside_ignores_case_slashes_and_trailing_separators() {
    assert!(is_same_or_inside("D:\\Games\\", "d:/games/emulation"));
    assert!(!is_same_or_inside("D:\\Games", "D:\\Games2"));
    assert!(is_same_or_inside("D:\\", "D:\\Emulation"));
}

/// `fs.symlink(target, link, 'junction')`: a junction on Windows (no privilege needed), a symlink elsewhere.
fn make_junction(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).unwrap();
    }
}

#[tokio::test]
async fn sees_through_a_junction_into_the_install_folder() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let install = dir.join("PlayOut");
    std::fs::create_dir_all(install.join("Data")).unwrap();
    let link = dir.join("Shortcut");
    make_junction(&install, &link);
    let real = forbidden_roots(ForbiddenRootsInput {
        exe_dir: Some(install.clone()),
        user_data: dir.join("appdata"),
        ..Default::default()
    });
    assert_eq!(
        forbidden_kind_of_sync(link.join("Data").join("Emulation"), &real),
        None
    );
    assert_eq!(
        forbidden_kind_of(link.join("Data").join("Emulation"), &real).await,
        Some(ForbiddenKind::Install)
    );
    assert_eq!(
        forbidden_kind_of(dir.join("Elsewhere").join("Emulation"), &real).await,
        None
    );
}

// --- the folder a pick names ------------------------------------------------

#[tokio::test]
async fn generate_an_emulation_folder_inside_the_pick_unless_the_pick_is_one() {
    let tmp = temp_dir();
    let dir = tmp.path();
    assert_eq!(
        target_for_pick(TargetForPickKind::Generate, dir.join("Games")).await,
        dir.join("Games").join("Emulation")
    );
    assert_eq!(
        target_for_pick(TargetForPickKind::Generate, dir.join("emulation")).await,
        dir.join("emulation")
    );
}

#[tokio::test]
async fn choose_an_empty_folder_or_one_laid_out_like_an_emulation_folder_is_used_itself() {
    let tmp = temp_dir();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("Empty")).unwrap();
    std::fs::create_dir_all(dir.join("Emu").join("roms")).unwrap();
    assert_eq!(
        target_for_pick(TargetForPickKind::Choose, dir.join("Empty")).await,
        dir.join("Empty")
    );
    assert_eq!(
        target_for_pick(TargetForPickKind::Choose, dir.join("Emu")).await,
        dir.join("Emu")
    );
}

#[tokio::test]
async fn choose_a_folder_of_other_things_gets_an_emulation_folder_inside_it() {
    let tmp = temp_dir();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("Documents")).unwrap();
    std::fs::write(dir.join("Documents").join("letter.txt"), "x").unwrap();
    assert_eq!(
        target_for_pick(TargetForPickKind::Choose, dir.join("Documents")).await,
        dir.join("Documents").join("Emulation")
    );
}

// --- the default Emulation folder: Documents\Emulation on a new install only --

fn settings_with(emulation_dir: Option<&Path>) -> std::sync::Arc<TestSettings> {
    library_settings_with(LibrarySettingsPatch {
        emulation_dir: Some(emulation_dir.map(|dir| dir.to_string_lossy().into_owned())),
        roms_root: Some(None),
        ..Default::default()
    })
}

#[tokio::test]
async fn a_new_install_names_documents_emulation_and_it_is_made_with_every_folder() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let documents = dir.join("Documents");
    let settings = settings_with(None);
    let def = documents_emulation_dir(&documents);
    assert!(set_documents_on_first_start(
        SetDocumentsOnFirstStartOptions {
            first_start: true,
            settings: settings.clone(),
            documents_default: def.clone(),
        }
    ));
    assert_eq!(
        settings.get().library.emulation_dir,
        Some(def.to_string_lossy().into_owned())
    );
    ensure_default_emulation_dir(EnsureEmulationDirDeps {
        settings: settings.clone(),
        user_data: dir.join("appdata"),
        system_ids: vec!["snes".to_string()],
        log: Logger::silent(),
        documents_default: Some(def.clone()),
    })
    .await;
    for sub in [
        def.join("roms").join("snes"),
        def.join("bios"),
        def.join("saves"),
    ] {
        assert!(std::fs::metadata(&sub).unwrap().is_dir());
    }
    // Nothing was made in the data folder.
    assert!(std::fs::metadata(dir.join("appdata").join("Emulation")).is_err());
}

#[test]
fn an_existing_install_keeps_its_folder_never_moved_silently() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let def = documents_emulation_dir(dir.join("Documents"));
    let legacy = settings_with(None);
    assert!(!set_documents_on_first_start(
        SetDocumentsOnFirstStartOptions {
            first_start: false,
            settings: legacy.clone(),
            documents_default: def.clone(),
        }
    ));
    assert_eq!(legacy.get().library.emulation_dir, None);
    let chosen = settings_with(Some(Path::new("D:\\Emulation")));
    assert!(!set_documents_on_first_start(
        SetDocumentsOnFirstStartOptions {
            first_start: true,
            settings: chosen.clone(),
            documents_default: def,
        }
    ));
    assert_eq!(
        chosen.get().library.emulation_dir.as_deref(),
        Some("D:\\Emulation")
    );
}

#[tokio::test]
async fn a_chosen_folder_that_is_missing_a_drive_not_plugged_in_is_not_made() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let settings = settings_with(Some(dir.join("Unplugged").join("Emulation").as_path()));
    ensure_default_emulation_dir(EnsureEmulationDirDeps {
        settings,
        user_data: dir.join("appdata"),
        system_ids: vec!["snes".to_string()],
        log: Logger::silent(),
        documents_default: Some(documents_emulation_dir(dir.join("Documents"))),
    })
    .await;
    assert!(std::fs::metadata(dir.join("Unplugged")).is_err());
}
