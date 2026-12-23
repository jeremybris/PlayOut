// Port of src/main/store/settings-schema.test.ts.

use std::fs;

use playout_shared::defaults::{default_settings, SETTINGS_VERSION};
use playout_shared::types::{ScraperId, Settings, SourceId};
use serde_json::{json, Map, Value};

use super::settings_schema::{
    normalize_settings, parse_settings_patch, LIBRARY_TAB_DEF_SCHEMA, SETTINGS_PATCH_SCHEMA,
};
use super::settings_store::SettingsStore;

/// `normalizeSettings(raw)!`
fn norm(raw: Value) -> Settings {
    normalize_settings(&raw).expect("an object normalizes")
}

/// `normalizeSettings(raw)!` as the JSON it is saved as.
fn norm_json(raw: Value) -> Value {
    serde_json::to_value(norm(raw)).unwrap()
}

/// The value at a JSON pointer (`/library/trimGames`); Null when it is not there.
fn at(value: &Value, pointer: &str) -> Value {
    value.pointer(pointer).cloned().unwrap_or(Value::Null)
}

fn has(value: &Value, pointer: &str) -> bool {
    value.pointer(pointer).is_some()
}

fn defaults_json() -> Value {
    serde_json::to_value(default_settings()).unwrap()
}

/// `parseSettingsPatch(patch)` as JSON (what the patch says, key by key).
fn patch_json(patch: Value) -> Value {
    serde_json::to_value(parse_settings_patch(&patch).expect("a valid patch")).unwrap()
}

fn patch_throws(patch: Value) -> bool {
    parse_settings_patch(&patch).is_err()
}

/// `{ ...base, ...over }`
fn spread(base: &Value, over: Value) -> Value {
    let mut out: Map<String, Value> = base.as_object().cloned().unwrap_or_default();
    if let Value::Object(over) = over {
        for (key, value) in over {
            out.insert(key, value);
        }
    }
    Value::Object(out)
}

/// The default settings as JSON with `ui.libraryTabs` set.
fn with_tabs(tabs: Value) -> Value {
    let base = defaults_json();
    let ui = spread(&base["ui"], json!({ "libraryTabs": tabs }));
    spread(&base, json!({ "ui": ui }))
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-settings-")
        .tempdir()
        .unwrap()
}

// --- settingsPatchSchema ---

#[test]
fn accepts_every_patch_shape_the_settings_screens_send() {
    let sources = spread(
        &defaults_json()["library"]["sources"],
        json!({ "steam": { "enabled": false } }),
    );
    let ok = vec![
        json!({}),
        json!({ "library": { "romsRoot": "D:\\ROMs" } }),
        json!({ "library": { "romsRoot": null, "esdeHome": null } }),
        json!({ "library": { "sources": sources } }),
        json!({ "library": { "sources": { "steam": { "enabled": false } } } }),
        json!({ "emulators": { "overrides": { "RETROARCH": "C:\\RetroArch\\retroarch.exe" } } }),
        json!({ "emulators": { "coresDir": null } }),
        json!({ "emulators": { "preferred": { "snes": "RETROARCH-SNES9X" } } }),
        json!({ "scrapers": { "steamgriddb": { "apiKey": "k" } } }),
        json!({ "scrapers": { "igdb": { "clientId": "a", "clientSecret": "b" } } }),
        json!({ "scrapers": { "screenscraper": { "devId": "", "devPassword": "", "user": "u", "password": "p" } } }),
        json!({ "scrapers": { "steam": { "apiKey": "", "steamId64": "76561198000000000" } } }),
        json!({ "scrapers": { "hltb": { "enabled": false } } }),
        json!({ "scrapers": { "autoScrape": false, "region": "eu" } }),
        json!({ "scrapers": { "artPriority": ["steam", "steamgriddb"] } }),
        json!({ "ui": { "recentCount": 20, "startFullscreen": false } }),
        json!({ "input": { "deadzone": 0.05, "repeatDelayMs": 150, "repeatRateMs": 300 } }),
        json!({ "system": { "launchAtLogin": true } }),
        json!({ "system": { "confirmPowerActions": false } }),
        json!({ "system": { "minimizeToTray": true } }),
    ];
    for patch in ok {
        assert!(SETTINGS_PATCH_SCHEMA.safe_parse(&patch).success, "{patch}");
        // The typed reader takes what the schema accepts.
        assert!(parse_settings_patch(&patch).is_ok(), "{patch}");
    }
}

#[test]
fn rejects_nulls_wrong_types_out_of_range_numbers_and_unknown_keys() {
    let bad = vec![
        json!(null),
        json!("x"),
        json!([]),
        json!({ "version": 2 }),
        json!({ "library": null }),
        json!({ "library": "x" }),
        json!({ "library": { "sources": null } }),
        json!({ "library": { "sources": { "steam": { "enabled": "yes" } } } }),
        json!({ "library": { "sources": { "nope": { "enabled": true } } } }),
        json!({ "library": { "romsRoot": 5 } }),
        json!({ "library": { "romsRoot": "x".repeat(5000) } }),
        json!({ "library": { "showHidden": 1 } }),
        json!({ "library": { "extra": true } }),
        json!({ "emulators": { "overrides": { "RETROARCH": null } } }),
        json!({ "emulators": { "overrides": ["a"] } }),
        json!({ "scrapers": { "steamgriddb": { "apiKey": 1 } } }),
        json!({ "scrapers": { "steamgriddb": { "apiKey": "k", "other": 1 } } }),
        json!({ "scrapers": { "region": "xx" } }),
        json!({ "scrapers": { "language": "fr" } }),
        json!({ "scrapers": { "artPriority": ["nope"] } }),
        json!({ "scrapers": { "artPriority": "steam" } }),
        json!({ "ui": { "recentCount": "x" } }),
        json!({ "ui": { "recentCount": 3 } }),
        json!({ "ui": { "recentCount": 41 } }),
        json!({ "ui": { "recentCount": 10.5 } }),
        json!({ "input": { "deadzone": 1 } }),
        json!({ "input": { "deadzone": -0.1 } }),
        json!({ "input": { "repeatDelayMs": 99999 } }),
        json!({ "system": "x" }),
        json!({ "system": 7 }),
        json!({ "system": { "launchAtLogin": "true" } }),
        json!({ "system": { "launchAtLogin": null } }),
        json!({ "system": { "minimizeToTray": "yes" } }),
    ];
    for patch in bad {
        assert!(!SETTINGS_PATCH_SCHEMA.safe_parse(&patch).success, "{patch}");
        assert!(patch_throws(patch.clone()), "{patch}");
    }
}

// --- normalizeSettings ---

