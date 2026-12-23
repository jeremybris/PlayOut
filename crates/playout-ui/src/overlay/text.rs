//! Pure text and list helpers for the overlay (docs/home-overlay.md) and Settings › Controls' home button group: the
//! port of overlay/text.ts. Kept free of components so they can be unit tested (text_tests.rs). The words come from
//! the overlay language file (shared i18n locales/<language>/overlay.json), read in the current language at each call.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use indexmap::map::Entry;
use indexmap::IndexMap;
use playout_shared::api::ApplyPowerProfileChoice;
use playout_shared::overlay::{
    DisplayMode, DynamicTdpStatus, DynamicTdpStatusState, HomeButtonStatus,
    HomeButtonStatusReaderState, OverrideStatus, OverrideStatusState, PadButton, PerformanceStatus,
    PowerChoice, PowerHelperState, PowerProfileConfig, PowerProfileId, WattsBackendStatus,
    WattsBackendStatusState, DYNAMIC_FPS,
};
use playout_shared::overlay_extras::{
    CpuBoostStatus, IntelFeatureStatus, LiveStats, LiveStatsFpsSource, OverlayExtrasStatus,
    PerfOverlayLevel, SyncRefreshStatus,
};
use playout_shared::translate_vars;
use playout_shared::types::{PerfSample, PerformanceSettingsDefaultProfile};

use crate::i18n::{t, tv, TranslateVar};

/// `Math.round`: halves go up, also below zero.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// A text of the core that is there and not empty (JavaScript's truthiness).
fn said(text: &Option<String>) -> Option<&String> {
    text.as_ref().filter(|text| !text.is_empty())
}

/// `PowerChoice | 'none'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileChoice {
    Silent,
    Balanced,
    Performance,
    Custom,
    Dynamic,
    None,
}

impl ProfileChoice {
    pub const fn as_str(self) -> &'static str {
        match self {
            ProfileChoice::Silent => "silent",
            ProfileChoice::Balanced => "balanced",
            ProfileChoice::Performance => "performance",
            ProfileChoice::Custom => "custom",
            ProfileChoice::Dynamic => "dynamic",
            ProfileChoice::None => "none",
        }
    }

    /// The PowerChoice this is, `None` for 'none'.
    pub const fn as_power_choice(self) -> Option<PowerChoice> {
        match self {
            ProfileChoice::Silent => Some(PowerChoice::Silent),
            ProfileChoice::Balanced => Some(PowerChoice::Balanced),
            ProfileChoice::Performance => Some(PowerChoice::Performance),
            ProfileChoice::Custom => Some(PowerChoice::Custom),
            ProfileChoice::Dynamic => Some(PowerChoice::Dynamic),
            ProfileChoice::None => None,
        }
    }
}

impl fmt::Display for ProfileChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProfileChoice {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "none" {
            return Ok(ProfileChoice::None);
        }
        Ok(PowerChoice::from_str(s)?.into())
    }
}

impl From<PowerChoice> for ProfileChoice {
    fn from(choice: PowerChoice) -> Self {
        match choice {
            PowerChoice::Silent => ProfileChoice::Silent,
            PowerChoice::Balanced => ProfileChoice::Balanced,
            PowerChoice::Performance => ProfileChoice::Performance,
            PowerChoice::Custom => ProfileChoice::Custom,
            PowerChoice::Dynamic => ProfileChoice::Dynamic,
        }
    }
}

impl From<PowerProfileId> for ProfileChoice {
    fn from(id: PowerProfileId) -> Self {
        PowerChoice::from(id).into()
    }
}

/// `active ?? 'none'`.
impl From<Option<PowerChoice>> for ProfileChoice {
    fn from(choice: Option<PowerChoice>) -> Self {
        choice.map_or(ProfileChoice::None, Into::into)
    }
}

impl From<ProfileChoice> for ApplyPowerProfileChoice {
    fn from(choice: ProfileChoice) -> Self {
        match choice.as_power_choice() {
            Some(choice) => ApplyPowerProfileChoice::Profile(choice),
            None => ApplyPowerProfileChoice::None,
        }
    }
}

