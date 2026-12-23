//! PORT-NOTE: the original stubbed `localStorage` and silenced `console.info` around every test; there is nothing to
//! stub here (each `ui_test` window is its own). `run(ms, call)` is its "start the call, let `ms` pass, await it".

use std::future::Future;
use std::sync::Arc;

use parking_lot::Mutex;

use playout_shared::api::{
    ApiResult, PlayOutApi, RecompImageOfferAnswer, RunningGame, SaveConflictKeep,
};
use playout_shared::recomp::{
    AddedRecompState, GameFileSource, GameFileVerified, InstalledRecompVerified, RecompAddInput,
    RecompBrowseEntry, RecompExecutableSource, RecompHeldAnswer, RecompHeldState, RecompImageOffer,
    RecompImportLauncher, RecompImportMatch, RecompImportPhase, RecompImportRequest,
    RecompLaunchFailure, RecompLaunchResult, RecompOriginalImage, RecompProgress,
    RecompProgressPhase, RecompRepoCheck, RecompRepoRefusal, RecompRow, RecompRowRelease,
    RecompSaveSource, STARTS_BEFORE_IMAGE_ASK,
};
use playout_shared::types::{
    AchievementsProvider, Game, LocalDeletePlanKind, PlayOutEvent, RecompHeldImagesPayloadNote,
    SourceId,
};

use super::recomp::{
    DOOM64EX, DOOM64EX_PLUS, MOCK_CRASH_AFTER_MS, MOCK_IMAGE_TEST_MS, RECOMP_INSTALL_MS,
    SONIC2_DECOMP, XERENGE, XERENGE_UNPACKED,
};
use super::{create_mock_api, MockOptions};
use crate::testing::*;

const STARTED: RecompLaunchResult = RecompLaunchResult::Ok { warning: None };

fn mock(search: &str) -> Arc<dyn PlayOutApi> {
    create_mock_api(MockOptions {
        search: Some(search.to_string()),
    })
}

/// Start `call`, let `ms` milliseconds pass, and give its result.
async fn run<T>(ms: u64, call: impl Future<Output = ApiResult<T>>) -> ApiResult<T> {
    futures::join!(call, advance(ms)).0
}

/// Every event `pick` takes something of, from now on (a `vi.fn()` listener's calls).
fn record<T: Send + 'static>(
    api: &Arc<dyn PlayOutApi>,
    pick: impl Fn(&PlayOutEvent) -> Option<T> + Send + Sync + 'static,
) -> Arc<Mutex<Vec<T>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    // The Unsubscribe is dropped: the listener lives as long as the mock.
    let _ = api.on(Arc::new(move |event: &PlayOutEvent| {
        if let Some(value) = pick(event) {
            log.lock().push(value);
        }
    }));
    seen
}

async fn all_games(api: &Arc<dyn PlayOutApi>) -> Vec<Game> {
    api.get_library().await.unwrap().games
}

async fn game_of(api: &Arc<dyn PlayOutApi>, id: &str) -> Game {
    all_games(api)
        .await
        .into_iter()
        .find(|game| game.id == id)
        .unwrap()
}

async fn game_id_of(api: &Arc<dyn PlayOutApi>, title: &str) -> String {
    all_games(api)
        .await
        .into_iter()
        .find(|game| game.source == SourceId::Rom && game.title == title)
        .unwrap_or_else(|| panic!("no {title} in the mock library"))
        .id
}

async fn rows(api: &Arc<dyn PlayOutApi>) -> Vec<RecompRow> {
    api.get_recomp_settings().await.unwrap().rows
}

async fn row_of(api: &Arc<dyn PlayOutApi>, recomp_id: &str) -> RecompRow {
    rows(api)
        .await
        .into_iter()
        .find(|row| row.entry.id == recomp_id)
        .unwrap()
}

async fn original_image(api: &Arc<dyn PlayOutApi>, game_id: &str) -> Option<RecompOriginalImage> {
    api.get_game_recomps(game_id)
        .await
        .unwrap()
        .unwrap()
        .original_image
}

/// Start `recomp_id` from game `game_id`, then let the mock's play session end on its own (after 6 s).
async fn play_recomp(api: &Arc<dyn PlayOutApi>, game_id: &str, recomp_id: &str) {
    assert_eq!(
        api.launch_recomp(game_id, Some(recomp_id)).await.unwrap(),
        STARTED
    );
    advance(6_100).await;
    assert_eq!(api.get_running_game().await.unwrap(), None);
}

/// Start `recomp_id` STARTS_BEFORE_IMAGE_ASK times: no "Delete the original disc image?" question before the last
/// start, one at it. Returns the waiting question.
async fn play_until_image_asked(
    api: &Arc<dyn PlayOutApi>,
    game_id: &str,
    recomp_id: &str,
) -> RecompImageOffer {
    for i in 1..STARTS_BEFORE_IMAGE_ASK {
        play_recomp(api, game_id, recomp_id).await;
        assert_eq!(
            api.get_recomp_image_offers().await.unwrap(),
            [],
            "not asked after start {i}"
        );
    }
    play_recomp(api, game_id, recomp_id).await;
    let mut offers = api.get_recomp_image_offers().await.unwrap();
    assert_eq!(offers.len(), 1);
    offers.remove(0)
}

