//! The port of recompView.test.ts.
//!
//! PORT-NOTE: the original handed partial records to functions that read a few fields; here the helpers below fill in
//! the rest of each record.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::EventHandler;
use indexmap::IndexMap;
use playout_shared::recomp::{
    GameFileAccepts, GameFileHow, GameFileNeed, GameFileNeedKind, GameFileState, GameFileVerified,
    GameRecomps, InstalledRecomp, InstalledRecompVerified, RecompCloudConflict, RecompCloudState,
    RecompCompleteness, RecompEntry, RecompExecutable, RecompExecutableSource, RecompExecutables,
    RecompHost, RecompProgress, RecompProgressPhase, RecompRelease, RecompSource, RecompTag,
    RecompTagKind, RecompTitle,
};
use playout_shared::types::GameRecompInfo;

use super::recomp_view::*;
use crate::screens::game_detail::features::RecompFeatureState;
use crate::testing::ui_test;

const MB: u64 = 1024 * 1024;

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn entry() -> RecompEntry {
    RecompEntry {
        id: "github:zelda64recomp/zelda64recomp".to_string(),
        name: "Zelda 64: Recompiled".to_string(),
        game: "The Legend of Zelda: Majora's Mask".to_string(),
        system_id: "n64".to_string(),
        console: "Nintendo 64".to_string(),
        other_names: None,
        host: RecompHost::Github,
        repo: "Zelda64Recomp/Zelda64Recomp".to_string(),
        repo_url: "https://github.com/Zelda64Recomp/Zelda64Recomp".to_string(),
        author: "Mr-Wiseguy".to_string(),
        blurb: "Majora's Mask as a native PC game.".to_string(),
        description: String::new(),
        features: Vec::new(),
        tags: Vec::new(),
        latest_tag: some("v1.2.0"),
        released: some("2025-05-01"),
        added_at: None,
        updated_at: None,
        download_bytes: Some(28 * MB),
        stars: Some(6000),
        downloads: Some(120_000),
        license: some("GPL-3.0"),
        completeness: Some(RecompCompleteness::Playable),
        recommended: true,
        asset_pattern: None,
        exe: None,
        installer: false,
        scanned_sha256: None,
        scanned_asset: None,
        needs: Vec::new(),
        setup_notes: Vec::new(),
        save_paths: Vec::new(),
        icon_url: None,
        cover_url: None,
        hero_url: None,
        archived: false,
        sources: vec![RecompSource::DecompBuddy],
        rl: None,
    }
}

fn cloud_off() -> RecompCloudState {
    RecompCloudState {
        enabled: false,
        synced_hash: None,
        local_hash: None,
        synced_at: None,
        pending: false,
        error: None,
        conflict: None,
        fresh_start: None,
    }
}

fn installed() -> InstalledRecomp {
    InstalledRecomp {
        id: "github:zelda64recomp/zelda64recomp".to_string(),
        dir: "C:\\PlayOut\\Recompilations\\Zelda64Recompiled".to_string(),
        tag: "v1.1.0".to_string(),
        published_at: None,
        asset: "Zelda64Recompiled-Windows.zip".to_string(),
        download_bytes: 27 * MB,
        disk_bytes: Some(80 * MB),
        sha256: "ab".to_string(),
        verified: InstalledRecompVerified::Github,
        exe: some("Zelda64Recompiled.exe"),
        exe_chosen: None,
        auto_exe: None,
        exe_identified: None,
        image_ask_after: None,
        installed_at: "2025-04-01T00:00:00Z".to_string(),
        updated_at: "2025-04-01T00:00:00Z".to_string(),
        release_files: Vec::new(),
        auto_update: false,
        game_files: IndexMap::new(),
        save_paths: Vec::new(),
        save_source: None,
        save_suggestions: None,
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: cloud_off(),
        prev_tag: None,
        pinned_tag: None,
        imported: None,
    }
}

fn progress(phase: RecompProgressPhase) -> RecompProgress {
    RecompProgress {
        id: "x".to_string(),
        phase,
        progress: None,
        bytes: None,
        total: None,
        message: None,
        warning: None,
    }
}

fn need() -> GameFileNeed {
    GameFileNeed {
        id: "game".to_string(),
        label: "Game ROM".to_string(),
        description: "Your Majora's Mask ROM".to_string(),
        kind: GameFileNeedKind::Game,
        how: GameFileHow::Flag,
        accepts: GameFileAccepts::File,
        formats: vec![".z64".to_string(), ".n64".to_string()],
        folder: None,
        file_name: None,
        into_folder: None,
        flag: None,
        env: None,
        optional: false,
        hashes: Vec::new(),
        region: None,
        serial: None,
    }
}

