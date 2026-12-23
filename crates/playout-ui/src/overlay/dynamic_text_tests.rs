//! Dynamic TDP in the overlay: the option lists (options.rs) and the texts (text.rs) together.

use playout_shared::defaults::default_settings;
use playout_shared::overlay::{
    DynamicTdpStatus, DynamicTdpStatusState, PerformanceStatus, PerformanceStatusSource,
    PowerChoice, PowerHelperState, WattsBackendStatus, WattsBackendStatusState,
};
use playout_shared::types::PerformanceSettingsDefaultProfile;

use super::options::{
    default_profile_options, fallback_profile_options, target_fps_options, watts_bound_options,
};
use super::text::{
    clamp_target_fps, dynamic_available, dynamic_readout, effective_default_profile, profile_chip,
    profile_choices, profile_detail, shown_choice, ProfileChoice, WattsRange,
    HELPER_PROFILE_CHOICES, PROFILE_CHOICES,
};
use crate::components::select_field::SelectOption;

fn ready() -> WattsBackendStatus {
    WattsBackendStatus {
        state: WattsBackendStatusState::Ready,
        method: Some("ryzen-smu".into()),
        cpu: None,
        min_watts: Some(5.0),
        max_watts: Some(30.0),
        current_watts: None,
        helper_version: None,
        message: None,
    }
}

fn values<T: Clone>(options: &[SelectOption<T>]) -> Vec<T> {
    options.iter().map(|o| o.value.clone()).collect()
}

fn labels<T>(options: &[SelectOption<T>]) -> Vec<String> {
    options.iter().map(|o| o.label.clone()).collect()
}

#[test]
fn shows_dynamic_first_custom_watts_and_off_only_with_a_ready_helper_else_the_fallback_profiles() {
    let ready = Some(PowerHelperState::Ready);
    assert_eq!(
        *profile_choices(ready),
        [
            ProfileChoice::Dynamic,
            ProfileChoice::Custom,
            ProfileChoice::None
        ]
    );
    assert_eq!(*profile_choices(ready), *HELPER_PROFILE_CHOICES);
    for h in [
        Some(PowerHelperState::Outdated),
        Some(PowerHelperState::Missing),
        Some(PowerHelperState::None),
        None,
    ] {
        assert_eq!(*profile_choices(h), *PROFILE_CHOICES);
        assert!(!dynamic_available(h));
    }
    assert!(!PROFILE_CHOICES.contains(&ProfileChoice::Dynamic));
    assert_eq!(
        labels(&default_profile_options(ready)),
        ["Dynamic TDP", "Custom watts", "Off (Windows as it is)"]
    );
    let missing = default_profile_options(Some(PowerHelperState::Missing));
    assert_eq!(missing, fallback_profile_options());
    assert_eq!(
        values(&fallback_profile_options()),
        [
            ProfileChoice::Silent,
            ProfileChoice::Balanced,
            ProfileChoice::Performance,
            ProfileChoice::Custom,
            ProfileChoice::None
        ]
    );
}

#[test]
fn never_shows_a_fallback_profile_with_a_ready_helper_one_saved_or_in_effect_shows_as_dynamic() {
    use PerformanceSettingsDefaultProfile as Saved;
    let ready = Some(PowerHelperState::Ready);
    for (c, saved) in [
        (ProfileChoice::Silent, Saved::Silent),
        (ProfileChoice::Balanced, Saved::Balanced),
        (ProfileChoice::Performance, Saved::Performance),
    ] {
        assert_eq!(shown_choice(Some(c), ready), Some(ProfileChoice::Dynamic));
        assert_eq!(
            shown_choice(Some(c), Some(PowerHelperState::Missing)),
            Some(c)
        );
        assert_eq!(
            effective_default_profile(saved, ready),
            ProfileChoice::Dynamic
        );
        assert_eq!(
            effective_default_profile(saved, Some(PowerHelperState::Outdated)),
            c
        );
    }
    for c in [
        ProfileChoice::Custom,
        ProfileChoice::Dynamic,
        ProfileChoice::None,
    ] {
        assert_eq!(shown_choice(Some(c), ready), Some(c));
    }
    assert_eq!(shown_choice(None, ready), None);
    // The value shown is always one of the options offered.
    for v in [
        Saved::Auto,
        Saved::Silent,
        Saved::Balanced,
        Saved::Performance,
        Saved::Custom,
        Saved::Dynamic,
        Saved::None,
    ] {
        assert!(
            values(&default_profile_options(ready)).contains(&effective_default_profile(v, ready))
        );
    }
    assert!(!default_profile_options(ready)
        .iter()
        .any(|o| o.label.to_lowercase().contains("legacy")));
}