impl From<ProfileChoice> for PerformanceSettingsDefaultProfile {
    fn from(choice: ProfileChoice) -> Self {
        choice
            .as_power_choice()
            .map_or(PerformanceSettingsDefaultProfile::None, Into::into)
    }
}

/// The profile cards in the order the overlay shows them without a ready power helper; 'none' = PlayOut leaves
/// Windows as it is.
pub const PROFILE_CHOICES: &[ProfileChoice] = &[
    ProfileChoice::Silent,
    ProfileChoice::Balanced,
    ProfileChoice::Performance,
    ProfileChoice::Custom,
    ProfileChoice::None,
];

/// With the power helper ready: Dynamic TDP first (the default), Custom watts, Off. The fallback profiles (Silent,
/// Balanced, Performance) are not offered: one saved before the helper runs, and shows, as Dynamic TDP.
pub const HELPER_PROFILE_CHOICES: &[ProfileChoice] = &[
    ProfileChoice::Dynamic,
    ProfileChoice::Custom,
    ProfileChoice::None,
];

/// True when Dynamic TDP is available (the power helper is installed, answering and new enough).
pub fn dynamic_available(helper: Option<PowerHelperState>) -> bool {
    helper == Some(PowerHelperState::Ready)
}

/// The cards (and the 'Default for games' choices) for this PC.
pub fn profile_choices(helper: Option<PowerHelperState>) -> &'static [ProfileChoice] {
    if dynamic_available(helper) {
        HELPER_PROFILE_CHOICES
    } else {
        PROFILE_CHOICES
    }
}

/// What [`shown_choice`] takes and answers: a choice, or one that may be missing (`T extends ProfileChoice |
/// undefined | null`).
pub trait ShownChoice: Copy {
    /// The choice, `None` when there is none.
    fn choice(self) -> Option<ProfileChoice>;
    /// The same kind of value holding `choice`.
    fn of(choice: ProfileChoice) -> Self;
}

impl ShownChoice for ProfileChoice {
    fn choice(self) -> Option<ProfileChoice> {
        Some(self)
    }
    fn of(choice: ProfileChoice) -> Self {
        choice
    }
}

impl ShownChoice for Option<ProfileChoice> {
    fn choice(self) -> Option<ProfileChoice> {
        self
    }
    fn of(choice: ProfileChoice) -> Self {
        Some(choice)
    }
}

/// A choice as it applies on this PC (what the main process does): with a ready helper the fallback profiles are
/// Dynamic TDP. A missing choice stays missing.
pub fn shown_choice<C: ShownChoice>(choice: C, helper: Option<PowerHelperState>) -> C {
    match choice.choice() {
        Some(picked) if dynamic_available(helper) && !HELPER_PROFILE_CHOICES.contains(&picked) => {
            C::of(ProfileChoice::Dynamic)
        }
        _ => choice,
    }
}

/// A profile's name, in the current language (a function, so a language change shows at the next render).
pub fn profile_label(choice: ProfileChoice) -> String {
    t(match choice {
        ProfileChoice::Dynamic => "overlay.profiles.labels.dynamic",
        ProfileChoice::Silent => "overlay.profiles.labels.silent",
        ProfileChoice::Balanced => "overlay.profiles.labels.balanced",
        ProfileChoice::Performance => "overlay.profiles.labels.performance",
        ProfileChoice::Custom => "overlay.profiles.labels.custom",
        ProfileChoice::None => "overlay.profiles.labels.none",
    })
}

/// What a profile does in a word or two (the cards sit five in a row), for cards without watts.
pub fn profile_description(choice: ProfileChoice) -> String {
    t(match choice {
        ProfileChoice::Dynamic => "overlay.profiles.descriptions.dynamic",
        ProfileChoice::Silent => "overlay.profiles.descriptions.silent",
        ProfileChoice::Balanced => "overlay.profiles.descriptions.balanced",
        ProfileChoice::Performance => "overlay.profiles.descriptions.performance",
        ProfileChoice::Custom => "overlay.profiles.descriptions.custom",
        ProfileChoice::None => "overlay.profiles.descriptions.none",
    })
}

