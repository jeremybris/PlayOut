use serde_json::{json, Value};

use crate::launch_options::{
    chosen_option, game_with_option, is_empty_launch_state, is_inside_dir, join_args,
    needs_chooser, play_choices, remembered_run, resolve_launch_options, steam_dialog_uri,
    tokenize_args, ChosenOptionError, ChosenOptionOptions, LaunchContext, ResolvedLaunchOption,
    DEFAULT_OPTION_ID,
};
use crate::types::{
    Game, GameLaunchUserData, LaunchOption, LaunchOptionSource, LaunchSpec, TrackingSpec,
};

const DIR: &str = "C:\\Games\\Fallout New Vegas";

fn option(value: Value) -> LaunchOption {
    serde_json::from_value(value).expect("a launch option")
}

fn game_only() -> LaunchOption {
    option(json!({
        "id": "gog:aaaaaaaaaa",
        "name": "Fallout: New Vegas (game only)",
        "spec": { "kind": "exec", "file": format!("{DIR}\\FalloutNV.exe"), "args": [], "cwd": DIR },
        "isPlay": true,
        "source": "store",
        "exePath": format!("{DIR}\\FalloutNV.exe")
    }))
}

fn geck() -> LaunchOption {
    option(json!({
        "id": "gog:bbbbbbbbbb",
        "name": "G.E.C.K.",
        "spec": { "kind": "exec", "file": format!("{DIR}\\GECK.exe"), "args": ["-editor"], "cwd": DIR },
        "isPlay": false,
        "source": "store"
    }))
}

fn scan() -> LaunchOption {
    option(json!({
        "id": "scan:cccccccccc",
        "name": "Config",
        "spec": { "kind": "exec", "file": format!("{DIR}\\Config.exe"), "args": [], "cwd": DIR },
        "isPlay": true,
        "source": "scan",
        "suggested": true
    }))
}

fn user() -> LaunchOption {
    option(json!({
        "id": "user:0123abcd-0000-4000-8000-000000000000",
        "name": "Mod Organizer",
        "spec": { "kind": "exec", "file": "D:\\Tools\\MO2\\ModOrganizer.exe", "args": ["-p", "NV"] },
        "isPlay": true,
        "source": "user"
    }))
}

const GAME_ONLY_ID: &str = "gog:aaaaaaaaaa";
const GECK_ID: &str = "gog:bbbbbbbbbb";
const SCAN_ID: &str = "scan:cccccccccc";
const USER_ID: &str = "user:0123abcd-0000-4000-8000-000000000000";

fn as_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("JSON")
}

/// The TS `game(overrides)`: Fallout: New Vegas on GOG with `overrides` laid over it (a `null` takes the field out).
fn game(overrides: Value) -> Game {
    let mut base = json!({
        "id": "gog:1454587428",
        "source": "gog",
        "externalId": "1454587428",
        "platformId": "gog",
        "title": "Fallout: New Vegas",
        "sortTitle": "fallout: new vegas",
        "installed": true,
        "installDir": DIR,
        "exePath": format!("{DIR}\\FalloutNVLauncher.exe"),
        "launch": { "kind": "exec", "file": format!("{DIR}\\FalloutNVLauncher.exe"), "args": [], "cwd": DIR },
        "tracking": { "mode": "installDir", "installDir": DIR },
        "launchOptions": [as_json(&game_only()), as_json(&geck()), as_json(&scan())],
        "launchName": "Fallout: New Vegas",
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
    if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            if value.is_null() {
                base.shift_remove(key);
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    }
    serde_json::from_value(base).expect("a game")
}

fn ids(options: &[ResolvedLaunchOption]) -> Vec<&str> {
    options.iter().map(|o| o.id.as_str()).collect()
}

fn find<'a>(options: &'a [ResolvedLaunchOption], id: &str) -> &'a ResolvedLaunchOption {
    options
        .iter()
        .find(|o| o.id == id)
        .expect("the option is listed")
}

fn ask(id: &str) -> ChosenOptionOptions {
    ChosenOptionOptions {
        launch_option_id: Some(id.to_string()),
    }
}

fn no_id() -> ChosenOptionOptions {
    ChosenOptionOptions::default()
}

const NOT_STREAMED: LaunchContext = LaunchContext { streamed: false };
const STREAMED: LaunchContext = LaunchContext { streamed: true };

// resolveLaunchOptions