#[test]
fn returns_defaults_for_an_empty_object_and_null_for_a_non_object() {
    // Defaults, except hosting: on only for a new install (no file), off for any file read back.
    let mut defaults = default_settings();
    defaults.streaming.host_enabled = false;
    assert_eq!(normalize_settings(&json!({})), Some(defaults));
    assert_eq!(normalize_settings(&json!(null)), None);
    assert_eq!(normalize_settings(&json!("x")), None);
    assert_eq!(normalize_settings(&json!([])), None);
}

#[test]
fn drops_the_old_emulators_setup_done_flag_setup_completion_lives_in_the_emulators_manifest() {
    let legacy = json!({
        "emulators": {
            "overrides": { "RPCS3": "C:\\RPCS3\\rpcs3.exe" },
            "coresDir": null,
            "preferred": {},
            "setupDone": true
        }
    });
    assert_eq!(
        at(&norm_json(legacy), "/emulators"),
        json!({
            "overrides": { "RPCS3": "C:\\RPCS3\\rpcs3.exe" },
            "coresDir": null,
            "preferred": {},
            // Automatic PS3 updates are on for files from before the setting existed.
            "ps3AutoUpdate": true
        })
    );
    assert!(patch_throws(json!({ "emulators": { "setupDone": true } })));
}

#[test]
fn turns_automatic_ps3_updates_on_by_default_keeps_a_choice_and_repairs_a_malformed_one() {
    assert!(default_settings().emulators.ps3_auto_update);
    let old = json!({ "overrides": {}, "coresDir": null, "preferred": {} });
    assert!(norm(json!({ "emulators": old })).emulators.ps3_auto_update);
    assert!(
        !norm(json!({ "emulators": spread(&old, json!({ "ps3AutoUpdate": false })) }))
            .emulators
            .ps3_auto_update
    );
    assert!(
        norm(json!({ "emulators": spread(&old, json!({ "ps3AutoUpdate": "no" })) }))
            .emulators
            .ps3_auto_update
    );
    assert_eq!(
        patch_json(json!({ "emulators": { "ps3AutoUpdate": false } })),
        json!({ "emulators": { "ps3AutoUpdate": false } })
    );
    assert!(patch_throws(
        json!({ "emulators": { "ps3AutoUpdate": "yes" } })
    ));
}

#[test]
fn trim_games_is_off_by_default_and_for_files_from_before_it_existed() {
    assert!(!default_settings().library.trim_games);
    assert!(
        !norm(json!({ "library": { "romsRoot": null } }))
            .library
            .trim_games
    );
    assert!(
        norm(json!({ "library": { "trimGames": true } }))
            .library
            .trim_games
    );
    assert!(
        !norm(json!({ "library": { "trimGames": "yes" } }))
            .library
            .trim_games
    );
    assert_eq!(
        patch_json(json!({ "library": { "trimGames": true } })),
        json!({ "library": { "trimGames": true } })
    );
    assert!(patch_throws(json!({ "library": { "trimGames": 1 } })));
}

#[test]
fn compress_games_automatically_is_off_by_default_and_for_files_from_before_it_existed() {
    assert!(!default_settings().library.auto_compress_games);
    assert!(
        !norm(json!({ "library": { "trimGames": true } }))
            .library
            .auto_compress_games
    );
    assert!(
        norm(json!({ "library": { "autoCompressGames": true } }))
            .library
            .auto_compress_games
    );
    assert!(
        !norm(json!({ "library": { "autoCompressGames": "yes" } }))
            .library
            .auto_compress_games
    );
    assert_eq!(
        patch_json(json!({ "library": { "autoCompressGames": true } })),
        json!({ "library": { "autoCompressGames": true } })
    );
    assert!(patch_throws(
        json!({ "library": { "autoCompressGames": 1 } })
    ));
}

#[test]
fn copying_the_saves_of_games_you_added_is_on_by_default_and_for_files_from_before_it_existed() {
    assert!(default_settings().library.copy_pc_saves);
    assert!(
        norm(json!({ "library": { "romsRoot": null } }))
            .library
            .copy_pc_saves
    );
    assert!(
        !norm(json!({ "library": { "copyPcSaves": false } }))
            .library
            .copy_pc_saves
    );
    assert_eq!(
        patch_json(json!({ "library": { "copyPcSaves": false } })),
        json!({ "library": { "copyPcSaves": false } })
    );
    assert!(patch_throws(json!({ "library": { "copyPcSaves": "no" } })));
}

#[test]
fn offline_mode_is_off_by_default_and_for_files_from_before_it_existed_and_takes_only_a_boolean() {
    assert!(!default_settings().library.offline_mode);
    assert!(
        !norm(json!({ "library": { "romsRoot": null } }))
            .library
            .offline_mode
    );
    assert!(
        norm(json!({ "library": { "offlineMode": true } }))
            .library
            .offline_mode
    );
    assert!(
        !norm(json!({ "library": { "offlineMode": "yes" } }))
            .library
            .offline_mode
    );
    assert_eq!(
        patch_json(json!({ "library": { "offlineMode": true } })),
        json!({ "library": { "offlineMode": true } })
    );
    assert!(patch_throws(json!({ "library": { "offlineMode": "on" } })));
    assert!(patch_throws(json!({ "library": { "offlineMode": null } })));
}

#[test]
fn the_playout_database_is_used_and_contributed_to_by_default_and_a_malformed_choice_is_repaired() {
    let on = json!({ "enabled": true, "contribute": true });
    assert_eq!(at(&defaults_json(), "/scrapers/gameDatabase"), on);
    // A file from before the setting existed.
    assert_eq!(
        at(
            &norm_json(json!({ "scrapers": { "autoScrape": true } })),
            "/scrapers/gameDatabase"
        ),
        on
    );
    let off = json!({ "enabled": true, "contribute": false });
    assert_eq!(
        at(
            &norm_json(json!({ "scrapers": { "gameDatabase": off } })),
            "/scrapers/gameDatabase"
        ),
        off
    );
    assert_eq!(
        at(
            &norm_json(
                json!({ "scrapers": { "gameDatabase": { "enabled": "no", "contribute": false } } })
            ),
            "/scrapers/gameDatabase"
        ),
        on
    );
    assert_eq!(
        patch_json(json!({ "scrapers": { "gameDatabase": off } })),
        json!({ "scrapers": { "gameDatabase": off } })
    );
    assert!(patch_throws(
        json!({ "scrapers": { "gameDatabase": { "enabled": false } } })
    ));
    assert!(patch_throws(
        json!({ "scrapers": { "gameDatabase": spread(&off, json!({ "other": true })) } })
    ));
    assert!(has(&defaults_json(), "/scrapers/gameDatabase"));
}

