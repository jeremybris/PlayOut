use std::collections::HashSet;
use std::path::Path;

use indexmap::IndexMap;
use serde_json::json;

use super::plan::{held_keys, plan_sync, BaseEntry, HeldKeysOptions, PlanInput, SyncAction};
use super::rules::{
    clean_sync_path, is_excluded, scope_for, sync_key, OLD_PS3_HDD, UPDATES_DLC_KEY,
};
use super::scan::SyncFile;
use super::types::EmulationManifest;

type Files = IndexMap<String, SyncFile>;
type Base = IndexMap<String, BaseEntry>;

fn full_hash(hash: &str) -> String {
    format!("{hash:0<40}")
}

fn file_at(path: &str, hash: &str, mtime_ms: f64) -> SyncFile {
    SyncFile {
        path: path.into(),
        size: hash.len() as u64,
        mtime_ms,
        hash: full_hash(hash),
    }
}

fn file(path: &str, hash: &str) -> SyncFile {
    file_at(path, hash, 1000.0)
}

fn map<const N: usize>(files: [SyncFile; N]) -> Files {
    files.into_iter().map(|f| (sync_key(&f.path), f)).collect()
}

fn base(entries: &[(&str, &str)]) -> Base {
    entries
        .iter()
        .map(|(path, hash)| {
            let entry = BaseEntry {
                path: path.to_string(),
                hash: full_hash(hash),
            };
            (sync_key(path), entry)
        })
        .collect()
}

fn describe(a: &SyncAction) -> String {
    match a {
        SyncAction::Download {
            key, backup_local, ..
        } => format!(
            "download {key}{}",
            if *backup_local { " (backup)" } else { "" }
        ),
        SyncAction::Upload {
            key,
            expect,
            backup_remote,
            ..
        } => format!(
            "upload {key}{} expect={}",
            if *backup_remote { " (backup)" } else { "" },
            expect.as_deref().map_or("none", |hash| &hash[..2])
        ),
        SyncAction::DeleteLocal { key, .. } => format!("deleteLocal {key}"),
        SyncAction::DeleteRemote { key, .. } => format!("deleteRemote {key}"),
        SyncAction::Record { key, entry } => format!(
            "record {key} {}",
            if entry.is_some() { "present" } else { "gone" }
        ),
    }
}

fn plan_skewed(local: Files, remote: Files, base: Base, skew_ms: f64) -> Vec<String> {
    plan_sync(&PlanInput {
        local: &local,
        remote: &remote,
        base: &base,
        hold: &HashSet::new(),
        hold_under: &[],
        skew_ms,
    })
    .iter()
    .map(describe)
    .collect()
}

fn plan(local: Files, remote: Files, base: Base) -> Vec<String> {
    plan_skewed(local, remote, base, 0.0)
}

#[test]
fn first_sync_merges_both_folders_same_contents_need_no_copy() {
    assert_eq!(
        plan(
            map([file("saves/a.srm", "aa"), file("bios/same.bin", "ss")]),
            map([file("saves/b.srm", "bb"), file("bios/same.bin", "ss")]),
            Base::new()
        ),
        [
            "record bios/same.bin present",
            "upload saves/a.srm expect=none",
            "download saves/b.srm"
        ]
    );
}

#[test]
fn first_sync_a_file_both_have_with_different_contents_goes_to_the_newer_the_other_is_backed_up() {
    assert_eq!(
        plan(
            map([file_at("saves/x", "l1", 2000.0)]),
            map([file_at("saves/x", "r1", 1000.0)]),
            Base::new()
        ),
        ["upload saves/x (backup) expect=r1"]
    );
    assert_eq!(
        plan(
            map([file_at("saves/x", "l1", 1000.0)]),
            map([file_at("saves/x", "r1", 2000.0)]),
            Base::new()
        ),
        ["download saves/x (backup)"]
    );
}

#[test]
fn puts_the_hosts_times_on_this_pcs_clock_before_comparing() {
    // The host's clock runs 10 s ahead: its 2000 is this PC's -8000, older than the local 1000.
    assert_eq!(
        plan_skewed(
            map([file_at("s", "l1", 1000.0)]),
            map([file_at("s", "r1", 2000.0)]),
            Base::new(),
            10_000.0
        ),
        ["upload s (backup) expect=r1"]
    );
}

