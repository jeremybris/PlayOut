//! The port of text.test.ts.

use indexmap::IndexMap;
use playout_shared::defaults::default_settings;
use playout_shared::overlay::{
    DisplayMode, HomeButtonStatus, OverrideStatus, PadButton, PerformanceStatus,
    PowerProfileConfig, PowerProfileId, WattsBackendStatus,
};
use playout_shared::overlay_extras::{
    CpuBoostStatus, FrameLimitStatus, IntelFeatureStatus, LiveStats, OverlayExtrasStatus,
    PerfOverlayLevel, SyncRefreshStatus,
};
use playout_shared::types::PerfSample;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::text::*;

/// An object literal of the original as its Rust type.
#[track_caller]
fn js<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("a value of this type")
}

fn profiles() -> IndexMap<PowerProfileId, PowerProfileConfig> {
    default_settings().performance.profiles
}

fn custom() -> PowerProfileConfig {
    profiles()[&PowerProfileId::Custom].clone()
}

fn ready() -> WattsBackendStatus {
    js(json!({ "state": "ready", "method": "ryzenadj", "minWatts": 5, "maxWatts": 30 }))
}

fn watts(value: Value) -> WattsBackendStatus {
    js(value)
}

/// `{ active: 'balanced', source: 'default', watts }`.
fn balanced(watts: WattsBackendStatus) -> PerformanceStatus {
    PerformanceStatus {
        watts,
        ..js(json!({
            "active": "balanced", "source": "default", "watts": { "state": "ready" }
        }))
    }
}

fn mode(width: i64, height: i64, hz: f64) -> DisplayMode {
    DisplayMode { width, height, hz }
}

// --- overlay text ---

#[test]
fn names_a_combo_with_the_pad_labels() {
    assert_eq!(combo_text(&[PadButton::Guide]), "Home (Guide / PS)");
    assert_eq!(
        combo_text(&[PadButton::View, PadButton::Menu]),
        "View + Menu"
    );
    assert_eq!(combo_text(&[]), "Not set");
}

#[test]
fn shows_watts_under_a_profile_only_when_the_helper_is_ready_and_the_profile_sets_them() {
    assert_eq!(
        profile_detail(
            ProfileChoice::Silent,
            profiles().get(&PowerProfileId::Silent),
            true,
            None
        ),
        "Quiet"
    );
    let with_limits = PowerProfileConfig {
        watts: Some(12.0),
        boost_watts: Some(18.0),
        ..custom()
    };
    let no_boost = PowerProfileConfig {
        boost_watts: None,
        ..with_limits.clone()
    };
    let detail = |config: &PowerProfileConfig, ready: bool| {
        profile_detail(ProfileChoice::Custom, Some(config), ready, None)
    };
    assert_eq!(detail(&with_limits, true), "12/18 W");
    assert_eq!(detail(&no_boost, true), "12 W");
    assert_eq!(detail(&with_limits, false), "Your own");
    assert_eq!(
        profile_detail(ProfileChoice::None, None, true, None),
        "Windows"
    );
    assert_eq!(format_watts(7.25), "7.3 W");
}

#[test]
fn needs_both_the_ready_helper_and_the_setting_for_watts() {
    assert!(watts_ready(Some(&ready()), true));
    assert!(!watts_ready(Some(&ready()), false));
    assert!(!watts_ready(
        Some(&watts(json!({ "state": "not-installed" }))),
        true
    ));
    assert!(!watts_ready(None, true));
}

#[test]
fn writes_the_header_chip_from_the_profile_in_effect() {
    let profiles = profiles();
    let chip = |status: Option<&PerformanceStatus>, use_watts: bool| {
        profile_chip(status, Some(&profiles), use_watts)
    };
    let status = balanced(ready());
    assert_eq!(chip(None, true), "…");
    let off = PerformanceStatus {
        active: None,
        ..status.clone()
    };
    assert_eq!(chip(Some(&off), true), "Windows");
    assert_eq!(chip(Some(&status), true), "Balanced");
    let drawing = balanced(WattsBackendStatus {
        current_watts: Some(14.0),
        ..ready()
    });
    assert_eq!(chip(Some(&drawing), true), "Balanced · 14 W");
    assert_eq!(chip(Some(&drawing), false), "Balanced");
}

