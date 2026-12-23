//! Port of `src/main/peerparty/launch.test.ts`.

use playout_shared::types::Game;
use serde_json::{json, Value};

use super::launch::{
    build_peer_party_command, peer_party_failure, BuildPeerPartyCommandOptions,
    BuildPeerPartyCommandSplit, ProcessEnv,
};

const PEER_PARTY_EXE: &str = "C:\\Data\\PeerParty\\peerparty.exe";
const LOGS_DIR: &str = "C:\\Data\\PeerParty\\logs";

fn handoff_same(dir: Option<&str>) -> Option<String> {
    dir.map(str::to_string)
}

fn handoff_none(_dir: Option<&str>) -> Option<String> {
    None
}

/// A game with the fields the command reads (the rest is filler).
fn game(fields: Value) -> Game {
    let mut value = json!({
        "id": "g",
        "platformId": "windows",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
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
            base.insert(key.clone(), v.clone());
        }
    }
    serde_json::from_value(value).expect("a game")
}

fn env(pairs: &[(&str, &str)]) -> ProcessEnv {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn base<'a>(game: &'a Game, game_exe: &str, env: ProcessEnv) -> BuildPeerPartyCommandOptions<'a> {
    BuildPeerPartyCommandOptions {
        peer_party_exe: PEER_PARTY_EXE.to_string(),
        logs_dir: LOGS_DIR.to_string(),
        game_exe: game_exe.to_string(),
        game,
        env,
        handoff_dir: &handoff_same,
        split: None,
        offline: None,
    }
}

// describe('buildPeerPartyCommand')

#[test]
fn starts_the_game_exe_with_the_log_folder_in_the_exe_folder_with_the_steam_app_id() {
    let portal = game(json!({
        "source": "steam",
        "externalId": "620",
        "installDir": "D:\\Games\\Portal 2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" }
    }));
    let cmd = build_peer_party_command(base(
        &portal,
        "D:\\Games\\Portal 2\\portal2.exe",
        env(&[("PATH", "x"), ("PEERPARTY_GAME_ROOT", "stale")]),
    ));
    assert_eq!(cmd.file, PEER_PARTY_EXE);
    assert_eq!(
        cmd.args,
        strings(&["--log-dir", LOGS_DIR, "D:\\Games\\Portal 2\\portal2.exe"])
    );
    // The folder of a Windows path, as Windows' path rules cut it.
    if cfg!(windows) {
        assert_eq!(cmd.cwd, "D:\\Games\\Portal 2");
    }
    assert_eq!(cmd.env.get("PATH").map(String::as_str), Some("x"));
    assert_eq!(
        cmd.env.get("PEERPARTY_GAME_ROOT").map(String::as_str),
        Some("D:\\Games\\Portal 2")
    );
    assert_eq!(cmd.env.get("SteamAppId").map(String::as_str), Some("620"));
    assert_eq!(cmd.env.get("SteamGameId").map(String::as_str), Some("620"));
}

#[test]
fn passes_the_launch_arguments_only_for_the_same_program_and_leaves_out_an_unsafe_game_root() {
    let manual = game(json!({
        "source": "manual",
        "externalId": "x",
        "installDir": "D:\\",
        "launch": { "kind": "exec", "file": "D:\\Game\\Game.exe", "args": ["-windowed"] }
    }));
    let same = build_peer_party_command(BuildPeerPartyCommandOptions {
        handoff_dir: &handoff_none,
        ..base(
            &manual,
            "d:\\game\\game.exe",
            env(&[("PEERPARTY_GAME_ROOT", "stale")]),
        )
    });
    assert_eq!(
        same.args[same.args.len() - 1..].to_vec(),
        strings(&["-windowed"])
    );
    assert_eq!(same.env.get("PEERPARTY_GAME_ROOT"), None);
    assert_eq!(same.env.get("SteamAppId"), None);
    let other = build_peer_party_command(base(&manual, "D:\\Game\\Other.exe", env(&[])));
    assert_eq!(
        other.args,
        strings(&["--log-dir", LOGS_DIR, "D:\\Game\\Other.exe"])
    );
}

// describe('buildPeerPartyCommand split-screen')

fn split(players: i64, keyboard_mouse: bool) -> Vec<String> {
    let manual = game(json!({
        "source": "manual",
        "externalId": "x",
        "installDir": "D:\\Game",
        "launch": { "kind": "exec", "file": "D:\\Game\\Game.exe", "args": ["-windowed"] }
    }));
    build_peer_party_command(BuildPeerPartyCommandOptions {
        split: Some(BuildPeerPartyCommandSplit {
            players,
            keyboard_mouse,
        }),
        ..base(&manual, "D:\\Game\\Game.exe", env(&[]))
    })
    .args
}