/// '60 fps': a frame rate (any number type) as the profile cards, chips and selects write it.
pub fn format_fps(fps: impl Into<TranslateVar>) -> String {
    tv("overlay.fps", translate_vars! { "fps" => fps.into() })
}

/// The 'Default for games' value as the UI shows it (what the main process does): 'auto' (the factory default) is
/// Dynamic TDP with a ready helper and Off without; a saved fallback profile is Dynamic TDP with the helper; a saved
/// 'dynamic' without the helper runs as Balanced.
pub fn effective_default_profile(
    value: PerformanceSettingsDefaultProfile,
    helper: Option<PowerHelperState>,
) -> ProfileChoice {
    let ready = dynamic_available(helper);
    match value {
        PerformanceSettingsDefaultProfile::Auto if ready => ProfileChoice::Dynamic,
        PerformanceSettingsDefaultProfile::Auto => ProfileChoice::None,
        PerformanceSettingsDefaultProfile::Dynamic if !ready => ProfileChoice::Balanced,
        value => shown_choice(ProfileChoice::from(value.as_power_choice()), helper),
    }
}

/// Dynamic TDP's target as a whole number in range.
pub fn clamp_target_fps(fps: f64) -> i64 {
    (js_round(fps) as i64).clamp(DYNAMIC_FPS.min, DYNAMIC_FPS.max)
}

/// The live readout under Dynamic TDP: '58 fps · 14 W', or what it is waiting for.
pub fn dynamic_readout(d: Option<&DynamicTdpStatus>) -> String {
    let Some(d) = d else {
        return String::new();
    };
    let watts = d.watts.map(format_watts);
    let fps = d.fps.map(|fps| format_fps(js_round(fps)));
    match d.state {
        DynamicTdpStatusState::Idle => {
            return tv(
                "overlay.dynamic.idle",
                translate_vars! { "fps" => d.target_fps },
            )
        }
        DynamicTdpStatusState::NoFps => {
            return match watts {
                Some(watts) => tv(
                    "overlay.dynamic.noFpsWatts",
                    translate_vars! { "watts" => watts },
                ),
                None => t("overlay.dynamic.noFps"),
            }
        }
        DynamicTdpStatusState::Measuring if fps.is_none() => {
            return match watts {
                Some(watts) => tv(
                    "overlay.dynamic.measuringWatts",
                    translate_vars! { "watts" => watts },
                ),
                None => t("overlay.dynamic.measuring"),
            }
        }
        _ => {}
    }
    // The readings themselves ('58 fps · 14 W'): numbers and units, joined the same way in every language.
    let reading = [fps, watts]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    match d.state {
        DynamicTdpStatusState::Plateau => tv(
            "overlay.dynamic.plateau",
            translate_vars! { "reading" => reading },
        ),
        DynamicTdpStatusState::Max => tv(
            "overlay.dynamic.max",
            translate_vars! { "reading" => reading },
        ),
        _ => reading,
    }
}

/// True when watts can be set: the helper answers and the user wants watts.
pub fn watts_ready(watts: Option<&WattsBackendStatus>, use_watts: bool) -> bool {
    use_watts && watts.is_some_and(|watts| watts.state == WattsBackendStatusState::Ready)
}

/// One decimal at most, without a trailing zero: `Math.round(watts * 10) / 10`.
fn watts_number(watts: f64) -> f64 {
    js_round(watts * 10.0) / 10.0
}

/// '15 W'; a fraction keeps one decimal ('7.5 W').
pub fn format_watts(watts: f64) -> String {
    format!("{} W", watts_number(watts))
}

/// The line under a profile card: its watts when they apply, else what the profile does.
pub fn profile_detail(
    choice: ProfileChoice,
    config: Option<&PowerProfileConfig>,
    ready: bool,
    target_fps: Option<i64>,
) -> String {
    if choice == ProfileChoice::Dynamic {
        return match target_fps {
            Some(fps) if fps != 0 => format_fps(fps),
            _ => profile_description(ProfileChoice::Dynamic),
        };
    }
    if choice != ProfileChoice::None && ready {
        if let Some((watts, boost)) = config.and_then(|c| Some((c.watts?, c.boost_watts))) {
            return match boost {
                Some(boost) => format!("{}/{}", watts_number(watts), format_watts(boost)),
                None => format_watts(watts),
            };
        }
    }
    profile_description(choice)
}