#[test]
fn a_tie_goes_to_the_host() {
    assert_eq!(
        plan(
            map([file_at("s", "l1", 1000.0)]),
            map([file_at("s", "r1", 1000.0)]),
            Base::new()
        ),
        ["download s (backup)"]
    );
}

#[test]
fn a_change_on_one_side_goes_to_the_other_without_a_backup() {
    let b = base(&[("s", "o1")]);
    assert_eq!(
        plan(map([file("s", "n1")]), map([file("s", "o1")]), b.clone()),
        ["upload s expect=o1"]
    );
    assert_eq!(
        plan(map([file("s", "o1")]), map([file("s", "n1")]), b),
        ["download s"]
    );
}

#[test]
fn a_deletion_on_one_side_goes_to_the_other() {
    let b = base(&[("s", "o1")]);
    assert_eq!(
        plan(Files::new(), map([file("s", "o1")]), b.clone()),
        ["deleteRemote s"]
    );
    assert_eq!(
        plan(map([file("s", "o1")]), Files::new(), b),
        ["deleteLocal s"]
    );
}

#[test]
fn a_deletion_never_beats_a_change_the_changed_copy_comes_back() {
    let b = base(&[("s", "o1")]);
    assert_eq!(
        plan(map([file("s", "n1")]), Files::new(), b.clone()),
        ["upload s expect=none"]
    );
    assert_eq!(
        plan(Files::new(), map([file("s", "n1")]), b),
        ["download s"]
    );
}

#[test]
fn both_deleted_or_both_changed_the_same_way_only_the_base_moves() {
    let b = base(&[("s", "o1")]);
    assert_eq!(
        plan(Files::new(), Files::new(), b.clone()),
        ["record s gone"]
    );
    assert_eq!(
        plan(map([file("s", "n1")]), map([file("s", "n1")]), b),
        ["record s present"]
    );
}

#[test]
fn nothing_changed_nothing_to_do() {
    assert!(plan(
        map([file("s", "o1")]),
        map([file("s", "o1")]),
        base(&[("s", "o1")])
    )
    .is_empty());
}

#[test]
fn compares_paths_without_letter_case() {
    assert_eq!(
        plan(
            map([file("Saves/A.srm", "aa")]),
            map([file("saves/a.srm", "aa")]),
            Base::new()
        ),
        ["record saves/a.srm present"]
    );
}

#[test]
fn leaves_held_files_alone_whatever_changed() {
    let actions = plan_sync(&PlanInput {
        local: &map([file("s", "n1"), file("t", "n2")]),
        remote: &Files::new(),
        base: &base(&[("s", "o1"), ("t", "o2")]),
        hold: &HashSet::from(["s".to_string()]),
        hold_under: &[],
        skew_ms: 0.0,
    });
    let keys: Vec<&str> = actions.iter().map(SyncAction::key).collect();
    assert_eq!(keys, ["t"]);
}

#[test]
fn holds_files_written_moments_ago_on_either_pc_each_by_its_own_clock_and_unreadable_ones() {
    let hold = held_keys(HeldKeysOptions {
        local: &map([
            file_at("new-here", "a", 95_000.0),
            file_at("old-here", "b", 10_000.0),
        ]),
        remote: &map([
            file_at("new-there", "c", 495_000.0),
            file_at("old-there", "d", 10_000.0),
        ]),
        local_now: 100_000.0,
        remote_now: 500_000.0,
        settle_ms: 30_000.0,
        unsettled: vec!["locked".into()],
    });
    let mut hold: Vec<String> = hold.into_iter().collect();
    hold.sort();
    assert_eq!(hold, ["locked", "new-here", "new-there"]);
}

#[test]
fn leaves_out_roms_and_texturepacks_with_everything_in_them_in_any_letter_case_and_playouts_leftovers(
) {
    let scope = scope_for("C:\\Emu", None);
    for (path, excluded) in [
        ("roms", true),
        ("ROMS/psx/game.chd", true),
        ("texturepacks/dolphin/x.png", true),
        ("TexturePacks", true),
        ("saves/roms/x.srm", false),
        ("saves/romsave.srm", false),
        ("bios/scph1001.bin", false),
        ("saves/a.srm.playout-sync", true),
        ("storage/x/savedata.playout-old-2/f", true),
        ("storage/x/savedata.playout-new", true),
    ] {
        assert_eq!(is_excluded(path, &scope), excluded, "{path}");
    }
}