fn index_of(args: &[String], value: &str) -> Option<usize> {
    args.iter().position(|a| a == value)
}

#[test]
fn puts_every_split_screen_option_before_the_game_and_its_arguments() {
    assert_eq!(
        split(3, false),
        strings(&[
            "--log-dir",
            LOGS_DIR,
            "--copy-saves",
            "--split-screen",
            "--instances",
            "3",
            "--inputs",
            "auto",
            "--no-kbm",
            "--stagger",
            "smart",
            "D:\\Game\\Game.exe",
            "-windowed"
        ])
    );
}

#[test]
fn keeps_the_keyboard_and_mouse_for_player_1_when_a_player_has_no_controller() {
    let args = split(2, true);
    assert_eq!(index_of(&args, "--no-kbm"), None);
    let at = index_of(&args, "--instances").expect("--instances");
    assert_eq!(args[at..at + 2].to_vec(), strings(&["--instances", "2"]));
}

#[test]
fn never_names_a_player_a_layout_or_a_room_peerparty_picks_the_layout_itself() {
    for args in [split(2, true), split(16, false)] {
        assert_eq!(index_of(&args, "--player"), None);
        assert_eq!(index_of(&args, "--layout"), None);
        assert_eq!(index_of(&args, "--room"), None);
        assert!(
            index_of(&args, "--split-screen").expect("--split-screen")
                < index_of(&args, "D:\\Game\\Game.exe").expect("the game")
        );
    }
}

// describe('peerPartyFailure')

#[test]
fn reads_peerpartys_last_error_line() {
    assert_eq!(
        peer_party_failure("noise\r\npeerparty: Steam is not running\r\n").as_deref(),
        Some("Steam is not running")
    );
    assert_eq!(peer_party_failure("nothing here"), None);
}

// describe('buildPeerPartyCommand for Offline Mode')

fn offline_game() -> Game {
    game(json!({
        "source": "steam",
        "externalId": "620",
        "installDir": "D:\\Games\\Portal 2",
        "launch": {
            "kind": "exec",
            "file": "D:\\Games\\Portal 2\\portal2.exe",
            "args": ["-novid"]
        },
        "user": { "extraArgs": "-windowed \"-name x\"" }
    }))
}

#[test]
fn turns_the_room_and_internet_play_off_then_the_game_its_arguments_and_its_extra_arguments() {
    let portal = offline_game();
    let cmd = build_peer_party_command(BuildPeerPartyCommandOptions {
        peer_party_exe: "C:\\Data\\PeerPartyOffline\\peerparty.exe".to_string(),
        offline: Some(true),
        ..base(
            &portal,
            "D:\\Games\\Portal 2\\portal2.exe",
            env(&[
                ("PATH", "x"),
                ("PEERPARTY_ROOM", "ABCD"),
                ("PEERPARTY_DATA_DIR", "C:\\elsewhere"),
                ("PEERPARTY_INTERNET", "1"),
            ]),
        )
    });
    assert_eq!(cmd.file, "C:\\Data\\PeerPartyOffline\\peerparty.exe");
    assert_eq!(
        cmd.args,
        strings(&[
            "--log-dir",
            LOGS_DIR,
            "--room",
            "off",
            "--set",
            "internet=off",
            "D:\\Games\\Portal 2\\portal2.exe",
            "-novid",
            "-windowed",
            "-name x"
        ])
    );
    assert_eq!(
        cmd.env.get("PEERPARTY_INTERNET").map(String::as_str),
        Some("0")
    );
    assert_eq!(cmd.env.get("PEERPARTY_ROOM"), None);
    assert_eq!(cmd.env.get("PEERPARTY_DATA_DIR"), None);
    assert_eq!(cmd.env.get("PATH").map(String::as_str), Some("x"));
    assert_eq!(cmd.env.get("SteamAppId").map(String::as_str), Some("620"));
    assert_eq!(cmd.env.get("SteamGameId").map(String::as_str), Some("620"));
}

#[test]
fn leaves_the_lan_and_split_screen_commands_as_they_were_no_extra_arguments() {
    let portal = offline_game();
    let lan = build_peer_party_command(base(
        &portal,
        "D:\\Games\\Portal 2\\portal2.exe",
        env(&[("PEERPARTY_ROOM", "ABCD")]),
    ));
    assert_eq!(
        lan.args,
        strings(&[
            "--log-dir",
            LOGS_DIR,
            "D:\\Games\\Portal 2\\portal2.exe",
            "-novid"
        ])
    );
    assert_eq!(
        lan.env.get("PEERPARTY_ROOM").map(String::as_str),
        Some("ABCD")
    );
    assert_eq!(lan.env.get("PEERPARTY_INTERNET"), None);
}