/// The header chip: 'Balanced · 15 W' (what the CPU draws now, else the profile's limit), or 'Windows' when off.
pub fn profile_chip(
    status: Option<&PerformanceStatus>,
    profiles: Option<&IndexMap<PowerProfileId, PowerProfileConfig>>,
    use_watts: bool,
) -> String {
    let Some(status) = status else {
        return "…".to_string();
    };
    let Some(active) = status.active else {
        return t("overlay.profiles.chipOff");
    };
    let label = profile_label(active.into());
    let Some(profile) = active.profile_id() else {
        // Dynamic TDP.
        return match &status.dynamic {
            Some(dynamic) => tv(
                "overlay.profiles.chipFps",
                translate_vars! { "label" => label, "fps" => dynamic.target_fps },
            ),
            None => label,
        };
    };
    if !watts_ready(Some(&status.watts), use_watts) {
        return label;
    }
    let watts = status
        .watts
        .current_watts
        .or_else(|| profiles?.get(&profile)?.watts);
    match watts {
        Some(watts) => tv(
            "overlay.profiles.chipWatts",
            translate_vars! { "label" => label, "watts" => format_watts(watts) },
        ),
        None => label,
    }
}

/// The watts backend in one line (Settings › System and the overlay's Custom editor).
pub fn watts_backend_text(watts: Option<&WattsBackendStatus>) -> String {
    let Some(watts) = watts else {
        return t("overlay.checking");
    };
    let method = said(&watts.method).map(|method| method_name(method));
    match watts.state {
        WattsBackendStatusState::Ready => {
            let (Some(min), Some(max)) = (watts.min_watts, watts.max_watts) else {
                return match method {
                    Some(method) => tv(
                        "overlay.watts.readyMethod",
                        translate_vars! { "method" => method },
                    ),
                    None => t("overlay.watts.ready"),
                };
            };
            let (min, max) = (format_watts(min), format_watts(max));
            match method {
                Some(method) => tv(
                    "overlay.watts.readyMethodRange",
                    translate_vars! { "method" => method, "min" => min, "max" => max },
                ),
                None => tv(
                    "overlay.watts.readyRange",
                    translate_vars! { "min" => min, "max" => max },
                ),
            }
        }
        WattsBackendStatusState::NotInstalled => match method {
            Some(method) => tv(
                "overlay.watts.notInstalledMethod",
                translate_vars! { "method" => method },
            ),
            None => t("overlay.watts.notInstalled"),
        },
        // The main process's own sentence when it has one (the reason this PC cannot).
        WattsBackendStatusState::Unsupported => watts
            .message
            .clone()
            .unwrap_or_else(|| t("overlay.watts.unsupported")),
        WattsBackendStatusState::Error => match said(&watts.message) {
            Some(message) => tv(
                "overlay.watts.errorMessage",
                translate_vars! { "message" => message },
            ),
            None => t("overlay.watts.error"),
        },
    }
}

/// `METHOD_NAMES[method] ?? method`.
fn method_name(method: &str) -> &str {
    match method {
        "ryzenadj" | "ryzen-smu" => "AMD Ryzen",
        "intel-msr" => "Intel",
        "asus-wmi" => "ASUS",
        other => other,
    }
}

/// 'View + Menu'; an empty combo reads 'Not set'.
pub fn combo_text(buttons: &[PadButton]) -> String {
    if buttons.is_empty() {
        return t("overlay.combo.notSet");
    }
    buttons
        .iter()
        .map(|button| button.label())
        .collect::<Vec<_>>()
        .join(" + ")
}

/// A single button other than Home is one games use: the home button needs two or more held together.
pub fn single_button_combo_text() -> String {
    t("overlay.combo.singleButton")
}

/// At most this many buttons in the home combo (the settings schema).
pub const MAX_COMBO_BUTTONS: usize = 4;