#[test]
fn also_leaves_out_a_rom_folder_inside_the_emulation_folder() {
    let extra = |roms: &str| scope_for("C:\\Emu", Some(Path::new(roms))).extra_excluded;
    let s = scope_for("C:\\Emu", Some(Path::new("c:\\emu\\Games\\")));
    assert_eq!(s.extra_excluded, [OLD_PS3_HDD, UPDATES_DLC_KEY, "games"]);
    assert!(is_excluded("games/psx/a.chd", &s));
    assert!(!is_excluded("gamesaves/a", &s));
    assert_eq!(extra("D:\\Roms"), [OLD_PS3_HDD, UPDATES_DLC_KEY]);
    assert_eq!(extra("C:\\Emu"), [OLD_PS3_HDD, UPDATES_DLC_KEY]);
    // PlayOut's old PS3 HDD place: each PC moves its own copy, and none deletes another's.
    assert!(is_excluded(
        "storage/rpcs3/dev_hdd0/game/BLUS30443/PARAM.SFO",
        &s
    ));
    assert!(!is_excluded("storage/rpcs3/other.txt", &s));
}

#[test]
fn never_syncs_updates_and_dlc_and_names_it_as_excluded_for_the_other_pc() {
    let s = scope_for("C:\\Emu", None);
    assert_eq!(UPDATES_DLC_KEY, "updates and dlc");
    assert!(s.extra_excluded.iter().any(|x| x == "updates and dlc"));
    for (path, excluded) in [
        ("Updates and DLC/PS3/dev_hdd0/game/x", true),
        ("updates and dlc/ps3/dev_hdd0/game/x", true),
        ("UPDATES AND DLC/Switch/title.nsp", true),
        ("Updates and DLC", true),
        ("Updates and DLC2/x", false),
        ("saves/Updates and DLC/x", false),
    ] {
        assert_eq!(is_excluded(path, &s), excluded, "{path}");
    }
}

#[test]
fn checks_paths_from_the_other_pc() {
    let scope = scope_for("C:\\Emu", None);
    let clean = |path: &str| clean_sync_path(path, &scope);
    assert_eq!(clean("saves/a.srm").as_deref(), Some("saves/a.srm"));
    assert_eq!(clean("saves\\a.srm").as_deref(), Some("saves/a.srm"));
    for bad in [
        "../x",
        "C:/x",
        "/abs",
        "saves/../../x",
        "a/b:c",
        "roms/x",
        "",
    ] {
        assert_eq!(clean(bad), None, "{bad}");
    }
    // What is no text at all (5 and null in the original's list) is dropped as the host's answer is read, along with
    // every other entry that is not a file.
    let hash = full_hash("aa");
    let manifest = EmulationManifest::from_value(&json!({
        "root": "D:\\Emu",
        "folderId": "folder-01",
        "now": 5000,
        "files": [
            { "path": 5, "size": 1, "mtimeMs": 1, "hash": hash },
            { "path": null, "size": 1, "mtimeMs": 1, "hash": hash },
            { "path": "negative", "size": -1, "mtimeMs": 1, "hash": hash },
            { "path": "half", "size": 1.5, "mtimeMs": 1, "hash": hash },
            { "path": "no-time", "size": 1, "hash": hash },
            null,
            { "path": "saves/a.srm", "size": 2, "mtimeMs": 1.5, "hash": hash }
        ],
        "unsettled": ["locked", 7],
        "linked": null
    }))
    .expect("a manifest");
    assert_eq!(
        manifest,
        EmulationManifest {
            root: "D:\\Emu".into(),
            folder_id: "folder-01".into(),
            now: 5000.0,
            files: vec![file_at("saves/a.srm", "aa", 1.5)],
            unsettled: vec!["locked".into()],
            linked: vec![],
            excluded: vec![],
        }
    );
    // Whole numbers go out as JavaScript writes them.
    assert!(serde_json::to_string(&manifest)
        .unwrap()
        .contains("\"now\":5000,"));
}
