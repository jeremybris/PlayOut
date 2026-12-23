//! Read-only checks against this PC: the real reg.exe and tasklist.exe output parses, and an edit of the real Steam
//! files (in memory only, never written) touches nothing but the key. Nothing here changes Windows or Steam.
//!
//! Off Windows every test passes without doing anything (TypeScript's `describe.skipIf(!onWindows)`).

use std::path::Path;

use super::game_bar::{GAME_BAR_KEY, GAME_BAR_VALUES};
use super::io::{
    create_real_io, reg_query, running_processes, win32_join, win32_normalize, RegData,
};
use super::steam_guide::STEAM_GUIDE_KEY;
use super::steam_vdf::{decode_vdf, encode_vdf, find_vdf_key, remove_vdf_key, set_vdf_key};
use super::winhanced::detect_winhanced;

const ON_WINDOWS: bool = cfg!(windows);

#[tokio::test]
async fn reads_the_game_bar_values_through_reg_exe() {
    if !ON_WINDOWS {
        return;
    }
    let io = create_real_io();
    let run = io.run();
    for name in GAME_BAR_VALUES {
        if let Some(v) = reg_query(&run, GAME_BAR_KEY, name).await.unwrap() {
            assert!(matches!(v.data, RegData::Number(_)));
        }
    }
    assert_eq!(
        reg_query(&run, GAME_BAR_KEY, "PlayOutNoSuchValue")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        reg_query(&run, "HKCU\\Software\\PlayOutNoSuchKey", "x")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn lists_running_programs_through_tasklist_exe() {
    if !ON_WINDOWS {
        return;
    }
    let io = create_real_io();
    let running = running_processes(
        &io.run(),
        &[
            "explorer.exe".to_string(),
            "playout-no-such.exe".to_string(),
        ],
    )
    .await
    .unwrap();
    assert!(!running.contains(&"playout-no-such.exe".to_string()));
}

#[tokio::test]
async fn reads_winhanced_when_it_runs() {
    if !ON_WINDOWS {
        return;
    }
    let io = create_real_io();
    // The settings are typed: a WinhancedSettings always holds booleans (TypeScript checked the type of one).
    let _settings = detect_winhanced(io.as_ref()).await.unwrap();
}

#[tokio::test]
async fn edits_the_real_steam_files_in_memory_without_touching_anything_else() {
    if !ON_WINDOWS {
        return;
    }
    let io = create_real_io();
    let path = reg_query(&io.run(), "HKCU\\Software\\Valve\\Steam", "SteamPath")
        .await
        .unwrap();
    let Some(RegData::Text(path)) = path.map(|v| v.data) else {
        return;
    };
    let steam = win32_normalize(&path.replace('/', "\\"));
    let mut files = vec![win32_join(&[&steam, "config", "config.vdf"])];
    // No userdata: only config.vdf.
    if let Ok(entries) = std::fs::read_dir(win32_join(&[&steam, "userdata"])) {
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            files.push(win32_join(&[
                &steam,
                "userdata",
                &id,
                "config",
                "localconfig.vdf",
            ]));
        }
    }
    for file in files {
        let Some(data) = io.read_file(Path::new(&file)).await.unwrap() else {
            continue;
        };
        let decoded = decode_vdf(&data);
        let (text, bom) = (decoded.text, decoded.bom);
        let block: &[&str] = if file.to_lowercase().contains("localconfig") {
            &["UserLocalConfigStore"]
        } else {
            &["InstallConfigStore", "Software", "Valve", "Steam"]
        };
        let before = find_vdf_key(&text, STEAM_GUIDE_KEY).unwrap();
        let edited = set_vdf_key(&text, STEAM_GUIDE_KEY, "0", block).unwrap();
        assert!(find_vdf_key(&edited.text, STEAM_GUIDE_KEY)
            .unwrap()
            .iter()
            .all(|e| e.value == "0"));
        if before.is_empty() {
            // Absent: adding then removing gives the exact bytes back.
            let removed = remove_vdf_key(&edited.text, STEAM_GUIDE_KEY).unwrap();
            assert!(encode_vdf(&removed.text, bom) == data);
        } else {
            let back = set_vdf_key(&edited.text, STEAM_GUIDE_KEY, &before[0].value, block)
                .unwrap()
                .text;
            assert_eq!(
                encode_vdf(&back, bom) == data,
                before.iter().all(|e| e.value == before[0].value)
            );
        }
    }
}