fn too_many_buttons_text() -> String {
    tv(
        "overlay.combo.tooMany",
        translate_vars! { "max" => MAX_COMBO_BUTTONS },
    )
}

/// Why a captured combo cannot be the home button, or None when it can: 1 to 4 different buttons, and a single
/// button only when it is Home (Guide / PS).
pub fn combo_problem(buttons: &[PadButton]) -> Option<String> {
    if buttons.is_empty() {
        return Some(t("overlay.combo.noButtons"));
    }
    if buttons.iter().collect::<HashSet<_>>().len() != buttons.len() {
        return Some(t("overlay.combo.twice"));
    }
    if buttons.len() > MAX_COMBO_BUTTONS {
        return Some(too_many_buttons_text());
    }
    if buttons.len() == 1 && buttons[0] != PadButton::Guide {
        return Some(single_button_combo_text());
    }
    None
}

/// The toast after a capture that ended without a usable combo: `done` is what it ended with ([] = the main process
/// rejected or cancelled it) and `most_held` the most buttons held at once. Nothing when no button was pressed (a
/// plain cancel needs no explanation).
pub fn capture_notice(done: &[PadButton], most_held: usize) -> Option<String> {
    if !done.is_empty() {
        return combo_problem(done);
    }
    match most_held {
        0 => None,
        1 => Some(single_button_combo_text()),
        held if held > MAX_COMBO_BUTTONS => Some(too_many_buttons_text()),
        _ => Some(t("overlay.combo.notRecorded")),
    }
}

/// `overrideText`'s `kind`: `'steam' | 'gameBar'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OverrideKind {
    Steam,
    GameBar,
}

impl OverrideKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            OverrideKind::Steam => "steam",
            OverrideKind::GameBar => "gameBar",
        }
    }
}

/// Steam's or Game Bar's override state in one line. `wanted` (default false): the override is on in Settings (Game
/// Bar's is put in effect only while a game started from PlayOut runs, so 'off' then means "waiting for such a game").
pub fn override_text(
    kind: OverrideKind,
    status: Option<&OverrideStatus>,
    wanted: Option<bool>,
) -> String {
    let steam = kind == OverrideKind::Steam;
    // Product names, the same in every language.
    let name = if steam { "Steam" } else { "Game Bar" };
    let Some(status) = status else {
        return t("overlay.checking");
    };
    let message = said(&status.message);
    let either =
        |steam_key: &str, game_bar_key: &str| t(if steam { steam_key } else { game_bar_key });
    let named = |key: &str| tv(key, translate_vars! { "name" => name });
    let text = match status.state {
        OverrideStatusState::Off if !steam && wanted.unwrap_or(false) => {
            t("overlay.override.gameBarIdle")
        }
        OverrideStatusState::Off => named("overlay.override.off"),
        OverrideStatusState::Applied => either(
            "overlay.override.steamApplied",
            "overlay.override.gameBarApplied",
        ),
        OverrideStatusState::Already => either(
            "overlay.override.steamAlready",
            "overlay.override.gameBarAlready",
        ),
        OverrideStatusState::Missing => named("overlay.override.missing"),
        OverrideStatusState::Pending => {
            // A pending status that carries its own reason (waiting for a game to end) says just that.
            if let Some(message) = message {
                return message.clone();
            }
            either(
                "overlay.override.steamPending",
                "overlay.override.gameBarPending",
            )
        }
        OverrideStatusState::Error => named("overlay.override.error"),
    };
    // The main process's own sentence follows ours (two whole sentences, so no word order to keep).
    match message {
        Some(message) => format!("{text} {message}"),
        None => text,
    }
}