#[test]
fn explains_the_watts_backend_in_one_line() {
    assert_eq!(
        watts_backend_text(Some(&ready())),
        "Power helper ready (AMD Ryzen, 5 W to 30 W)."
    );
    assert!(watts_backend_text(Some(&watts(
        json!({ "state": "not-installed", "method": "intel-msr" })
    )))
    .contains("(Intel)"));
    assert_eq!(
        watts_backend_text(Some(&watts(
            json!({ "state": "error", "message": "no answer" })
        ))),
        "The power helper is not working: no answer"
    );
    assert_eq!(watts_backend_text(None), "Checking…");
}

#[test]
fn explains_the_overrides_and_the_reader() {
    let steam = |status: Value| {
        override_text(
            OverrideKind::Steam,
            Some(&js::<OverrideStatus>(status)),
            None,
        )
    };
    let game_bar = |status: Value, wanted: Option<bool>| {
        override_text(
            OverrideKind::GameBar,
            Some(&js::<OverrideStatus>(status)),
            wanted,
        )
    };
    assert_eq!(
        steam(json!({ "state": "pending" })),
        "Waiting for Steam to close…"
    );
    assert_eq!(
        game_bar(json!({ "state": "missing" }), None),
        "Game Bar is not installed."
    );
    // On in Settings but outside a PlayOut game: Game Bar is the user's own until one starts.
    assert_eq!(
        game_bar(json!({ "state": "off" }), Some(true)),
        "Xbox Game Bar works as usual now. PlayOut turns it off only while a game started from PlayOut runs."
    );
    assert_eq!(
        game_bar(json!({ "state": "off" }), None),
        "PlayOut leaves Game Bar as it is."
    );
    assert_eq!(
        steam(json!({ "state": "error", "message": "Access denied." })),
        "Could not change Steam. Access denied."
    );

    // The original's `Pick<HomeButtonStatus, 'reader' | 'pads'>`, completed with what readerText does not read.
    let reader = |reader: Value, pads: Value| {
        reader_text(Some(&js::<HomeButtonStatus>(json!({
            "enabled": true,
            "reader": reader,
            "pads": pads,
            "steam": { "state": "off" },
            "gameBar": { "state": "off" }
        }))))
    };
    assert_eq!(
        reader(json!({ "state": "running" }), json!([])),
        "Reading controllers. None connected."
    );
    assert_eq!(
        reader(
            json!({ "state": "running" }),
            json!([{ "id": "xinput:0", "name": "Xbox Wireless Controller", "buttons": 0 }])
        ),
        "Reading controllers: Xbox Wireless Controller."
    );
    assert_eq!(
        reader(
            json!({ "state": "unavailable", "message": "no PowerShell" }),
            json!([])
        ),
        "The controller reader is not available: no PowerShell"
    );
}

#[test]
fn lists_the_refresh_rates_of_the_current_resolution_and_one_mode_per_resolution() {
    let modes = [
        mode(1920, 1080, 60.0),
        mode(1920, 1080, 120.0),
        mode(1920, 1080, 119.88),
        mode(1280, 720, 60.0),
        mode(1280, 720, 120.0),
        mode(800, 600, 60.0),
    ];
    let current = mode(1920, 1080, 120.0);
    assert_eq!(
        refresh_options(&modes, &current)
            .iter()
            .map(|m| m.hz)
            .collect::<Vec<_>>(),
        [120.0, 60.0]
    );
    assert_eq!(
        resolution_options(&modes, &current)
            .iter()
            .map(|m| (m.width, m.hz))
            .collect::<Vec<_>>(),
        [(1920, 120.0), (1280, 120.0), (800, 60.0)]
    );
    assert_eq!(format_resolution(&current), "1920 × 1080");
    assert_eq!(format_hz(59.94), "60 Hz");
}