fn need_how(how: GameFileHow) -> GameFileNeed {
    GameFileNeed { how, ..need() }
}

fn release(tag: &str, published_at: Option<&str>) -> RecompRelease {
    RecompRelease {
        tag: tag.to_string(),
        name: tag.to_string(),
        published_at: published_at.map(str::to_string),
        prerelease: false,
        notes: String::new(),
        url: String::new(),
        asset: None,
        newest: None,
        pins: None,
    }
}

// recompButton

fn info(installed: &[&str]) -> GameRecompInfo {
    GameRecompInfo {
        title_key: "n64:majoras mask".to_string(),
        count: 2,
        installed: installed.iter().map(|id| id.to_string()).collect(),
        preferred: "a".to_string(),
        achievements: None,
        updated_at: "2025-01-01".to_string(),
    }
}

/// The original's `launch` and `open` mocks, with what they were called with.
#[derive(Clone, Default)]
struct Calls {
    launched: Rc<RefCell<Vec<String>>>,
    opened: Rc<Cell<u32>>,
}

impl Calls {
    /// `recompButton('MM', info, progress, launch, open, names)`.
    fn button(
        &self,
        info: Option<&GameRecompInfo>,
        progress: Option<&RecompProgress>,
        names: Option<&IndexMap<String, String>>,
    ) -> Option<RecompButtonState> {
        let launched = self.launched.clone();
        let opened = self.opened.clone();
        recomp_button(
            "MM",
            info,
            progress,
            EventHandler::new(move |id| launched.borrow_mut().push(id)),
            EventHandler::new(move |()| opened.set(opened.get() + 1)),
            names,
        )
    }
}

fn shown(button: &Option<RecompButtonState>) -> Option<(RecompFeatureState, &str)> {
    button.as_ref().map(|b| (b.state, b.label.as_str()))
}

fn press(button: &Option<RecompButtonState>) {
    button.as_ref().expect("a button").on_press.call(());
}

#[test]
fn is_absent_without_recompilations() {
    ui_test(async {
        let calls = Calls::default();
        assert!(calls.button(None, None, None).is_none());
        let none = GameRecompInfo {
            count: 0,
            ..info(&[])
        };
        assert!(calls.button(Some(&none), None, None).is_none());
    });
}

#[test]
fn opens_the_page_while_the_chosen_one_is_not_installed() {
    ui_test(async {
        let calls = Calls::default();
        let b = calls.button(Some(&info(&[])), None, None);
        assert_eq!(
            shown(&b),
            Some((RecompFeatureState::Available, "Recompilations"))
        );
        press(&b);
        assert_eq!(calls.opened.get(), 1);
    });
}

#[test]
fn starts_the_chosen_one_once_installed_by_id() {
    ui_test(async {
        let calls = Calls::default();
        let b = calls.button(Some(&info(&["b", "a"])), None, None);
        assert_eq!(
            shown(&b),
            Some((RecompFeatureState::Installed, "Play MM (recompilation)"))
        );
        press(&b);
        assert_eq!(*calls.launched.borrow(), ["a"]);
    });
}

#[test]
fn starts_another_installed_one_when_the_chosen_one_is_not_installed() {
    ui_test(async {
        let calls = Calls::default();
        let names = IndexMap::from([("b".to_string(), "MM Port".to_string())]);
        let b = calls.button(Some(&info(&["b", "c"])), None, Some(&names));
        assert_eq!(
            shown(&b),
            Some((RecompFeatureState::Installed, "Play MM with MM Port"))
        );
        press(&b);
        assert_eq!(*calls.launched.borrow(), ["b"]);
        assert_eq!(calls.opened.get(), 0);
    });
}

#[test]
fn picks_the_one_to_start_as_the_delete_menu_does() {
    assert_eq!(recomp_to_launch(None), None);
    assert_eq!(recomp_to_launch(Some(&info(&[]))), None);
    assert_eq!(recomp_to_launch(Some(&info(&["b", "a"]))), some("a"));
    assert_eq!(recomp_to_launch(Some(&info(&["c", "b"]))), some("c"));
}