/// The controller reader and the pads it sees, in one line.
pub fn reader_text(status: Option<&HomeButtonStatus>) -> String {
    let Some(HomeButtonStatus { reader, pads, .. }) = status else {
        return t("overlay.checking");
    };
    match reader.state {
        HomeButtonStatusReaderState::Starting => t("overlay.reader.starting"),
        HomeButtonStatusReaderState::Unavailable => match said(&reader.message) {
            Some(message) => tv(
                "overlay.reader.unavailableMessage",
                translate_vars! { "message" => message },
            ),
            None => t("overlay.reader.unavailable"),
        },
        HomeButtonStatusReaderState::Running if pads.is_empty() => t("overlay.reader.none"),
        HomeButtonStatusReaderState::Running => {
            let names: Vec<&str> = pads.iter().map(|pad| pad.name.as_str()).collect();
            tv(
                "overlay.reader.pads",
                translate_vars! { "pads" => names.join(", ") },
            )
        }
    }
}

/// '1920 × 1080'.
pub fn format_resolution(mode: &DisplayMode) -> String {
    format!("{} × {}", mode.width, mode.height)
}

/// '60 Hz'.
pub fn format_hz(hz: f64) -> String {
    format!("{} Hz", js_round(hz))
}

/// The refresh rates of the current resolution, highest first.
pub fn refresh_options(modes: &[DisplayMode], current: &DisplayMode) -> Vec<DisplayMode> {
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out: Vec<DisplayMode> = Vec::new();
    for mode in modes {
        if mode.width != current.width || mode.height != current.height {
            continue;
        }
        if seen.insert(js_round(mode.hz) as i64) {
            out.push(*mode);
        }
    }
    if !seen.contains(&(js_round(current.hz) as i64)) {
        out.push(*current);
    }
    out.sort_by(|a, b| b.hz.total_cmp(&a.hz));
    out
}

/// One mode per resolution, largest first: each keeps the current refresh rate where that resolution has it, else
/// its highest (so changing the resolution never drops the screen to a low rate it was not at).
pub fn resolution_options(modes: &[DisplayMode], current: &DisplayMode) -> Vec<DisplayMode> {
    let keeps_rate = |mode: &DisplayMode| js_round(mode.hz) == js_round(current.hz);
    let mut best: IndexMap<(i64, i64), DisplayMode> = IndexMap::new();
    for mode in modes.iter().chain([current]) {
        match best.entry((mode.width, mode.height)) {
            Entry::Vacant(entry) => {
                entry.insert(*mode);
            }
            Entry::Occupied(mut entry) => {
                let kept = entry.get_mut();
                if !keeps_rate(kept) && (keeps_rate(mode) || mode.hz > kept.hz) {
                    *kept = *mode;
                }
            }
        }
    }
    let mut out: Vec<DisplayMode> = best.into_values().collect();
    out.sort_by(|a, b| {
        (b.width * b.height)
            .cmp(&(a.width * a.height))
            .then(b.width.cmp(&a.width))
    });
    out
}

pub fn same_mode(a: &DisplayMode, b: &DisplayMode) -> bool {
    a.width == b.width && a.height == b.height && js_round(a.hz) == js_round(b.hz)
}

/// Memory in use as a percentage, or None when unknown.
pub fn memory_percent(perf: Option<&PerfSample>) -> Option<f64> {
    let perf = perf?;
    let used = perf.memory_used_mb?;
    let total = perf.memory_total_mb.filter(|total| *total != 0.0)?;
    Some(used / total * 100.0)
}

/// What settings.performance.profiles[*].watts / boostWatts accept (the settings schema).
pub const PROFILE_WATTS_MIN: f64 = 3.0;
pub const PROFILE_WATTS_MAX: f64 = 200.0;

/// `{ min, max }`: the watts a slider offers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WattsRange {
    pub min: f64,
    pub max: f64,
}

/// A whole number of watts inside what the settings accept.
fn fit(watts: f64) -> f64 {
    js_round(watts)
        .max(PROFILE_WATTS_MIN)
        .min(PROFILE_WATTS_MAX)
}

/// The power helper's range for this PC, with a safe fallback when it did not say, inside what the settings accept: a
/// desktop CPU can report far more than 200 W (TDP x 2.5 without a PL max), which the settings would reject.
pub fn watts_range(watts: Option<&WattsBackendStatus>) -> WattsRange {
    let min = fit(watts.and_then(|w| w.min_watts).unwrap_or(5.0));
    let max = fit(watts.and_then(|w| w.max_watts).unwrap_or(30.0));
    if max > min {
        WattsRange { min, max }
    } else if min < PROFILE_WATTS_MAX {
        WattsRange {
            min,
            max: min + 1.0,
        }
    } else {
        WattsRange {
            min: min - 1.0,
            max: min,
        }
    }
}