/// Install Sonic 2's decompilation, pick its Data.rsdk and confirm PlayOut's pick of its program. Returns the game.
async fn set_up_sonic2(api: &Arc<dyn PlayOutApi>) -> String {
    let id = game_id_of(api, "Sonic the Hedgehog 2").await;
    api.install_recomp(SONIC2_DECOMP, None).await.unwrap();
    advance(RECOMP_INSTALL_MS + 100).await;
    run(400, api.pick_recomp_game_file(&id, SONIC2_DECOMP, "game"))
        .await
        .unwrap();
    id
}

fn refusal(check: RecompRepoCheck) -> (RecompRepoRefusal, Option<String>) {
    match check {
        RecompRepoCheck::Refused(refused) => (refused.reason, refused.existing_id),
        RecompRepoCheck::Ok(ok) => panic!("{} was not refused", ok.repo),
    }
}

// --- mock recompilations ------------------------------------------------------------------------

#[test]
fn adds_a_github_repository_in_the_browser_checked_shown_as_added_by_you_then_removed() {
    async fn find(api: &Arc<dyn PlayOutApi>, id: &str) -> Option<RecompBrowseEntry> {
        let view = api.browse_recomps().await.unwrap();
        view.titles
            .into_iter()
            .flat_map(|title| title.entries)
            .find(|entry| entry.id == id)
    }
    ui_test(async {
        let api = mock("");
        for (url, reason) in [
            ("https://gitlab.com/a/b", RecompRepoRefusal::NotGithub),
            ("github.com/a/missing", RecompRepoRefusal::NotFound),
            ("github.com/a/nowin", RecompRepoRefusal::NoWindows),
        ] {
            let check = run(1000, api.check_recomp_repo(url)).await.unwrap();
            assert_eq!(refusal(check).0, reason, "{url}");
        }
        let pasted = api.read_recomp_clipboard().await.unwrap();
        let RecompRepoCheck::Ok(ok) = run(1000, api.check_recomp_repo(&pasted)).await.unwrap()
        else {
            panic!("not ok");
        };
        assert_eq!(ok.repo, "Zelda64Recomp/Zelda64Recomp");
        let input = RecompAddInput {
            id: ok.id.clone(),
            game: "Doom 64".into(),
            system_id: "n64".into(),
        };
        let added = run(500, api.add_recomp(input)).await.unwrap();
        assert_eq!(added.title_key, "n64:doom 64");
        let listed = run(1000, api.check_recomp_repo("Zelda64Recomp/Zelda64Recomp"))
            .await
            .unwrap();
        assert_eq!(
            refusal(listed),
            (RecompRepoRefusal::AlreadyListed, Some(ok.id.clone()))
        );
        let entry = find(&api, &ok.id).await.unwrap();
        assert_eq!(entry.added, Some(AddedRecompState::Queued));
        assert_eq!(entry.awaiting, Some(true));
        assert!(!entry.is_new);
        advance(2500).await;
        let entry = find(&api, &ok.id).await.unwrap();
        assert_eq!(entry.added, Some(AddedRecompState::Suggested));
        assert_eq!(entry.awaiting, Some(true));
        run(500, api.remove_added_recomp(&ok.id, false))
            .await
            .unwrap();
        assert_eq!(find(&api, &ok.id).await, None);
    });
}

#[test]
fn marks_the_matched_sample_games_with_metadata_recomp() {
    ui_test(async {
        let api = mock("");
        let games = all_games(&api).await;
        let named = |title: &str| games.iter().find(|game| game.title == title).unwrap();
        let doom = named("Doom 64").metadata.recomp.as_ref().unwrap();
        assert_eq!(doom.title_key, "n64:doom 64");
        assert_eq!(doom.count, 2);
        assert_eq!(doom.installed, [DOOM64EX_PLUS]);
        assert_eq!(doom.preferred, DOOM64EX_PLUS);
        let sonic = named("Sonic the Hedgehog 2")
            .metadata
            .recomp
            .as_ref()
            .unwrap();
        assert_eq!(sonic.count, 1);
        assert!(sonic.installed.is_empty());
        assert_eq!(sonic.preferred, SONIC2_DECOMP);
        let matched = games.iter().filter(|game| game.metadata.recomp.is_some());
        assert_eq!(matched.count(), 3);
        let hades = api.get_game_recomps(&named("Hades").id).await.unwrap();
        assert_eq!(hades, None);
    });
}

#[test]
fn shows_burnout_revenges_recompilation_achievements_gamerscore_and_unlock_dates() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Burnout Revenge").await;
        let before = game_of(&api, &id).await;
        assert_eq!(
            before.metadata.recomp.unwrap().achievements,
            Some(vec![XERENGE.to_string()])
        );
        let info = api.get_achievements(&id).await.unwrap().unwrap();
        assert_eq!(info.provider, Some(AchievementsProvider::Recomp));
        assert_eq!((info.total, info.unlocked), (8, 3));
        let points = info.points.unwrap();
        assert!(points.total > points.earned);
        assert!(info
            .list
            .iter()
            .filter(|achievement| achievement.unlocked)
            .all(|achievement| achievement
                .unlocked_at
                .as_ref()
                .is_some_and(|at| !at.is_empty())));
        // The counts land on the card, as the core's do.
        let counts = game_of(&api, &id).await.metadata.achievements.unwrap();
        assert_eq!((counts.unlocked, counts.total), (3, 8));
    });
}