#[test]
fn is_busy_while_it_installs_and_done_failed_are_not_busy() {
    ui_test(async {
        let calls = Calls::default();
        let state = |installed: &[&str], phase| {
            let b = calls.button(Some(&info(installed)), Some(&progress(phase)), None);
            shown(&b).map(|(state, label)| (state, label.to_string()))
        };
        assert_eq!(
            state(&[], RecompProgressPhase::Queued),
            Some((RecompFeatureState::Busy, "Installing…".to_string()))
        );
        assert_eq!(
            state(&[], RecompProgressPhase::Failed).map(|(state, _)| state),
            Some(RecompFeatureState::Available)
        );
        assert_eq!(
            state(&["a"], RecompProgressPhase::Done).map(|(state, _)| state),
            Some(RecompFeatureState::Installed)
        );
    });
}

#[test]
fn is_busy_while_the_installed_one_it_would_start_updates_the_chosen_one_not_installed() {
    ui_test(async {
        let calls = Calls::default();
        let fallback = info(&["b"]);
        // GameDetail reads the progress of recomp_progress_id's id: the installed fallback, not the chosen one.
        assert_eq!(recomp_progress_id(Some(&fallback)), some("b"));
        assert_eq!(recomp_progress_id(Some(&info(&[]))), some("a"));
        assert_eq!(recomp_progress_id(None), None);
        let b = calls.button(
            Some(&fallback),
            Some(&progress(RecompProgressPhase::Downloading)),
            None,
        );
        assert_eq!(shown(&b), Some((RecompFeatureState::Busy, "Installing…")));
        press(&b);
        assert_eq!(calls.opened.get(), 1);
        assert!(calls.launched.borrow().is_empty());
    });
}

#[test]
fn shows_the_unpack_percent_not_installing_while_a_game_disc_is_unpacked() {
    ui_test(async {
        let unpacking = RecompProgress {
            progress: Some(0.42),
            ..progress(RecompProgressPhase::Extracting)
        };
        let b = Calls::default().button(Some(&info(&["a"])), Some(&unpacking), None);
        assert_eq!(
            shown(&b),
            Some((RecompFeatureState::Busy, "Unpacking… 42%"))
        );
    });
}

// the program it starts

fn executables(candidates: Vec<RecompExecutable>) -> RecompExecutables {
    RecompExecutables {
        id: "x".to_string(),
        dir: "C:\\R".to_string(),
        current: None,
        current_full: None,
        source: RecompExecutableSource::Auto,
        auto: None,
        outside: false,
        missing: false,
        candidates,
        truncated: false,
    }
}

fn exe(path: &str) -> RecompExecutable {
    RecompExecutable {
        path: path.to_string(),
        full: format!("C:/R/{path}"),
        note: None,
        current: false,
        auto: false,
    }
}

fn noted(path: &str, note: &str) -> RecompExecutable {
    RecompExecutable {
        note: some(note),
        ..exe(path)
    }
}

fn badge(label: &str, kind: ExeBadgeKind) -> ExeBadge {
    ExeBadge {
        label: label.to_string(),
        kind,
    }
}

#[test]
fn says_who_chose_it() {
    ui_test(async {
        assert_eq!(
            exe_source_text(RecompExecutableSource::User),
            "Chosen by you"
        );
        assert_eq!(
            exe_source_text(RecompExecutableSource::Developer),
            "Named by the developer"
        );
        assert_eq!(
            exe_source_text(RecompExecutableSource::Auto),
            "PlayOut's pick"
        );
    });
}

#[test]
fn shows_a_program_in_the_folder_relative_and_one_outside_in_full() {
    ui_test(async {
        let view = |current: Option<&str>, full: Option<&str>, outside| RecompExecutables {
            current: current.map(str::to_string),
            current_full: full.map(str::to_string),
            outside,
            ..executables(Vec::new())
        };
        assert_eq!(
            exe_shown_path(&view(
                Some("bin\\Game.exe"),
                Some("C:\\R\\bin\\Game.exe"),
                false
            )),
            "bin\\Game.exe"
        );
        assert_eq!(
            exe_shown_path(&view(
                Some("D:\\Games\\BR\\BR.exe"),
                Some("D:\\Games\\BR\\BR.exe"),
                true
            )),
            "D:\\Games\\BR\\BR.exe"
        );
        assert_eq!(exe_shown_path(&view(None, None, false)), "None found");
    });
}

#[test]
fn marks_the_program_in_use_playouts_pick_and_the_ones_that_are_not_the_game() {
    ui_test(async {
        let in_use = RecompExecutable {
            current: true,
            auto: true,
            ..exe("Game.exe")
        };
        assert_eq!(
            exe_badges(&in_use),
            [
                badge("In use", ExeBadgeKind::Accent),
                badge("PlayOut's pick", ExeBadgeKind::Plain),
            ]
        );
        assert_eq!(
            exe_badges(&noted("unins000.exe", "Uninstaller")),
            [badge("Uninstaller", ExeBadgeKind::Warn)]
        );
    });
}