#[test]
fn lists_the_default_the_store_and_folder_entries_then_the_user_s_with_names_and_flags() {
    let all = resolve_launch_options(&game(
        json!({ "user": { "launch": { "added": [as_json(&user())] } } }),
    ));
    assert_eq!(
        ids(&all),
        [DEFAULT_OPTION_ID, GAME_ONLY_ID, GECK_ID, SCAN_ID, USER_ID]
    );
    assert_eq!(all[0].name.as_deref(), Some("Fallout: New Vegas"));
    assert!(all[0].is_play);
    assert!(all[0].offered);
    let geck = find(&all, GECK_ID);
    assert!(!geck.is_play);
    assert!(!geck.offered);
    // A folder suggestion is listed but not offered at Play until the user turns it on.
    let scan = find(&all, SCAN_ID);
    assert!(scan.suggested);
    assert!(!scan.offered);
    let user = find(&all, USER_ID);
    assert_eq!(user.source, LaunchOptionSource::User);
    assert!(user.offered);
}

#[test]
fn applies_renames_hiding_store_scan_only_offered_suggestions_and_the_user_order() {
    let all = resolve_launch_options(&game(json!({
        "user": {
            "launch": {
                "added": [as_json(&user())],
                "names": { "default": "Launcher", GAME_ONLY_ID: "Game" },
                "hidden": [GAME_ONLY_ID, DEFAULT_OPTION_ID, USER_ID],
                "offered": [SCAN_ID],
                "order": [SCAN_ID, "gog:0000000000", DEFAULT_OPTION_ID]
            }
        }
    })));
    assert_eq!(
        ids(&all),
        [SCAN_ID, DEFAULT_OPTION_ID, GAME_ONLY_ID, GECK_ID, USER_ID]
    );
    let default = find(&all, DEFAULT_OPTION_ID);
    assert_eq!(default.name.as_deref(), Some("Launcher"));
    assert!(!default.hidden);
    let game_only = find(&all, GAME_ONLY_ID);
    assert_eq!(game_only.name.as_deref(), Some("Game"));
    assert!(game_only.hidden);
    assert!(!game_only.offered);
    let user = find(&all, USER_ID);
    assert!(!user.hidden);
    assert!(user.offered);
    assert!(find(&all, SCAN_ID).offered);
}

#[test]
fn gives_emulator_games_only_their_default_entry() {
    let rom = game(json!({
        "source": "rom",
        "launch": { "kind": "emulator", "systemId": "snes", "romPath": "C:\\roms\\a.sfc" }
    }));
    assert_eq!(ids(&resolve_launch_options(&rom)), [DEFAULT_OPTION_ID]);
}

// needsChooser

#[test]
fn asks_for_two_or_more_play_choices_without_a_remembered_one() {
    assert_eq!(
        ids(&play_choices(&game(json!({})))),
        [DEFAULT_OPTION_ID, GAME_ONLY_ID]
    );
    assert!(needs_chooser(&game(json!({}))));
}

#[test]
fn does_not_ask_with_a_valid_remembered_choice_asks_again_when_it_is_stale_or_always_ask_is_on() {
    assert!(!needs_chooser(&game(
        json!({ "user": { "launch": { "defaultId": GAME_ONLY_ID } } })
    )));
    assert!(needs_chooser(&game(
        json!({ "user": { "launch": { "defaultId": "gog:0000000000" } } })
    )));
    assert!(needs_chooser(&game(
        json!({ "user": { "launch": { "defaultId": GAME_ONLY_ID, "alwaysAsk": true } } })
    )));
    // A hidden option is no choice any more.
    assert!(!needs_chooser(&game(json!({
        "user": { "launch": { "defaultId": GAME_ONLY_ID, "hidden": [GAME_ONLY_ID] } }
    }))));
}

#[test]
fn never_asks_for_a_host_game_an_uninstalled_one_an_emulator_game_a_recompilation_or_one_choice() {
    assert!(!needs_chooser(&game(json!({
        "remote": {
            "hostId": "h",
            "hostName": "H",
            "hostGameId": "x",
            "streamable": true,
            "downloadable": false
        }
    }))));
    assert!(!needs_chooser(&game(json!({ "installed": false }))));
    assert!(!needs_chooser(&game(json!({
        "launch": { "kind": "emulator", "systemId": "snes", "romPath": "C:\\roms\\a.sfc" }
    }))));
    assert!(!needs_chooser(&game(json!({
        "source": "rom",
        "metadata": {
            "recomp": {
                "titleKey": "snes:x",
                "count": 1,
                "installed": ["r1"],
                "preferred": "r1",
                "updatedAt": "2026-01-01T00:00:00.000Z"
            }
        }
    }))));
    assert!(!needs_chooser(&game(
        json!({ "launchOptions": [as_json(&geck()), as_json(&scan())] })
    )));
}

