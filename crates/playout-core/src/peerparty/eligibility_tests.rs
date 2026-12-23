//! Port of `src/main/peerparty/eligibility.test.ts`.

use indexmap::IndexMap;
use playout_shared::peerparty::{PeerPartyBlock, PeerPartyService};
use playout_shared::types::{Game, GameMetadata, LaunchSpec, RemoteGameInfo, SourceId};
use regex::Regex;
use serde_json::{json, Value};

use super::eligibility::{
    offline_falls_through, peer_party_eligibility, EligibilityPurpose, PeerPartyProbe,
    PeerPartyVerdict,
};

fn metadata(value: Value) -> GameMetadata {
    serde_json::from_value(value).expect("game metadata")
}

fn make_game(overrides: impl FnOnce(&mut Game)) -> Game {
    let mut game: Game = serde_json::from_value(json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "windows",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "installDir": "D:\\Games\\Portal 2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": "D:\\Games\\Portal 2" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": { "steamTags": { "tags": ["Puzzle", "Online Co-Op"], "vac": false } },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    }))
    .expect("a game");
    overrides(&mut game);
    game
}

fn clean() -> PeerPartyProbe {
    PeerPartyProbe {
        anti_cheat: vec![],
        anti_cheat_complete: true,
        anti_cheat_error: None,
        exe: Some("D:\\Games\\Portal 2\\portal2.exe".to_string()),
        services: vec![PeerPartyService::Steamworks],
        sdk_complete: None,
    }
}

fn recomp_only(game: &mut Game) {
    let mut extra = IndexMap::new();
    extra.insert("recompOnly".to_string(), json!("sm64"));
    game.extra = Some(extra);
    game.installed = false;
}

// describe('peerPartyEligibility')

#[test]
fn offers_an_installed_multiplayer_game_with_a_supported_service_and_no_anti_cheat() {
    assert_eq!(
        peer_party_eligibility(&make_game(|_| {}), Some(&clean()), None),
        PeerPartyVerdict {
            blocked: None,
            reason: None,
            services: vec![PeerPartyService::Steamworks],
            anti_cheat: vec![],
            exe: clean().exe,
            needs_scan: false,
        }
    );
}

#[test]
fn asks_for_a_folder_scan_only_once_the_metadata_checks_pass() {
    assert!(peer_party_eligibility(&make_game(|_| {}), None, None).needs_scan);
    assert!(!peer_party_eligibility(&make_game(|g| g.installed = false), None, None).needs_scan);
}

#[test]
fn checks_in_order_remote_rom_recompilation_installed_folder_tags_multiplayer() {
    let block = |g: &dyn Fn(&mut Game)| -> Option<PeerPartyBlock> {
        peer_party_eligibility(&make_game(|game| g(game)), Some(&clean()), None).blocked
    };
    assert_eq!(
        block(&|g| {
            g.remote = Some(RemoteGameInfo::default());
            g.installed = false;
        }),
        Some(PeerPartyBlock::Remote)
    );
    assert_eq!(
        block(&|g| g.source = SourceId::Rom),
        Some(PeerPartyBlock::Rom)
    );
    assert_eq!(
        block(&|g| {
            g.launch = LaunchSpec::Emulator {
                system_id: "snes".to_string(),
                rom_path: "x.sfc".to_string(),
                emulator_id: None,
            }
        }),
        Some(PeerPartyBlock::Rom)
    );
    assert_eq!(block(&recomp_only), Some(PeerPartyBlock::Recomp));
    assert_eq!(
        block(&|g| g.installed = false),
        Some(PeerPartyBlock::NotInstalled)
    );
    assert_eq!(
        block(&|g| g.install_dir = None),
        Some(PeerPartyBlock::NoFolder)
    );
    assert_eq!(
        block(&|g| {
            g.metadata =
                metadata(json!({ "steamTags": { "tags": ["Competitive", "Online Co-Op"] } }))
        }),
        Some(PeerPartyBlock::Competitive)
    );
    // Ricochet (Call of Duty since 2019) leaves no files: known by the title.
    assert_eq!(
        block(&|g| g.title = "Call of Duty®: Modern Warfare® III".to_string()),
        Some(PeerPartyBlock::AntiCheat)
    );
    // An Xbox 360 game in Windows' emulator.
    assert_eq!(
        block(&|g| {
            g.source = SourceId::Xbox;
            g.external_id = "Xbox360BackwardCompatibil.PrimaryFuzion_ksqcvrsvwz2jp".to_string();
        }),
        Some(PeerPartyBlock::NoService)
    );
    assert_eq!(
        block(&|g| g.metadata = metadata(json!({ "genres": ["Free to Play", "Multiplayer"] }))),
        Some(PeerPartyBlock::Competitive)
    );
    assert_eq!(
        block(&|g| g.metadata = metadata(json!({ "steamTags": { "tags": ["Puzzle"] } }))),
        Some(PeerPartyBlock::NoMultiplayer)
    );
}

#[test]
fn treats_local_multiplayer_lan_tags_and_2_plus_players_as_multiplayer() {
    let ok = |extra: Value| -> bool {
        let mut value = json!({ "steamTags": { "tags": [], "vac": false } });
        if let (Some(base), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
            for (key, v) in extra {
                base.insert(key.clone(), v.clone());
            }
        }
        peer_party_eligibility(
            &make_game(|g| g.metadata = metadata(value)),
            Some(&clean()),
            None,
        )
        .blocked
        .is_none()
    };
    assert!(ok(json!({ "tags": ["split screen"] })));
    assert!(ok(json!({ "genres": ["LAN"] })));
    assert!(ok(json!({ "localPlayers": { "max": 4 } })));
    assert!(!ok(json!({ "localPlayers": { "max": 1 } })));
}

#[test]
fn blocks_valve_anti_cheat_from_steam_and_a_steam_game_whose_vac_answer_is_not_read_yet() {
    let tags = |steam_tags: Value| -> GameMetadata {
        let mut value = json!({ "tags": ["Online Co-Op"] });
        if let (Some(base), Some(extra)) = (value.as_object_mut(), steam_tags.as_object()) {
            for (key, v) in extra {
                base.insert(key.clone(), v.clone());
            }
        }
        metadata(json!({ "steamTags": value }))
    };
    let vac = peer_party_eligibility(
        &make_game(|g| g.metadata = tags(json!({ "vac": true }))),
        Some(&clean()),
        None,
    );
    assert_eq!(vac.blocked, Some(PeerPartyBlock::AntiCheat));
    assert!(vac
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("Valve Anti-Cheat"));
    assert_eq!(
        peer_party_eligibility(
            &make_game(|g| g.metadata = tags(json!({}))),
            Some(&clean()),
            None
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheatUnknown)
    );
    // Another store's game: VAC blocks it when its matched Steam app has it; no answer is not a block.
    let epic = |g: &mut Game| {
        g.source = SourceId::Epic;
        g.launch = LaunchSpec::Uri {
            uri: "x".to_string(),
        };
    };
    assert_eq!(
        peer_party_eligibility(
            &make_game(|g| {
                epic(g);
                g.metadata = tags(json!({ "vac": true }));
            }),
            Some(&clean()),
            None
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheat)
    );
    assert_eq!(
        peer_party_eligibility(
            &make_game(|g| {
                epic(g);
                g.metadata = tags(json!({}));
            }),
            Some(&clean()),
            None
        )
        .blocked,
        None
    );
}

#[test]
fn blocks_anti_cheat_found_an_unknown_anti_cheat_answer_no_program_and_no_service() {
    let g = make_game(|_| {});
    let v = peer_party_eligibility(
        &g,
        Some(&PeerPartyProbe {
            anti_cheat: vec!["Easy Anti-Cheat".to_string()],
            ..clean()
        }),
        None,
    );
    assert_eq!(v.blocked, Some(PeerPartyBlock::AntiCheat));
    assert!(v
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("Easy Anti-Cheat"));
    assert_eq!(
        peer_party_eligibility(
            &g,
            Some(&PeerPartyProbe {
                anti_cheat_complete: false,
                ..clean()
            }),
            None
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheatUnknown)
    );
    assert_eq!(
        peer_party_eligibility(
            &g,
            Some(&PeerPartyProbe {
                anti_cheat_error: Some(true),
                anti_cheat_complete: false,
                ..clean()
            }),
            None
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheatUnknown)
    );
    assert_eq!(
        peer_party_eligibility(
            &g,
            Some(&PeerPartyProbe {
                exe: None,
                ..clean()
            }),
            None
        )
        .blocked,
        Some(PeerPartyBlock::NoExe)
    );
    assert_eq!(
        peer_party_eligibility(
            &g,
            Some(&PeerPartyProbe {
                services: vec![],
                ..clean()
            }),
            None
        )
        .blocked,
        Some(PeerPartyBlock::NoService)
    );
}

// describe('peerPartyEligibility for Offline Mode')

fn offline(g: impl FnOnce(&mut Game), probe: &PeerPartyProbe) -> PeerPartyVerdict {
    peer_party_eligibility(
        &make_game(g),
        Some(probe),
        Some(EligibilityPurpose::Offline),
    )
}

fn solo(g: &mut Game) {
    g.metadata = metadata(json!({ "steamTags": { "tags": ["Puzzle"], "vac": false } }));
}

#[test]
fn passes_a_single_player_game_with_no_multiplayer_service() {
    let no_services = PeerPartyProbe {
        services: vec![],
        ..clean()
    };
    let v = offline(solo, &no_services);
    assert_eq!(v.blocked, None);
    assert_eq!(v.exe, clean().exe);
    assert!(!v.needs_scan);
    assert!(
        peer_party_eligibility(&make_game(solo), None, Some(EligibilityPurpose::Offline))
            .needs_scan
    );
    // The LAN verdict for the same game is unchanged.
    assert_eq!(
        peer_party_eligibility(&make_game(solo), Some(&no_services), None).blocked,
        Some(PeerPartyBlock::NoMultiplayer)
    );
    assert_eq!(
        peer_party_eligibility(&make_game(|_| {}), Some(&no_services), None).blocked,
        Some(PeerPartyBlock::NoService)
    );
}

#[test]
fn keeps_every_anti_cheat_check_vac_vac_unknown_kernel_titles_competitive_tags_the_scan() {
    assert_eq!(
        offline(
            |g| g.metadata = metadata(json!({ "steamTags": { "tags": ["Puzzle"], "vac": true } })),
            &clean()
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheat)
    );
    assert_eq!(
        offline(
            |g| g.metadata = metadata(json!({ "steamTags": { "tags": ["Puzzle"] } })),
            &clean()
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheatUnknown)
    );
    assert_eq!(
        offline(
            |g| {
                solo(g);
                g.title = "Call of Duty: Black Ops 6".to_string();
            },
            &clean()
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheat)
    );
    assert_eq!(
        offline(
            |g| {
                g.metadata =
                    metadata(json!({ "steamTags": { "tags": ["Free to Play"], "vac": false } }))
            },
            &clean()
        )
        .blocked,
        Some(PeerPartyBlock::Competitive)
    );
    assert_eq!(
        offline(
            solo,
            &PeerPartyProbe {
                anti_cheat: vec!["EasyAntiCheat".to_string()],
                ..clean()
            }
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheat)
    );
    assert_eq!(
        offline(
            solo,
            &PeerPartyProbe {
                anti_cheat_complete: false,
                ..clean()
            }
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheatUnknown)
    );
    assert_eq!(
        offline(
            solo,
            &PeerPartyProbe {
                anti_cheat_error: Some(true),
                ..clean()
            }
        )
        .blocked,
        Some(PeerPartyBlock::AntiCheatUnknown)
    );
}

#[test]
fn counts_a_battle_net_game_as_anti_cheat_unknown_warden_leaves_no_files_before_any_scan() {
    let d2r = |g: &mut Game| {
        solo(g);
        g.source = SourceId::Battlenet;
        g.title = "Diablo II: Resurrected".to_string();
    };
    let v = offline(d2r, &clean());
    assert_eq!(v.blocked, Some(PeerPartyBlock::AntiCheatUnknown));
    assert!(Regex::new(r"Battle\.net")
        .expect("pattern")
        .is_match(v.reason.as_deref().unwrap_or("")));
    let unscanned =
        peer_party_eligibility(&make_game(d2r), None, Some(EligibilityPurpose::Offline));
    assert_eq!(unscanned.blocked, Some(PeerPartyBlock::AntiCheatUnknown));
    assert!(!unscanned.needs_scan);
    assert!(!offline_falls_through(v.blocked));
    // Other stores still go by the scan.
    assert_eq!(
        offline(
            |g| {
                solo(g);
                g.source = SourceId::Gog;
            },
            &clean()
        )
        .blocked,
        None
    );
}

#[test]
fn blocks_a_game_with_no_program_and_an_xbox_360_game() {
    assert_eq!(
        offline(
            solo,
            &PeerPartyProbe {
                exe: None,
                ..clean()
            }
        )
        .blocked,
        Some(PeerPartyBlock::NoExe)
    );
    let xbox = offline(
        |g| {
            solo(g);
            g.source = SourceId::Xbox;
            g.external_id = "Microsoft.Xbox360BackwardCompatibility_x".to_string();
        },
        &clean(),
    );
    assert!(xbox.reason.as_deref().unwrap_or("").contains("Xbox 360"));
}

#[test]
fn lets_games_it_never_applies_to_fall_through_silently() {
    let cases: Vec<Box<dyn Fn(&mut Game)>> = vec![
        Box::new(|g| g.remote = Some(RemoteGameInfo::default())),
        Box::new(|g| g.source = SourceId::Rom),
        Box::new(recomp_only),
        Box::new(|g| g.installed = false),
        Box::new(|g| g.install_dir = None),
    ];
    for case in cases {
        let v = offline(
            |g| {
                solo(g);
                case(g);
            },
            &clean(),
        );
        assert!(offline_falls_through(v.blocked), "{:?}", v.blocked);
    }
    assert!(!offline_falls_through(Some(PeerPartyBlock::AntiCheat)));
    assert!(!offline_falls_through(Some(PeerPartyBlock::NoExe)));
    assert!(!offline_falls_through(None));
}