// versions

/// The entries a (recommended), b and c; b installed, chosen and with an update.
fn versions() -> (RecompEntry, RecompEntry, RecompEntry, GameRecomps) {
    let version = |id: &str, recommended| RecompEntry {
        id: id.to_string(),
        recommended,
        ..entry()
    };
    let (a, b, c) = (version("a", true), version("b", false), version("c", false));
    let data = GameRecomps {
        game_id: "g".to_string(),
        title: RecompTitle {
            key: "k".to_string(),
            game: "MM".to_string(),
            system_id: "n64".to_string(),
            console: "Nintendo 64".to_string(),
            aliases: None,
            entries: ["a", "b", "c"].map(str::to_string).to_vec(),
        },
        entries: vec![c.clone(), b.clone(), a.clone()],
        installed: IndexMap::from([(
            "b".to_string(),
            InstalledRecomp {
                id: "b".to_string(),
                ..installed()
            },
        )]),
        preferred: "b".to_string(),
        updates: IndexMap::from([("b".to_string(), "v2".to_string())]),
        game_files: IndexMap::new(),
        library_files: Vec::new(),
        original_image: None,
    };
    (a, b, c, data)
}

#[test]
fn keeps_the_title_order() {
    let (.., data) = versions();
    let ids: Vec<String> = ordered_entries(&data).into_iter().map(|e| e.id).collect();
    assert_eq!(ids, ["a", "b", "c"]);
}

#[test]
fn labels_the_choice_the_recommended_the_installed_and_an_update() {
    ui_test(async {
        let (a, b, c, data) = versions();
        let labels = |entry: &RecompEntry| -> Vec<String> {
            version_badges(entry, &data)
                .into_iter()
                .map(|badge| badge.label)
                .collect()
        };
        assert_eq!(labels(&a), ["Recommended"]);
        assert_eq!(labels(&b), ["Your choice", "Installed", "Update"]);
        assert_eq!(version_badges(&c, &data), []);
    });
}

// entryActions

#[test]
fn offers_install_with_the_size_when_not_installed() {
    ui_test(async {
        assert_eq!(
            entry_actions(&entry(), None, None, None),
            EntryActions {
                busy: false,
                install: some("Install · 28 MB"),
                play: false,
                update: None,
                pinned: None,
                failed: None,
                warning: None,
            }
        );
        let unknown_size = RecompEntry {
            download_bytes: None,
            ..entry()
        };
        assert_eq!(
            entry_actions(&unknown_size, None, None, None).install,
            some("Install")
        );
    });
}

#[test]
fn offers_play_and_the_update_when_installed() {
    ui_test(async {
        let actions = entry_actions(&entry(), Some(&installed()), Some("v1.2.0"), None);
        assert!(actions.play);
        assert_eq!(actions.update, some("v1.2.0"));
        assert_eq!(actions.install, None);
    });
}

#[test]
fn shows_the_pin_instead_of_an_update_when_kept_on_an_older_release() {
    ui_test(async {
        let held = InstalledRecomp {
            tag: "v1.0.0".to_string(),
            pinned_tag: some("v1.0.0"),
            ..installed()
        };
        let kept = entry_actions(&entry(), Some(&held), Some("v1.2.0"), None);
        assert!(kept.play);
        assert_eq!(kept.update, None);
        assert_eq!(kept.pinned, some("v1.0.0"));
        assert_eq!(
            entry_actions(&entry(), Some(&installed()), Some("v1.2.0"), None).pinned,
            None
        );
        // While it installs (Back to latest), the progress shows instead.
        let held = InstalledRecomp {
            pinned_tag: some("v1.0.0"),
            ..installed()
        };
        let queued = progress(RecompProgressPhase::Queued);
        assert_eq!(
            entry_actions(&entry(), Some(&held), None, Some(&queued)).pinned,
            None
        );
    });
}

#[test]
fn shows_progress_instead_while_busy() {
    ui_test(async {
        let busy = entry_actions(
            &entry(),
            Some(&installed()),
            Some("v1.2.0"),
            Some(&progress(RecompProgressPhase::Extracting)),
        );
        assert!(busy.busy);
        assert!(!busy.play);
        assert_eq!(busy.update, None);
        let queued = progress(RecompProgressPhase::Queued);
        assert_eq!(
            entry_actions(&entry(), None, None, Some(&queued)).install,
            None
        );
    });
}