#[test]
fn get_game_recomps_lists_both_doom_64_ports_with_the_installed_one_its_update_and_the_rom_found() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Doom 64").await;
        let view = api.get_game_recomps(&id).await.unwrap().unwrap();
        let entries: Vec<&str> = view.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(entries, [DOOM64EX_PLUS, DOOM64EX]);
        assert_eq!(view.installed.keys().collect::<Vec<_>>(), [DOOM64EX_PLUS]);
        // The beta is newer but a prerelease: the stable v4.0.0.4 is the update.
        assert_eq!(view.updates.len(), 1);
        assert_eq!(view.updates[DOOM64EX_PLUS], "v4.0.0.4");
        assert!(view.library_files[0].ends_with("Doom 64 (USA).z64"));
        let file = &view.game_files[DOOM64EX][0];
        assert_eq!(file.source, Some(GameFileSource::Library));
        assert!(file.ready);
        assert_eq!(file.verified, Some(GameFileVerified::Match));
    });
}

#[test]
fn installs_with_progress_events_then_updates_the_metadata_and_emits_recomp_changed() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Doom 64").await;
        let phases = record(&api, |event| match event {
            PlayOutEvent::RecompProgress(progress) => Some(progress.clone()),
            _ => None,
        });
        let changed = record(&api, |event| match event {
            PlayOutEvent::RecompChanged(payload) => Some(payload.ids.clone()),
            _ => None,
        });

        api.install_recomp(DOOM64EX, None).await.unwrap();
        let again = api.install_recomp(DOOM64EX, None).await.unwrap_err();
        assert!(again.message().contains("already installing"));
        advance(RECOMP_INSTALL_MS + 100).await;

        let phases: Vec<RecompProgress> = phases.lock().clone();
        assert_eq!(phases[0].phase, RecompProgressPhase::Queued);
        assert!(phases
            .iter()
            .any(|p| p.phase == RecompProgressPhase::Downloading && p.progress == Some(0.5)));
        let last = phases.last().unwrap();
        assert_eq!(last.phase, RecompProgressPhase::Done);
        // Doom64EX's releases publish no checksum: the install carries the warning.
        assert!(last.warning.as_ref().unwrap().contains("could not verify"));
        assert!(changed.lock().contains(&vec![DOOM64EX.to_string()]));

        let info = game_of(&api, &id).await.metadata.recomp.unwrap();
        assert_eq!(info.installed, [DOOM64EX_PLUS, DOOM64EX]);
        let view = api.get_recomp_settings().await.unwrap();
        let mut listed: Vec<&str> = view.rows.iter().map(|row| row.entry.id.as_str()).collect();
        listed.sort();
        let mut expected = [DOOM64EX, DOOM64EX_PLUS, XERENGE];
        expected.sort();
        assert_eq!(listed, expected);
        assert_eq!(
            row_of(&api, DOOM64EX).await.installed.verified,
            InstalledRecompVerified::Unverified
        );
        assert!(view.busy.is_empty());
    });
}

#[test]
fn updates_all_one_after_another_and_nothing_is_left_to_update() {
    ui_test(async {
        let api = mock("");
        let updates = run(400, api.check_recomp_updates()).await.unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[DOOM64EX_PLUS], "v4.0.0.4");
        api.update_all_recomps().await.unwrap();
        let busy = api.get_recomp_settings().await.unwrap().busy;
        let busy: Vec<&str> = busy.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(busy, [DOOM64EX_PLUS]);
        advance(RECOMP_INSTALL_MS + 100).await;
        let row = rows(&api).await.remove(0);
        assert_eq!(row.installed.tag, "v4.0.0.4");
        assert_eq!(row.installed.prev_tag.as_deref(), Some("v4.0.0.3"));
        assert_eq!(row.update, None);
        // The user's choices survive the update.
        assert!(row.installed.cloud.enabled);
        assert_eq!(
            row.installed.game_files["game"].source,
            GameFileSource::Library
        );
    });
}

#[test]
fn swaps_the_preferred_version_and_refuses_one_of_another_game() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Doom 64").await;
        api.set_preferred_recomp(&id, DOOM64EX).await.unwrap();
        let view = api.get_game_recomps(&id).await.unwrap().unwrap();
        assert_eq!(view.preferred, DOOM64EX);
        let info = game_of(&api, &id).await.metadata.recomp.unwrap();
        assert_eq!(info.preferred, DOOM64EX);
        assert!(api.set_preferred_recomp(&id, SONIC2_DECOMP).await.is_err());
        // Not installed: pressing UP says so.
        assert!(matches!(
            api.launch_recomp(&id, None).await.unwrap(),
            RecompLaunchResult::Failed {
                reason: RecompLaunchFailure::NotInstalled,
                ..
            }
        ));
    });
}