#[test]
fn works_out_memory_use() {
    let sample = |used: Option<f64>| PerfSample {
        cpu_percent: Some(1.0),
        memory_used_mb: used,
        memory_total_mb: Some(16384.0),
        gpu_percent: None,
        updated_at: String::new(),
    };
    assert_eq!(memory_percent(Some(&sample(Some(4096.0)))), Some(25.0));
    assert_eq!(memory_percent(Some(&sample(None))), None);
    assert_eq!(memory_percent(None), None);
}

#[test]
fn turns_watts_on_inside_the_range_and_keeps_boost_at_or_above_sustained() {
    let range = watts_range(Some(&ready()));
    let expected = WattsRange {
        min: 5.0,
        max: 30.0,
    };
    assert_eq!(range, expected);
    assert_eq!(
        watts_range(Some(&watts(json!({ "state": "ready" })))),
        expected
    );
    let on = with_watts(&custom(), true, range);
    assert_eq!(on.watts, Some(18.0));
    assert_eq!(on.boost_watts, Some(23.0));
    let off = with_watts(&on, false, range);
    assert_eq!((off.watts, off.boost_watts), (None, None));
    assert_eq!(set_sustained_watts(&on, 25.0).boost_watts, Some(25.0));
    assert_eq!(set_boost_watts(&on, 10.0).boost_watts, Some(18.0));
}

#[test]
fn keeps_watts_inside_the_settings_schema_at_most_200_w_on_a_high_tdp_desktop_cpu() {
    // Intel without a PL max: TDP 125 W x 2.5 = 312 W.
    let range = watts_range(Some(&watts(json!({
        "state": "ready", "method": "intel-msr", "minWatts": 5, "maxWatts": 312
    }))));
    assert_eq!(
        range,
        WattsRange {
            min: 5.0,
            max: PROFILE_WATTS_MAX
        }
    );
    let on = with_watts(&custom(), true, range);
    let (sustained, boost) = (on.watts.expect("watts"), on.boost_watts.expect("boost"));
    assert!(sustained <= 200.0);
    assert!(boost <= 200.0);
    assert!(boost >= sustained);
    assert_eq!(
        watts_range(Some(&watts(json!({
            "state": "ready", "minWatts": 250, "maxWatts": 400
        })))),
        WattsRange {
            min: 199.0,
            max: 200.0
        }
    );
    assert_eq!(
        watts_range(Some(&watts(json!({
            "state": "ready", "minWatts": 1, "maxWatts": 30
        }))))
        .min,
        3.0
    );
    let fitted = |watts: Option<f64>, boost_watts: Option<f64>| {
        let config = fit_watts(&PowerProfileConfig {
            watts,
            boost_watts,
            ..custom()
        });
        (config.watts, config.boost_watts)
    };
    assert_eq!(fitted(Some(159.0), Some(206.4)), (Some(159.0), Some(200.0)));
    assert_eq!(fitted(None, None), (None, None));
}

#[test]
fn accepts_1_to_4_buttons_as_the_home_combo_and_a_single_button_only_when_it_is_home() {
    use PadButton::*;
    assert_eq!(combo_problem(&[Guide]), None);
    assert_eq!(combo_problem(&[View, Menu]), None);
    assert_eq!(combo_problem(&[Lb, Rb, Lt, Rt]), None);
    assert!(combo_problem(&[]).is_some());
    assert_eq!(combo_problem(&[B]), Some(single_button_combo_text()));
    assert_eq!(combo_problem(&[A]), Some(single_button_combo_text()));
    assert!(combo_problem(&[Lb, Rb, Lt, Rt, View])
        .expect("too many")
        .contains("at most 4"));
    assert!(combo_problem(&[A, A]).is_some());
}

