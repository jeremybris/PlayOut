//! Port of `src/main/peerparty/exe.test.ts`.

// The folder search is tested with Windows paths: off Windows its helpers are not used.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::Game;
use serde_json::{json, Value};

use super::exe::{game_config_executable, resolve_peer_party_exe, ExeDirEntry, ExeIo, NODE_EXE_IO};

const DIR: &str = "D:\\Games\\Thing";

/// `path.join(DIR, rel)` (the tests' paths are Windows paths).
fn join(rel: &str) -> String {
    format!("{DIR}\\{rel}")
}

/// A game folder in memory: its files (relative, backslashes), text files by full path, and the ranked guess.
struct FakeIo {
    files: Vec<String>,
    full: Vec<String>,
    texts: IndexMap<String, String>,
    ranked: Vec<String>,
}

fn io(files: &[&str], texts: &[(String, &str)], ranked: &[&str]) -> FakeIo {
    FakeIo {
        files: files.iter().map(|f| f.to_string()).collect(),
        full: files.iter().map(|f| join(f).to_lowercase()).collect(),
        texts: texts
            .iter()
            .map(|(path, text)| (path.clone(), text.to_string()))
            .collect(),
        ranked: ranked.iter().map(|r| r.to_string()).collect(),
    }
}

#[async_trait]
impl ExeIo for FakeIo {
    async fn readdir(&self, dir: &str) -> std::io::Result<Vec<ExeDirEntry>> {
        let rel = if dir.to_lowercase() == DIR.to_lowercase() {
            String::new()
        } else {
            format!("{}\\", dir.get(DIR.len() + 1..).unwrap_or(""))
        };
        let mut names: IndexMap<String, bool> = IndexMap::new();
        for f in &self.files {
            if !f.to_lowercase().starts_with(&rel.to_lowercase()) {
                continue;
            }
            let parts: Vec<&str> = f[rel.len()..].split('\\').collect();
            names.insert(parts[0].to_string(), parts.len() > 1);
        }
        Ok(names
            .into_iter()
            .map(|(name, is_directory)| ExeDirEntry {
                name,
                is_directory,
                is_link: false,
            })
            .collect())
    }

    async fn is_file(&self, path: &str) -> bool {
        self.full.contains(&path.to_lowercase())
    }

    async fn read_text(&self, path: &str) -> Option<String> {
        self.texts.get(path).cloned()
    }

    async fn ranked_exes(&self, _dir: &str) -> Vec<String> {
        self.ranked.iter().map(|r| join(r)).collect()
    }
}

/// A game with the fields the search reads (the rest is filler).
fn game(fields: Value) -> Game {
    let mut value = json!({
        "id": "g",
        "source": "epic",
        "externalId": "x",
        "platformId": "windows",
        "title": "Thing",
        "sortTitle": "thing",
        "installed": true,
        "installDir": DIR,
        "launch": { "kind": "uri", "uri": "x://" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(fields)) = (value.as_object_mut(), fields.as_object()) {
        for (key, v) in fields {
            if v.is_null() {
                base.remove(key);
            } else {
                base.insert(key.clone(), v.clone());
            }
        }
    }
    serde_json::from_value(value).expect("a game")
}

/// Rust only: `path.basename` drops a trailing separator, so the folder's name still ranks its exes.
#[cfg(windows)]
#[tokio::test]
async fn ranks_by_the_folders_name_also_when_its_path_ends_in_a_separator() {
    let tmp = tempfile::tempdir().expect("a temp folder");
    let dir = tmp.path().join("Thing");
    std::fs::create_dir_all(&dir).expect("the folder");
    // The larger program is not the one with the folder's name.
    std::fs::write(dir.join("Other.exe"), vec![0u8; 4096]).expect("write");
    std::fs::write(dir.join("Thing.exe"), vec![0u8; 16]).expect("write");
    let plain = dir.to_string_lossy().into_owned();
    let with_separator = format!("{plain}{}", std::path::MAIN_SEPARATOR);
    for path in [plain, with_separator] {
        let ranked = NODE_EXE_IO.ranked_exes(&path).await;
        assert!(
            ranked.first().is_some_and(|p| p.ends_with("Thing.exe")),
            "{path}: {ranked:?}"
        );
    }
}

// describe('gameConfigExecutable')

#[test]
fn reads_microsoftgame_configs_executable_name() {
    assert_eq!(
        game_config_executable(
            "<Game><ExecutableList><Executable Name=\"bin\\Game.exe\" Id=\"Game\"/></ExecutableList></Game>"
        )
        .as_deref(),
        Some("bin\\Game.exe")
    );
    assert_eq!(game_config_executable("<Game/>"), None);
}

// describe('resolvePeerPartyExe'): Windows paths, so Windows' path rules.

#[cfg(windows)]
#[tokio::test]
async fn takes_an_xbox_app_games_configured_program() {
    let f = io(
        &["bin\\Game.exe"],
        &[(
            join("MicrosoftGame.config"),
            "<Executable Name=\"bin\\Game.exe\"/>",
        )],
        &[],
    );
    assert_eq!(
        resolve_peer_party_exe(&game(json!({ "source": "xbox" })), Some(&f)).await,
        Some(join("bin\\Game.exe"))
    );
}

#[cfg(windows)]
#[tokio::test]
async fn takes_the_known_exe_unless_it_is_a_launcher_or_outside_the_folder() {
    let f = io(&["Game.exe", "Launcher.exe"], &[], &["Game.exe"]);
    assert_eq!(
        resolve_peer_party_exe(&game(json!({ "exePath": join("Game.exe") })), Some(&f)).await,
        Some(join("Game.exe"))
    );
    assert_eq!(
        resolve_peer_party_exe(&game(json!({ "exePath": join("Launcher.exe") })), Some(&f)).await,
        Some(join("Game.exe"))
    );
    assert_eq!(
        resolve_peer_party_exe(&game(json!({ "exePath": "C:\\Other\\Game.exe" })), Some(&f)).await,
        Some(join("Game.exe"))
    );
}

#[cfg(windows)]
#[tokio::test]
async fn prefers_unreals_shipping_exe_outside_engine_before_the_ranked_guess() {
    let f = io(
        &[
            "Thing.exe",
            "Thing\\Binaries\\Win64\\Thing-Win64-Shipping.exe",
            "Engine\\Binaries\\Win64\\X-Win64-Shipping.exe",
        ],
        &[],
        &["Thing.exe"],
    );
    assert_eq!(
        resolve_peer_party_exe(&game(json!({})), Some(&f)).await,
        Some(join("Thing\\Binaries\\Win64\\Thing-Win64-Shipping.exe"))
    );
}

#[cfg(windows)]
#[tokio::test]
async fn takes_an_exec_launch_file_else_null_without_a_folder() {
    let f = io(&["run\\Game.exe"], &[], &[]);
    assert_eq!(
        resolve_peer_party_exe(
            &game(json!({
                "source": "manual",
                "launch": { "kind": "exec", "file": join("run\\Game.exe"), "args": [] }
            })),
            Some(&f)
        )
        .await,
        Some(join("run\\Game.exe"))
    );
    assert_eq!(
        resolve_peer_party_exe(&game(json!({ "installDir": null })), Some(&f)).await,
        None
    );
}