#[test]
fn launches_the_installed_port_as_a_play_session_of_the_game() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Doom 64").await;
        let started = record(&api, |event| match event {
            PlayOutEvent::SessionStarted(payload) => Some(payload.game_id.clone()),
            _ => None,
        });
        // Doom64EX+ has two programs that could be the game: UP asks which (PlayOut's pick among them), starts
        // nothing.
        let RecompLaunchResult::ChooseExe {
            recomp_id,
            executables,
        } = api.launch_recomp(&id, None).await.unwrap()
        else {
            panic!("UP did not ask which program to start");
        };
        assert_eq!(recomp_id, DOOM64EX_PLUS);
        let auto = executables.candidates.iter().find(|c| c.auto).unwrap();
        assert_eq!(auto.path, "DOOM64EX-Plus.exe");
        assert!(started.lock().is_empty());
        // The pick is saved; UP starts it, and later starts do not ask.
        api.set_recomp_executable(DOOM64EX_PLUS, Some("DOOM64EX-Plus.exe"))
            .await
            .unwrap();
        assert_eq!(api.launch_recomp(&id, None).await.unwrap(), STARTED);
        assert!(started.lock().contains(&id));
        assert!(matches!(
            api.get_running_game().await.unwrap(),
            Some(RunningGame { game_id, .. }) if game_id == id
        ));
    });
}

#[test]
fn lists_doom64ex_plus_programs_and_starts_the_one_chosen_or_playouts_pick_again() {
    ui_test(async {
        let api = mock("");
        let list = api.list_recomp_executables(DOOM64EX_PLUS).await.unwrap();
        assert_eq!(list.current.as_deref(), Some("DOOM64EX-Plus.exe"));
        assert_eq!(list.source, RecompExecutableSource::Auto);
        let candidates: Vec<(&str, Option<&str>)> = list
            .candidates
            .iter()
            .map(|c| (c.path.as_str(), c.note.as_deref()))
            .collect();
        assert_eq!(
            candidates,
            [
                ("DOOM64EX-Plus.exe", None),
                ("DOOM64EX-Plus-Vulkan.exe", None),
                ("tools\\wadgen.exe", Some("Helper program")),
                ("unins000.exe", Some("Uninstaller")),
                ("crashpad_handler.exe", Some("Crash reporter")),
            ]
        );
        let chosen = api
            .set_recomp_executable(DOOM64EX_PLUS, Some("tools\\wadgen.exe"))
            .await
            .unwrap();
        assert_eq!(chosen.current.as_deref(), Some("tools\\wadgen.exe"));
        assert_eq!(chosen.source, RecompExecutableSource::User);
        let refused = api
            .set_recomp_executable(DOOM64EX_PLUS, Some("readme.txt"))
            .await
            .unwrap_err();
        assert!(refused.message().contains("not a program"));
        let picked = run(1000, api.pick_recomp_executable(DOOM64EX_PLUS))
            .await
            .unwrap();
        assert!(picked.outside);
        assert_eq!(picked.source, RecompExecutableSource::User);
        let auto = api
            .set_recomp_executable(DOOM64EX_PLUS, None)
            .await
            .unwrap();
        assert_eq!(auto.current.as_deref(), Some("DOOM64EX-Plus.exe"));
        assert_eq!(auto.source, RecompExecutableSource::Auto);
        // Automatic is the player accepting PlayOut's pick: UP starts it without asking.
        let id = game_id_of(&api, "Doom 64").await;
        assert_eq!(api.launch_recomp(&id, None).await.unwrap(), STARTED);
    });
}

#[test]
fn asks_for_sonic_2_data_first_then_accepts_a_picked_file() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Sonic the Hedgehog 2").await;
        // Before the pick the .md ROM does not satisfy a .rsdk need.
        let view = api.get_game_recomps(&id).await.unwrap().unwrap();
        let file = &view.game_files[SONIC2_DECOMP][0];
        assert_eq!(file.path, None);
        assert!(!file.ready);

        api.install_recomp(SONIC2_DECOMP, None).await.unwrap();
        advance(RECOMP_INSTALL_MS + 100).await;
        assert!(matches!(
            api.launch_recomp(&id, None).await.unwrap(),
            RecompLaunchResult::NeedsFiles { .. }
        ));

        let picked = run(400, api.pick_recomp_game_file(&id, SONIC2_DECOMP, "game"))
            .await
            .unwrap();
        assert_eq!(picked[0].source, Some(GameFileSource::Picked));
        assert!(picked[0].ready);
        assert_eq!(picked[0].verified, Some(GameFileVerified::Match));
        assert_eq!(api.launch_recomp(&id, None).await.unwrap(), STARTED);

        let cleared = api
            .set_recomp_game_file(&id, SONIC2_DECOMP, "game", None)
            .await
            .unwrap();
        assert!(!cleared[0].ready);
    });
}

