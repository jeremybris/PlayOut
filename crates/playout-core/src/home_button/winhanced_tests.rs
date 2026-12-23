use playout_shared::overlay::PadButton;

use super::testing::create_fake_windows;
use super::winhanced::{
    detect_winhanced, parse_winhanced_settings, winhanced_clash, WinhancedSettings,
};

fn this_pc() -> WinhancedSettings {
    parse_winhanced_settings(Some(
        &serde_json::json!({
            "RemapGuideButton": false,
            "UseInAppOverlay": false,
            "GuideButtonOpensOverlay": false,
            "StartSelectOpensGameBar": true
        })
        .to_string(),
    ))
}

/// `expect(text).toMatch(/needle/)` on a clash that must be there.
fn assert_clash_has(clash: Option<String>, needle: &str) {
    let text = clash.expect("a clash");
    assert!(text.contains(needle), "{text:?} has no {needle:?}");
}

// --- parseWinhancedSettings ----------------------------------------------------------------------------------------

#[test]
fn parse_winhanced_settings_reads_the_four_flags() {
    assert_eq!(
        parse_winhanced_settings(Some(
            "\u{FEFF}{\"StartSelectOpensGameBar\":false,\"GuideButtonOpensOverlay\":true,\"RemapGuideButton\":true,\"UseInAppOverlay\":true}"
        )),
        WinhancedSettings {
            start_select_opens_game_bar: false,
            guide_button_opens_overlay: true,
            remap_guide_button: true,
            use_in_app_overlay: true,
        }
    );
}

#[test]
fn parse_winhanced_settings_falls_back_to_winhanceds_defaults_view_menu_on() {
    let defaults = WinhancedSettings {
        start_select_opens_game_bar: true,
        guide_button_opens_overlay: false,
        remap_guide_button: false,
        use_in_app_overlay: false,
    };
    assert_eq!(parse_winhanced_settings(None), defaults);
    assert_eq!(parse_winhanced_settings(Some("{oops")), defaults);
    assert_eq!(
        parse_winhanced_settings(Some("{\"StartSelectOpensGameBar\":null}")),
        defaults
    );
}

// --- winhancedClash ------------------------------------------------------------------------------------------------

#[test]
fn winhanced_clash_has_no_clash_for_the_default_guide_combo_on_this_pc() {
    assert_eq!(winhanced_clash(&[PadButton::Guide], &this_pc()), None);
}

#[test]
fn winhanced_clash_warns_when_the_combo_overlaps_view_menu() {
    let this_pc = this_pc();
    assert_clash_has(
        winhanced_clash(&[PadButton::View, PadButton::Menu], &this_pc),
        "opens Game Bar with View + Menu",
    );
    assert!(winhanced_clash(&[PadButton::Menu], &this_pc).is_some());
    assert!(winhanced_clash(&[PadButton::View, PadButton::Menu, PadButton::A], &this_pc).is_some());
    assert_eq!(
        winhanced_clash(&[PadButton::Menu, PadButton::A], &this_pc),
        None
    );
    assert_eq!(winhanced_clash(&[], &this_pc), None);
    assert_clash_has(
        winhanced_clash(
            &[PadButton::View, PadButton::Menu],
            &WinhancedSettings {
                use_in_app_overlay: true,
                ..this_pc
            },
        ),
        "opens its overlay",
    );
    assert_eq!(
        winhanced_clash(
            &[PadButton::View, PadButton::Menu],
            &WinhancedSettings {
                start_select_opens_game_bar: false,
                ..this_pc
            },
        ),
        None
    );
}

#[test]
fn winhanced_clash_warns_about_guide_when_winhanced_takes_it() {
    let this_pc = this_pc();
    let guide = WinhancedSettings {
        guide_button_opens_overlay: true,
        ..this_pc
    };
    assert_clash_has(winhanced_clash(&[PadButton::Guide], &guide), "Home button");
    assert_clash_has(
        winhanced_clash(
            &[PadButton::Guide, PadButton::A],
            &WinhancedSettings {
                remap_guide_button: true,
                ..this_pc
            },
        ),
        "Home button",
    );
    assert_eq!(
        winhanced_clash(&[PadButton::Lb, PadButton::Rb], &guide),
        None
    );
}

// --- detectWinhanced -----------------------------------------------------------------------------------------------

#[tokio::test]
async fn detect_winhanced_is_null_when_winhanced_does_not_run_without_reading_its_settings() {
    let w = create_fake_windows();
    w.processes.lock().insert("explorer.exe".to_string());
    assert_eq!(detect_winhanced(w.io.as_ref()).await.unwrap(), None);
}

#[tokio::test]
async fn detect_winhanced_reads_its_settings_when_it_runs() {
    let w = create_fake_windows();
    w.processes.lock().insert("WHService.exe".to_string());
    w.set_text(
        "C:\\Users\\u\\AppData\\Local\\Winhanced\\appsettings.json",
        "{\"StartSelectOpensGameBar\":false,\"GuideButtonOpensOverlay\":true}",
    );
    let found = detect_winhanced(w.io.as_ref())
        .await
        .unwrap()
        .expect("Winhanced runs");
    assert!(!found.start_select_opens_game_bar);
    assert!(found.guide_button_opens_overlay);
    w.files.lock().clear();
    let found = detect_winhanced(w.io.as_ref()).await.unwrap();
    assert_eq!(found.map(|s| s.start_select_opens_game_bar), Some(true));
}
