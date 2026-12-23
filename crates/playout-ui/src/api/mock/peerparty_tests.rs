use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::peerparty::{
    PeerPartyBlock, PeerPartyInviteResultResult, PeerPartyMode, PeerPartyOverlayStatus,
    PeerPartyOverlayStatusLan, PeerPartyPlayOptions, PeerPartyProgressPhase, PeerPartyService,
    PeerPartySessionMode, PeerPartyStatusOffline,
};
use playout_shared::types::{LibrarySettingsPatch, PlayOutEvent, PlayOutEventName, SettingsPatch};

use super::overlay_tests::{mock, record, Api};
use super::peerparty::{MOCK_OFFLINE_NAME, MOCK_PEERPARTY_VERSION};
use crate::testing::{advance, ui_test};

async fn id_of(api: &Api, title: &str) -> String {
    let library = api.get_library().await.unwrap();
    let game = library
        .games
        .iter()
        .find(|g| g.title == title && g.remote.is_none());
    game.unwrap_or_else(|| panic!("no {title}")).id.clone()
}

async fn turn_offline_mode_on(api: &Api) {
    api.update_settings(SettingsPatch {
        library: Some(LibrarySettingsPatch {
            offline_mode: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await
    .unwrap();
}

/// The messages of 'peerparty:offline-notice'.
fn record_notices(api: &Api) -> Arc<Mutex<Vec<String>>> {
    record(
        api,
        PlayOutEventName::PeerpartyOfflineNotice,
        |event| match event {
            PlayOutEvent::PeerpartyOfflineNotice(notice) => Some(notice.message.clone()),
            _ => None,
        },
    )
}

#[test]
fn offers_portal_2_after_its_folder_check_and_blocks_helldivers_2_for_its_anti_cheat() {
    ui_test(async {
        let api = mock("");
        let portal = id_of(&api, "Portal 2").await;
        let first = api.peer_party_status(&portal).await.unwrap();
        assert!(first.checking);
        assert!(!first.supported);
        advance(700).await;
        let status = api.peer_party_status(&portal).await.unwrap();
        assert!(status.supported);
        assert_eq!(
            status.services,
            [PeerPartyService::Steamworks, PeerPartyService::Eos]
        );
        let helldivers = id_of(&api, "Helldivers 2").await;
        api.peer_party_status(&helldivers).await.unwrap();
        let blocked = api.peer_party_status(&helldivers).await.unwrap();
        assert!(!blocked.supported);
        assert_eq!(blocked.blocked, Some(PeerPartyBlock::AntiCheat));
    });
}

#[test]
fn downloads_peer_party_on_the_first_start_then_runs_the_game_with_a_session() {
    ui_test(async {
        let api = mock("");
        let portal = id_of(&api, "Portal 2").await;
        let phases = record(
            &api,
            PlayOutEventName::PeerpartyProgress,
            |event| match event {
                PlayOutEvent::PeerpartyProgress(progress) => Some(progress.phase),
                _ => None,
            },
        );
        let sessions = record(
            &api,
            PlayOutEventName::PeerpartySession,
            |event| match event {
                PlayOutEvent::PeerpartySession(payload) => {
                    Some(payload.session.as_ref().map(|s| s.game_id.clone()))
                }
                _ => None,
            },
        );
        let (started, ()) = futures::join!(api.play_with_peer_party(&portal, None), advance(5000));
        assert!(started.unwrap().ok);
        assert_eq!(
            phases.lock().first(),
            Some(&PeerPartyProgressPhase::Checking)
        );
        assert!(phases.lock().contains(&PeerPartyProgressPhase::Downloading));
        assert_eq!(phases.lock().last(), Some(&PeerPartyProgressPhase::Done));
        assert_eq!(*sessions.lock(), [Some(portal.clone())]);
        let session = api.peer_party_session().await.unwrap().unwrap();
        assert_eq!(session.game_id, portal);
        let status = api.peer_party_status(&portal).await.unwrap();
        assert_eq!(
            status.installed_version.as_deref(),
            Some(MOCK_PEERPARTY_VERSION)
        );
    });
}

#[test]
fn shows_the_overlay_peer_party_tab_only_while_a_session_runs_peerparty_1_on_2_players() {
    ui_test(async {
        let none = mock("");
        assert_eq!(
            none.peer_party_overlay().await.unwrap(),
            PeerPartyOverlayStatus {
                active: false,
                game_title: None,
                lan: PeerPartyOverlayStatusLan::Off,
                players: None,
                mode: None,
                split_players: None,
            }
        );
        let (invited, ()) = futures::join!(none.peer_party_invite(), advance(600));
        assert_eq!(invited.unwrap().result, PeerPartyInviteResultResult::None);

        let api = mock("?mock=1&overlay=1&peerparty=1");
        // The overlay preview runs a game, through PeerParty with peerparty=1.
        let session = api.peer_party_session().await.unwrap().unwrap();
        assert_eq!(
            api.peer_party_overlay().await.unwrap(),
            PeerPartyOverlayStatus {
                active: true,
                game_title: Some(session.title),
                lan: PeerPartyOverlayStatusLan::On,
                players: Some(2),
                mode: None,
                split_players: None,
            }
        );
        let (sent, ()) = futures::join!(api.peer_party_invite(), advance(600));
        assert_eq!(sent.unwrap().result, PeerPartyInviteResultResult::Sent);
    });
}

#[test]
fn starts_split_screen_with_one_player_per_controller_and_shows_it_in_the_overlay_tab() {
    ui_test(async {
        let api = mock("");
        let portal = id_of(&api, "Portal 2").await;
        let modes = record(
            &api,
            PlayOutEventName::PeerpartyProgress,
            |event| match event {
                PlayOutEvent::PeerpartyProgress(progress) => Some(progress.mode),
                _ => None,
            },
        );
        let options = PeerPartyPlayOptions {
            mode: PeerPartyMode::Split,
            pads: Some(3),
        };
        let (started, ()) = futures::join!(
            api.play_with_peer_party(&portal, Some(options)),
            advance(5000)
        );
        assert!(started.unwrap().ok);
        let split = Some(PeerPartySessionMode::Split);
        assert!(modes.lock().iter().all(|mode| *mode == split));
        let session = api.peer_party_session().await.unwrap().unwrap();
        // Portal 2 is a two-player game: three controllers still start two players.
        assert_eq!(session.game_id, portal);
        assert_eq!((session.mode, session.players), (split, Some(2)));
        let overlay = api.peer_party_overlay().await.unwrap();
        assert_eq!(overlay.mode, Some(PeerPartyMode::Split));
        assert_eq!(overlay.split_players, Some(2));
        let (invite, ()) = futures::join!(api.peer_party_invite(), advance(600));
        assert_eq!(invite.unwrap().result, PeerPartyInviteResultResult::None);
    });
}

#[test]
fn starts_split_screen_in_the_overlay_preview_with_peerparty_split() {
    ui_test(async {
        let api = mock("?mock=1&overlay=1&peerparty=split");
        let session = api.peer_party_session().await.unwrap().unwrap();
        assert_eq!(session.mode, Some(PeerPartySessionMode::Split));
        assert_eq!(session.players, Some(3));
    });
}

#[test]
fn lists_the_games_lan_party_shows() {
    ui_test(async {
        let api = mock("");
        let portal = id_of(&api, "Portal 2").await;
        let compatible = api.peer_party_compatible().await.unwrap();
        assert!(!compatible.scanning);
        assert!(compatible.ids.contains(&portal));
    });
}

#[test]
fn offline_mode_turning_it_on_downloads_its_peer_party_the_status_says_whether_play_goes_through_it(
) {
    ui_test(async {
        let api = mock("");
        let portal = id_of(&api, "Portal 2").await;
        let status = api.peer_party_status(&portal).await.unwrap();
        assert_eq!(status.offline, None);
        let sent = record(
            &api,
            PlayOutEventName::PeerpartyOffline,
            |event| match event {
                PlayOutEvent::PeerpartyOffline(status) => Some(status.clone()),
                _ => None,
            },
        );
        turn_offline_mode_on(&api).await;
        advance(5000).await;
        assert!(sent.lock().iter().any(|s| {
            let phase = s.progress.as_ref().map(|p| p.phase);
            phase == Some(PeerPartyProgressPhase::Downloading)
        }));
        let last = sent.lock().last().cloned().unwrap();
        assert!(last.installed);
        assert_eq!(last.name.as_deref(), Some(MOCK_OFFLINE_NAME));
        assert_eq!(last.progress, None);
        assert!(api.peer_party_offline_status().await.unwrap().installed);
        let status = api.peer_party_status(&portal).await.unwrap();
        assert_eq!(
            status.offline,
            Some(PeerPartyStatusOffline {
                through: true,
                checking: false,
                reason: None,
            })
        );
        let helldivers = id_of(&api, "Helldivers 2").await;
        let status = api.peer_party_status(&helldivers).await.unwrap();
        assert!(!status.offline.unwrap().through);
    });
}

#[test]
fn offline_mode_offlinefail_1_fails_the_download_and_try_again_works() {
    ui_test(async {
        let api = mock("?offlinefail=1");
        turn_offline_mode_on(&api).await;
        advance(5000).await;
        let failed = api.peer_party_offline_status().await.unwrap();
        assert!(!failed.installed);
        assert!(failed.error.unwrap().contains("could not be downloaded"));
        let (retry, ()) = futures::join!(api.peer_party_offline_refresh(), advance(5000));
        let retry = retry.unwrap();
        assert!(retry.installed);
        assert_eq!(retry.error, None);
    });
}

#[test]
fn offline_mode_play_runs_a_game_through_it_and_an_anti_cheat_game_normally_with_a_notice() {
    ui_test(async {
        let api = mock("?offline=1");
        assert!(api.get_settings().await.unwrap().library.offline_mode);
        let portal = id_of(&api, "Portal 2").await;
        let sessions = record(
            &api,
            PlayOutEventName::PeerpartySession,
            |event| match event {
                PlayOutEvent::PeerpartySession(payload) => {
                    Some(payload.session.as_ref().and_then(|s| s.mode))
                }
                _ => None,
            },
        );
        let notices = record_notices(&api);
        assert!(api.launch_game(&portal, None).await.unwrap().ok);
        assert_eq!(*sessions.lock(), [Some(PeerPartySessionMode::Offline)]);
        assert!(notices.lock().is_empty());

        let other = mock("?offline=1");
        let helldivers = id_of(&other, "Helldivers 2").await;
        let other_notices = record_notices(&other);
        assert!(other.launch_game(&helldivers, None).await.unwrap().ok);
        assert_eq!(other_notices.lock().len(), 1);
        assert!(other_notices.lock()[0].contains("started normally, without Offline Mode"));
        assert_eq!(other.peer_party_session().await.unwrap(), None);
    });
}