#[test]
fn minimize_to_tray_defaults_to_off_for_older_files_and_is_repaired_when_malformed() {
    let legacy = json!({ "system": { "launchAtLogin": true, "confirmPowerActions": false } });
    assert_eq!(
        at(&norm_json(legacy), "/system"),
        json!({
            // No language yet: the next start picks one (the core's i18n).
            "language": "",
            "launchAtLogin": true,
            "confirmPowerActions": false,
            "minimizeToTray": false,
            // Enhanced Sleep/Wake is on for files from before it existed too.
            "enhancedSleepWake": true,
            // Wake with the Xbox button is off by default.
            "controllerWake": false
        })
    );
    assert!(
        !norm(json!({ "system": { "minimizeToTray": "yes" } }))
            .system
            .minimize_to_tray
    );
    assert!(
        norm(json!({ "system": { "minimizeToTray": true } }))
            .system
            .minimize_to_tray
    );
}

#[test]
fn keeps_valid_values_and_repairs_every_malformed_field_from_defaults() {
    let raw = json!({
        "version": "old",
        "library": {
            "romsRoot": 5,
            "showUninstalled": true,
            "sources": { "steam": { "enabled": false }, "bogus": { "enabled": true }, "gog": { "enabled": "x" } },
            "esdeHome": "C:\\ES-DE"
        },
        "emulators": {
            "overrides": { "RETROARCH": "C:\\ra.exe", "BROKEN": 42, "": "x" },
            "coresDir": [],
            "preferred": { "snes": "RETROARCH-SNES9X", "nes": null }
        },
        "scrapers": {
            "steamgriddb": { "apiKey": "key" },
            "igdb": { "clientId": "id" },
            "region": "jp",
            "artPriority": ["steam", "invalid"],
            "autoScrape": "no"
        },
        "ui": { "recentCount": "x", "clock24h": true },
        "input": { "deadzone": 2, "repeatRateMs": 80 },
        "system": null,
        "unknownSection": { "a": 1 }
    });
    let result = norm(raw);
    let as_json = serde_json::to_value(&result).unwrap();
    let d = default_settings();
    assert_eq!(result.version, SETTINGS_VERSION);
    assert_eq!(result.library.roms_root, None);
    assert!(result.library.show_uninstalled);
    assert_eq!(result.library.esde_home.as_deref(), Some("C:\\ES-DE"));
    assert!(!result.library.sources[&SourceId::Steam].enabled);
    assert!(result.library.sources[&SourceId::Gog].enabled);
    assert!(result.library.sources[&SourceId::Rom].enabled);
    assert!(!has(&as_json, "/library/sources/bogus"));
    assert_eq!(
        at(&as_json, "/emulators/overrides"),
        json!({ "RETROARCH": "C:\\ra.exe" })
    );
    assert_eq!(result.emulators.cores_dir, None);
    assert_eq!(
        at(&as_json, "/emulators/preferred"),
        json!({ "snes": "RETROARCH-SNES9X" })
    );
    assert_eq!(result.scrapers.steamgriddb.api_key, "key");
    assert_eq!(result.scrapers.igdb, d.scrapers.igdb);
    assert_eq!(at(&as_json, "/scrapers/region"), json!("jp"));
    assert_eq!(result.scrapers.art_priority, d.scrapers.art_priority);
    assert!(result.scrapers.auto_scrape);
    assert_eq!(result.ui.recent_count, d.ui.recent_count);
    assert!(result.ui.clock24h);
    assert_eq!(result.input.deadzone, d.input.deadzone);
    assert_eq!(result.input.repeat_rate_ms, 80);
    assert_eq!(result.system, d.system);
    assert!(!has(&as_json, "/unknownSection"));
}

#[test]
fn keeps_the_library_tabs_scroll_positions_and_drops_broken_ones() {
    let result = norm_json(json!({
        "version": 2,
        "ui": {
            "libraryScroll": {
                "a": { "gameId": "g12", "offset": 80 },
                "b": { "gameId": "", "offset": 10 },
                "c": { "gameId": "g1", "offset": -5 },
                "d": "g1"
            }
        }
    }));
    assert_eq!(
        at(&result, "/ui/libraryScroll"),
        json!({ "a": { "gameId": "g12", "offset": 80 } })
    );
    assert_eq!(
        at(&norm_json(json!({ "version": 2 })), "/ui/libraryScroll"),
        json!({})
    );
    assert!(!patch_throws(
        json!({ "ui": { "libraryScroll": { "a": { "gameId": "g1", "offset": 3 } } } })
    ));
}

#[test]
fn keeps_the_library_cover_size_on_a_step_default_1_old_files_1_others_snapped_or_clamped() {
    let scale = |raw: Value| norm(raw).ui.library_cover_scale;
    assert_eq!(default_settings().ui.library_cover_scale, 1.0);
    assert_eq!(scale(json!({ "version": 2, "ui": {} })), 1.0);
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": 1.2 } })), 1.2);
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": 0.83 } })), 0.86);
    // sizes saved by the older nine-step slider land on the nearest of today's steps
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": 1.3 } })), 1.2);
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": 0.7 } })), 0.67);
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": 1.6 } })), 1.5);
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": 5 } })), 1.5);
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": 0 } })), 0.6);
    assert_eq!(scale(json!({ "ui": { "libraryCoverScale": "big" } })), 1.0);
    let patch = parse_settings_patch(&json!({ "ui": { "libraryCoverScale": 1.16 } })).unwrap();
    assert_eq!(patch.ui.and_then(|ui| ui.library_cover_scale), Some(1.2));
    assert!(patch_throws(json!({ "ui": { "libraryCoverScale": "x" } })));
}

#[test]
fn icons_for_tabs_is_on_by_default_and_for_files_from_before_it_keeps_a_choice_and_repairs_a_malformed_one(
) {
    assert!(default_settings().ui.library_tab_icons);
    assert!(norm(json!({ "version": 4, "ui": {} })).ui.library_tab_icons);
    assert!(
        !norm(json!({ "ui": { "libraryTabIcons": false } }))
            .ui
            .library_tab_icons
    );
    assert!(
        norm(json!({ "ui": { "libraryTabIcons": "yes" } }))
            .ui
            .library_tab_icons
    );
    let patch = parse_settings_patch(&json!({ "ui": { "libraryTabIcons": false } })).unwrap();
    assert_eq!(patch.ui.and_then(|ui| ui.library_tab_icons), Some(false));
    assert!(patch_throws(json!({ "ui": { "libraryTabIcons": 1 } })));
}

