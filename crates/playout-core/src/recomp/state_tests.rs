use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use playout_shared::recomp::{
    GameFileSource, InstalledRecompVerified, RecompExeChosen, RecompExeIdentified,
    RecompExeIdentifiedBy,
};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::state::{
    create_recomp_state, create_recomp_state_with, empty_manifest, parse_recomp_manifest,
    recomp_manifest_path, resolve_recomp_root, RecompHeldRecord, RecompHeldRecordState,
    RecompImageOfferRecordState, RecompManifest, RecompStateOptions,
    RecompUnpackedFolderRecordState, ResolveRecompRootOptions,
};
use crate::services::held_files::HeldEntry;

fn temp_root() -> TempDir {
    tempfile::Builder::new()
        .prefix("recomp-state-")
        .tempdir()
        .expect("a temp folder")
}

fn parse(value: Value) -> RecompManifest {
    parse_recomp_manifest(&value.to_string()).expect("a manifest")
}

fn keys<T>(map: &indexmap::IndexMap<String, T>) -> Vec<&str> {
    map.keys().map(String::as_str).collect()
}

// createRecompState

#[tokio::test]
async fn reads_empty_when_there_is_no_manifest() {
    let root = temp_root();
    assert_eq!(
        create_recomp_state(root.path()).read().await.unwrap(),
        empty_manifest()
    );
}

#[tokio::test]
async fn writes_atomically_and_reads_back() {
    let root = temp_root();
    let state = create_recomp_state(root.path());
    state
        .update(|m| {
            m.preferred.insert(
                "n64:majoras mask".to_string(),
                "github:zelda64recomp/zelda64recomp".to_string(),
            );
            m.cloud_dir = Some("G:\\My Drive".to_string());
        })
        .await
        .unwrap();
    let text = std::fs::read_to_string(recomp_manifest_path(root.path())).unwrap();
    let stored: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(stored["cloudDir"], json!("G:\\My Drive"));
    let fresh = create_recomp_state(root.path()).read().await.unwrap();
    assert_eq!(
        fresh.preferred.get("n64:majoras mask").map(String::as_str),
        Some("github:zelda64recomp/zelda64recomp")
    );
}

#[tokio::test]
async fn serializes_concurrent_updates() {
    let root = temp_root();
    let state = create_recomp_state(root.path());
    let updates = (0..20u64).map(|i| {
        state.update_async(move |m| {
            async move {
                let n: u64 = m
                    .preferred
                    .get("count")
                    .and_then(|count| count.parse().ok())
                    .unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(i % 3)).await;
                m.preferred.insert("count".to_string(), (n + 1).to_string());
                Ok(())
            }
            .boxed()
        })
    });
    for result in futures::future::join_all(updates).await {
        result.unwrap();
    }
    assert_eq!(
        state
            .read()
            .await
            .unwrap()
            .preferred
            .get("count")
            .map(String::as_str),
        Some("20")
    );
}