#[test]
fn explains_a_capture_that_ended_without_a_combo_only_when_buttons_were_held() {
    // done: [] after B alone: the main process rejected it.
    assert_eq!(capture_notice(&[], 1), Some(single_button_combo_text()));
    // Nothing pressed: a plain cancel.
    assert_eq!(capture_notice(&[], 0), None);
    assert!(capture_notice(&[], 5)
        .expect("too many")
        .contains("at most 4"));
    assert!(capture_notice(&[], 2).is_some_and(|text| !text.is_empty()));
    // An older main process that still sends the single button: refused here too.
    assert_eq!(
        capture_notice(&[PadButton::B], 1),
        Some(single_button_combo_text())
    );
}

#[test]
fn reads_an_app_name_from_its_id() {
    assert_eq!(app_name("Spotify.exe"), "Spotify");
    assert_eq!(
        app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
        "Spotify"
    );
    assert_eq!(app_name("C:\\Program Files\\VLC\\vlc.exe"), "vlc");
}

// --- overlay extras text ---

fn limit() -> FrameLimitStatus {
    js(json!({
        "available": true, "fps": 60, "chosen": 60, "options": [0, 60], "exe": "Game.exe"
    }))
}

fn sync() -> SyncRefreshStatus {
    js(json!({ "enabled": false, "available": true, "hz": 144 }))
}

fn live(value: Value) -> LiveStats {
    js(value)
}

#[test]
fn writes_frame_limits_and_performance_overlay_levels() {
    assert_eq!(format_frame_limit(0), "∞");
    assert_eq!(format_frame_limit(60), "60 FPS");
    assert_eq!(perf_overlay_label(PerfOverlayLevel::Off), "Off");
    assert_eq!(perf_overlay_label(PerfOverlayLevel::Full), "Level 3");
    assert_eq!(perf_overlay_detail(PerfOverlayLevel::Off), None);
    assert_eq!(
        perf_overlay_detail(PerfOverlayLevel::Fps).as_deref(),
        Some("FPS")
    );
    assert_eq!(
        perf_overlay_detail(PerfOverlayLevel::Detailed).as_deref(),
        Some("FPS, frame time, CPU, GPU, watts")
    );
    assert_eq!(
        perf_overlay_detail(PerfOverlayLevel::Full).as_deref(),
        Some("Level 2 plus RAM, battery and time")
    );
}

#[test]
fn shows_the_live_watts_else_the_ready_backends_and_hides_when_unknown() {
    let status = balanced(WattsBackendStatus {
        current_watts: Some(14.6),
        ..ready()
    });
    let nine = live(json!({ "fps": null, "fpsSource": null, "watts": 9 }));
    let unknown = LiveStats {
        watts: None,
        ..nine.clone()
    };
    assert_eq!(
        watts_chip(Some(&nine), Some(&status)).as_deref(),
        Some("9 W")
    );
    assert_eq!(
        watts_chip(Some(&unknown), Some(&status)).as_deref(),
        Some("15 W")
    );
    let dynamic = PerformanceStatus {
        dynamic: Some(js(
            json!({ "targetFps": 60, "state": "holding", "watts": 11 }),
        )),
        ..status
    };
    assert_eq!(watts_chip(None, Some(&dynamic)).as_deref(), Some("11 W"));
    let not_installed = balanced(watts(json!({ "state": "not-installed" })));
    assert_eq!(watts_chip(None, Some(&not_installed)), None);
    assert_eq!(watts_chip(None, None), None);
}

#[test]
fn shows_the_frame_rate_chip_only_with_a_reading_and_names_its_source() {
    let chip = |value: Value| fps_chip(Some(&live(value)));
    assert_eq!(
        chip(json!({ "fps": 119.6, "fpsSource": "rtss", "watts": null })).as_deref(),
        Some("120 FPS")
    );
    assert_eq!(
        chip(json!({ "fps": null, "fpsSource": null, "watts": 12 })),
        None
    );
    assert_eq!(fps_chip(None), None);
    let title = |source: &str| {
        fps_chip_title(Some(&live(
            json!({ "fps": 60, "fpsSource": source, "watts": null }),
        )))
    };
    assert!(title("rtss").contains("RivaTuner"));
    assert!(title("presentmon").contains("Dynamic TDP"));
    assert_eq!(fps_chip_title(None), "Frame rate");
}