// chosenOption

#[test]
fn takes_the_option_asked_for_even_a_hidden_one_or_a_tool_and_refuses_an_unknown_id() {
    let g = game(json!({ "user": { "launch": { "hidden": [GAME_ONLY_ID] } } }));
    assert_eq!(
        chosen_option(&g, &ask(GAME_ONLY_ID))
            .map(|o| o.id)
            .as_deref(),
        Ok(GAME_ONLY_ID)
    );
    let geck = chosen_option(&g, &ask(GECK_ID)).expect("the tool");
    assert_eq!(geck.id, GECK_ID);
    assert!(!geck.is_play);
    assert_eq!(
        chosen_option(&g, &ask("user:ffffffff")),
        Err(ChosenOptionError::Gone)
    );
    assert_eq!(ChosenOptionError::Gone.as_str(), "gone");
}

#[test]
fn without_an_id_the_remembered_choice_always_ask_too_a_stream_never_asks_else_the_default() {
    assert_eq!(
        chosen_option(&game(json!({})), &no_id())
            .map(|o| o.id)
            .as_deref(),
        Ok(DEFAULT_OPTION_ID)
    );
    assert_eq!(
        chosen_option(
            &game(
                json!({ "user": { "launch": { "defaultId": GAME_ONLY_ID, "alwaysAsk": true } } })
            ),
            &no_id()
        )
        .map(|o| o.id)
        .as_deref(),
        Ok(GAME_ONLY_ID)
    );
    assert_eq!(
        chosen_option(
            &game(json!({ "user": { "launch": { "defaultId": "gog:0000000000" } } })),
            &no_id()
        )
        .map(|o| o.id)
        .as_deref(),
        Ok(DEFAULT_OPTION_ID)
    );
}

// chosenOption without an id and a user order

#[test]
fn falls_back_to_the_default_entry_never_to_a_tool_hidden_entry_or_unoffered_suggestion_moved_first(
) {
    for first in [GECK_ID, SCAN_ID, GAME_ONLY_ID] {
        let g = game(json!({
            "user": {
                "launch": {
                    "order": [first, DEFAULT_OPTION_ID, GAME_ONLY_ID, GECK_ID, SCAN_ID],
                    "hidden": [GAME_ONLY_ID],
                    "alwaysAsk": true
                }
            }
        }));
        let chosen = chosen_option(&g, &no_id()).expect("an option");
        assert_eq!(chosen.id, DEFAULT_OPTION_ID);
        assert!(chosen.is_play);
    }
}

// rememberedRun

#[test]
fn is_the_game_itself_with_no_remembered_choice_else_the_game_with_that_option() {
    assert_eq!(
        remembered_run(&game(json!({}))).option_id,
        DEFAULT_OPTION_ID
    );
    assert_eq!(
        remembered_run(&game(json!({}))).run.exe_path,
        Some(format!("{DIR}\\FalloutNVLauncher.exe"))
    );
    let picked = remembered_run(&game(
        json!({ "user": { "launch": { "defaultId": GAME_ONLY_ID } } }),
    ));
    assert_eq!(picked.option_id, GAME_ONLY_ID);
    assert_eq!(picked.run.exe_path, Some(format!("{DIR}\\FalloutNV.exe")));
    assert_eq!(picked.run.launch, game_only().spec);
}

// gameWithOption

fn pick(g: &Game, id: &str) -> ResolvedLaunchOption {
    chosen_option(g, &ask(id)).expect("gone")
}

#[test]
fn keeps_the_game_for_the_default_entry_its_extra_args_too() {
    let g = game(json!({ "user": { "extraArgs": "-windowed" } }));
    assert_eq!(
        game_with_option(&g, &pick(&g, DEFAULT_OPTION_ID), NOT_STREAMED),
        g
    );
}

#[test]
fn starts_an_option_with_its_own_arguments_exe_and_the_game_tracking_inside_the_folder() {
    let g = game(json!({
        "user": { "extraArgs": "-windowed", "launch": { "args": { GAME_ONLY_ID: "-nolauncher" } } }
    }));
    let run = game_with_option(&g, &pick(&g, GAME_ONLY_ID), NOT_STREAMED);
    assert_eq!(run.launch, game_only().spec);
    assert_eq!(run.user.extra_args.as_deref(), Some("-nolauncher"));
    let file = match game_only().spec {
        LaunchSpec::Exec { file, .. } => file,
        _ => String::new(),
    };
    assert_eq!(run.exe_path, Some(file));
    assert_eq!(run.tracking, g.tracking);
    let geck = game_with_option(&g, &pick(&g, GECK_ID), NOT_STREAMED);
    assert_eq!(geck.user.extra_args, None);
}