#[test]
fn asks_to_delete_the_original_at_the_third_start_of_the_identified_program_and_the_kept_card_starts_the_recompilation(
) {
    ui_test(async {
        let api = mock("");
        let offers = record(&api, |event| match event {
            PlayOutEvent::RecompImageOffers(payload) => Some(payload.offers.clone()),
            _ => None,
        });
        // Doom64EX+ is started with the ROM (a flag): never asked.
        api.set_recomp_executable(DOOM64EX_PLUS, Some("DOOM64EX-Plus.exe"))
            .await
            .unwrap();
        assert!(offers.lock().is_empty());
        assert_eq!(api.get_recomp_image_offers().await.unwrap(), []);

        let id = set_up_sonic2(&api).await;
        let original = original_image(&api, &id).await.unwrap();
        assert_eq!(original.recomp_id, SONIC2_DECOMP);
        assert!(!original.kept);
        // Automatic: the player confirmed PlayOut's pick. That does not ask; its third start does.
        api.set_recomp_executable(SONIC2_DECOMP, None)
            .await
            .unwrap();
        assert_eq!(api.get_recomp_image_offers().await.unwrap(), []);
        assert!(offers.lock().is_empty());
        let offer = play_until_image_asked(&api, &id, SONIC2_DECOMP).await;
        assert_eq!(offer.recomp_id, SONIC2_DECOMP);
        assert_eq!(offer.game_id, id);
        assert_eq!(*offers.lock().last().unwrap(), [offer.clone()]);

        let answer = run(
            400,
            api.answer_recomp_image_offer(&offer.key, RecompImageOfferAnswer::Delete),
        )
        .await
        .unwrap();
        assert!(answer.ok);
        let game = game_of(&api, &id).await;
        assert_eq!(game.rom_path, None);
        assert_eq!(game.rom_removed.unwrap().recomp_id, SONIC2_DECOMP);
        assert_eq!(api.get_recomp_image_offers().await.unwrap(), []);
        assert_eq!(original_image(&api, &id).await, None);
        assert_eq!(
            api.get_local_delete_plan(&id).await.unwrap().kind,
            LocalDeletePlanKind::RemoveOnly
        );
        // The check after Delete: Sonic 2's decompilation "crashes" right after it starts, so Restore is asked.
        advance(MOCK_CRASH_AFTER_MS + 400).await;
        let item = api.get_recomp_held_images().await.unwrap().remove(0);
        assert_eq!(item.recomp_id, SONIC2_DECOMP);
        assert_eq!(item.game_id, id);
        assert_eq!(item.state, RecompHeldState::Crashed);
        assert!(item.reason.unwrap().contains("closed"));
        let anyway = run(
            400,
            api.answer_recomp_held_image(&item.hold_id, RecompHeldAnswer::Delete),
        )
        .await
        .unwrap();
        assert!(anyway.ok);
        assert_eq!(api.get_recomp_held_images().await.unwrap(), []);
        // Play starts the recompilation.
        assert!(api.launch_game(&id, None).await.unwrap().ok);
    });
}

#[test]
fn the_check_after_delete_a_crash_asks_to_restore_which_makes_the_card_a_rom_again() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Sonic the Hedgehog 2").await;
        let before = game_of(&api, &id).await;
        set_up_sonic2(&api).await;
        api.set_recomp_executable(SONIC2_DECOMP, None)
            .await
            .unwrap();
        let offer = play_until_image_asked(&api, &id, SONIC2_DECOMP).await;
        let answer = run(
            400,
            api.answer_recomp_image_offer(&offer.key, RecompImageOfferAnswer::Delete),
        )
        .await
        .unwrap();
        assert!(answer.message.contains("aside"));
        let held = api.get_recomp_held_images().await.unwrap();
        assert_eq!(held[0].state, RecompHeldState::Testing);
        advance(MOCK_CRASH_AFTER_MS + 400).await;
        let item = api.get_recomp_held_images().await.unwrap().remove(0);
        assert_eq!(item.state, RecompHeldState::Crashed);
        let restore = run(
            400,
            api.answer_recomp_held_image(&item.hold_id, RecompHeldAnswer::Restore),
        )
        .await
        .unwrap();
        assert!(restore.ok);
        let game = game_of(&api, &id).await;
        assert_eq!(game.rom_removed, None);
        assert_eq!(game.rom_path, before.rom_path);
        assert_eq!(game.launch, before.launch);
        // Kept for that recompilation: not offered again.
        assert_eq!(api.get_recomp_image_offers().await.unwrap(), []);
        assert!(original_image(&api, &id).await.unwrap().kept);
        assert_eq!(api.get_recomp_held_images().await.unwrap(), []);
    });
}

#[test]
fn recomp_conflict_launching_reports_the_conflict_until_a_side_is_kept() {
    ui_test(async {
        let api = mock("?recomp=conflict");
        let id = game_id_of(&api, "Doom 64").await;
        // Which program starts it is asked first (before the saves are looked at).
        assert!(matches!(
            api.launch_recomp(&id, None).await.unwrap(),
            RecompLaunchResult::ChooseExe { .. }
        ));
        api.set_recomp_executable(DOOM64EX_PLUS, Some("DOOM64EX-Plus.exe"))
            .await
            .unwrap();
        assert!(matches!(
            api.launch_recomp(&id, None).await.unwrap(),
            RecompLaunchResult::SaveConflict { .. }
        ));
        let state = api
            .resolve_recomp_conflict(DOOM64EX_PLUS, SaveConflictKeep::Cloud)
            .await
            .unwrap();
        assert_eq!(state.conflict, None);
        assert_eq!(api.launch_recomp(&id, None).await.unwrap(), STARTED);
    });
}