#[test]
fn migrates_a_version_1_show_uninstalled_false_to_true_and_keeps_a_version_2_false() {
    let v1 = norm(json!({ "version": 1, "library": { "showUninstalled": false } }));
    assert!(v1.library.show_uninstalled);
    assert_eq!(v1.version, SETTINGS_VERSION);
    let unversioned = norm(json!({ "library": { "showUninstalled": false } }));
    assert!(unversioned.library.show_uninstalled);
    let v2 = norm(json!({ "version": 2, "library": { "showUninstalled": false } }));
    assert!(!v2.library.show_uninstalled);
    let v3 = norm(json!({ "version": 3, "library": { "showUninstalled": false } }));
    assert!(!v3.library.show_uninstalled);
}

#[test]
fn turns_an_older_default_power_profile_of_none_into_auto_dynamic_tdp_with_the_helper_and_keeps_choices(
) {
    let profile = |raw: Value| at(&norm_json(raw), "/performance/defaultProfile");
    assert_eq!(
        profile(json!({ "version": 2, "performance": { "defaultProfile": "none" } })),
        json!("auto")
    );
    assert_eq!(
        profile(json!({ "version": 2, "performance": { "defaultProfile": "silent" } })),
        json!("silent")
    );
    assert_eq!(
        profile(json!({ "version": 3, "performance": { "defaultProfile": "none" } })),
        json!("none")
    );
    // Version 4: "Home button opens the overlay" is switched on once; turned off after that, it stays off.
    assert!(
        norm(json!({ "version": 3, "input": { "homeButtonEnabled": false } }))
            .input
            .home_button_enabled
    );
    assert!(
        !norm(json!({ "version": 4, "input": { "homeButtonEnabled": false } }))
            .input
            .home_button_enabled
    );
    assert_eq!(
        at(&norm_json(json!({ "version": 2 })), "/performance/dynamic"),
        json!({ "targetFps": 60, "minWatts": null, "maxWatts": null })
    );
    let bad = norm(json!({
        "version": 3,
        "performance": { "dynamic": { "targetFps": 1000, "minWatts": null, "maxWatts": null } }
    }));
    assert_eq!(bad.performance.dynamic.target_fps, 60);
    assert!(!patch_throws(json!({
        "performance": {
            "defaultProfile": "dynamic",
            "dynamic": { "targetFps": 45, "minWatts": 8, "maxWatts": null }
        }
    })));
}

/// The three overlay extras of `performance` (toMatchObject's subset).
fn overlay_extras(settings: &Value) -> Value {
    json!({
        "perfOverlay": at(settings, "/performance/perfOverlay"),
        "syncFpsToRefresh": at(settings, "/performance/syncFpsToRefresh"),
        "boostOverrides": at(settings, "/performance/boostOverrides")
    })
}

#[test]
fn defaults_and_validates_the_overlay_extras_performance_overlay_sync_cpu_boost_overrides() {
    let old = norm_json(json!({ "version": 3, "performance": { "defaultProfile": "silent" } }));
    assert_eq!(
        overlay_extras(&old),
        json!({ "perfOverlay": 0, "syncFpsToRefresh": false, "boostOverrides": {} })
    );
    let kept = norm_json(json!({
        "version": 3,
        "performance": { "perfOverlay": 2, "syncFpsToRefresh": true, "boostOverrides": { "balanced": false } }
    }));
    assert_eq!(
        overlay_extras(&kept),
        json!({ "perfOverlay": 2, "syncFpsToRefresh": true, "boostOverrides": { "balanced": false } })
    );
    let bad = norm_json(json!({
        "version": 3,
        "performance": { "perfOverlay": 4, "syncFpsToRefresh": "yes", "boostOverrides": { "custom": true } }
    }));
    assert_eq!(
        overlay_extras(&bad),
        json!({ "perfOverlay": 0, "syncFpsToRefresh": false, "boostOverrides": {} })
    );
    assert!(!patch_throws(json!({
        "performance": { "perfOverlay": 3, "syncFpsToRefresh": true, "boostOverrides": { "silent": true } }
    })));
    for performance in [
        json!({ "perfOverlay": 1.5 }),
        json!({ "perfOverlay": -1 }),
        json!({ "syncFpsToRefresh": null }),
        json!({ "boostOverrides": { "custom": false } }),
        json!({ "boostOverrides": { "balanced": "on" } }),
    ] {
        assert!(
            patch_throws(json!({ "performance": performance })),
            "{performance}"
        );
    }
}

#[test]
fn keeps_free_up_memory_off_unless_it_was_turned_on_with_no_migration() {
    assert!(!default_settings().performance.memory.enabled);
    // A settings.json from before the setting: filled from the defaults.
    let old = norm(json!({ "version": 4, "performance": { "perGame": false } }));
    assert!(!old.performance.memory.enabled);
    assert!(!old.performance.per_game);
    let on = norm(json!({ "performance": { "memory": { "enabled": true } } }));
    assert!(on.performance.memory.enabled);
    for memory in [
        json!({ "enabled": "yes" }),
        json!({ "enabled": true, "aggressive": true }),
        json!(true),
        json!(null),
        json!({}),
    ] {
        assert_eq!(
            at(
                &norm_json(json!({ "performance": { "memory": memory } })),
                "/performance/memory"
            ),
            json!({ "enabled": false }),
            "{memory}"
        );
    }
    assert_eq!(
        patch_json(json!({ "performance": { "memory": { "enabled": true } } })),
        json!({ "performance": { "memory": { "enabled": true } } })
    );
    for memory in [
        json!({ "enabled": 1 }),
        json!({ "enabled": true, "services": "stop" }),
        json!({}),
        json!(null),
        json!(true),
    ] {
        assert!(
            patch_throws(json!({ "performance": { "memory": memory } })),
            "{memory}"
        );
    }
}

#[test]
fn round_trips_valid_settings_untouched() {
    let mut s = default_settings();
    s.library.roms_root = Some("D:\\ROMs".to_string());
    s.library.sources[&SourceId::Xbox].enabled = false;
    s.emulators.overrides.insert(
        "DOLPHIN".to_string(),
        "C:\\Dolphin\\Dolphin.exe".to_string(),
    );
    s.scrapers.art_priority = vec![ScraperId::Igdb, ScraperId::Steam];
    s.ui.recent_count = 8;
    let saved: Value = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    assert_eq!(normalize_settings(&saved), Some(s));
}

// --- SettingsStore ---

#[tokio::test]
async fn repairs_a_hand_edited_settings_json_on_load_instead_of_merging_it_verbatim() {
    let dir = temp_dir();
    let file = dir.path().join("settings.json");
    fs::write(
        &file,
        json!({
            "version": 1,
            "library": { "sources": null, "romsRoot": 5, "showHidden": true },
            "ui": { "recentCount": null }
        })
        .to_string(),
    )
    .unwrap();
    let store = SettingsStore::new(file);
    let loaded = store.load().await.unwrap();
    assert_eq!(loaded.library.sources, default_settings().library.sources);
    assert_eq!(loaded.library.roms_root, None);
    assert!(loaded.library.show_hidden);
    assert_eq!(loaded.ui.recent_count, default_settings().ui.recent_count);
    // Nothing was treated as corrupt: no .bak, the user's valid values survived.
    let names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["settings.json"]);
}

