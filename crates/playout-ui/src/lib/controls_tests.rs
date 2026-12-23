//! The port of controls.test.ts.

use playout_shared::metadata_edit::{
    apply_edit_to_metadata, controls_from_picks, ControlsPick, MetadataEdit,
};
use playout_shared::types::{Game, GameMetadata};
use serde_json::{json, Value};

use super::controls::{
    controls_filter_ids, controls_filter_label, game_controls, library_controls_filters,
    ControlsKind, CONTROLS_FILTERS,
};
use crate::testing::ui_test;

use ControlsPick::{Full, Keyboard, Lightgun, Partial, Touch, Vr};

fn game(source: &str, launch: Value, metadata: GameMetadata) -> Game {
    let mut game: Game = serde_json::from_value(json!({
        "id": "x",
        "source": source,
        "externalId": "x",
        "platformId": "x",
        "title": "x",
        "sortTitle": "x",
        "installed": true,
        "launch": launch,
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a game");
    game.metadata = metadata;
    game
}

fn pc_game(metadata: GameMetadata) -> Game {
    game("steam", json!({ "kind": "uri", "uri": "" }), metadata)
}

/// A PC game with no Steam controls record.
fn pc() -> Game {
    pc_game(GameMetadata::default())
}

/// A PC game with Steam's controls (`controller` and `vr` null unless given).
fn pc_with(controls: Value) -> Game {
    let mut all = json!({ "controller": null, "vr": null });
    if let (Some(all), Value::Object(controls)) = (all.as_object_mut(), controls) {
        all.extend(controls);
    }
    let metadata = json!({ "steamTags": { "tags": [], "controls": all } });
    pc_game(serde_json::from_value(metadata).expect("metadata"))
}

fn picked_metadata(picks: &[ControlsPick]) -> GameMetadata {
    let edit = MetadataEdit {
        controls: Some(controls_from_picks(picks)),
        ..Default::default()
    };
    apply_edit_to_metadata(&GameMetadata::default(), &edit, None)
}

/// A PC game whose Edit sheet rows picked these controls.
fn picked(picks: &[ControlsPick]) -> Game {
    pc_game(picked_metadata(picks))
}

fn rom_game(metadata: GameMetadata) -> Game {
    game(
        "rom",
        json!({ "kind": "emulator", "systemId": "ps2", "romPath": "x" }),
        metadata,
    )
}

fn rom() -> Game {
    rom_game(GameMetadata::default())
}

fn rom_with(picks: &[ControlsPick]) -> Game {
    rom_game(picked_metadata(picks))
}

fn kind(game: &Game) -> ControlsKind {
    game_controls(game).kind
}

fn sorted_ids(game: &Game) -> Vec<String> {
    let mut ids = controls_filter_ids(game);
    ids.sort();
    ids
}

// --- game_controls ---------------------------------------------------------------------------------------------

#[test]
fn follows_steams_controller_and_vr_support_else_keyboard_and_mouse() {
    ui_test(async {
        assert_eq!(
            kind(&pc_with(json!({ "controller": "full" }))),
            ControlsKind::Controller
        );
        assert_eq!(
            kind(&pc_with(json!({ "controller": "partial" }))),
            ControlsKind::Partial
        );
        assert_eq!(
            kind(&pc_with(json!({ "vr": "only" }))),
            ControlsKind::VrOnly
        );
        assert_eq!(
            kind(&pc_with(json!({ "vr": "supported" }))),
            ControlsKind::Vr
        );
        let text = game_controls(&pc_with(json!({ "controller": "full", "vr": "supported" }))).text;
        let full = text.find("Full controller").expect("Full controller");
        assert!(text[full..].contains("VR supported"), "{text}");
        assert_eq!(kind(&pc_with(json!({}))), ControlsKind::Keyboard);
        // Nothing known from Steam: keyboard and mouse.
        assert_eq!(kind(&pc()), ControlsKind::Keyboard);
    });
}

#[test]
fn takes_a_console_game_a_rom_as_played_with_a_controller() {
    ui_test(async {
        assert_eq!(kind(&rom()), ControlsKind::Controller);
    });
}

// --- Controls filter -------------------------------------------------------------------------------------------

#[test]
fn lists_vr_controller_mouse_and_keyboard_touch_and_lightgun_in_that_order() {
    ui_test(async {
        let labels: Vec<String> = CONTROLS_FILTERS.iter().map(|c| c.label()).collect();
        assert_eq!(
            labels,
            [
                "VR",
                "Controller",
                "Mouse and Keyboard",
                "Touch",
                "Lightgun"
            ]
        );
        assert_eq!(controls_filter_label("lightgun"), "Lightgun");
        assert_eq!(controls_filter_label("touch"), "Touch");
        assert_eq!(controls_filter_label("keyboard"), "Mouse and Keyboard");
    });
}

#[test]
fn puts_each_game_under_the_ways_it_is_played() {
    assert_eq!(
        controls_filter_ids(&pc_with(json!({ "vr": "only" }))),
        ["vr"]
    );
    assert_eq!(
        controls_filter_ids(&pc_with(json!({ "vr": "supported" }))),
        ["vr", "keyboard"]
    );
    assert_eq!(
        controls_filter_ids(&pc_with(json!({ "controller": "full" }))),
        ["controller"]
    );
    assert_eq!(
        controls_filter_ids(&pc_with(json!({ "controller": "partial" }))),
        ["controller", "keyboard"]
    );
    assert_eq!(controls_filter_ids(&pc()), ["keyboard"]);
    assert_eq!(controls_filter_ids(&rom()), ["controller"]);
}

// --- Controls filter: touch ------------------------------------------------------------------------------------

#[test]
fn adds_touch_to_the_ways_a_game_with_touch_support_is_played() {
    assert_eq!(
        controls_filter_ids(&pc_with(
            json!({ "controller": "full", "touch": "supported" })
        )),
        ["controller", "touch"]
    );
    // Touch only: under Touch alone.
    assert_eq!(
        controls_filter_ids(&pc_with(json!({ "touch": "supported" }))),
        ["touch"]
    );
    assert_eq!(
        controls_filter_ids(&pc_with(json!({ "vr": "supported", "touch": "supported" }))),
        ["vr", "keyboard", "touch"]
    );
    assert!(
        !controls_filter_ids(&pc_with(json!({ "controller": "full" })))
            .contains(&"touch".to_string())
    );
}

// --- library_controls_filters ----------------------------------------------------------------------------------

#[test]
fn offers_only_the_choices_some_game_falls_under_in_the_menu_order() {
    assert_eq!(library_controls_filters::<Game>(&[]), Vec::<String>::new());
    assert_eq!(library_controls_filters(&[rom()]), ["controller"]);
    assert_eq!(
        library_controls_filters(&[pc(), rom()]),
        ["controller", "keyboard"]
    );
    assert_eq!(
        library_controls_filters(&[pc_with(json!({ "vr": "supported" })), rom()]),
        ["vr", "controller", "keyboard"]
    );
}

#[test]
fn has_no_touch_with_todays_data_and_touch_once_a_game_has_touch_support() {
    let mut games = vec![
        pc_with(json!({ "controller": "full", "vr": "supported" })),
        pc_with(json!({ "controller": "partial", "vr": "only" })),
        pc(),
        rom(),
    ];
    assert!(!library_controls_filters(&games).contains(&"touch".to_string()));
    games.push(pc_with(json!({ "touch": "supported" })));
    assert_eq!(
        library_controls_filters(&games),
        ["vr", "controller", "keyboard", "touch"]
    );
}

// --- the Edit sheet Controls rows ------------------------------------------------------------------------------

/// The old 7 choices' picks, and the new single picks.
const SETS: [&[ControlsPick]; 8] = [
    &[Vr],
    &[Touch],
    &[Full],
    &[Partial],
    &[Keyboard],
    &[Full, Keyboard],
    &[Full, Keyboard, Vr],
    &[Lightgun],
];

#[test]
fn gives_each_set_its_badge() {
    ui_test(async {
        assert_eq!(
            SETS.map(|p| kind(&picked(p)).as_str()),
            [
                "vr-only",
                "touch",
                "controller",
                "partial",
                "keyboard",
                "both",
                "all",
                "lightgun"
            ]
        );
        assert_eq!(
            SETS.map(|p| game_controls(&picked(p)).label),
            ["VR", "Touch", "Pad", "Partial", "KB+M", "Pad+KB+M", "All", "Gun"]
        );
        assert_eq!(
            game_controls(&picked(&[Full, Keyboard])).text,
            "Full controller support and full mouse and keyboard support"
        );
        assert_eq!(game_controls(&picked(&[Touch])).text, "Touch screen");
        assert_eq!(
            game_controls(&picked(&[Lightgun])).text,
            "Played with a light gun"
        );
        // With other controls a light gun only adds to Filters > Controls, like touch.
        assert_eq!(kind(&picked(&[Full, Lightgun])), ControlsKind::Controller);
        assert_eq!(kind(&picked(&[Keyboard, Lightgun])), ControlsKind::Keyboard);
        assert_eq!(kind(&picked(&[Keyboard, Touch])), ControlsKind::Keyboard);
        assert_eq!(kind(&picked(&[Touch, Lightgun])), ControlsKind::Touch);
    });
}

#[test]
fn puts_each_set_under_its_filters_controls_choices() {
    let expected: [&[&str]; 8] = [
        &["vr"],
        &["touch"],
        &["controller"],
        &["controller", "keyboard"],
        &["keyboard"],
        &["controller", "keyboard"],
        &["vr", "controller", "keyboard"],
        &["lightgun"],
    ];
    for (picks, ids) in SETS.iter().zip(expected) {
        assert_eq!(controls_filter_ids(&picked(picks)), ids, "{picks:?}");
    }
    assert_eq!(
        controls_filter_ids(&picked(&[Full, Lightgun])),
        ["controller", "lightgun"]
    );
    assert_eq!(
        controls_filter_ids(&picked(&[Keyboard, Lightgun])),
        ["keyboard", "lightgun"]
    );
    assert_eq!(
        controls_filter_ids(&picked(&[Vr, Touch, Lightgun])),
        ["vr", "touch", "lightgun"]
    );
    assert_eq!(library_controls_filters(&[picked(&[Touch])]), ["touch"]);
    assert_eq!(
        library_controls_filters(&[
            picked(&[Full, Keyboard, Vr]),
            picked(&[Touch]),
            picked(&[Lightgun])
        ]),
        ["vr", "controller", "keyboard", "touch", "lightgun"]
    );
}

#[test]
fn lets_vr_only_win_over_full_controller_and_keyboard_support() {
    ui_test(async {
        let game = pc_with(json!({ "controller": "full", "vr": "only", "keyboard": "full" }));
        assert_eq!(kind(&game), ControlsKind::VrOnly);
        assert_eq!(controls_filter_ids(&game), ["vr"]);
    });
}

#[test]
fn keeps_a_console_game_on_pad_whatever_its_metadata_says() {
    ui_test(async {
        assert_eq!(kind(&rom_with(&[Lightgun])), ControlsKind::Controller);
    });
}

// --- Controls filter: lightgun ---------------------------------------------------------------------------------

#[test]
fn has_no_lightgun_while_no_game_is_played_with_one_and_lightgun_once_one_is() {
    let mut games = vec![
        pc_with(json!({ "controller": "full", "vr": "supported" })),
        pc_with(json!({ "touch": "supported" })),
        pc(),
        rom(),
    ];
    assert!(!library_controls_filters(&games).contains(&"lightgun".to_string()));
    games.push(pc_with(json!({ "lightgun": "supported" })));
    assert_eq!(
        library_controls_filters(&games),
        ["vr", "controller", "keyboard", "touch", "lightgun"]
    );
}

// --- Controls filter: VR next to a controller ------------------------------------------------------------------

#[test]
fn lists_full_vr_and_partial_vr_and_with_touch_lightgun_under_vr_too() {
    ui_test(async {
        assert_eq!(sorted_ids(&picked(&[Full, Vr])), ["controller", "vr"]);
        assert_eq!(
            sorted_ids(&picked(&[Partial, Vr])),
            ["controller", "keyboard", "vr"]
        );
        assert_eq!(
            sorted_ids(&picked(&[Full, Vr, Lightgun])),
            ["controller", "lightgun", "vr"]
        );
        assert_eq!(
            sorted_ids(&picked(&[Full, Vr, Touch])),
            ["controller", "touch", "vr"]
        );
        // Scraped Steam data reads the same way.
        assert_eq!(
            sorted_ids(&pc_with(json!({ "controller": "full", "vr": "supported" }))),
            ["controller", "vr"]
        );
        // The badge is unchanged.
        assert_eq!(kind(&picked(&[Full, Vr])), ControlsKind::Controller);
    });
}

#[test]
fn offers_vr_in_filters_controls_once_a_full_vr_game_is_in_the_list() {
    assert_eq!(
        library_controls_filters(&[picked(&[Full, Vr])]),
        ["vr", "controller"]
    );
}

// --- Controls on a console game --------------------------------------------------------------------------------

#[test]
fn files_a_rom_picked_lightgun_under_controller_and_lightgun_its_badge_still_pad() {
    ui_test(async {
        assert_eq!(
            sorted_ids(&rom_with(&[Full, Lightgun])),
            ["controller", "lightgun"]
        );
        assert_eq!(
            sorted_ids(&rom_with(&[Lightgun])),
            ["controller", "lightgun"]
        );
        assert_eq!(kind(&rom_with(&[Lightgun])), ControlsKind::Controller);
        assert_eq!(
            library_controls_filters(&[rom_with(&[Lightgun])]),
            ["controller", "lightgun"]
        );
    });
}

#[test]
fn adds_touch_and_vr_picks_for_a_rom_the_same_way() {
    assert_eq!(
        sorted_ids(&rom_with(&[Full, Touch, Vr])),
        ["controller", "touch", "vr"]
    );
}

#[test]
fn keeps_a_rom_with_no_controls_under_controller_alone() {
    assert_eq!(controls_filter_ids(&rom()), ["controller"]);
}

// --- Touch + Lightgun badge ------------------------------------------------------------------------------------

#[test]
fn shows_touch_for_touch_lightgun_alone_under_both_filters() {
    ui_test(async {
        let game = picked(&[Touch, Lightgun]);
        assert_eq!(kind(&game), ControlsKind::Touch);
        assert_eq!(sorted_ids(&game), ["lightgun", "touch"]);
    });
}