#[test]
fn says_why_it_failed_and_offers_a_retry() {
    ui_test(async {
        let report = RecompProgress {
            message: some("Checksum mismatch"),
            ..progress(RecompProgressPhase::Failed)
        };
        let failed = entry_actions(&entry(), None, None, Some(&report));
        assert_eq!(failed.failed, some("Checksum mismatch"));
        assert_eq!(failed.install, some("Retry install · 28 MB"));
    });
}

const WARNING: &str = "This download has no published checksum, so PlayOut could not verify it.";

#[test]
fn passes_the_unverified_download_warning_on() {
    ui_test(async {
        let done = RecompProgress {
            warning: some(WARNING),
            ..progress(RecompProgressPhase::Done)
        };
        assert_eq!(
            entry_actions(&entry(), Some(&installed()), None, Some(&done)).warning,
            some(WARNING)
        );
    });
}

#[test]
fn drops_the_warning_of_a_finished_install_once_the_version_is_uninstalled() {
    ui_test(async {
        let done = RecompProgress {
            warning: some(WARNING),
            ..progress(RecompProgressPhase::Done)
        };
        let actions = entry_actions(&entry(), None, None, Some(&done));
        assert_eq!(actions.warning, None);
        assert_eq!(actions.failed, None);
        assert_eq!(actions.install, some("Install · 28 MB"));
    });
}

// releaseInstallLabel

fn mine(tag: &str) -> InstalledRecomp {
    InstalledRecomp {
        tag: tag.to_string(),
        installed_at: "2026-06-01T00:00:00Z".to_string(),
        updated_at: "2026-06-01T00:00:00Z".to_string(),
        ..installed()
    }
}

#[test]
fn offers_a_plain_install_when_nothing_is_installed() {
    ui_test(async {
        let v2 = release("v2", None);
        assert_eq!(
            release_install_label(&v2, &[v2.clone()], None),
            "Install this one"
        );
    });
}

#[test]
fn tells_updates_from_going_back_by_where_the_installed_tag_is_in_the_list() {
    ui_test(async {
        let list = ["v3", "v2", "v1"].map(|tag| release(tag, None));
        assert_eq!(
            release_install_label(&list[0], &list, Some(&mine("v2"))),
            "Update to this one"
        );
        assert_eq!(
            release_install_label(&list[2], &list, Some(&mine("v2"))),
            "Go back to this one"
        );
        // The installed tag is past the 10 rows shown: every shown row is newer.
        let long: Vec<RecompRelease> = (0..12)
            .map(|i| release(&format!("v{}", 12 - i), None))
            .collect();
        assert_eq!(
            release_install_label(&long[0], &long, Some(&mine("v1"))),
            "Update to this one"
        );
    });
}

#[test]
fn does_not_call_an_older_release_an_update_when_the_installed_tag_is_gone_from_the_host() {
    ui_test(async {
        let list = [
            release("v3", Some("2026-09-01T00:00:00Z")),
            release("v1", Some("2026-01-01T00:00:00Z")),
        ];
        assert_eq!(
            release_install_label(&list[0], &list, Some(&mine("v2"))),
            "Update to this one"
        );
        assert_eq!(
            release_install_label(&list[1], &list, Some(&mine("v2"))),
            "Install this one"
        );
        let v4 = release("v4", None);
        assert_eq!(
            release_install_label(&v4, &[v4.clone()], Some(&mine("v2"))),
            "Install this one"
        );
    });
}

// progressText

#[test]
fn shows_the_percent_and_bytes_while_downloading() {
    ui_test(async {
        let p = RecompProgress {
            progress: Some(0.456),
            bytes: Some(10 * MB),
            total: Some(28 * MB),
            ..progress(RecompProgressPhase::Downloading)
        };
        assert_eq!(
            progress_text(&p),
            ProgressText {
                title: "Downloading… 46%".to_string(),
                detail: "10 MB of 28 MB".to_string(),
                percent: Some(45.6),
            }
        );
    });
}

#[test]
fn names_the_phase_otherwise_with_mains_message_as_the_detail() {
    ui_test(async {
        let p = RecompProgress {
            message: some("sha256"),
            ..progress(RecompProgressPhase::Verifying)
        };
        assert_eq!(
            progress_text(&p),
            ProgressText {
                title: "Checking the download…".to_string(),
                detail: "sha256".to_string(),
                percent: None,
            }
        );
        assert_eq!(
            progress_text(&progress(RecompProgressPhase::Downloading)).percent,
            None
        );
    });
}