// Port-only: JS ran each update to its end before the next; here they come from several threads.
#[test]
fn updates_made_at_the_same_time_keep_each_others_changes() {
    let dir = temp_dir();
    let store = SettingsStore::new(dir.path().join("settings.json"));
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let store = &store;
            scope.spawn(move || {
                for i in 0..25 {
                    let mut overrides = Map::new();
                    overrides.insert(format!("E{thread}-{i}"), json!("C:\\e.exe"));
                    let patch = json!({ "emulators": { "overrides": overrides } });
                    store.update(parse_settings_patch(&patch).unwrap());
                }
            });
        }
    });
    assert_eq!(store.get().emulators.overrides.len(), 100);
}

// --- ui.libraryTabs ---

fn plain_filters() -> Value {
    json!({
        "platforms": [],
        "stores": [],
        "genres": [],
        "eras": [],
        "tags": [],
        "sizes": [],
        "hltb": [],
        "hidden": false,
        "favorites": false
    })
}

fn tab(id: &str, platforms: Vec<String>) -> Value {
    json!({
        "id": id,
        "filters": spread(&plain_filters(), json!({ "platforms": platforms })),
        "sort": "playable",
        "sortReversed": false
    })
}

/// The ids of the tabs `raw` loads with.
fn tab_ids(raw: Value) -> Vec<String> {
    norm(raw)
        .ui
        .library_tabs
        .expect("tabs")
        .into_iter()
        .map(|tab| tab.id)
        .collect()
}

/// The tabs `raw` loads with, as JSON.
fn loaded_tabs(raw: Value) -> Vec<Value> {
    at(&norm_json(raw), "/ui/libraryTabs")
        .as_array()
        .cloned()
        .expect("tabs")
}

#[test]
fn accepts_a_migrated_other_tab_holding_every_system() {
    let systems: Vec<String> = (0..195).map(|i| format!("system-{i}")).collect();
    assert!(!patch_throws(
        json!({ "ui": { "libraryTabs": [tab("other", systems)] } })
    ));
}

#[test]
fn repairs_the_tabs_one_by_one_when_loading() {
    let raw = with_tabs(json!([
        tab("a", vec![]),
        { "id": "broken" },
        tab("a", vec![]),
        tab("b", vec![])
    ]));
    assert_eq!(tab_ids(raw), vec!["a", "b"]);
}

// --- library.showDuplicates ---

#[test]
fn is_off_by_default_and_for_settings_saved_before_it() {
    assert!(!default_settings().library.show_duplicates);
    let base = defaults_json();
    let mut old_library = base["library"].as_object().cloned().unwrap();
    old_library.shift_remove("showDuplicates");
    assert!(
        !norm(spread(&base, json!({ "library": old_library })))
            .library
            .show_duplicates
    );
    let library = spread(&base["library"], json!({ "showDuplicates": true }));
    assert!(
        norm(spread(&base, json!({ "library": library })))
            .library
            .show_duplicates
    );
}

// --- ui.libraryTabs Nucleus Co-Op filter ---

#[test]
fn turns_the_removed_filter_into_split_screen_and_keeps_the_tab_with_its_other_filters() {
    let coop_tab = |filters: Value| {
        json!({
            "id": "coop-tab",
            "filters": spread(
                &spread(&plain_filters(), json!({ "genres": ["RPG"], "favorites": true })),
                filters
            ),
            "sort": "title-asc",
            "sortReversed": false
        })
    };
    let raw = with_tabs(json!([
        coop_tab(json!({ "coop": true })),
        spread(&coop_tab(json!({ "coop": false })), json!({ "id": "b" }))
    ]));
    let tabs = loaded_tabs(raw);
    let ids: Vec<&str> = tabs.iter().filter_map(|tab| tab["id"].as_str()).collect();
    assert_eq!(ids, vec!["coop-tab", "b"]);
    assert!(!has(&tabs[0], "/filters/coop"));
    assert_eq!(at(&tabs[0], "/filters/genres"), json!(["RPG"]));
    assert_eq!(at(&tabs[0], "/filters/favorites"), json!(true));
    assert_eq!(at(&tabs[0], "/filters/players"), json!(["split-screen"]));
    assert!(!has(&tabs[1], "/filters/coop"));
    assert_eq!(at(&tabs[1], "/filters/players"), json!([]));
}

#[test]
fn adds_split_screen_once_to_the_local_multiplayer_choices_a_tab_already_had() {
    let filters = |players: Value| {
        spread(
            &plain_filters(),
            json!({ "players": players, "coop": true }),
        )
    };
    let raw = with_tabs(json!([
        { "id": "a", "filters": filters(json!(["2"])), "sort": "title-asc", "sortReversed": false },
        { "id": "b", "filters": filters(json!(["split-screen"])), "sort": "title-asc", "sortReversed": false }
    ]));
    let tabs = loaded_tabs(raw);
    assert_eq!(
        at(&tabs[0], "/filters/players"),
        json!(["2", "split-screen"])
    );
    assert_eq!(at(&tabs[1], "/filters/players"), json!(["split-screen"]));
}

#[test]
fn drops_the_removed_co_op_settings() {
    let base = defaults_json();
    let library = spread(
        &base["library"],
        json!({ "coopKeyboardMouse": true, "coopTwoPlayerLayout": "sideBySide" }),
    );
    let loaded = norm_json(spread(&base, json!({ "library": library })));
    assert!(!has(&loaded, "/library/coopKeyboardMouse"));
    assert!(!has(&loaded, "/library/coopTwoPlayerLayout"));
}

// --- ui.libraryTabs old filters ---

#[test]
fn reads_tabs_saved_before_newer_filters_as_off() {
    let old = json!({
        "id": "a",
        "filters": plain_filters(),
        "sort": "playable",
        "sortReversed": false
    });
    let tabs = norm(with_tabs(json!([old]))).ui.library_tabs.expect("tabs");
    let filters = &tabs[0].filters;
    // Saved before the Controls filter: none picked.
    assert!(filters.controls.is_empty());
    assert!(filters.players.is_empty());
    assert!(filters.online.is_empty());
    // Saved before the Recompilations filter too.
    assert!(!filters.recomp);
}

// --- ui.libraryTabs developers and publishers ---

/// The filters a tab with `tab_filters` loads with, as JSON.
fn load_filters(tab_filters: Value) -> Value {
    let tab =
        json!({ "id": "ea", "filters": tab_filters, "sort": "title-asc", "sortReversed": false });
    at(&loaded_tabs(with_tabs(json!([tab])))[0], "/filters")
}