#[test]
fn details_the_frame_limit_and_sync_tiles_reason_followed_display_program() {
    // The original's `Pick<OverlayExtrasStatus, 'frameLimit' | 'sync'>`, completed with what it does not read.
    let detail = |frame_limit: FrameLimitStatus, sync: SyncRefreshStatus| {
        frame_limit_detail(&OverlayExtrasStatus {
            frame_limit,
            sync,
            ..js(json!({
                "rtss": { "state": "running" },
                "rtssTiles": true,
                "osdTile": true,
                "frameLimit": { "available": true, "fps": 0, "chosen": 0, "options": [0] },
                "sync": { "enabled": false, "available": true },
                "perfOverlay": { "level": 0, "available": true, "drawing": false },
                "autoHdr": { "enabled": null, "hdrOn": null, "available": false, "note": "" },
                "cpuBoost": {
                    "enabled": true, "available": true, "profile": null, "overridden": false
                }
            }))
        })
    };
    let following = SyncRefreshStatus {
        enabled: true,
        ..sync()
    };
    assert_eq!(detail(limit(), sync()).as_deref(), Some("Game.exe"));
    assert_eq!(
        detail(limit(), following.clone()).as_deref(),
        Some("Follows the display (144 Hz)")
    );
    let blocked = FrameLimitStatus {
        available: false,
        reason: Some("Start a game first".to_string()),
        ..limit()
    };
    assert_eq!(
        detail(blocked, following.clone()).as_deref(),
        Some("Start a game first")
    );
    assert_eq!(sync_detail(&following).as_deref(), Some("Limit = 144 Hz"));
    let no_rtss = SyncRefreshStatus {
        available: false,
        reason: Some("No RTSS".to_string()),
        ..sync()
    };
    assert_eq!(sync_detail(&no_rtss).as_deref(), Some("No RTSS"));
}

#[test]
fn details_the_cpu_boost_tile_with_the_profile_it_changes_or_why_it_cannot() {
    let detail = |value: Value| cpu_boost_detail(&js::<CpuBoostStatus>(value));
    assert_eq!(
        detail(json!({
            "enabled": true, "available": true, "profile": "balanced", "overridden": true
        }))
        .as_deref(),
        Some("Balanced (changed)")
    );
    assert_eq!(
        detail(json!({
            "enabled": false, "available": true, "profile": "custom", "overridden": false
        }))
        .as_deref(),
        Some("Custom")
    );
    assert_eq!(
        detail(json!({
            "enabled": false,
            "available": false,
            "reason": "Managed by Dynamic TDP",
            "profile": "dynamic",
            "overridden": false
        }))
        .as_deref(),
        Some("Managed by Dynamic TDP")
    );
}

// --- Endurance Gaming tile text ---

fn endurance(value: Value) -> IntelFeatureStatus {
    js(value)
}

fn driver_options() -> Value {
    json!([
        { "key": "off", "label": "Off" },
        { "key": "auto:balanced", "label": "Auto, balanced" }
    ])
}

#[test]
fn shows_the_driver_label_of_the_current_value() {
    assert_eq!(
        endurance_value(&endurance(json!({
            "supported": true, "value": "auto:balanced", "options": driver_options()
        }))),
        "Auto, balanced"
    );
    assert_eq!(
        endurance_value(&endurance(
            json!({ "supported": true, "value": "off", "options": [] })
        )),
        "Off"
    );
    assert_eq!(
        endurance_value(&endurance(
            json!({ "supported": false, "value": null, "options": [] })
        )),
        "—"
    );
}

#[test]
fn says_why_it_cannot_act_else_what_it_does() {
    assert_eq!(
        endurance_detail(&endurance(json!({
            "supported": false, "value": null, "options": [], "reason": "Nope"
        }))),
        "Nope"
    );
    assert!(endurance_detail(&endurance(json!({
        "supported": true, "value": "off", "options": driver_options()
    })))
    .contains("battery"));
}