#[test]
fn reads_the_factory_default_auto_as_dynamic_with_the_helper_and_off_without() {
    use PerformanceSettingsDefaultProfile as Saved;
    let shown = |value, helper| effective_default_profile(value, Some(helper));
    assert_eq!(
        shown(Saved::Auto, PowerHelperState::Ready),
        ProfileChoice::Dynamic
    );
    assert_eq!(
        shown(Saved::Auto, PowerHelperState::Missing),
        ProfileChoice::None
    );
    assert_eq!(
        shown(Saved::Dynamic, PowerHelperState::Ready),
        ProfileChoice::Dynamic
    );
    assert_eq!(
        shown(Saved::Dynamic, PowerHelperState::Outdated),
        ProfileChoice::Balanced
    );
    assert_eq!(
        shown(Saved::None, PowerHelperState::Ready),
        ProfileChoice::None
    );
}

#[test]
fn writes_the_live_readout_the_card_detail_and_the_header_chip() {
    let dynamic = |state, fps: Option<f64>, watts: Option<f64>| DynamicTdpStatus {
        target_fps: 60,
        state,
        fps,
        frame_time_ms: None,
        watts,
    };
    let readout = |state, fps, watts| dynamic_readout(Some(&dynamic(state, fps, watts)));
    assert_eq!(dynamic_readout(None), "");
    assert_eq!(
        readout(DynamicTdpStatusState::Idle, None, None),
        "Starts with a game · target 60 fps"
    );
    assert_eq!(
        readout(DynamicTdpStatusState::Measuring, None, Some(18.0)),
        "Measuring… · 18 W"
    );
    assert_eq!(
        readout(DynamicTdpStatusState::Holding, Some(58.4), Some(14.0)),
        "58 fps · 14 W"
    );
    assert_eq!(
        readout(DynamicTdpStatusState::Plateau, Some(45.0), Some(22.0)),
        "45 fps · 22 W · more watts would not help"
    );
    assert_eq!(
        readout(DynamicTdpStatusState::NoFps, None, Some(18.0)),
        "No frames measured · 18 W"
    );
    assert_eq!(
        profile_detail(ProfileChoice::Dynamic, None, true, Some(60)),
        "60 fps"
    );
    assert_eq!(
        profile_detail(ProfileChoice::Dynamic, None, true, None),
        "Holds the FPS"
    );
    let status = PerformanceStatus {
        active: Some(PowerChoice::Dynamic),
        source: Some(PerformanceStatusSource::Default),
        game_id: None,
        game_profile: None,
        game_target_fps: None,
        watts: ready(),
        helper: Some(PowerHelperState::Ready),
        dynamic: Some(dynamic(
            DynamicTdpStatusState::Holding,
            Some(59.0),
            Some(14.0),
        )),
        error: None,
    };
    let profiles = default_settings().performance.profiles;
    assert_eq!(
        profile_chip(Some(&status), Some(&profiles), true),
        "Dynamic · 60 fps"
    );
}

#[test]
fn offers_target_presets_and_watts_bounds_as_select_options() {
    assert_eq!(
        values(&target_fps_options(Some(60))),
        ["30", "40", "45", "60", "90", "120"]
    );
    assert!(values(&target_fps_options(Some(75))).contains(&"75".to_string()));
    assert_eq!(clamp_target_fps(500.0), 240);
    assert_eq!(clamp_target_fps(10.0), 20);
    assert_eq!(clamp_target_fps(59.6), 60);
    let bounds = watts_bound_options(
        WattsRange {
            min: 5.0,
            max: 28.0,
        },
        Some(12.0),
    );
    assert_eq!(values(&bounds), ["none", "5", "10", "12", "15", "20", "25"]);
    assert_eq!(bounds[0].label, "No limit");
}