/// A current tab (every filter list it must have, no optional one).
fn current_tab(id: &str) -> Value {
    json!({
        "id": id,
        "filters": {
            "platforms": [],
            "stores": [],
            "genres": [],
            "eras": [],
            "tags": [],
            "sizes": [],
            "hltb": [],
            "controls": [],
            "players": [],
            "online": [],
            "hidden": false,
            "favorites": false,
            "recomp": false
        },
        "sort": "title-asc",
        "sortReversed": false,
        "playableFirst": true
    })
}

/// `{ ...tab, filters: { ...tab.filters, ...filters } }`
fn with_filters(tab: &Value, filters: Value) -> Value {
    spread(tab, json!({ "filters": spread(&tab["filters"], filters) }))
}

fn parse_tab(tab: &Value) -> Value {
    LIBRARY_TAB_DEF_SCHEMA.parse(tab).expect("a valid tab")
}

#[test]
fn has_none_on_tabs_saved_before_them() {
    assert!(!has(&load_filters(plain_filters()), "/developers"));
    assert!(!has(&load_filters(plain_filters()), "/publishers"));
}

#[test]
fn leaves_empty_lists_out_so_a_tab_without_them_is_byte_for_byte_what_an_older_playout_accepts() {
    let old = with_filters(
        &current_tab("ea"),
        json!({ "platforms": ["steam"], "tags": ["rpg"] }),
    );
    // Filters > Controls > Touch is a choice like the others: a tab with it loads with it.
    let touch = with_filters(&old, json!({ "controls": ["touch"] }));
    assert_eq!(
        at(&parse_tab(&touch), "/filters/controls"),
        json!(["touch"])
    );
    // As saved by 0.9.41 (no developer / publisher keys): the same JSON back.
    assert_eq!(parse_tab(&old).to_string(), old.to_string());
    // Empty lists (a renderer or peer that wrote them) are dropped.
    let empty = with_filters(&old, json!({ "developers": [], "publishers": [] }));
    assert_eq!(parse_tab(&empty).to_string(), old.to_string());
    // A tab with a developer / publisher filter keeps its lists.
    let with_creators = with_filters(
        &old,
        json!({ "developers": ["Atlus"], "publishers": ["Sega"] }),
    );
    assert_eq!(parse_tab(&with_creators), with_creators);
}

#[test]
fn turns_the_one_developer_publisher_name_of_a_tab_saved_before_0_9_42_into_a_list_of_one() {
    let loaded = load_filters(spread(
        &plain_filters(),
        json!({ "developer": "EA Redwood Shores", "publisher": "Electronic Arts" }),
    ));
    assert_eq!(at(&loaded, "/developers"), json!(["EA Redwood Shores"]));
    assert_eq!(at(&loaded, "/publishers"), json!(["Electronic Arts"]));
    assert!(!has(&loaded, "/developer"));
    assert!(!has(&loaded, "/publisher"));
    // An empty old name (the button turned off) is none.
    let none = load_filters(spread(
        &plain_filters(),
        json!({ "developer": "", "publisher": "" }),
    ));
    assert!(!has(&none, "/developers"));
    assert!(!has(&none, "/publishers"));
    assert!(!has(&none, "/developer"));
}

#[test]
fn keeps_the_lists_and_accepts_a_patch_with_them() {
    let loaded = load_filters(spread(
        &plain_filters(),
        json!({ "developers": ["Atlus", "Sega"], "publishers": ["Sega"] }),
    ));
    assert_eq!(at(&loaded, "/developers"), json!(["Atlus", "Sega"]));
    assert_eq!(at(&loaded, "/publishers"), json!(["Sega"]));
    let tab = json!({
        "id": "a",
        "filters": spread(&plain_filters(), json!({ "developers": ["Atlus"], "publishers": [] })),
        "sort": "title-asc",
        "sortReversed": false
    });
    assert!(!patch_throws(json!({ "ui": { "libraryTabs": [tab] } })));
    // An old peer's tab (the Library tabs sync) with the single name is still read.
    let old = spread(
        &tab,
        json!({ "filters": spread(&plain_filters(), json!({ "developer": "Atlus" })) }),
    );
    assert!(!patch_throws(json!({ "ui": { "libraryTabs": [old] } })));
    let bad = spread(
        &tab,
        json!({ "filters": spread(&plain_filters(), json!({ "developers": [""] })) }),
    );
    assert!(patch_throws(json!({ "ui": { "libraryTabs": [bad] } })));
}

// --- ui.libraryTabs playable first ---

/// The tab `tab` loads as, as JSON.
fn load_tab(tab: Value) -> Value {
    loaded_tabs(with_tabs(json!([tab])))[0].clone()
}

/// `sort`, `sortReversed` and `playableFirst` of a loaded tab.
fn order_of(tab: &Value) -> (Value, Value, Value) {
    (
        at(tab, "/sort"),
        at(tab, "/sortReversed"),
        at(tab, "/playableFirst"),
    )
}

#[test]
fn turns_the_removed_playable_first_sort_into_recently_played_with_playable_first_on() {
    let recent = (json!("recent"), json!(false), json!(true));
    assert_eq!(
        order_of(&load_tab(
            json!({ "id": "a", "filters": plain_filters(), "sort": "playable", "sortReversed": false })
        )),
        recent
    );
    // reversed Playable First (not-installed first) has no match: it loads unreversed
    assert_eq!(
        order_of(&load_tab(
            json!({ "id": "a", "filters": plain_filters(), "sort": "playable", "sortReversed": true })
        )),
        recent
    );
}

#[test]
fn has_playable_first_on_for_tabs_saved_before_it_and_keeps_a_saved_choice_and_sort() {
    assert_eq!(
        order_of(&load_tab(
            json!({ "id": "a", "filters": plain_filters(), "sort": "size", "sortReversed": true })
        )),
        (json!("size"), json!(true), json!(true))
    );
    let kept = load_tab(json!({
        "id": "a", "filters": plain_filters(), "sort": "title-asc", "sortReversed": false,
        "playableFirst": false
    }));
    assert_eq!(at(&kept, "/sort"), json!("title-asc"));
    assert_eq!(at(&kept, "/playableFirst"), json!(false));
}