/// The Custom profile with its watts turned on (a middle sustained limit and a boost about a third above it, inside
/// the range) or off (both None: PlayOut leaves the CPU's own limits).
pub fn with_watts(config: &PowerProfileConfig, on: bool, range: WattsRange) -> PowerProfileConfig {
    if !on {
        return PowerProfileConfig {
            watts: None,
            boost_watts: None,
            ..config.clone()
        };
    }
    let clamp = |w: f64| js_round(w).max(range.min).min(range.max);
    let watts = clamp(config.watts.unwrap_or((range.min + range.max) / 2.0));
    let boost_watts = clamp(config.boost_watts.unwrap_or(watts * 1.3)).max(watts);
    PowerProfileConfig {
        watts: Some(watts),
        boost_watts: Some(boost_watts),
        ..config.clone()
    }
}

/// Both watts limits as whole numbers inside what the settings accept (None stays None).
pub fn fit_watts(config: &PowerProfileConfig) -> PowerProfileConfig {
    PowerProfileConfig {
        watts: config.watts.map(fit),
        boost_watts: config.boost_watts.map(fit),
        ..config.clone()
    }
}

/// Set the sustained limit; the boost limit never stays below it.
pub fn set_sustained_watts(config: &PowerProfileConfig, watts: f64) -> PowerProfileConfig {
    PowerProfileConfig {
        watts: Some(watts),
        boost_watts: config.boost_watts.map(|boost| boost.max(watts)),
        ..config.clone()
    }
}

/// Set the boost limit; never below the sustained one.
pub fn set_boost_watts(config: &PowerProfileConfig, boost_watts: f64) -> PowerProfileConfig {
    PowerProfileConfig {
        boost_watts: Some(boost_watts.max(config.watts.unwrap_or(boost_watts))),
        ..config.clone()
    }
}

/// 'Spotify.exe' -> 'Spotify'; a packaged app's id keeps its readable part ('…SpotifyMusic_zpdnekdrzrea0!Spotify').
pub fn app_name(app: &str) -> String {
    let tail = app.rsplit('!').next().unwrap_or(app);
    let file = tail.rsplit('\\').next().unwrap_or(tail);
    let name = match file
        .len()
        .checked_sub(4)
        .and_then(|at| file.split_at_checked(at))
    {
        Some((name, extension)) if extension.eq_ignore_ascii_case(".exe") => name,
        _ => file,
    };
    if name.is_empty() { app } else { name }.to_string()
}

// --- overlay extras (shared overlay_extras) ----------------------------------------------------------

/// '60 FPS'.
fn fps_upper(fps: f64) -> String {
    tv(
        "overlay.fpsUpper",
        translate_vars! { "fps" => js_round(fps) },
    )
}

/// A frame rate limit: '∞' for unlimited (0), else '60 FPS'.
pub fn format_frame_limit(fps: i64) -> String {
    if fps > 0 {
        fps_upper(fps as f64)
    } else {
        "∞".to_string()
    }
}

/// The performance overlay tile's value: 'Off', 'Level 1' … 'Level 3'.
pub fn perf_overlay_label(level: PerfOverlayLevel) -> String {
    if level == PerfOverlayLevel::Off {
        return t("overlay.off");
    }
    tv(
        "overlay.extras.perfOverlay.level",
        translate_vars! { "level" => i64::from(level.as_u8()) },
    )
}

/// What a performance overlay level shows (the drawer's second line); None for Off.
pub fn perf_overlay_detail(level: PerfOverlayLevel) -> Option<String> {
    match level {
        PerfOverlayLevel::Off => None,
        PerfOverlayLevel::Fps => Some(t("overlay.extras.perfOverlay.level1")),
        PerfOverlayLevel::Detailed => Some(t("overlay.extras.perfOverlay.level2")),
        PerfOverlayLevel::Full => Some(t("overlay.extras.perfOverlay.level3")),
    }
}

