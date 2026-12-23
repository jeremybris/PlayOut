use playout_shared::types::{Game, RemoteGameInfo};
use serde_json::json;

use super::competitive::{competitive_under, CompetitiveTarget};

#[derive(Default)]
struct Over<'a> {
    id: &'a str,
    title: &'a str,
    tags: &'a [&'a str],
    install_dir: Option<&'a str>,
    exe_path: Option<&'a str>,
    remote: bool,
}

fn game(over: Over<'_>) -> Game {
    let id = if over.id.is_empty() { "g" } else { over.id };
    let title = if over.title.is_empty() {
        "Game"
    } else {
        over.title
    };
    let mut game: Game = serde_json::from_value(json!({
        "id": id,
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
        "title": title,
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": { "steamTags": { "tags": over.tags } },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    }))
    .expect("a game");
    game.install_dir = over.install_dir.map(str::to_string);
    game.exe_path = over.exe_path.map(str::to_string);
    game.remote = over.remote.then(RemoteGameInfo::default);
    game
}

fn target(program: &str, exe: Option<&str>) -> CompetitiveTarget {
    CompetitiveTarget {
        program: program.to_string(),
        exe: exe.map(str::to_string),
    }
}

fn cs() -> Game {
    game(Over {
        id: "cs",
        title: "Arena Shooter",
        tags: &["FPS", "Competitive"],
        install_dir: Some("C:\\Steam\\steamapps\\common\\Arena"),
        ..Over::default()
    })
}

fn coop() -> Game {
    game(Over {
        id: "co",
        title: "Co-op Quest",
        tags: &["Online Co-Op"],
        install_dir: Some("C:\\Steam\\steamapps\\common\\Quest"),
        ..Over::default()
    })
}

fn mmo() -> Game {
    game(Over {
        id: "mmo",
        title: "Big World",
        tags: &["MMO"],
        exe_path: Some("D:\\BW\\bin\\bw.exe"),
        ..Over::default()
    })
}

// competitiveUnder (the overlay never pauses these)

#[test]
fn names_the_competitive_game_playout_is_running() {
    assert_eq!(
        competitive_under(&target("x.exe", None), Some(&cs()), Vec::new),
        Some("Arena Shooter is a competitive online game".to_string())
    );
    assert_eq!(
        competitive_under(&target("x.exe", None), Some(&coop()), Vec::new),
        None
    );
}

#[test]
fn finds_a_steam_game_started_outside_playout_by_its_install_folder_and_others_by_their_exe() {
    let all = || vec![coop(), cs(), mmo()];
    assert_eq!(
        competitive_under(
            &target(
                "arena.exe",
                Some("c:/steam/steamapps/common/arena/bin/win64/arena.exe")
            ),
            None,
            all
        ),
        Some("Arena Shooter is a competitive online game".to_string())
    );
    assert_eq!(
        competitive_under(&target("BW.EXE", None), None, all),
        Some("Big World is a competitive online game".to_string())
    );
    // A co-op game, a folder that only starts with the same name, and a host's game: paused as before.
    assert_eq!(
        competitive_under(
            &target(
                "quest.exe",
                Some("C:\\Steam\\steamapps\\common\\Quest\\quest.exe")
            ),
            None,
            all
        ),
        None
    );
    assert_eq!(
        competitive_under(
            &target("a.exe", Some("C:\\Steam\\steamapps\\common\\Arena2\\a.exe")),
            None,
            all
        ),
        None
    );
    assert_eq!(
        competitive_under(&target("bw.exe", None), None, || {
            vec![game(Over {
                id: "mmo",
                title: "Big World",
                tags: &["MMO"],
                exe_path: Some("D:\\BW\\bin\\bw.exe"),
                remote: true,
                ..Over::default()
            })]
        }),
        None
    );
}