#[test]
fn accepts_a_patch_with_the_button_and_still_refuses_an_unknown_sort() {
    let tab = json!({
        "id": "a", "filters": plain_filters(), "sort": "release", "sortReversed": false,
        "playableFirst": false
    });
    assert!(!patch_throws(json!({ "ui": { "libraryTabs": [tab] } })));
    // The Active Players, Reviews, Difficulty and H.L.T.B. sorts.
    for sort in ["players", "reviews", "difficulty", "hltb"] {
        let sorted = spread(&tab, json!({ "sort": sort, "sortReversed": true }));
        assert!(
            !patch_throws(json!({ "ui": { "libraryTabs": [sorted] } })),
            "{sort}"
        );
        let loaded = load_tab(
            json!({ "id": "a", "filters": plain_filters(), "sort": sort, "sortReversed": true }),
        );
        assert_eq!(at(&loaded, "/sort"), json!(sort));
        assert_eq!(at(&loaded, "/sortReversed"), json!(true));
    }
    let unknown = spread(&tab, json!({ "sort": "nope" }));
    assert!(patch_throws(json!({ "ui": { "libraryTabs": [unknown] } })));
}

// --- streaming hosting and login sharing defaults ---

fn before() -> Value {
    json!({
        "hostEnabled": false,
        "hostPort": 47900,
        "showHostGames": true,
        "resolution": "auto",
        "fps": 60,
        "bitrateKbps": 0,
        "syncEmulation": true
    })
}

#[test]
fn hosts_and_shares_logins_by_default_on_a_new_install() {
    assert!(default_settings().streaming.host_enabled);
    assert!(default_settings().streaming.share_logins);
}

#[test]
fn keeps_hosting_off_for_an_existing_file_that_never_chose_it_or_holds_a_malformed_value() {
    // An existing settings.json (anything normalize_settings reads) is not a new install.
    let empty = norm(json!({}));
    assert!(!empty.streaming.host_enabled);
    assert!(empty.streaming.share_logins);
    let mut without_host = before().as_object().cloned().unwrap();
    without_host.shift_remove("hostEnabled");
    assert!(
        !norm(json!({ "streaming": without_host }))
            .streaming
            .host_enabled
    );
    assert!(!norm(json!({ "streaming": "x" })).streaming.host_enabled);
    for bad in [json!("yes"), json!(1), json!(null)] {
        assert!(
            !norm(json!({ "streaming": spread(&before(), json!({ "hostEnabled": bad })) }))
                .streaming
                .host_enabled
        );
    }
}

#[test]
fn keeps_hosting_off_for_settings_saved_with_it_off_and_fills_in_share_my_logins() {
    let loaded = norm_json(json!({ "streaming": before() }));
    let streaming = at(&loaded, "/streaming");
    assert_eq!(streaming["hostEnabled"], json!(false));
    assert_eq!(streaming["shareLogins"], json!(true));
    assert_eq!(
        streaming,
        spread(
            &before(),
            json!({
                "shareLogins": true,
                "syncLibraryTabs": true,
                "syncFavorites": true,
                "syncPlaytime": true
            })
        )
    );
    assert!(
        norm(json!({ "streaming": spread(&before(), json!({ "hostEnabled": true })) }))
            .streaming
            .host_enabled
    );
}

#[test]
fn keeps_share_my_logins_off_once_switched_off_and_repairs_a_malformed_one() {
    assert!(
        !norm(json!({ "streaming": spread(&before(), json!({ "shareLogins": false })) }))
            .streaming
            .share_logins
    );
    assert!(
        norm(json!({ "streaming": spread(&before(), json!({ "shareLogins": "no" })) }))
            .streaming
            .share_logins
    );
    assert_eq!(
        patch_json(json!({ "streaming": { "shareLogins": false } })),
        json!({ "streaming": { "shareLogins": false } })
    );
    assert!(patch_throws(
        json!({ "streaming": { "shareLogins": "yes" } })
    ));
}

#[test]
fn syncs_the_library_tabs_by_default_older_files_too_and_keeps_the_switch_off_once_off() {
    assert!(default_settings().streaming.sync_library_tabs);
    assert!(
        norm(json!({ "streaming": before() }))
            .streaming
            .sync_library_tabs
    );
    assert!(
        !norm(json!({ "streaming": spread(&before(), json!({ "syncLibraryTabs": false })) }))
            .streaming
            .sync_library_tabs
    );
    assert_eq!(
        patch_json(json!({ "streaming": { "syncLibraryTabs": false } })),
        json!({ "streaming": { "syncLibraryTabs": false } })
    );
    assert!(patch_throws(
        json!({ "streaming": { "syncLibraryTabs": 1 } })
    ));
}

#[test]
fn syncs_the_favourites_by_default_older_files_too_and_keeps_the_switch_off_once_off() {
    assert!(default_settings().streaming.sync_favorites);
    assert!(
        norm(json!({ "streaming": before() }))
            .streaming
            .sync_favorites
    );
    assert!(
        !norm(json!({ "streaming": spread(&before(), json!({ "syncFavorites": false })) }))
            .streaming
            .sync_favorites
    );
    assert_eq!(
        patch_json(json!({ "streaming": { "syncFavorites": false } })),
        json!({ "streaming": { "syncFavorites": false } })
    );
    assert!(patch_throws(
        json!({ "streaming": { "syncFavorites": "no" } })
    ));
}

#[test]
fn syncs_the_play_time_by_default_older_files_too_and_keeps_the_switch_off_once_off() {
    assert!(default_settings().streaming.sync_playtime);
    assert!(
        norm(json!({ "streaming": before() }))
            .streaming
            .sync_playtime
    );
    assert!(
        !norm(json!({ "streaming": spread(&before(), json!({ "syncPlaytime": false })) }))
            .streaming
            .sync_playtime
    );
    assert_eq!(
        patch_json(json!({ "streaming": { "syncPlaytime": false } })),
        json!({ "streaming": { "syncPlaytime": false } })
    );
    assert!(patch_throws(
        json!({ "streaming": { "syncPlaytime": "no" } })
    ));
}

// --- ui.libraryTabs difficulty ---

#[test]
fn accepts_a_tab_with_filters_difficulty_levels() {
    let tab = with_filters(
        &current_tab("hard"),
        json!({ "difficulty": ["hard", "impossible"] }),
    );
    assert_eq!(parse_tab(&tab), tab);
    assert_eq!(
        at(&load_tab(tab), "/filters/difficulty"),
        json!(["hard", "impossible"])
    );
}

#[test]
fn reads_tabs_saved_before_it_as_none_and_leaves_an_empty_list_out() {
    let old = current_tab("hard");
    assert!(!has(&parse_tab(&old), "/filters/difficulty"));
    let empty = with_filters(&old, json!({ "difficulty": [] }));
    // The same JSON as a tab without it: what an older PlayOut syncing tabs accepts.
    assert_eq!(parse_tab(&empty).to_string(), old.to_string());
}

