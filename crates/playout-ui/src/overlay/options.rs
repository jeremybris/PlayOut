//! Option lists shared by the overlay's Settings tab and PlayOut's Settings › System.
//!
//! PORT-NOTE: `DEFAULT_PROFILE_OPTIONS` and `GAME_START_OPTIONS` were module constants whose labels were getters, read
//! in the current language each time one was shown (a label kept as plain text would have stayed in the language of the
//! moment the module loaded). A [`SelectOption`]'s label is plain text here, so the two are functions a component
//! calls while it renders ([`fallback_profile_options`], [`game_start_options`]).

use playout_shared::overlay::{PowerHelperState, DYNAMIC_FPS_PRESETS};
use playout_shared::types::MusicSettingsGameStart;

use super::text::{
    format_fps, profile_choices, profile_label, ProfileChoice, WattsRange, PROFILE_CHOICES,
};
use crate::components::select_field::SelectOption;
use crate::i18n::t;

fn profile_option(choice: ProfileChoice) -> SelectOption<ProfileChoice> {
    SelectOption::new(
        choice,
        match choice {
            ProfileChoice::None => t("overlay.options.profileOff"),
            ProfileChoice::Dynamic => t("overlay.options.dynamic"),
            ProfileChoice::Custom => t("overlay.options.customWatts"),
            _ => profile_label(choice),
        },
    )
}

/// 'Default for games' without a ready power helper (the profiles): the original's `DEFAULT_PROFILE_OPTIONS`.
pub fn fallback_profile_options() -> Vec<SelectOption<ProfileChoice>> {
    PROFILE_CHOICES
        .iter()
        .copied()
        .map(profile_option)
        .collect()
}

/// 'Default for games' for this PC: with a ready power helper Dynamic TDP, Custom watts and Off (a fallback profile
/// saved before the helper shows, and runs, as Dynamic TDP: `effective_default_profile`); without it the profiles.
pub fn default_profile_options(
    helper: Option<PowerHelperState>,
) -> Vec<SelectOption<ProfileChoice>> {
    profile_choices(helper)
        .iter()
        .copied()
        .map(profile_option)
        .collect()
}

/// Dynamic TDP's target frame rate (values are the fps as text): the presets, and the current value.
pub fn target_fps_options(current: Option<i64>) -> Vec<SelectOption> {
    let mut values = DYNAMIC_FPS_PRESETS.to_vec();
    if let Some(current) = current.filter(|current| !values.contains(current)) {
        values.push(current);
    }
    values.sort_unstable();
    values
        .into_iter()
        .map(|v| SelectOption::new(v.to_string(), format_fps(v)))
        .collect()
}

/// A watts floor or ceiling for Dynamic TDP (values are the watts as text, 'none' = the PC's own): every 5 W inside
/// the PC's range, and the current value.
pub fn watts_bound_options(range: WattsRange, current: Option<f64>) -> Vec<SelectOption> {
    let mut values: Vec<f64> = Vec::new();
    let mut w = (range.min / 5.0).ceil() * 5.0;
    while w <= range.max {
        values.push(w);
        w += 5.0;
    }
    if let Some(current) = current.filter(|current| !values.contains(current)) {
        values.push(current);
    }
    values.sort_by(f64::total_cmp);
    std::iter::once(SelectOption::new(
        "none".to_string(),
        t("overlay.options.noLimit"),
    ))
    .chain(
        values
            .into_iter()
            .map(|w| SelectOption::new(w.to_string(), format!("{w} W"))),
    )
    .collect()
}

/// 'When a game starts' of the music player: the original's `GAME_START_OPTIONS`.
pub fn game_start_options() -> Vec<SelectOption<MusicSettingsGameStart>> {
    vec![
        SelectOption::new(
            MusicSettingsGameStart::Keep,
            t("overlay.options.gameStart.keep"),
        ),
        SelectOption::new(
            MusicSettingsGameStart::Play,
            t("overlay.options.gameStart.play"),
        ),
        SelectOption::new(
            MusicSettingsGameStart::Load,
            t("overlay.options.gameStart.load"),
        ),
    ]
}