#[test]
fn clamps_the_percent() {
    ui_test(async {
        let p = RecompProgress {
            progress: Some(1.7),
            ..progress(RecompProgressPhase::Downloading)
        };
        assert_eq!(progress_text(&p).percent, Some(100.0));
    });
}

#[test]
fn shows_the_percent_while_a_setup_programs_game_is_unpacked() {
    ui_test(async {
        let p = RecompProgress {
            progress: Some(0.42),
            message: some("Preparing"),
            ..progress(RecompProgressPhase::Extracting)
        };
        assert_eq!(
            progress_text(&p),
            ProgressText {
                title: "Unpacking… 42%".to_string(),
                detail: "Preparing".to_string(),
                percent: Some(42.0),
            }
        );
        assert_eq!(
            progress_text(&progress(RecompProgressPhase::Extracting)).title,
            "Unpacking…"
        );
    });
}

// entryFacts

fn labels(facts: &[Fact]) -> Vec<&str> {
    facts.iter().map(|f| f.label.as_str()).collect()
}

fn value<'a>(facts: &'a [Fact], label: &str) -> Option<&'a str> {
    facts
        .iter()
        .find(|f| f.label == label)
        .map(|f| f.value.as_str())
}

#[test]
fn lists_what_is_known_versions_first() {
    ui_test(async {
        let facts = entry_facts(&entry(), Some(&installed()), Some("v1.2.0"), None);
        assert_eq!(
            labels(&facts),
            [
                "Installed version",
                "Latest version",
                "Released",
                "Last updated",
                "Download size",
                "Size on disk",
                "Completeness",
                "Original",
                "Stars",
                "Downloads",
                "License",
                "By",
                "Download check",
            ]
        );
        assert_eq!(value(&facts, "Size on disk"), Some("80 MB"));
        assert_eq!(value(&facts, "Completeness"), Some("Playable"));
    });
}

#[test]
fn leaves_out_the_unknown_and_an_up_to_date_latest_version() {
    ui_test(async {
        let little_known = RecompEntry {
            stars: None,
            downloads: None,
            license: None,
            released: None,
            completeness: None,
            ..entry()
        };
        let up_to_date = InstalledRecomp {
            tag: "v1.2.0".to_string(),
            disk_bytes: None,
            ..installed()
        };
        let facts = entry_facts(&little_known, Some(&up_to_date), None, None);
        assert_eq!(
            labels(&facts),
            [
                "Installed version",
                "Download size",
                "Original",
                "By",
                "Download check",
            ]
        );
    });
}

#[test]
fn says_when_the_project_last_put_out_a_release_by_its_releases_when_loaded_else_by_the_catalogs() {
    ui_test(async {
        let dated = |released: Option<&str>, updated_at: Option<&str>| RecompEntry {
            released: released.map(str::to_string),
            updated_at: updated_at.map(str::to_string),
            ..entry()
        };
        let e = dated(Some("2025-02-01T00:00:00Z"), Some("2025-03-10T00:00:00Z"));
        assert_eq!(last_updated(&e, None), some("2025-03-10T00:00:00Z"));
        // A newer release than the catalogs know; a test build after it does not count.
        let releases = [
            RecompRelease {
                prerelease: true,
                ..release("nightly", Some("2025-06-01T00:00:00Z"))
            },
            release("v1.3.0", Some("2025-05-20T00:00:00Z")),
            release("v1.2.0", Some("2025-03-10T00:00:00Z")),
        ];
        assert_eq!(
            last_updated(&e, Some(&releases)),
            some("2025-05-20T00:00:00Z")
        );
        let with_releases = entry_facts(&e, None, None, Some(&releases));
        let by_catalog = entry_facts(&dated(None, Some("2025-05-20T00:00:00Z")), None, None, None);
        assert!(value(&with_releases, "Last updated").is_some());
        assert_eq!(
            value(&with_releases, "Last updated"),
            value(&by_catalog, "Last updated")
        );
        // With the releases, Released is the project's first one (Last updated its newest).
        let first = entry_facts(&dated(Some("2025-03-10T00:00:00Z"), None), None, None, None);
        assert_eq!(value(&with_releases, "Released"), value(&first, "Released"));
        assert_eq!(
            first_released(Some(&releases)),
            some("2025-03-10T00:00:00Z")
        );
        assert_eq!(first_released(None), None);
        assert_eq!(last_updated(&dated(None, None), None), None);
        assert_eq!(
            value(
                &entry_facts(&dated(None, None), None, None, None),
                "Last updated"
            ),
            None
        );
    });
}