#[test]
fn refuses_a_list_that_is_not_one_of_names() {
    let old = current_tab("hard");
    assert!(
        !LIBRARY_TAB_DEF_SCHEMA
            .safe_parse(&with_filters(&old, json!({ "difficulty": "hard" })))
            .success
    );
    assert!(
        !LIBRARY_TAB_DEF_SCHEMA
            .safe_parse(&with_filters(&old, json!({ "difficulty": [""] })))
            .success
    );
}

// --- ui.libraryTabs reviews ---

#[test]
fn accepts_a_tab_with_filters_reviews_bands_beside_difficulty() {
    let tab = with_filters(
        &current_tab("loved"),
        json!({ "difficulty": ["hard"], "reviews": ["r95", "r90"] }),
    );
    assert_eq!(parse_tab(&tab), tab);
    assert_eq!(
        at(&load_tab(tab), "/filters/reviews"),
        json!(["r95", "r90"])
    );
}

#[test]
fn reads_tabs_saved_before_reviews_as_none_and_leaves_an_empty_list_out() {
    let old = current_tab("loved");
    assert!(!has(&parse_tab(&old), "/filters/reviews"));
    let empty = with_filters(&old, json!({ "reviews": [] }));
    assert_eq!(parse_tab(&empty).to_string(), old.to_string());
}

#[test]
fn refuses_a_reviews_list_that_is_not_one_of_names() {
    let old = current_tab("loved");
    assert!(
        !LIBRARY_TAB_DEF_SCHEMA
            .safe_parse(&with_filters(&old, json!({ "reviews": "r95" })))
            .success
    );
}

// --- library.customFilters ---

fn filter() -> Value {
    json!({ "id": "cf1", "name": "Hard", "icon": "skull", "gameIds": ["steam:1", "rom:snes:abc"] })
}

/// `library.customFilters` as `raw` loads with it, as JSON.
fn loaded_filters(raw: Value) -> Value {
    at(&norm_json(raw), "/library/customFilters")
}

#[test]
fn defaults_to_none_and_loads_and_patches_filters() {
    assert!(default_settings().library.custom_filters.is_empty());
    assert_eq!(loaded_filters(json!({ "library": {} })), json!([]));
    assert_eq!(
        loaded_filters(json!({ "library": { "customFilters": [filter()] } })),
        json!([filter()])
    );
    assert_eq!(
        patch_json(json!({ "library": { "customFilters": [filter()] } })),
        json!({ "library": { "customFilters": [filter()] } })
    );
}

#[test]
fn trims_a_name_gives_an_unknown_icon_the_default_one_and_keeps_each_game_once() {
    let patch = patch_json(json!({
        "library": {
            "customFilters": [spread(
                &filter(),
                json!({ "name": "  Hard ", "icon": "nope", "gameIds": ["a", "a"] })
            )]
        }
    }));
    assert_eq!(
        at(&patch, "/library/customFilters"),
        json!([{ "id": "cf1", "name": "Hard", "icon": "star", "gameIds": ["a"] }])
    );
}

#[test]
fn refuses_a_patch_past_the_limits_or_with_repeated_ids_or_names() {
    let many_games: Vec<String> = (0..10_001).map(|i| format!("g{i}")).collect();
    let many_filters: Vec<Value> = (0..101)
        .map(|i| {
            spread(
                &filter(),
                json!({ "id": format!("f{i}"), "name": format!("F{i}") }),
            )
        })
        .collect();
    let bad = vec![
        json!([spread(&filter(), json!({ "name": "" }))]),
        json!([spread(&filter(), json!({ "name": "x".repeat(41) }))]),
        json!([spread(&filter(), json!({ "gameIds": many_games }))]),
        json!(many_filters),
        json!([filter(), spread(&filter(), json!({ "name": "Other" }))]),
        json!([
            filter(),
            spread(&filter(), json!({ "id": "cf2", "name": "HARD" }))
        ]),
        json!([spread(&filter(), json!({ "extra": true }))]),
    ];
    for (index, custom_filters) in bad.into_iter().enumerate() {
        assert!(
            !SETTINGS_PATCH_SCHEMA
                .safe_parse(&json!({ "library": { "customFilters": custom_filters } }))
                .success,
            "case {index}"
        );
    }
}

#[test]
fn removes_repeated_game_ids_before_checking_the_limit_as_the_loader_does() {
    let mut ids: Vec<String> = (0..10_000).map(|i| format!("g{i}")).collect();
    ids.push("g0".to_string());
    let raw =
        json!({ "library": { "customFilters": [spread(&filter(), json!({ "gameIds": ids }))] } });
    let patch = SETTINGS_PATCH_SCHEMA.safe_parse(&raw);
    assert!(patch.success);
    let data = patch.data.expect("parsed");
    assert_eq!(
        at(&data, "/library/customFilters/0/gameIds")
            .as_array()
            .map(Vec::len),
        Some(10_000)
    );
    let loaded = norm(raw);
    assert_eq!(loaded.library.custom_filters[0].game_ids.len(), 10_000);
}

#[test]
fn keeps_the_keys_games_are_found_again_by_only_for_the_filters_own_games() {
    let game_keys = json!({ "steam:1": "manual|pc|x", "gone": "manual|pc|y" });
    let raw = json!({
        "library": { "customFilters": [spread(&filter(), json!({ "gameKeys": game_keys }))] }
    });
    let kept = json!({ "steam:1": "manual|pc|x" });
    assert_eq!(
        at(
            &patch_json(raw.clone()),
            "/library/customFilters/0/gameKeys"
        ),
        kept
    );
    assert_eq!(at(&loaded_filters(raw), "/0/gameKeys"), kept);
    assert!(
        !SETTINGS_PATCH_SCHEMA
            .safe_parse(&json!({
                "library": {
                    "customFilters": [spread(
                        &filter(),
                        json!({ "gameKeys": { "steam:1": "k".repeat(2001) } })
                    )]
                }
            }))
            .success
    );
}

#[test]
fn repairs_a_saved_list_entry_by_entry_one_bad_filter_does_not_cost_the_others() {
    let loaded = loaded_filters(json!({
        "library": {
            "customFilters": [filter(), { "id": "", "name": "x" }, spread(&filter(), json!({ "id": "cf2" }))]
        }
    }));
    assert_eq!(
        loaded,
        json!([
            filter(),
            spread(&filter(), json!({ "id": "cf2", "name": "Hard 2" }))
        ])
    );
}

#[test]
fn a_tab_keeps_its_filters_custom_picks_and_an_empty_list_is_left_out() {
    let tab = current_tab("mine");
    let picked = with_filters(&tab, json!({ "custom": ["cf1"] }));
    assert_eq!(parse_tab(&picked), picked);
    let empty = with_filters(&tab, json!({ "custom": [] }));
    assert_eq!(parse_tab(&empty).to_string(), tab.to_string());
}
