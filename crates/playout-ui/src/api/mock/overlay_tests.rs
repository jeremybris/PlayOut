use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::{
    on_event, ApplyPowerProfileChoice, ApplyPowerProfileOptions, PlayOutApi,
};
use playout_shared::memory::{
    MemoryPassReason, MemoryStatus, MemoryStepState, MemorySystemTier, MemoryTier,
};
use playout_shared::overlay::{
    DisplayMode, DynamicTdpStatusState, OverlayState, PadButton, PowerChoice, PowerHelperState,
    WattsBackendStatusState,
};
use playout_shared::overlay_extras::{
    LiveStats, LiveStatsFpsSource, OverlayExtrasStatus, PerfOverlayLevel, RtssStatusState,
};
use playout_shared::types::{
    EnabledSetting, Game, MusicSettingsPatch, PerformanceSettingsPatch, PlayOutEvent,
    PlayOutEventName, Settings, SettingsPatch,
};

use super::overlay::{mock_game_exe, MOCK_MEMORY_PASS_MS, MOCK_MUSIC_FOLDER};
use super::{create_mock_api, MockOptions};
use crate::testing::{advance, ui_test};

pub(super) type Api = Arc<dyn PlayOutApi>;

/// `createMockApi({ search })`.
pub(super) fn mock(search: &str) -> Api {
    create_mock_api(MockOptions {
        search: Some(search.into()),
    })
}

/// `const seen = []; api.on(event, (payload) => seen.push(pick(payload)))`.
pub(super) fn record<T: Send + 'static>(
    api: &Api,
    event: PlayOutEventName,
    pick: impl Fn(&PlayOutEvent) -> Option<T> + Send + Sync + 'static,
) -> Arc<Mutex<Vec<T>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let list = Arc::clone(&seen);
    // Dropping the unsubscribe function keeps the subscription.
    let _ = on_event(api.as_ref(), event, move |event| {
        if let Some(value) = pick(event) {
            list.lock().push(value);
        }
    });
    seen
}

fn record_extras(api: &Api) -> Arc<Mutex<Vec<OverlayExtrasStatus>>> {
    record(api, PlayOutEventName::OverlayExtras, |event| match event {
        PlayOutEvent::OverlayExtras(status) => Some(status.clone()),
        _ => None,
    })
}

async fn overlay_game_id(api: &Api) -> String {
    let state = api.get_overlay_state().await.unwrap();
    state.game_id.expect("the overlay preview runs a game")
}

async fn game(api: &Api, id: &str) -> Game {
    api.get_game(id).await.unwrap().expect("the game")
}

async fn settings(api: &Api) -> Settings {
    api.get_settings().await.unwrap()
}

fn choose(choice: PowerChoice) -> ApplyPowerProfileChoice {
    ApplyPowerProfileChoice::Profile(choice)
}

#[test]
fn overlay_1_starts_open_over_a_running_game_and_quit_game_ends_it_and_closes() {
    ui_test(async {
        let api = mock("?mock=1&overlay=1");
        let state = api.get_overlay_state().await.unwrap();
        assert!(state.open);
        let running = api.get_running_game().await.unwrap();
        assert_eq!(running.map(|r| r.game_id), state.game_id);

        let states = record(&api, PlayOutEventName::OverlayState, |event| match event {
            PlayOutEvent::OverlayState(state) => Some(state.clone()),
            _ => None,
        });
        assert!(api.quit_running_game().await.unwrap());
        assert_eq!(api.get_running_game().await.unwrap(), None);
        assert_eq!(states.lock().last(), Some(&OverlayState::default()));
    });
}

#[test]
fn records_view_and_menu_on_a_combo_capture_and_stopping_cancels_it() {
    ui_test(async {
        let api = mock("");
        let events = record(&api, PlayOutEventName::HomeCapture, |event| match event {
            PlayOutEvent::HomeCapture(event) => Some(event.clone()),
            _ => None,
        });
        api.start_combo_capture().await.unwrap();
        advance(2_000).await;
        assert_eq!(
            events.lock().last().and_then(|e| e.done.clone()),
            Some(vec![PadButton::View, PadButton::Menu])
        );

        events.lock().clear();
        api.start_combo_capture().await.unwrap();
        api.stop_combo_capture().await.unwrap();
        advance(2_000).await;
        assert!(events.lock().is_empty());
    });
}