#[test]
fn flags_a_download_without_a_checksum() {
    ui_test(async {
        let unverified = InstalledRecomp {
            verified: InstalledRecompVerified::Unverified,
            ..installed()
        };
        let facts = entry_facts(&entry(), Some(&unverified), None, None);
        assert_eq!(
            facts.last(),
            Some(&Fact {
                label: "Download check".to_string(),
                value: "No published checksum".to_string(),
                tone: Some(Tone::Warn),
            })
        );
    });
}

// game files

#[test]
fn turns_needs_into_unset_states_self_none_and_optional_are_always_ready() {
    let named = |id: &str, need: GameFileNeed| GameFileNeed {
        id: id.to_string(),
        ..need
    };
    let states = needs_as_states(&RecompEntry {
        needs: vec![
            need(),
            named("bios", need_how(GameFileHow::Self_)),
            named(
                "dlc",
                GameFileNeed {
                    optional: true,
                    ..need()
                },
            ),
            named("x", need_how(GameFileHow::None)),
        ],
        ..entry()
    });
    let lines: Vec<(&str, bool, Option<&str>)> = states
        .iter()
        .map(|s| (s.need.id.as_str(), s.ready, s.path.as_deref()))
        .collect();
    assert_eq!(
        lines,
        [
            ("game", false, None),
            ("bios", true, None),
            ("dlc", true, None),
            ("x", true, None),
        ]
    );
    let shown: Vec<String> = shown_needs(&states)
        .into_iter()
        .map(|s| s.need.id)
        .collect();
    assert_eq!(shown, ["game", "bios", "dlc"]);
}

#[test]
fn says_how_the_file_gets_there() {
    ui_test(async {
        let copied = |folder: &str, file_name: &str| GameFileNeed {
            folder: some(folder),
            file_name: some(file_name),
            ..need_how(GameFileHow::Folder)
        };
        assert!(need_how_text(&need_how(GameFileHow::Self_), "Zelda 64")
            .contains("asks for this itself"));
        assert_eq!(
            need_how_text(&copied("roms", "mm.z64"), "Z"),
            "PlayOut copies it into the install's \"roms\" folder as mm.z64 before each start."
        );
        assert_eq!(
            need_how_text(&copied(".", "Data.rsdk"), "Z"),
            "PlayOut copies it next to the game as Data.rsdk before each start."
        );
        let by_env = GameFileNeed {
            env: some("ROM"),
            ..need_how(GameFileHow::Env)
        };
        assert_eq!(
            need_how_text(&by_env, "Z"),
            "PlayOut hands it to Z each time it starts."
        );
        assert!(!need_pickable(&need_how(GameFileHow::Self_)));
        assert!(need_pickable(&need_how(GameFileHow::Folder)));
    });
}

#[test]
fn describes_a_good_file() {
    ui_test(async {
        let exact = GameFileNeed {
            region: some("USA"),
            serial: some("NUS-NZSE-USA"),
            ..need()
        };
        assert_eq!(
            need_spec_text(&exact),
            "Accepts .z64, .n64 · USA · NUS-NZSE-USA"
        );
        let folder = GameFileNeed {
            formats: Vec::new(),
            accepts: GameFileAccepts::Folder,
            ..need()
        };
        assert_eq!(need_spec_text(&folder), "A folder");
    });
}

#[test]
fn badges_the_verification_of_a_set_file_only() {
    ui_test(async {
        let badge = |path: Option<&str>, verified| {
            verified_badge(&GameFileState {
                need: need(),
                path: path.map(str::to_string),
                source: None,
                verified: Some(verified),
                ready: false,
            })
        };
        assert_eq!(badge(None, GameFileVerified::Match), None);
        assert_eq!(
            badge(Some("a"), GameFileVerified::Match),
            Some(VerifiedBadge {
                label: "Verified".to_string(),
                tone: Tone::Accent,
            })
        );
        assert_eq!(
            badge(Some("a"), GameFileVerified::Mismatch).map(|b| b.tone),
            Some(Tone::Warn)
        );
        assert_eq!(
            badge(Some("a"), GameFileVerified::Unverified).map(|b| b.label),
            some("Not checked")
        );
    });
}

// saves and their copy

fn conflict(local_at: &str, cloud_at: &str, device: &str) -> RecompCloudConflict {
    RecompCloudConflict {
        local_at: local_at.to_string(),
        cloud_at: cloud_at.to_string(),
        cloud_device: device.to_string(),
        gone: None,
    }
}