#[tokio::test]
async fn writes_nothing_when_the_change_throws_and_keeps_going() {
    let root = temp_root();
    let state = create_recomp_state(root.path());
    let err = state
        .update(|m| -> anyhow::Result<()> {
            m.cloud_dir = Some("X:\\nope".to_string());
            Err(anyhow::anyhow!("boom"))
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("boom"));
    assert_eq!(state.read().await.unwrap().cloud_dir, None);
    state
        .update(|m| {
            m.cloud_dir = Some("D:\\Dropbox".to_string());
        })
        .await
        .unwrap();
    assert_eq!(
        state.read().await.unwrap().cloud_dir.as_deref(),
        Some("D:\\Dropbox")
    );
}

#[tokio::test]
async fn returns_copies_callers_cannot_change_the_cached_manifest() {
    let root = temp_root();
    let state = create_recomp_state(root.path());
    let mut a = state.read().await.unwrap();
    a.preferred.insert("x".to_string(), "y".to_string());
    assert_eq!(state.read().await.unwrap().preferred.get("x"), None);
}

#[tokio::test(start_paused = true)]
async fn never_takes_a_manifest_it_cannot_read_for_an_empty_one_a_write_would_erase_it() {
    let root = temp_root();
    let seed = create_recomp_state(root.path());
    seed.update(|m| {
        m.cloud_dir = Some("G:\\My Drive".to_string());
    })
    .await
    .unwrap();
    let file = recomp_manifest_path(root.path());
    let before = std::fs::read_to_string(&file).unwrap();
    // The TS test spies on fs.readFile: here the read seam fails while `fails` is above 0.
    let fails = Arc::new(AtomicI64::new(i64::MAX));
    let read_file = {
        let fails = fails.clone();
        Arc::new(move |path: PathBuf| {
            let fails = fails.clone();
            async move {
                if fails.fetch_sub(1, Ordering::SeqCst) > 0 {
                    return Err(io::Error::other("locked"));
                }
                tokio::fs::read_to_string(path).await
            }
            .boxed()
        })
    };
    let state = create_recomp_state_with(
        root.path(),
        RecompStateOptions {
            read_file: Some(read_file),
        },
    );
    let err = state.read().await.unwrap_err();
    assert!(err.to_string().contains("cannot be read"), "{err}");
    let err = state
        .update(|m| {
            m.preferred.insert("x".to_string(), "y".to_string());
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("cannot be read"), "{err}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    // A lock that clears: read again, nothing lost.
    fails.store(2, Ordering::SeqCst);
    assert_eq!(
        state.read().await.unwrap().cloud_dir.as_deref(),
        Some("G:\\My Drive")
    );
}

#[tokio::test]
async fn sets_a_damaged_manifest_aside_as_bad() {
    let root = temp_root();
    let file = recomp_manifest_path(root.path());
    std::fs::create_dir_all(root.path().join(".playout")).unwrap();
    std::fs::write(&file, "{ not json").unwrap();
    assert_eq!(
        create_recomp_state(root.path()).read().await.unwrap(),
        empty_manifest()
    );
    let mut bad = file.into_os_string();
    bad.push(".bad");
    assert!(PathBuf::from(bad).exists());
}

// Rust only: a JS promise cannot be dropped halfway, a future can.
#[tokio::test]
async fn an_update_dropped_halfway_never_leaves_the_kept_manifest_behind_the_file() {
    let root = temp_root();
    let state = create_recomp_state(root.path());
    for i in 0..40u64 {
        let _ = tokio::time::timeout(
            Duration::from_micros(i * 50),
            state.update(move |m| {
                m.preferred.insert(format!("k{i}"), "v".to_string());
            }),
        )
        .await;
        let kept = state.read().await.unwrap();
        let stored = create_recomp_state(root.path()).read().await.unwrap();
        assert_eq!(kept, stored);
    }
}

#[test]
fn fills_in_missing_fields_of_installed_records_and_drops_unusable_ones() {
    let m = parse(json!({
        "version": 1,
        "installed": {
            "github:a/b": {
                "dir": "C:\\R\\B",
                "tag": "v1",
                "releaseFiles": ["b.exe", 3],
                "gameFiles": { "game": { "path": "C:\\rom.z64" } }
            },
            "broken": { "tag": "v1" },
            "worse": "nope"
        },
        "preferred": { "k": "github:a/b", "bad": 4 },
        "cloudDir": 7
    }));
    assert_eq!(keys(&m.installed), vec!["github:a/b"]);
    let rec = &m.installed["github:a/b"];
    assert_eq!(rec.id, "github:a/b");
    assert_eq!(rec.dir, "C:\\R\\B");
    assert_eq!(rec.release_files, vec!["b.exe".to_string()]);
    assert!(!rec.auto_update);
    assert_eq!(rec.verified, InstalledRecompVerified::Unverified);
    assert_eq!(rec.save_source, None);
    assert_eq!(keys(&rec.game_files), vec!["game"]);
    assert_eq!(rec.game_files["game"].path, "C:\\rom.z64");
    assert_eq!(rec.game_files["game"].source, GameFileSource::Picked);
    // No stored state: copying the saves to the Emulation folder is on, as for a new install.
    assert!(rec.cloud.enabled);
    assert_eq!(rec.cloud.conflict, None);
    assert_eq!(rec.save_suggestions, None);
    // No program choice in an older manifest: PlayOut's pick.
    assert_eq!(rec.exe_chosen, None);
    assert_eq!(rec.auto_exe, None);
    assert_eq!(keys(&m.preferred), vec!["k"]);
    assert_eq!(m.preferred["k"], "github:a/b");
    assert_eq!(m.cloud_dir, None);
    assert!(!m.saves_migrated);
    // No pin in an older manifest: it follows the newest release.
    assert_eq!(rec.pinned_tag, None);
}

#[test]
fn reads_the_disc_image_questions_and_the_identified_program_back_dropping_broken_ones() {
    let m = parse(json!({
        "version": 1,
        "installed": {
            "github:a/b": {
                "dir": "C:\\R\\B",
                "tag": "v1",
                "exeIdentified": { "exe": "c:\\r\\b\\game.exe", "by": "auto", "starts": 2 }
            },
            "github:c/d": { "dir": "C:\\R\\D", "tag": "v1", "exeIdentified": { "exe": "x", "by": "robot" } }
        },
        "imageOffers": {
            "github:a/b|d:\\game.iso": {
                "state": "kept",
                "recompId": "github:a/b",
                "gameId": "rom:ps2:x",
                "image": "D:\\Game.iso",
                "at": "2026-11-18T00:00:00.000Z"
            },
            "bad": { "state": "maybe", "recompId": "x", "gameId": "y", "image": "z" },
            "no-image": { "state": "pending", "recompId": "x", "gameId": "y" }
        }
    }));
    assert_eq!(
        m.installed["github:a/b"].exe_identified,
        Some(RecompExeIdentified {
            exe: "c:\\r\\b\\game.exe".to_string(),
            by: RecompExeIdentifiedBy::Auto,
            starts: 2,
        })
    );
    assert_eq!(m.installed["github:c/d"].exe_identified, None);
    assert_eq!(keys(&m.image_offers), vec!["github:a/b|d:\\game.iso"]);
    assert_eq!(
        m.image_offers["github:a/b|d:\\game.iso"].state,
        RecompImageOfferRecordState::Kept
    );
    assert!(parse_recomp_manifest("{}").unwrap().image_offers.is_empty());
}

#[test]
fn reads_the_unpacked_game_folders_and_folder_questions_back_dropping_broken_ones() {
    let folder = "C:\\Users\\me\\Games\\BR\\game";
    let m = parse(json!({
        "imageOffers": {
            "x|folder|c:\\users\\me\\games\\br\\game": {
                "state": "pending",
                "recompId": "x",
                "gameId": "rom:xbox360:br",
                "image": null,
                "folder": folder,
                "at": "2026-11-18T00:00:00.000Z"
            },
            "x|d:\\br.iso": {
                "state": "kept",
                "recompId": "x",
                "gameId": "rom:xbox360:br",
                "image": "D:\\BR.iso",
                "folder": folder,
                "at": "2026-11-18T00:00:00.000Z"
            }
        },
        "unpackedFolders": {
            "c:\\users\\me\\games\\br\\game": {
                "folder": folder,
                "recompId": "x",
                "gameId": "rom:xbox360:br",
                "at": "2026-11-18T00:00:00.000Z",
                "state": "kept"
            },
            "bad": { "folder": folder, "recompId": "x", "gameId": "y", "state": "gone" },
            "nofolder": { "recompId": "x", "gameId": "y", "state": "unpacked" }
        }
    }));
    let folder_only = &m.image_offers["x|folder|c:\\users\\me\\games\\br\\game"];
    assert_eq!(folder_only.image, None);
    assert_eq!(folder_only.folder.as_deref(), Some(folder));
    let both = &m.image_offers["x|d:\\br.iso"];
    assert_eq!(both.image.as_deref(), Some("D:\\BR.iso"));
    assert_eq!(both.folder.as_deref(), Some(folder));
    assert_eq!(
        keys(&m.unpacked_folders),
        vec!["c:\\users\\me\\games\\br\\game"]
    );
    assert_eq!(
        m.unpacked_folders["c:\\users\\me\\games\\br\\game"].state,
        RecompUnpackedFolderRecordState::Kept
    );
    assert!(parse_recomp_manifest("{}")
        .unwrap()
        .unpacked_folders
        .is_empty());
}

// The paths are Windows ones: what makes an entry this hold's own is decided by Windows path rules.
#[cfg(windows)]
#[test]
fn reads_held_images_back_keeping_only_entries_playout_made_for_that_hold() {
    let id = "m3x9k2-4f7a1c";
    let iso = "D:\\ROMs\\ps2\\Okami.iso";
    let held = "D:\\ROMs\\ps2\\.playout-held\\m3x9k2-4f7a1c\\Okami.iso";
    let m = parse(json!({
        "heldImages": {
            (id): {
                "recompId": "x",
                "gameId": "rom:ps2:okami",
                "offerKey": "x|d:\\roms\\ps2\\okami.iso",
                "image": iso,
                "folder": null,
                "entries": [
                    { "original": iso, "held": held },
                    // Not this hold's path: dropped (never renamed or trashed).
                    { "original": "D:\\ROMs\\ps2\\Other.iso", "held": "C:\\Windows\\Other.iso" }
                ],
                "at": "2026-11-18T00:00:00.000Z",
                "state": "crashed",
                "reason": "it closed",
                "decidedAt": "2026-11-18T00:00:21.000Z"
            },
            "../bad": { "recompId": "x", "gameId": "y", "entries": [], "state": "testing" },
            "okid-123456": { "recompId": "x", "gameId": "y", "entries": [], "state": "gone" }
        }
    }));
    assert_eq!(keys(&m.held_images), vec![id]);
    assert_eq!(
        m.held_images[id],
        RecompHeldRecord {
            hold_id: id.to_string(),
            recomp_id: "x".to_string(),
            game_id: "rom:ps2:okami".to_string(),
            offer_key: "x|d:\\roms\\ps2\\okami.iso".to_string(),
            image: Some(iso.to_string()),
            folder: None,
            entries: vec![HeldEntry {
                original: iso.to_string(),
                held: held.to_string(),
            }],
            at: "2026-11-18T00:00:00.000Z".to_string(),
            state: RecompHeldRecordState::Crashed,
            reason: Some("it closed".to_string()),
            decided_at: Some("2026-11-18T00:00:21.000Z".to_string()),
        }
    );
    assert!(parse_recomp_manifest("{}").unwrap().held_images.is_empty());
}

#[test]
fn reads_a_pinned_version_back() {
    let m = parse(json!({
        "version": 1,
        "installed": {
            "github:a/b": { "dir": "C:\\R\\B", "tag": "v1", "prevTag": "v2", "pinnedTag": "v1" },
            "github:c/d": { "dir": "C:\\R\\D", "tag": "v1", "pinnedTag": 5 }
        }
    }));
    assert_eq!(m.installed["github:a/b"].pinned_tag.as_deref(), Some("v1"));
    assert_eq!(m.installed["github:a/b"].prev_tag.as_deref(), Some("v2"));
    assert_eq!(m.installed["github:c/d"].pinned_tag, None);
}

// the program the user chose

#[test]
fn reads_back_and_an_incomplete_choice_is_dropped() {
    let m = parse(json!({
        "installed": {
            "chosen": {
                "dir": "C:\\R\\A",
                "tag": "v1",
                "exe": "D:\\Games\\A\\A.exe",
                "exeChosen": "user",
                "autoExe": "A_Installer.exe"
            },
            "noExe": { "dir": "C:\\R\\B", "tag": "v1", "exe": null, "exeChosen": "user" },
            "other": { "dir": "C:\\R\\C", "tag": "v1", "exe": "c.exe", "exeChosen": "robot" },
            "confirmed": { "dir": "C:\\R\\D", "tag": "v1", "exe": "d.exe", "exeChosen": "confirmed" }
        }
    }));
    let chosen = &m.installed["chosen"];
    assert_eq!(chosen.exe.as_deref(), Some("D:\\Games\\A\\A.exe"));
    assert_eq!(chosen.exe_chosen, Some(RecompExeChosen::User));
    assert_eq!(
        chosen.auto_exe.clone().flatten().as_deref(),
        Some("A_Installer.exe")
    );
    assert_eq!(m.installed["noExe"].exe_chosen, None);
    assert_eq!(m.installed["other"].exe_chosen, None);
    // PlayOut's pick, accepted by the player (Automatic, or it started the game).
    let confirmed = &m.installed["confirmed"];
    assert_eq!(confirmed.exe.as_deref(), Some("d.exe"));
    assert_eq!(confirmed.exe_chosen, Some(RecompExeChosen::Confirmed));
    assert_eq!(confirmed.auto_exe, None);
}

// resolveRecompRoot

fn no_program_files() -> ResolveRecompRootOptions {
    ResolveRecompRootOptions {
        program_files_dirs: Some(Vec::new()),
    }
}

#[tokio::test]
async fn uses_the_folder_next_to_playout_exe_when_it_can_be_written() {
    let root = temp_root();
    let exe_dir = root.path().join("PlayOut");
    let user_data = root.path().join("userData");
    assert_eq!(
        resolve_recomp_root(&exe_dir, &user_data, no_program_files()).await,
        exe_dir.join("Recompilations")
    );
}

#[tokio::test]
async fn never_uses_program_files() {
    let root = temp_root();
    let pf = root.path().join("Program Files");
    let exe_dir = pf.join("PlayOut");
    let user_data = root.path().join("userData");
    assert_eq!(
        resolve_recomp_root(
            &exe_dir,
            &user_data,
            ResolveRecompRootOptions {
                program_files_dirs: Some(vec![pf.clone()]),
            }
        )
        .await,
        user_data.join("Recompilations")
    );
    assert!(user_data.join("Recompilations").exists());
}

#[tokio::test]
async fn keeps_a_root_that_already_holds_installs() {
    let root = temp_root();
    let exe_dir = root.path().join("PlayOut");
    let user_data = root.path().join("userData");
    let fallback = user_data.join("Recompilations");
    let record = parse(json!({
        "installed": {
            "github:a/b": { "dir": fallback.join("B").to_string_lossy(), "tag": "v1" }
        }
    }))
    .installed
    .swap_remove("github:a/b")
    .expect("the record");
    create_recomp_state(&fallback)
        .update(move |m| {
            m.installed.insert("github:a/b".to_string(), record);
        })
        .await
        .unwrap();
    assert_eq!(
        resolve_recomp_root(&exe_dir, &user_data, no_program_files()).await,
        fallback
    );
}

// Port-only: PlayOut's pick kept aside, as saved.

#[test]
fn a_pick_that_is_null_is_told_from_one_that_is_missing() {
    let chosen = |auto: Value| {
        let mut record = json!({
            "dir": "C:\\R\\A", "tag": "v1", "exe": "a.exe", "exeChosen": "user"
        });
        if !auto.is_null() {
            record["autoExe"] = auto;
        }
        record
    };
    let mut none = chosen(Value::Null);
    none["autoExe"] = Value::Null;
    let m = parse(json!({
        "installed": {
            "known": chosen(json!("b.exe")),
            "none": none,
            "playouts": { "dir": "C:\\R\\B", "tag": "v1", "exe": "b.exe" }
        }
    }));
    assert_eq!(m.installed["known"].auto_exe, Some(Some("b.exe".into())));
    assert_eq!(m.installed["none"].auto_exe, Some(None));
    assert_eq!(m.installed["playouts"].auto_exe, None);
    // Saved and read again it is the same.
    let saved = serde_json::to_value(&m).unwrap();
    let records = &saved["installed"];
    assert_eq!(records["known"]["autoExe"], json!("b.exe"));
    assert_eq!(records["none"].get("autoExe"), Some(&Value::Null));
    assert_eq!(records["playouts"].get("autoExe"), None);
    assert_eq!(parse(saved), m);
}

#[test]
fn a_manifest_with_half_a_surrogate_pair_still_reads() {
    let m = parse_recomp_manifest(
        r#"{ "installed": {}, "preferred": { "n64:a\ud83c": "github:a/b", "n64:b": "github:c/d" } }"#,
    )
    .expect("a manifest");
    assert_eq!(m.preferred.len(), 2);
    assert_eq!(
        m.preferred.get("n64:b").map(String::as_str),
        Some("github:c/d")
    );
}