#[test]
fn keeps_a_profile_as_the_running_games_own_and_clears_it_with_null() {
    ui_test(async {
        let api = mock("?overlay=1");
        let id = overlay_game_id(&api).await;
        let for_game = Some(Some(id.as_str()));
        let kept = api
            .apply_power_profile(choose(PowerChoice::Custom), for_game, None)
            .await
            .unwrap();
        assert_eq!(kept.active, Some(PowerChoice::Custom));
        assert_eq!(kept.game_profile, Some(PowerChoice::Custom));
        let own = game(&api, &id).await.user.performance.unwrap();
        assert_eq!((own.profile, own.target_fps), (PowerChoice::Custom, None));
        // With the helper ready a fallback profile is Dynamic TDP (and kept as Dynamic TDP for the game).
        let fallback = api
            .apply_power_profile(choose(PowerChoice::Performance), for_game, None)
            .await
            .unwrap();
        assert_eq!(fallback.active, Some(PowerChoice::Dynamic));
        assert_eq!(fallback.game_profile, Some(PowerChoice::Dynamic));
        let own = game(&api, &id).await.user.performance.unwrap();
        assert_eq!(own.profile, PowerChoice::Dynamic);
        let cleared = api
            .apply_power_profile(choose(PowerChoice::Custom), Some(None), None)
            .await
            .unwrap();
        assert_eq!(cleared.game_profile, None);
    });
}

#[test]
fn shows_a_fallback_profile_saved_before_the_helper_as_dynamic_tdp_with_it_and_puts_it_back_without(
) {
    ui_test(async {
        let api = mock("?overlay=1");
        let id = overlay_game_id(&api).await;
        api.remove_power_helper().await.unwrap();
        let kept = api
            .apply_power_profile(choose(PowerChoice::Balanced), Some(Some(&id)), None)
            .await
            .unwrap();
        assert_eq!(kept.active, Some(PowerChoice::Balanced));
        assert_eq!(kept.game_profile, Some(PowerChoice::Balanced));
        let (installed, ()) = futures::join!(api.install_power_helper(), advance(1_500));
        let installed = installed.unwrap();
        assert_eq!(installed.active, Some(PowerChoice::Dynamic));
        assert_eq!(installed.game_profile, Some(PowerChoice::Dynamic));
        assert_eq!(installed.helper, Some(PowerHelperState::Ready));
        let own = game(&api, &id).await.user.performance.unwrap();
        assert_eq!(own.profile, PowerChoice::Balanced);
        let removed = api.remove_power_helper().await.unwrap();
        assert_eq!(removed.active, Some(PowerChoice::Balanced));
        assert_eq!(removed.game_profile, Some(PowerChoice::Balanced));
    });
}

#[test]
fn starts_with_the_power_helper_ready_and_dynamic_tdp_removing_and_installing_it_again_switches_back(
) {
    ui_test(async {
        let api = mock("");
        let status = api.get_performance_status().await.unwrap();
        assert_eq!(status.active, Some(PowerChoice::Dynamic));
        assert_eq!(status.helper, Some(PowerHelperState::Ready));
        assert_eq!(status.watts.state, WattsBackendStatusState::Ready);
        let dynamic = status.dynamic.unwrap();
        assert_eq!(dynamic.state, DynamicTdpStatusState::Idle);
        assert_eq!(dynamic.target_fps, 60);
        let removed = api.remove_power_helper().await.unwrap();
        assert_eq!(removed.active, None);
        assert_eq!(removed.helper, Some(PowerHelperState::Missing));
        assert_eq!(removed.watts.state, WattsBackendStatusState::NotInstalled);
        assert_eq!(removed.dynamic, None);
        let (installed, ()) = futures::join!(api.install_power_helper(), advance(1_500));
        let installed = installed.unwrap();
        assert_eq!(installed.active, Some(PowerChoice::Dynamic));
        assert_eq!(installed.watts.state, WattsBackendStatusState::Ready);
    });
}