#[test]
fn reports_the_state_of_the_copy_in_the_emulation_folder_worst_first() {
    ui_test(async {
        assert!(cloud_status_text(&cloud_off()).text.contains("not copied"));
        let on = RecompCloudState {
            enabled: true,
            ..cloud_off()
        };
        assert_eq!(
            cloud_status_text(&on).text,
            "Copied to the Emulation folder before and after you play."
        );
        let pending = RecompCloudState {
            pending: true,
            ..on.clone()
        };
        assert!(cloud_status_text(&pending).text.contains("waiting"));
        let failed = RecompCloudState {
            error: some("Drive offline"),
            ..pending
        };
        assert_eq!(
            cloud_status_text(&failed),
            CloudStatusText {
                text: "The saves could not be copied: Drive offline".to_string(),
                tone: Some(Tone::Warn),
            }
        );
        let conflicting = RecompCloudState {
            error: some("x"),
            conflict: Some(conflict("2025-01-02", "2025-01-03", "DECK")),
            ..on
        };
        assert_eq!(cloud_status_text(&conflicting).tone, Some(Tone::Warn));
    });
}

#[test]
fn words_a_conflict() {
    ui_test(async {
        assert_eq!(
            conflict_text(&conflict("", "", "STEAMDECK")),
            "Your saves changed on this PC and in the Emulation folder's copy from STEAMDECK. Pick the ones to keep; \
             the others are kept as a backup."
        );
    });
}

#[test]
fn words_saves_gone_from_this_pc() {
    ui_test(async {
        let gone = RecompCloudConflict {
            gone: Some(true),
            ..conflict("", "", "STEAMDECK")
        };
        assert!(conflict_text(&gone).starts_with(
            "This PC has no saves any more, but the Emulation folder has a copy from STEAMDECK. Restore it, or start \
             fresh"
        ));
        let cloud = RecompCloudState {
            enabled: true,
            conflict: Some(gone),
            ..cloud_off()
        };
        assert_eq!(
            cloud_status_text(&cloud),
            CloudStatusText {
                text: "This PC's saves are gone: restore them from the Emulation folder or start fresh."
                    .to_string(),
                tone: Some(Tone::Warn),
            }
        );
    });
}

// misc

#[test]
fn tones_tags() {
    let tone = |label: &str, kind| {
        tag_tone(&RecompTag {
            label: label.to_string(),
            kind,
        })
    };
    assert_eq!(tone("Playable", RecompTagKind::Status), Tone::Accent);
    assert_eq!(tone("Archived", RecompTagKind::Warning), Tone::Warn);
    assert_eq!(tone("Mods", RecompTagKind::Feature), Tone::Plain);
}

#[test]
fn shows_ten_releases_at_most() {
    let fourteen: Vec<i32> = (0..14).collect();
    assert_eq!(shown_releases(&fourteen, None).len(), 10);
    assert_eq!(shown_releases(&[1, 2], Some(1)), [1]);
}

// the UP button's program chooser

fn paths(list: &[RecompExecutable]) -> Vec<&str> {
    list.iter().map(|c| c.path.as_str()).collect()
}

#[test]
fn lists_the_programs_that_could_be_the_game_first_playouts_pick_first_the_others_after() {
    let choices = exe_choice_list(&executables(vec![
        exe("Game.exe"),
        RecompExecutable {
            auto: true,
            current: true,
            ..exe("Launcher.exe")
        },
        noted("unins000.exe", "Uninstaller"),
    ]));
    assert_eq!(choices.best.map(|best| best.path), some("Launcher.exe"));
    assert_eq!(
        paths(&choices.list),
        ["Launcher.exe", "Game.exe", "unins000.exe"]
    );
}

#[test]
fn guesses_the_first_that_could_be_the_game_without_a_pick_and_none_when_no_program_could_be() {
    let games = exe_choice_list(&executables(vec![exe("A.exe"), exe("B.exe")]));
    assert_eq!(games.best.map(|best| best.path), some("A.exe"));
    let helpers = exe_choice_list(&executables(vec![noted("setup.exe", "Setup program")]));
    assert_eq!(helpers.best, None);
    assert_eq!(paths(&helpers.list), ["setup.exe"]);
}

#[test]
fn labels_the_best_guess_and_why_a_program_is_probably_not_the_game() {
    ui_test(async {
        assert_eq!(
            exe_choice_badges(&exe("Game.exe"), true),
            [badge("Best guess", ExeBadgeKind::Accent)]
        );
        assert_eq!(
            exe_choice_badges(&noted("unins000.exe", "Uninstaller"), false),
            [badge("Uninstaller", ExeBadgeKind::Warn)]
        );
    });
}
