use serde_json::{json, Value};

use crate::peerparty::{
    is_xbox360_backward_compatible, offline_play_state, peer_party_block_tags,
    peer_party_for_overlay, peer_party_has_multiplayer, peer_party_kernel_anti_cheat,
    split_screen_max_players, split_screen_plan, PeerPartyOverlayTarget, PeerPartySession,
    PeerPartySessionMode, PeerPartyStatusOffline, SplitScreenPlan, PEERPARTY_BLOCK_TAGS,
    PEERPARTY_MULTIPLAYER_TAGS,
};
use crate::types::Game;

/// A whole game (the TS tests pass objects holding only the fields under test) with `overrides` laid over it.
fn game(overrides: Value) -> Game {
    let mut game = json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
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
    if let (Some(base), Some(overrides)) = (game.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(game).expect("a game")
}

fn meta(metadata: Value) -> Game {
    game(json!({ "metadata": metadata }))
}

mod peer_party_tags {
    use super::*;

    #[test]
    fn blocks_free_to_play_competitive_esports_and_mmo_but_not_a_plain_pvp_tag() {
        assert!(PEERPARTY_BLOCK_TAGS.contains(&"Free to Play"));
        assert!(!PEERPARTY_BLOCK_TAGS.contains(&"PvP"));
        // TowerFall, Spelunky 2, Age of Mythology: PvP and LAN-friendly, no anti-cheat.
        assert_eq!(
            peer_party_block_tags(&meta(
                json!({ "steamTags": { "tags": ["pvp", "Online Co-Op"] } })
            )),
            Vec::<String>::new()
        );
        assert_eq!(
            peer_party_block_tags(&meta(
                json!({ "steamTags": { "tags": ["PvP", "Competitive"] } })
            )),
            vec!["Competitive"]
        );
        assert_eq!(
            peer_party_block_tags(&meta(json!({ "tags": ["Free To Play"] }))),
            vec!["Free to Play"]
        );
        assert_eq!(
            peer_party_block_tags(&meta(json!({ "steamTags": { "tags": ["Online Co-Op"] } }))),
            Vec::<String>::new()
        );
    }

    #[test]
    fn blocks_competitive_genres_and_tags_of_games_with_no_steam_tags() {
        assert_eq!(
            peer_party_block_tags(&meta(json!({ "genres": ["Shooter", "PvP"] }))),
            Vec::<String>::new()
        );
        assert_eq!(
            peer_party_block_tags(&meta(json!({ "tags": ["eSports", "MMO"] }))),
            vec!["eSports", "MMO"]
        );
        assert_eq!(
            peer_party_block_tags(&meta(json!({ "genres": ["Massively Multiplayer"] }))),
            vec!["Massively Multiplayer"]
        );
    }

    #[test]
    fn knows_the_call_of_duty_games_whose_ricochet_anti_cheat_leaves_no_files_and_no_others() {
        for t in [
            "Call of Duty®",
            "Call of Duty HQ",
            "Call of Duty: Modern Warfare",
            "Call of Duty®: Modern Warfare® II",
            "Call of Duty®: Modern Warfare® III",
            "Call of Duty: Black Ops Cold War",
            "Call of Duty®: Black Ops 6",
            "Call of Duty: Vanguard",
            "Call of Duty: Warzone",
        ] {
            assert_eq!(
                peer_party_kernel_anti_cheat(t).as_deref(),
                Some("Ricochet"),
                "{t}"
            );
        }
        for t in [
            "Call of Duty (2003)",
            "Call of Duty: United Offensive",
            "Call of Duty 4: Modern Warfare",
            "Call of Duty: Modern Warfare Remastered",
            "Call of Duty: Black Ops",
            "Call of Duty: World at War",
            "Factorio",
        ] {
            assert_eq!(peer_party_kernel_anti_cheat(t), None, "{t}");
        }
    }

    #[test]
    fn tells_an_xbox_360_game_in_windows_emulator_from_an_xbox_app_pc_game() {
        let xbox = |external_id: &str| game(json!({ "source": "xbox", "externalId": external_id }));
        assert!(is_xbox360_backward_compatible(
            &xbox("Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_ksqcvrsvwz2jp"),
            None
        ));
        assert!(is_xbox360_backward_compatible(
            &xbox("SomeGame_8wekyb3d8bbwe"),
            Some("C:\\XboxGames\\Conker\\Content\\EmuMenu\\EmuMenu.exe")
        ));
        assert!(!is_xbox360_backward_compatible(
            &xbox("Microsoft.Halo_8wekyb3d8bbwe"),
            Some("C:\\XboxGames\\Halo\\Content\\halo.exe")
        ));
        assert!(!is_xbox360_backward_compatible(
            &game(json!({ "source": "steam", "externalId": "1" })),
            Some("C:\\g\\EmuMenu.exe")
        ));
    }

    #[test]
    fn finds_multiplayer_from_any_tag_list_case_insensitively() {
        assert!(PEERPARTY_MULTIPLAYER_TAGS.contains(&"Online Co-Op"));
        assert!(PEERPARTY_MULTIPLAYER_TAGS.contains(&"LAN"));
        let unique: std::collections::HashSet<_> = PEERPARTY_MULTIPLAYER_TAGS.iter().collect();
        assert_eq!(unique.len(), PEERPARTY_MULTIPLAYER_TAGS.len());
        assert!(peer_party_has_multiplayer(&meta(
            json!({ "genres": ["multiplayer"] })
        )));
        assert!(!peer_party_has_multiplayer(&meta(
            json!({ "genres": ["Puzzle"] })
        )));
    }
}

mod split_screen_set_up {
    use super::*;

    fn players(max: Option<i64>) -> Game {
        match max {
            None => meta(json!({})),
            Some(max) => meta(json!({ "localPlayers": { "max": max } })),
        }
    }

    fn plan(players: i64, keyboard_mouse: bool) -> SplitScreenPlan {
        SplitScreenPlan {
            players,
            keyboard_mouse,
        }
    }

    #[test]
    fn gives_one_player_per_controller_2_at_least_and_the_games_maximum_else_16_at_most() {
        assert_eq!(split_screen_plan(0.0, &players(None)), plan(2, true));
        assert_eq!(split_screen_plan(1.0, &players(None)), plan(2, true));
        assert_eq!(split_screen_plan(2.0, &players(None)), plan(2, false));
        assert_eq!(split_screen_plan(5.0, &players(None)), plan(5, false));
        assert_eq!(split_screen_plan(30.0, &players(None)), plan(16, false));
        assert_eq!(split_screen_plan(6.0, &players(Some(4))), plan(4, false));
        assert_eq!(split_screen_plan(f64::NAN, &players(None)), plan(2, true));
    }

    #[test]
    fn ignores_a_local_maximum_below_2_an_online_game_peer_party_joins_over_its_lan_hook() {
        assert_eq!(split_screen_max_players(&players(Some(1))), 16);
        assert_eq!(split_screen_max_players(&players(Some(8))), 8);
        assert_eq!(split_screen_max_players(&players(Some(64))), 16);
        assert_eq!(split_screen_max_players(&players(None)), 16);
    }
}

mod peer_party_for_overlay_ {
    use super::*;

    fn lan() -> PeerPartySession {
        PeerPartySession {
            game_id: "g1".to_string(),
            exe: "D:\\Games\\G\\Game.exe".to_string(),
            mode: Some(PeerPartySessionMode::Lan),
            ..Default::default()
        }
    }

    fn target(game_id: Option<&str>, program: Option<&str>) -> PeerPartyOverlayTarget {
        PeerPartyOverlayTarget {
            game_id: game_id.map(str::to_string),
            program: program.map(str::to_string),
        }
    }

    #[test]
    fn follows_the_game_its_program_or_any_game_but_never_an_offline_mode_session() {
        let lan = lan();
        assert!(peer_party_for_overlay(
            Some(&lan),
            &target(Some("g1"), None)
        ));
        assert!(!peer_party_for_overlay(
            Some(&lan),
            &target(Some("g2"), None)
        ));
        assert!(peer_party_for_overlay(
            Some(&lan),
            &target(None, Some("C:\\x\\game.EXE"))
        ));
        assert!(peer_party_for_overlay(Some(&lan), &target(None, None)));
        let offline = PeerPartySession {
            mode: Some(PeerPartySessionMode::Offline),
            ..lan.clone()
        };
        assert!(!peer_party_for_overlay(
            Some(&offline),
            &target(Some("g1"), None)
        ));
        assert!(!peer_party_for_overlay(Some(&offline), &target(None, None)));
        assert!(!peer_party_for_overlay(None, &target(None, None)));
    }
}

mod offline_play_state_ {
    use super::*;

    fn through() -> PeerPartyStatusOffline {
        PeerPartyStatusOffline {
            through: true,
            checking: false,
            reason: None,
        }
    }

    fn other(title: &str) -> String {
        format!("PeerParty is already running {title}.")
    }

    fn session(game_id: &str, title: &str) -> PeerPartySession {
        PeerPartySession {
            game_id: game_id.to_string(),
            title: title.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn reads_starts_normally_while_another_games_peer_party_session_runs() {
        assert_eq!(
            offline_play_state(Some(&through()), Some(&session("a", "A")), "b", other),
            Some(PeerPartyStatusOffline {
                through: false,
                checking: false,
                reason: Some("PeerParty is already running A.".to_string()),
            })
        );
    }

    #[test]
    fn keeps_mains_answer_for_no_session_the_games_own_session_or_a_game_not_going_through() {
        let through = through();
        assert_eq!(
            offline_play_state(Some(&through), None, "b", other),
            Some(through.clone())
        );
        assert_eq!(
            offline_play_state(Some(&through), Some(&session("b", "B")), "b", other),
            Some(through.clone())
        );
        let normal = PeerPartyStatusOffline {
            through: false,
            checking: false,
            reason: Some("anti-cheat".to_string()),
        };
        assert_eq!(
            offline_play_state(Some(&normal), Some(&session("a", "A")), "b", other),
            Some(normal.clone())
        );
        assert_eq!(
            offline_play_state(None, Some(&session("a", "A")), "b", other),
            None
        );
        assert_eq!(offline_play_state(None, None, "b", other), None);
    }
}