#[test]
fn frees_memory_from_the_button_system_wide_with_the_power_helper_this_users_apps_without() {
    ui_test(async {
        let api = mock("");
        assert_eq!(
            api.get_memory_status().await.unwrap(),
            MemoryStatus {
                enabled: false,
                running: false,
                system_wide: MemorySystemTier::Ready,
                last: None,
            }
        );
        let seen = record(&api, PlayOutEventName::MemoryStatus, |event| match event {
            PlayOutEvent::MemoryStatus(status) => Some(status.clone()),
            _ => None,
        });
        // A second press joins the pass that is running.
        let (first, second, ()) =
            futures::join!(api.free_memory_now(), api.free_memory_now(), async {
                assert!(api.get_memory_status().await.unwrap().running);
                advance(MOCK_MEMORY_PASS_MS).await;
            });
        let done = first.unwrap();
        assert_eq!(second.unwrap(), done);
        assert!(!done.running);
        let last = done.last.unwrap();
        assert_eq!(last.reason, MemoryPassReason::Manual);
        assert_eq!(last.tier, MemoryTier::System);
        assert_eq!(last.freed_mb, 1843.0);
        assert_eq!(
            last.after_available_mb - last.before_available_mb,
            last.freed_mb
        );
        assert_eq!(last.steps.standby.unwrap().state, MemoryStepState::Skipped);
        let running: Vec<bool> = seen.lock().iter().map(|s| s.running).collect();
        assert_eq!(running, [true, true, false]);

        // The setting follows Settings › System, and removing the helper leaves the tier that needs no administrator.
        api.update_settings(SettingsPatch {
            performance: Some(PerformanceSettingsPatch {
                memory: Some(EnabledSetting { enabled: true }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        let latest = seen.lock().last().cloned().unwrap();
        assert!(latest.enabled);
        assert_eq!(latest.system_wide, MemorySystemTier::Ready);
        api.remove_power_helper().await.unwrap();
        let latest = seen.lock().last().cloned().unwrap();
        assert_eq!(latest.system_wide, MemorySystemTier::Missing);
        let (without, ()) = futures::join!(api.free_memory_now(), advance(MOCK_MEMORY_PASS_MS));
        let last = without.unwrap().last.unwrap();
        assert_eq!(last.tier, MemoryTier::User);
        assert_eq!(last.freed_mb, 640.0);
        assert_eq!(last.steps.working_sets.state, MemoryStepState::Done);
    });
}

#[test]
fn simulates_dynamic_tdp_readings_during_a_game_and_keeps_a_per_game_target() {
    ui_test(async {
        let api = mock("?overlay=1");
        let id = overlay_game_id(&api).await;
        let options = ApplyPowerProfileOptions {
            target_fps: Some(45),
        };
        let kept = api
            .apply_power_profile(choose(PowerChoice::Dynamic), Some(Some(&id)), Some(options))
            .await
            .unwrap();
        assert_eq!(kept.active, Some(PowerChoice::Dynamic));
        assert_eq!(kept.game_profile, Some(PowerChoice::Dynamic));
        assert_eq!(kept.game_target_fps, Some(45));
        advance(10_000).await;
        let status = api.get_performance_status().await.unwrap();
        let dynamic = status.dynamic.unwrap();
        assert_eq!(dynamic.target_fps, 45);
        assert!(dynamic.fps.unwrap() > 0.0);
        assert!(dynamic.watts.unwrap() >= 5.0);
    });
}

#[test]
fn lists_the_music_folder_once_one_is_chosen_and_changes_the_display_mode() {
    ui_test(async {
        let api = mock("");
        assert!(api.get_music_library().await.unwrap().tracks.is_empty());
        let folder = api.choose_music_folder().await.unwrap();
        assert_eq!(folder.as_deref(), Some(MOCK_MUSIC_FOLDER));
        api.update_settings(SettingsPatch {
            music: Some(MusicSettingsPatch {
                folder: Some(folder),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!api.get_music_library().await.unwrap().tracks.is_empty());

        let mode = DisplayMode {
            width: 1280,
            height: 720,
            hz: 60.0,
        };
        let display = api.set_display_mode(mode).await.unwrap();
        assert_eq!(display.unwrap().current, mode);
    });
}

#[test]
fn sends_settings_changed_with_the_saved_settings_after_every_change_like_main() {
    ui_test(async {
        let api = mock("");
        let seen = record(
            &api,
            PlayOutEventName::SettingsChanged,
            |event| match event {
                PlayOutEvent::SettingsChanged(settings) => Some(settings.music.volume),
                _ => None,
            },
        );
        api.update_settings(SettingsPatch {
            music: Some(MusicSettingsPatch {
                volume: Some(0.25),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(*seen.lock(), [0.25]);
    });
}

mod overlay_extras {
    use super::*;

    #[test]
    fn applies_a_frame_limit_to_the_running_games_exe_and_remembers_it_per_game() {
        ui_test(async {
            let api = mock("?overlay=1");
            let id = overlay_game_id(&api).await;
            let title = game(&api, &id).await.title;
            let before = api.get_overlay_extras().await.unwrap();
            assert_eq!(before.rtss.state, RtssStatusState::Running);
            assert_eq!(before.rtss.version.as_deref(), Some("7.3.7"));
            let limit = before.frame_limit;
            assert!(limit.available);
            assert_eq!(limit.fps, 0);
            assert_eq!(limit.exe, Some(mock_game_exe(&title)));
            assert_eq!(limit.game_id, Some(id));
            assert_eq!(limit.options, [0, 30, 40, 45, 60, 72, 90, 120]);
            let seen = record_extras(&api);
            let after = api.set_frame_limit(60).await.unwrap();
            assert_eq!((after.frame_limit.fps, after.frame_limit.chosen), (60, 60));
            assert_eq!(seen.lock().last().map(|s| s.frame_limit.fps), Some(60));
            // PORT-NOTE: TS tried 12.5 here, which a u32 cannot be; the other refused kind is one over the maximum.
            assert!(api.set_frame_limit(1001).await.is_err());

            let live = api.get_live_stats().await.unwrap();
            assert_eq!(live.fps_source, Some(LiveStatsFpsSource::Rtss));
            let fps = live.fps.unwrap();
            assert!((57.0..=60.0).contains(&fps), "{fps}");
            assert!(live.watts.is_some());

            let unlimited = api.set_frame_limit(0).await.unwrap();
            assert_eq!(unlimited.frame_limit.fps, 0);
        });
    }

    #[test]
    fn refuses_a_limit_without_a_game_and_reads_no_live_stats_then() {
        ui_test(async {
            let api = mock("");
            let limit = api.get_overlay_extras().await.unwrap().frame_limit;
            assert!(!limit.available);
            assert_eq!(limit.reason.as_deref(), Some("Start a game first"));
            let refused = api.set_frame_limit(30).await.unwrap_err();
            assert!(refused.message().contains("Start a game first"));
            assert_eq!(
                api.get_live_stats().await.unwrap(),
                LiveStats {
                    fps: None,
                    frame_time_ms: None,
                    fps_source: None,
                    watts: None,
                }
            );
        });
    }

    #[test]
    fn follows_the_display_while_synced_and_an_explicit_pick_turns_sync_off() {
        ui_test(async {
            let api = mock("?overlay=1");
            api.set_frame_limit(45).await.unwrap();
            let synced = api.set_frame_limit_sync(true).await.unwrap();
            assert!(synced.sync.enabled);
            assert_eq!(synced.sync.hz, Some(120));
            assert_eq!(
                (synced.frame_limit.fps, synced.frame_limit.chosen),
                (120, 45)
            );
            assert!(settings(&api).await.performance.sync_fps_to_refresh);

            let seen = record_extras(&api);
            api.set_display_mode(DisplayMode {
                width: 1920,
                height: 1080,
                hz: 60.0,
            })
            .await
            .unwrap();
            assert_eq!(seen.lock().last().map(|s| s.frame_limit.fps), Some(60));

            let picked = api.set_frame_limit(30).await.unwrap();
            assert!(!picked.sync.enabled);
            assert_eq!(picked.frame_limit.fps, 30);
        });
    }

    #[test]
    fn keeps_the_performance_overlay_level_in_the_settings_and_draws_it_during_a_game() {
        ui_test(async {
            let api = mock("?overlay=1");
            let level = PerfOverlayLevel::Detailed;
            let shown = api
                .set_perf_overlay_level(level)
                .await
                .unwrap()
                .perf_overlay;
            assert_eq!(shown.level, level);
            assert!(shown.available && shown.drawing);
            assert_eq!(shown.reason, None);
            assert_eq!(settings(&api).await.performance.perf_overlay, level);
            // PORT-NOTE: TS saw level 7 refused by the call; here there is no such level to pass.
            assert_eq!(PerfOverlayLevel::from_u8(7), None);
        });
    }

    #[test]
    fn switches_auto_hdr() {
        ui_test(async {
            let api = mock("");
            let hdr = api.get_overlay_extras().await.unwrap().auto_hdr;
            assert_eq!((hdr.enabled, hdr.hdr_on), (Some(true), Some(true)));
            let off = api.set_auto_hdr(false).await.unwrap();
            assert_eq!(off.auto_hdr.enabled, Some(false));
        });
    }

    #[test]
    fn leaves_cpu_boost_to_dynamic_tdp_overrides_a_preset_and_edits_custom() {
        ui_test(async {
            let api = mock("");
            let boost = api.get_overlay_extras().await.unwrap().cpu_boost;
            assert!(!boost.available);
            assert_eq!(boost.reason.as_deref(), Some("Managed by Dynamic TDP"));
            let refused = api.set_cpu_boost(false).await.unwrap_err();
            assert!(refused.message().contains("Managed by Dynamic TDP"));

            // The presets are offered only without the power helper.
            api.remove_power_helper().await.unwrap();
            api.apply_power_profile(choose(PowerChoice::Balanced), None, None)
                .await
                .unwrap();
            let off = api.set_cpu_boost(false).await.unwrap().cpu_boost;
            assert!(!off.enabled && off.overridden);
            assert_eq!(off.profile, Some(PowerChoice::Balanced));
            let overrides = settings(&api).await.performance.boost_overrides;
            assert_eq!(
                serde_json::to_value(&overrides).unwrap(),
                serde_json::json!({ "balanced": false })
            );
            let back = api.set_cpu_boost(true).await.unwrap().cpu_boost;
            assert!(back.enabled && !back.overridden);
            assert!(settings(&api).await.performance.boost_overrides.is_empty());

            api.apply_power_profile(choose(PowerChoice::Custom), None, None)
                .await
                .unwrap();
            let custom = api.set_cpu_boost(true).await.unwrap().cpu_boost;
            assert!(custom.enabled);
            assert_eq!(custom.profile, Some(PowerChoice::Custom));
            let profiles = settings(&api).await.performance.profiles;
            assert!(profiles[&playout_shared::overlay::PowerProfileId::Custom].cpu_boost);

            api.apply_power_profile(ApplyPowerProfileChoice::None, None, None)
                .await
                .unwrap();
            let none = api.get_overlay_extras().await.unwrap().cpu_boost;
            assert!(!none.available);
            assert_eq!(none.reason.as_deref(), Some("Choose a power profile first"));
        });
    }
}

#[test]
fn offers_endurance_gaming_as_the_probed_intel_driver_does_and_rejects_a_choice_it_does_not_list() {
    ui_test(async {
        let api = mock("?overlay=1");
        let intel = api.get_intel_graphics().await.unwrap();
        let gaming = intel.endurance_gaming.unwrap();
        assert!(gaming.supported);
        assert_eq!(gaming.value.as_deref(), Some("off"));
        assert!(gaming.options.iter().all(|o| o.key != "on:balanced"));
        let next = api.set_endurance_gaming("auto:battery").await.unwrap();
        assert_eq!(
            next.endurance_gaming.unwrap().value.as_deref(),
            Some("auto:battery")
        );
        let refused = api.set_endurance_gaming("on:balanced").await.unwrap_err();
        assert!(refused.message().contains("does not offer"));
    });
}