#[test]
fn tracks_a_program_outside_the_install_folder_by_its_own_process_user_args_stay_in_its_spec() {
    let g = game(json!({
        "user": {
            "extraArgs": "-x",
            "launch": { "added": [as_json(&user())], "args": { USER_ID: "-ignored" } }
        }
    }));
    let run = game_with_option(&g, &pick(&g, USER_ID), NOT_STREAMED);
    assert_eq!(run.tracking, TrackingSpec::Spawned);
    assert_eq!(run.user.extra_args, None);
    assert_eq!(run.launch, user().spec);
}

#[test]
fn keeps_uwp_tracking_for_another_app_of_the_same_package() {
    let pfn = "Microsoft.Chelan_8wekyb3d8bbwe";
    let g = game(json!({
        "source": "xbox",
        "launch": { "kind": "uwp", "aumid": format!("{pfn}!Game") },
        "tracking": { "mode": "uwp", "packageFamilyName": pfn },
        "launchOptions": [
            {
                "id": "xbox:NoAntiCheat",
                "name": "No AC",
                "spec": { "kind": "uwp", "aumid": format!("{pfn}!NoAntiCheat") },
                "isPlay": true,
                "source": "store",
                "exePath": "C:\\XboxGames\\Halo\\Content\\MCC\\MCC-Win64-Shipping.exe"
            }
        ]
    }));
    let run = game_with_option(&g, &pick(&g, "xbox:NoAntiCheat"), NOT_STREAMED);
    assert_eq!(run.tracking, g.tracking);
    assert_eq!(
        run.exe_path.as_deref(),
        Some("C:\\XboxGames\\Halo\\Content\\MCC\\MCC-Win64-Shipping.exe")
    );
}

#[test]
fn steam_s_launch_menu_only_for_steam_games_with_the_toggle_never_in_a_stream() {
    let steam = game(json!({
        "id": "steam:976730",
        "source": "steam",
        "launch": { "kind": "uri", "uri": "steam://rungameid/976730" },
        "launchOptions": null,
        "user": { "launch": { "steamDialog": true } }
    }));
    let def = pick(&steam, DEFAULT_OPTION_ID);
    assert_eq!(
        game_with_option(&steam, &def, NOT_STREAMED).launch,
        LaunchSpec::Uri {
            uri: "steam://launch/976730/Dialog".to_string()
        }
    );
    assert_eq!(
        game_with_option(&steam, &def, STREAMED).launch,
        steam.launch
    );
    let mut off = steam.clone();
    off.user = Default::default();
    assert_eq!(
        game_with_option(&off, &pick(&off, DEFAULT_OPTION_ID), NOT_STREAMED).launch,
        steam.launch
    );
    let epic = game(json!({
        "source": "epic",
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "user": { "launch": { "steamDialog": true } }
    }));
    assert_eq!(steam_dialog_uri(&epic, NOT_STREAMED), None);
}

// helpers

#[test]
fn tokenizes_and_joins_arguments() {
    assert_eq!(tokenize_args("-a \"b c\" \\\"q"), ["-a", "b c", "\"q"]);
    let args = ["-p".to_string(), "My Profile".to_string(), String::new()];
    assert_eq!(tokenize_args(&join_args(&args)), args);
}

#[test]
fn compares_paths_case_insensitively_on_windows() {
    assert!(is_inside_dir("C:\\Games\\X", "c:/games/x/bin/a.exe"));
    assert!(!is_inside_dir("C:\\Games\\X", "C:\\Games\\XY\\a.exe"));
    assert!(is_inside_dir("/home/u/games/x", "/home/u/games/x/run.sh"));
}

#[test]
fn knows_an_empty_launch_state() {
    let state = |value: Value| -> GameLaunchUserData {
        serde_json::from_value(value).expect("a launch state")
    };
    assert!(is_empty_launch_state(&state(json!({}))));
    assert!(is_empty_launch_state(&state(
        json!({ "added": [], "names": {} })
    )));
    assert!(!is_empty_launch_state(&state(
        json!({ "steamDialog": true })
    )));
}