/// The header's watts chip: '15 W' from the live reading, else Dynamic TDP's watts or the CPU's power now while the
/// watts backend is ready; None (the chip hides) when unknown.
pub fn watts_chip(
    live: Option<&LiveStats>,
    performance: Option<&PerformanceStatus>,
) -> Option<String> {
    let fallback = performance
        .filter(|p| p.watts.state == WattsBackendStatusState::Ready)
        .and_then(|p| {
            p.dynamic
                .as_ref()
                .and_then(|d| d.watts)
                .or(p.watts.current_watts)
        });
    live.and_then(|live| live.watts)
        .or(fallback)
        .filter(|watts| watts.is_finite())
        .map(|watts| format!("{} W", js_round(watts)))
}

/// The header's frame rate chip: '120 FPS', or None (the chip hides) when nothing is measured.
pub fn fps_chip(live: Option<&LiveStats>) -> Option<String> {
    live?.fps.filter(|fps| fps.is_finite()).map(fps_upper)
}

/// The frame rate chip's tooltip: where the reading comes from.
pub fn fps_chip_title(live: Option<&LiveStats>) -> String {
    t(match live.and_then(|live| live.fps_source) {
        Some(LiveStatsFpsSource::Rtss) => "overlay.header.fpsTitleRtss",
        Some(LiveStatsFpsSource::Presentmon) => "overlay.header.fpsTitleDynamic",
        None => "overlay.header.fpsTitle",
    })
}

/// The frame limit tile's detail: why it cannot act, the display it follows, or the program it applies to.
///
/// Reads `frame_limit` and `sync` only (the original took a Pick of those two).
pub fn frame_limit_detail(extras: &OverlayExtrasStatus) -> Option<String> {
    let OverlayExtrasStatus {
        frame_limit, sync, ..
    } = extras;
    if !frame_limit.available {
        return frame_limit.reason.clone();
    }
    if let Some(hz) = sync.hz.filter(|hz| sync.enabled && *hz != 0) {
        return Some(tv(
            "overlay.extras.frameLimit.followsDisplay",
            translate_vars! { "hz" => format_hz(hz as f64) },
        ));
    }
    frame_limit.exe.clone()
}

/// The sync tile's detail: why it cannot act, or the limit it sets while on.
pub fn sync_detail(sync: &SyncRefreshStatus) -> Option<String> {
    if !sync.available {
        return sync.reason.clone();
    }
    if !sync.enabled {
        return Some(t("overlay.extras.sync.followsRefresh"));
    }
    Some(match sync.hz.filter(|hz| *hz != 0) {
        Some(hz) => tv(
            "overlay.extras.sync.limit",
            translate_vars! { "hz" => format_hz(hz as f64) },
        ),
        None => t("overlay.extras.sync.followsDisplay"),
    })
}

/// The CPU boost tile's detail: why it cannot act, else the profile it changes ('Balanced (changed)').
pub fn cpu_boost_detail(boost: &CpuBoostStatus) -> Option<String> {
    if !boost.available {
        return boost.reason.clone();
    }
    let profile = profile_label(boost.profile?.into());
    Some(if boost.overridden {
        tv(
            "overlay.extras.cpuBoost.changed",
            translate_vars! { "profile" => profile },
        )
    } else {
        profile
    })
}

/// The Endurance Gaming tile's value: the driver's option label ('Auto, balanced'), or '—' when unknown.
pub fn endurance_value(eg: &IntelFeatureStatus) -> String {
    let value = eg.value.as_deref();
    if let Some(option) = eg.options.iter().find(|o| Some(o.key.as_str()) == value) {
        return option.label.clone();
    }
    if value == Some("off") {
        t("overlay.off")
    } else {
        "—".to_string()
    }
}

/// The Endurance Gaming tile's detail: why it cannot act (or the driver's last refusal), else what it does.
pub fn endurance_detail(eg: &IntelFeatureStatus) -> String {
    said(&eg.reason)
        .cloned()
        .unwrap_or_else(|| t("overlay.extras.endurance.detail"))
}