#[test]
fn save_folders_add_reset_to_the_catalog_copies_in_the_emulation_folder_off_and_on() {
    ui_test(async {
        let api = mock("");
        let added = run(400, api.add_recomp_save_folder(DOOM64EX_PLUS, None))
            .await
            .unwrap();
        assert_eq!(added.len(), 2);
        let row = rows(&api).await.remove(0);
        assert_eq!(row.installed.save_source, Some(RecompSaveSource::User));
        assert_eq!(
            row.resolved_save_paths[0],
            "C:\\Users\\Player\\AppData\\Roaming\\doom64ex-plus"
        );

        assert_eq!(
            api.set_recomp_save_paths(DOOM64EX_PLUS, None)
                .await
                .unwrap(),
            ["%APPDATA%\\doom64ex-plus"]
        );
        let view = api.get_recomp_settings().await.unwrap();
        let row = &view.rows[0];
        assert_eq!(row.installed.save_source, Some(RecompSaveSource::Catalog));
        assert!(view
            .saves_dir
            .ends_with("\\Emulation\\Recompilations Saves"));
        assert!(row.saves_dir.starts_with(&format!("{}\\", view.saves_dir)));

        api.set_recomp_cloud(DOOM64EX_PLUS, false).await.unwrap();
        assert!(!rows(&api).await[0].installed.cloud.enabled);
        api.set_recomp_cloud(DOOM64EX_PLUS, true).await.unwrap();
        let synced = run(1000, api.sync_recomp_saves(DOOM64EX_PLUS))
            .await
            .unwrap();
        assert!(!synced.pending);
        assert_eq!(synced.error, None);
        api.set_recomp_auto_update(DOOM64EX_PLUS, true)
            .await
            .unwrap();
        assert!(rows(&api).await[0].installed.auto_update);
    });
}

#[test]
fn changes_version_an_older_release_is_pinned_no_update_back_to_latest_unpins_as_main() {
    ui_test(async {
        let api = mock("");
        let releases = run(1000, api.get_recomp_releases(DOOM64EX_PLUS))
            .await
            .unwrap();
        // A pre-release and a release without a Windows download, for the Change version list.
        let beta = releases.iter().find(|r| r.prerelease).unwrap();
        let no_windows = releases.iter().find(|r| r.asset.is_none()).unwrap();
        assert_eq!(no_windows.tag, "v4.0.0.3a");
        // Marked as the core marks them: the newest, and which choices pin.
        let newest: Vec<&str> = releases
            .iter()
            .filter(|r| r.newest == Some(true))
            .map(|r| r.tag.as_str())
            .collect();
        assert_eq!(newest, ["v4.0.0.4"]);
        let tagged = |tag: &str| releases.iter().find(|r| r.tag == tag).unwrap();
        assert_eq!(tagged("v4.0.0.2").pins, Some(true));
        assert_eq!(tagged("v4.0.0.4").pins, Some(false));
        assert_eq!(beta.pins, Some(false));
        assert_eq!(no_windows.pins, Some(false));
        assert_eq!(
            rows(&api).await[0].release,
            Some(RecompRowRelease {
                prerelease: false,
                latest: Some("v4.0.0.4".into()),
            })
        );
        for (tag, message) in [
            ("v9", "not a release"),
            ("v4.0.0.3a", "no Windows download"),
        ] {
            let refused = api
                .set_recomp_version(DOOM64EX_PLUS, Some(tag))
                .await
                .unwrap_err();
            assert!(refused.message().contains(message), "{refused}");
        }

        api.set_recomp_version(DOOM64EX_PLUS, Some("v4.0.0.2"))
            .await
            .unwrap();
        advance(RECOMP_INSTALL_MS + 100).await;
        let row = rows(&api).await.remove(0);
        assert_eq!(row.installed.tag, "v4.0.0.2");
        assert_eq!(row.installed.pinned_tag.as_deref(), Some("v4.0.0.2"));
        assert_eq!(row.installed.prev_tag.as_deref(), Some("v4.0.0.3"));
        assert_eq!(row.update, None);
        let updates = run(400, api.check_recomp_updates()).await.unwrap();
        assert!(updates.is_empty());
        api.update_all_recomps().await.unwrap();
        assert_eq!(api.get_recomp_settings().await.unwrap().busy, []);

        api.set_recomp_version(DOOM64EX_PLUS, None).await.unwrap();
        advance(RECOMP_INSTALL_MS + 100).await;
        let row = rows(&api).await.remove(0);
        assert_eq!(row.installed.tag, "v4.0.0.4");
        assert_eq!(row.installed.pinned_tag, None);

        // An older release from the Recompilation page's Releases list pins it as well (the core's run_install).
        api.install_recomp(DOOM64EX_PLUS, Some("v4.0.0.2"))
            .await
            .unwrap();
        advance(RECOMP_INSTALL_MS + 100).await;
        let row = rows(&api).await.remove(0);
        assert_eq!(row.installed.tag, "v4.0.0.2");
        assert_eq!(row.installed.pinned_tag.as_deref(), Some("v4.0.0.2"));
        assert_eq!(row.update, None);
    });
}

#[test]
fn recomp_pinned_the_game_page_sees_doom64ex_plus_pinned_with_no_update_offered() {
    ui_test(async {
        let api = mock("?recomp=pinned");
        let id = game_id_of(&api, "Doom 64").await;
        let view = api.get_game_recomps(&id).await.unwrap().unwrap();
        let installed = &view.installed[DOOM64EX_PLUS];
        assert_eq!(installed.tag, "v4.0.0.3");
        assert_eq!(installed.pinned_tag.as_deref(), Some("v4.0.0.3"));
        assert!(view.updates.is_empty());
        assert_eq!(rows(&api).await[0].update, None);
    });
}

#[test]
fn uninstalls_releases_and_readme_catalog_refresh() {
    ui_test(async {
        let api = mock("");
        let (releases, readme, refreshed, ()) = futures::join!(
            api.get_recomp_releases(DOOM64EX_PLUS),
            api.get_recomp_readme(DOOM64EX_PLUS),
            api.refresh_recomp_catalog(),
            advance(1000)
        );
        assert!(releases.unwrap()[0].prerelease);
        assert!(readme.unwrap().contains("# Doom64EX+"));
        let refreshed = refreshed.unwrap();
        assert_eq!(refreshed.matched_games, 3);
        assert!(!refreshed.refreshing);

        api.uninstall_recomp(DOOM64EX_PLUS).await.unwrap();
        let left: Vec<String> = rows(&api).await.into_iter().map(|r| r.entry.id).collect();
        assert_eq!(left, [XERENGE]);
        let id = game_id_of(&api, "Doom 64").await;
        let info = game_of(&api, &id).await.metadata.recomp.unwrap();
        assert!(info.installed.is_empty());
    });
}

#[test]
fn suggests_save_folders_and_adds_one_and_finds_them_automatically() {
    ui_test(async {
        const SUGGESTED: &str = "C:\\Users\\Player\\Documents\\My Games\\DOOM 64";
        let api = mock("");
        let saves = api.get_recomp_saves(DOOM64EX_PLUS).await.unwrap();
        assert_eq!(saves.suggestions, [SUGGESTED]);
        api.add_recomp_save_folder(DOOM64EX_PLUS, Some(&saves.suggestions[0]))
            .await
            .unwrap();
        let saves = api.get_recomp_saves(DOOM64EX_PLUS).await.unwrap();
        assert!(saves.suggestions.is_empty());
        assert!(saves.resolved.iter().any(|path| path == SUGGESTED));
        let refused = api
            .add_recomp_save_folder(DOOM64EX_PLUS, Some("C:\\Users\\Player"))
            .await
            .unwrap_err();
        assert!(refused.message().contains("too broad"));
        let found = run(1000, api.find_recomp_save_folders(DOOM64EX_PLUS))
            .await
            .unwrap();
        assert_eq!(found.suggestions.len(), 1);
    });
}

// --- mock recompilations: the unpacked game folder ------------------------------------------------

#[test]
fn offers_burnout_revenges_disc_image_and_xerenges_unpacked_folder_in_the_delete_dropdown() {
    ui_test(async {
        const IMAGE: &str = "Burnout Revenge (USA).iso";
        let api = mock("");
        let id = game_id_of(&api, "Burnout Revenge").await;
        let original = original_image(&api, &id).await.unwrap();
        assert_eq!(original.recomp_id, XERENGE);
        assert_eq!(original.file_name.as_deref(), Some(IMAGE));
        assert!(!original.kept);
        let folder = original.folder.unwrap();
        assert_eq!(folder.path, XERENGE_UNPACKED);
        assert!(folder.total_bytes.is_some());
        assert!(!folder.kept);
        let offer = api.ask_recomp_image_delete(&id, XERENGE).await.unwrap();
        assert_eq!(offer.file_name.as_deref(), Some(IMAGE));
        assert_eq!(offer.folder.unwrap().path, XERENGE_UNPACKED);
        // Delete the unpacked game folder: the image stays (remembered as kept), the folder is moved aside, Xerenge
        // is started to check it runs without it, and it passes: the folder goes to the Recycle Bin.
        let notes = record(&api, |event| match event {
            PlayOutEvent::RecompHeldImages(payload) => Some(payload.clone()),
            _ => None,
        });
        let answer = run(
            400,
            api.answer_recomp_image_offer(&offer.key, RecompImageOfferAnswer::DeleteFolder),
        )
        .await
        .unwrap();
        assert!(answer.ok);
        assert_eq!(
            answer.message,
            format!(
                "Moved {XERENGE_UNPACKED} aside. Starting Xerenge to check it runs without it; it goes to the \
                 Recycle Bin once you close the game and it ran fine."
            )
        );
        advance(MOCK_IMAGE_TEST_MS + 400).await;
        // Still running proves nothing: the verdict waits for the game to close (the mock's session ends on its own).
        let held = api.get_recomp_held_images().await.unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].state, RecompHeldState::Testing);
        advance(6_000).await;
        assert_eq!(api.get_recomp_held_images().await.unwrap(), []);
        let last = notes.lock().last().cloned().unwrap();
        assert_eq!(last.items, []);
        assert_eq!(
            last.note,
            Some(RecompHeldImagesPayloadNote {
                ok: true,
                message: format!(
                    "Xerenge started without {XERENGE_UNPACKED}; it is now in the Recycle Bin."
                ),
            })
        );
        assert_eq!(
            original_image(&api, &id).await,
            Some(RecompOriginalImage {
                recomp_id: XERENGE.into(),
                file_name: Some(IMAGE.into()),
                kept: true,
                folder: None,
            })
        );
        let rom = game_of(&api, &id).await.rom_path;
        assert!(rom.is_some_and(|path| !path.is_empty()));
    });
}

#[test]
fn shows_the_same_delete_in_settings_recompilations_on_xerenges_row_only() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Burnout Revenge").await;
        let listed = rows(&api).await;
        let row = listed.iter().find(|row| row.entry.id == XERENGE).unwrap();
        let original = row.original_image.as_ref().unwrap();
        assert_eq!(
            Some(&original.image),
            original_image(&api, &id).await.as_ref()
        );
        assert_eq!(original.game_id, id);
        assert_eq!(
            original.image.folder.as_ref().unwrap().path,
            XERENGE_UNPACKED
        );
        // A recompilation whose game has nothing to let go shows nothing.
        assert!(listed
            .iter()
            .all(|row| row.entry.id == XERENGE || row.original_image.is_none()));
        let offer = api.ask_recomp_image_delete(&id, XERENGE).await.unwrap();
        let both = run(
            400,
            api.answer_recomp_image_offer(&offer.key, RecompImageOfferAnswer::DeleteBoth),
        )
        .await
        .unwrap();
        assert!(both.ok);
        assert_eq!(row_of(&api, XERENGE).await.original_image, None);
    });
}

#[test]
fn delete_both_moves_the_image_and_the_folder_a_folder_only_question_follows_a_deleted_image() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Burnout Revenge").await;
        let first = api.ask_recomp_image_delete(&id, XERENGE).await.unwrap();
        let image = run(
            400,
            api.answer_recomp_image_offer(&first.key, RecompImageOfferAnswer::Delete),
        )
        .await
        .unwrap();
        assert!(image.ok);
        // The folder is still offered (kept), alone.
        let again = api.ask_recomp_image_delete(&id, XERENGE).await.unwrap();
        assert_eq!(again.file_name, None);
        let folder = again.folder.unwrap();
        assert_eq!(folder.path, XERENGE_UNPACKED);
        assert!(folder.kept);
        let both = api
            .answer_recomp_image_offer(&again.key, RecompImageOfferAnswer::DeleteBoth)
            .await
            .unwrap();
        assert!(!both.ok);
        assert!(both.message.contains("offers no disc image"));
        let folder = run(
            400,
            api.answer_recomp_image_offer(&again.key, RecompImageOfferAnswer::DeleteFolder),
        )
        .await
        .unwrap();
        assert!(folder.ok);
        assert_eq!(original_image(&api, &id).await, None);
    });
}

#[test]
fn never_offers_the_folder_once_the_game_is_installed_around_it() {
    ui_test(async {
        let api = mock("");
        let id = game_id_of(&api, "Burnout Revenge").await;
        let around = XERENGE_UNPACKED.strip_suffix("\\game").unwrap();
        api.set_recomp_executable(XERENGE, Some(&format!("{around}\\bin\\burnout.exe")))
            .await
            .unwrap();
        // The image is still offered, only without a folder.
        let original = original_image(&api, &id).await.unwrap();
        assert_eq!(original.folder, None);
        let offer = play_until_image_asked(&api, &id, XERENGE).await;
        assert_eq!(
            offer.file_name.as_deref(),
            Some("Burnout Revenge (USA).iso")
        );
        assert_eq!(offer.folder, None);
    });
}

// --- mock recompilations: Import --------------------------------------------------------------------

#[test]
fn previews_the_found_folders_then_imports_the_chosen_ones_as_installed_version_unknown_marked() {
    ui_test(async {
        let api = mock("");
        let progress = record(&api, |event| match event {
            PlayOutEvent::RecompImportProgress(progress) => Some(progress.phase),
            _ => None,
        });
        let scan = run(700, api.scan_recomp_import(None))
            .await
            .unwrap()
            .unwrap();
        let found: Vec<_> = scan
            .items
            .iter()
            .map(|item| (item.launcher, item.match_))
            .collect();
        assert_eq!(
            found,
            [
                (
                    RecompImportLauncher::Recomplauncher,
                    RecompImportMatch::LauncherId
                ),
                (RecompImportLauncher::Decompbuddy, RecompImportMatch::Repo),
                (RecompImportLauncher::Quiver, RecompImportMatch::Repo),
                (
                    RecompImportLauncher::Recomplauncher,
                    RecompImportMatch::None
                ),
                (RecompImportLauncher::Quiver, RecompImportMatch::None),
            ]
        );
        assert!(scan.items[2].choices[0].installed);
        assert!(scan.items[4].blocked.as_ref().unwrap().contains("running"));
        let requests: Vec<RecompImportRequest> = [DOOM64EX, SONIC2_DECOMP, XERENGE]
            .iter()
            .zip(&scan.items)
            .map(|(recomp_id, item)| RecompImportRequest {
                folder: item.folder.clone(),
                recomp_id: recomp_id.to_string(),
            })
            .collect();
        let result = run(5000, api.import_recomps(&requests)).await.unwrap();
        let imported: Vec<(&str, bool)> = result
            .imported
            .iter()
            .map(|done| (done.recomp_id.as_str(), done.version_known))
            .collect();
        assert_eq!(imported, [(DOOM64EX, false), (SONIC2_DECOMP, true)]);
        let failed: Vec<&str> = result.failed.iter().map(|f| f.recomp_id.as_str()).collect();
        assert_eq!(failed, [XERENGE]);
        assert!(progress.lock().contains(&RecompImportPhase::Done));
        let from = row_of(&api, DOOM64EX).await.installed.imported.unwrap();
        assert_eq!(from.from, RecompImportLauncher::Recomplauncher);
        assert!(!from.version_known);
    });
}
