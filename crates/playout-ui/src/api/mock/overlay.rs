//! The home button, the in-game overlay and what it controls, in the mock (docs/home-overlay.md): one Xbox pad,
//! Steam's and Game Bar's overrides following the settings, a combo capture that records View + Menu, power profiles
//! with a ready power helper (Dynamic TDP the default, with made-up frame rates and watts during a game; removing it
//! brings back the fallback profiles and installing it again takes a moment), a 1080p 120 Hz built-in screen, a media
//! session that plays three made-up tracks and a small music folder. `?overlay=1` opens the overlay at start (the
//! browser preview of the overlay window).
//!
//! The overlay extras (shared overlay_extras): RivaTuner 7.3.7 running, a per-game frame limit applied to
//! '<game title>.exe', "Sync FPS + refresh" following the mock display, the performance overlay level in the settings,
//! Auto HDR on (with Windows HDR on), the CPU boost of the profile in effect and Intel's Endurance Gaming as the
//! probed Arc driver offers it (Off or Auto with a mode; On is not listed).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Weak};

use futures::channel::oneshot;
use futures::future::Shared;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult, ApplyPowerProfileChoice, ApplyPowerProfileOptions};
use playout_shared::controller_wake::{ControllerWakeStatus, ControllerWakeStep};
use playout_shared::memory::{
    MemoryPassReason, MemoryPassResult, MemoryPassSteps, MemoryStatus, MemoryStep, MemoryStepState,
    MemorySystemTier, MemoryTier,
};
use playout_shared::overlay::{
    ComboCaptureEvent, DisplayMode, DisplayStatus, DynamicTdpStatus, DynamicTdpStatusState,
    HomeButtonStatus, HomeButtonStatusReader, HomeButtonStatusReaderState, MediaAction,
    MediaSession, MediaSessionStatus, MusicLibrary, MusicTrack, OverlayState, OverrideStatus,
    OverrideStatusState, PadButton, PadInfo, PerformanceStatus, PerformanceStatusSource,
    PowerChoice, PowerHelperState, PowerProfileId, WattsBackendStatus, WattsBackendStatusState,
};
use playout_shared::overlay_extras::{
    frame_limit_options, AutoHdrStatus, BoostPresetId, CpuBoostStatus, FrameLimitStatus,
    IntelFeatureStatus, IntelFeatureStatusOption, IntelGraphicsStatus, LiveStats,
    LiveStatsFpsSource, OverlayExtrasStatus, PerfOverlayLevel, PerfOverlayStatus, RtssStatus,
    RtssStatusState, SyncRefreshStatus, FRAME_LIMIT_MAX,
};
use playout_shared::types::{
    Game, GameUserDataPerformance, PerformanceSettings, PerformanceSettingsDefaultProfile,
    PerformanceSettingsPatch, PlayOutEvent, PlayOutEventName, Settings, SettingsPatch,
};
use regex::Regex;
use tracing::info;

use super::emitter::MockEmitter;
use super::metadata_cloud::iso_now;
use super::MockGames;
use crate::lib::format::intl::{is_js_whitespace, js_round};
use crate::rt::{self, Timer};

/// The options the probed Arc B390 driver lists for Endurance Gaming (the core's intel graphics).
pub static MOCK_ENDURANCE_OPTIONS: LazyLock<Vec<IntelFeatureStatusOption>> = LazyLock::new(|| {
    [
        ("off", "Off"),
        ("auto:performance", "Auto, better performance"),
        ("auto:balanced", "Auto, balanced"),
        ("auto:battery", "Auto, maximum battery"),
    ]
    .into_iter()
    .map(|(key, label)| IntelFeatureStatusOption {
        key: key.into(),
        label: label.into(),
    })
    .collect()
});

pub struct OverlayMockDeps {
    pub emitter: MockEmitter,
    pub settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    /// Save a settings change (the mock's own update_settings: it persists and emits settings:changed).
    pub update_settings: Arc<dyn Fn(SettingsPatch) + Send + Sync>,
    pub games: MockGames,
    /// The running game's id, or None.
    pub running_game_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// End the running session (Quit game).
    pub end_session: Arc<dyn Fn() + Send + Sync>,
    /// `?overlay=1`: the overlay starts open.
    pub open_at_start: bool,
}

pub const MOCK_MUSIC_FOLDER: &str = "C:\\Users\\Player\\Music";
pub const MOCK_RTSS_VERSION: &str = "7.3.7";
pub const MOCK_CLASH: &str =
    "Winhanced also controls RivaTuner; PlayOut changes only each game’s own profile, never the global one. (mock)";
const AUTO_HDR_NOTE: &str = "Applies to PlayOut games started next, only while they run";
/// Windows HDR is on for the mock's display.
const HDR_ON: bool = true;
/// Without a frame limit the made-up game runs at about this rate.
const UNLIMITED_FPS: i64 = 90;

/// RivaTuner's profile name for a game: its title as a file name, '.exe' added ('Halo: Reach' -> 'Halo Reach.exe').
pub fn mock_game_exe(title: &str) -> String {
    let allowed: String = title
        .chars()
        .filter(|c| !"\\/:*?\"<>|".contains(*c))
        .collect();
    let name = allowed
        .split(is_js_whitespace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    format!("{}.exe", if name.is_empty() { "Game" } else { &name })
}

const HELPER_INSTALL_MS: u64 = 1_200;
/// How long the made-up memory cleanup takes.
pub const MOCK_MEMORY_PASS_MS: u64 = 900;

/// What a combo capture reports, and when.
fn capture_steps() -> [(u64, ComboCaptureEvent); 3] {
    use PadButton::{Menu, View};
    let event = |held: &[PadButton], done: Option<&[PadButton]>| ComboCaptureEvent {
        held: held.to_vec(),
        done: done.map(<[PadButton]>::to_vec),
    };
    [
        (500, event(&[View], None)),
        (900, event(&[View, Menu], None)),
        (1_800, event(&[], Some(&[View, Menu]))),
    ]
}

fn modes() -> Vec<DisplayMode> {
    [1920, 1600, 1280]
        .into_iter()
        .flat_map(|width| {
            [120.0, 60.0].map(|hz| DisplayMode {
                width,
                height: width * 9 / 16,
                hz,
            })
        })
        .collect()
}

/// Title, artist and album of what the media session plays.
const MEDIA_TRACKS: [(&str, &str, &str); 3] = [
    ("Night Drive", "The Mock Ensemble", "Sample Sessions"),
    ("Low Orbit", "The Mock Ensemble", "Sample Sessions"),
    ("Paper Lanterns", "Placeholder Trio", "Test Pressing"),
];

/// JS `encodeURIComponent`: everything but letters, digits and `-_.!~*'()` percent-encoded as UTF-8.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Album art as a data: URL (a gradient square), as SMTC hands it over.
static MEDIA_ART: LazyLock<String> = LazyLock::new(|| {
    format!(
        "data:image/svg+xml,{}",
        encode_uri_component(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#7b2ff7"/><stop offset="1" stop-color="#f107a3"/></linearGradient></defs><rect width="100" height="100" fill="url(#g)"/></svg>"##
        )
    )
});

const MUSIC_FILES: [&str; 9] = [
    "Placeholder Trio/Test Pressing/01 Opening.mp3",
    "Placeholder Trio/Test Pressing/02 Paper Lanterns.mp3",
    "Placeholder Trio/Test Pressing/03 Second Wind.flac",
    "The Mock Ensemble/Sample Sessions/01 Night Drive.mp3",
    "The Mock Ensemble/Sample Sessions/02 Low Orbit.mp3",
    "The Mock Ensemble/Sample Sessions/03 Long Way Home.m4a",
    "Game Soundtracks/Boss Theme.ogg",
    "Game Soundtracks/Menu Loop.opus",
    "Rain on the Window.wav",
];

static FILE_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.[^.]+$").expect("static regex"));
static TRACK_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+\s+").expect("static regex"));

fn music_tracks() -> Vec<MusicTrack> {
    MUSIC_FILES
        .iter()
        .map(|path| {
            let mut parts = path.rsplit('/');
            let file = parts.next().unwrap_or(path);
            let name = FILE_EXTENSION.replace(file, "");
            MusicTrack {
                path: path.to_string(),
                title: TRACK_NUMBER.replace(&name, "").into_owned(),
                folder: parts.next().unwrap_or("").to_string(),
            }
        })
        .collect()
}

/// The profiles that stand in for Dynamic TDP while there is no power helper.
fn is_fallback(choice: PowerChoice) -> bool {
    matches!(
        choice,
        PowerChoice::Silent | PowerChoice::Balanced | PowerChoice::Performance
    )
}

/// As the core: with the helper 'auto' and the fallback profiles are Dynamic TDP; without, 'auto' is Off and
/// 'dynamic' Balanced.
fn resolve_choice(
    choice: PerformanceSettingsDefaultProfile,
    helper_ready: bool,
) -> Option<PowerChoice> {
    if choice == PerformanceSettingsDefaultProfile::Auto {
        return helper_ready.then_some(PowerChoice::Dynamic);
    }
    // None: 'none'.
    let choice = choice.as_power_choice()?;
    Some(match choice {
        PowerChoice::Dynamic if !helper_ready => PowerChoice::Balanced,
        fallback if helper_ready && is_fallback(fallback) => PowerChoice::Dynamic,
        other => other,
    })
}

/// Dynamic TDP, simulated: a game that runs at ~4.2 fps per watt up to 75 fps; the watts move 1 W a second toward the
/// target, the frame rate wobbles a little.
#[derive(Clone, Copy)]
struct Sim {
    watts: f64,
    /// 0: nothing measured yet.
    fps: f64,
}

const SIM_START: Sim = Sim {
    watts: 18.0,
    fps: 0.0,
};

/// How far from the target the frame rate may be.
fn sim_band(target: f64) -> f64 {
    (target * 0.05).max(2.0)
}

/// A cleanup pass that everyone who asks meanwhile waits for.
type MemoryRun = Shared<oneshot::Receiver<MemoryStatus>>;

struct State {
    // home button
    capture_timers: Vec<Timer>,
    steam_applied: bool,
    // overlay
    overlay: OverlayState,
    // performance
    watts: WattsBackendStatus,
    active: Option<PowerChoice>,
    source: Option<PerformanceStatusSource>,
    /// The choice in effect as it was saved (the core's `chosen`): it applies again when the helper comes or goes.
    chosen: PerformanceSettingsDefaultProfile,
    manual_target: Option<i64>,
    sim: Sim,
    sim_timer: Option<Timer>,
    // display
    current: DisplayMode,
    // overlay extras
    /// Each game's remembered frame limit (0 = unlimited is not kept), by game id or 'exe:<name>' (the core's store).
    frame_limits: HashMap<String, i64>,
    auto_hdr: bool,
    last_extras: Option<OverlayExtrasStatus>,
    // memory
    memory_last: Option<MemoryPassResult>,
    memory_run: Option<MemoryRun>,
    // media
    media_index: usize,
    media_status: MediaSessionStatus,
    endurance: String,
}

impl State {
    fn helper_ready(&self) -> bool {
        self.watts.state == WattsBackendStatusState::Ready
    }

    /// Dynamic TDP is what a game runs with now.
    fn simulates(&self, game_runs: bool) -> bool {
        self.active == Some(PowerChoice::Dynamic) && game_runs && self.helper_ready()
    }

    /// Forget the simulation; its timer, to be cleared.
    fn stop_sim(&mut self) -> Option<Timer> {
        self.sim = SIM_START;
        self.sim_timer.take()
    }

    fn target_fps(&self, game: Option<&Game>, performance: &PerformanceSettings) -> i64 {
        let own = game
            .and_then(own_target_fps)
            .filter(|_| self.source == Some(PerformanceStatusSource::Game));
        // PORT-NOTE: TS fell back to DYNAMIC_FPS.default for settings without a `dynamic`; the field is always there.
        own.or(self.manual_target)
            .unwrap_or(performance.dynamic.target_fps)
    }

    fn dynamic_status(&self, game_runs: bool, target_fps: i64) -> Option<DynamicTdpStatus> {
        if self.active != Some(PowerChoice::Dynamic) {
            return None;
        }
        let status = |state: DynamicTdpStatusState| DynamicTdpStatus {
            target_fps,
            state,
            fps: None,
            frame_time_ms: None,
            watts: None,
        };
        if !game_runs {
            return Some(status(DynamicTdpStatusState::Idle));
        }
        let Sim { watts, fps } = self.sim;
        if fps == 0.0 {
            return Some(DynamicTdpStatus {
                watts: Some(watts),
                ..status(DynamicTdpStatusState::Measuring)
            });
        }
        let target = target_fps as f64;
        let band = sim_band(target);
        let state = if fps < target - band {
            if watts >= 30.0 {
                DynamicTdpStatusState::Max
            } else if fps >= 74.0 {
                DynamicTdpStatusState::Plateau
            } else {
                DynamicTdpStatusState::Raising
            }
        } else if fps > target + band {
            DynamicTdpStatusState::Lowering
        } else {
            DynamicTdpStatusState::Holding
        };
        Some(DynamicTdpStatus {
            fps: Some(js_round(fps * 10.0) / 10.0),
            frame_time_ms: Some(js_round((1000.0 / fps) * 100.0) / 100.0),
            watts: Some(watts),
            ..status(state)
        })
    }
}

/// The game's own Dynamic TDP target (0 counts as none).
fn own_target_fps(game: &Game) -> Option<i64> {
    let own = game.user.performance.as_ref()?;
    own.target_fps.filter(|fps| *fps != 0)
}

/// What the frame limit applies to.
struct ExtrasTarget {
    key: String,
    exe: String,
    game_id: Option<String>,
}

struct Inner {
    deps: OverlayMockDeps,
    state: Mutex<State>,
    /// For timers and listeners, which must not keep the mock alive.
    me: Weak<Inner>,
}

/// The overlay's part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct OverlayApi {
    inner: Arc<Inner>,
}

/// What [`create_overlay_mock`] returns.
#[derive(Clone)]
pub struct OverlayMock {
    pub api: OverlayApi,
}

pub fn create_overlay_mock(deps: OverlayMockDeps) -> OverlayMock {
    let settings = (deps.settings)();
    let chosen = settings.performance.default_profile;
    // The power helper is ready at the start.
    let active = resolve_choice(chosen, true);
    let overlay = if deps.open_at_start {
        OverlayState {
            open: true,
            game_id: (deps.running_game_id)(),
            ..Default::default()
        }
    } else {
        OverlayState::default()
    };
    let state = State {
        capture_timers: Vec::new(),
        steam_applied: home_status(&settings).steam.state == OverrideStatusState::Applied,
        overlay,
        watts: WattsBackendStatus {
            state: WattsBackendStatusState::Ready,
            method: Some("ryzen-smu".into()),
            cpu: Some("AMD Ryzen Z1 Extreme (mock)".into()),
            min_watts: Some(5.0),
            max_watts: Some(30.0),
            current_watts: None,
            helper_version: Some(2),
            message: None,
        },
        active,
        source: active.map(|_| PerformanceStatusSource::Default),
        chosen,
        manual_target: None,
        sim: SIM_START,
        sim_timer: None,
        current: DisplayMode {
            width: 1920,
            height: 1080,
            hz: 120.0,
        },
        frame_limits: HashMap::new(),
        auto_hdr: true,
        last_extras: None,
        memory_last: None,
        memory_run: None,
        media_index: 0,
        media_status: MediaSessionStatus::Playing,
        endurance: "off".into(),
    };
    let inner = Arc::new_cyclic(|me| Inner {
        deps,
        state: Mutex::new(state),
        me: me.clone(),
    });

    // A game starting or ending changes the target (and whether the performance overlay draws).
    for event in [
        PlayOutEventName::SessionStarted,
        PlayOutEventName::SessionEnded,
    ] {
        let me = inner.me.clone();
        let _ = inner.deps.emitter.on(event, move |_| {
            if let Some(inner) = me.upgrade() {
                inner.push_extras();
            }
        });
    }
    OverlayMock {
        api: OverlayApi { inner },
    }
}

fn home_status(settings: &Settings) -> HomeButtonStatus {
    let input = &settings.input;
    let combo = &input.home_combo;
    let guide = input.home_button_enabled && combo.contains(&PadButton::Guide);
    let override_ = |wanted: bool| OverrideStatus {
        state: if wanted {
            OverrideStatusState::Applied
        } else {
            OverrideStatusState::Off
        },
        message: None,
    };
    let view_menu =
        combo.len() == 2 && combo.contains(&PadButton::View) && combo.contains(&PadButton::Menu);
    HomeButtonStatus {
        enabled: input.home_button_enabled,
        reader: HomeButtonStatusReader {
            state: HomeButtonStatusReaderState::Running,
            message: None,
        },
        pads: vec![PadInfo {
            id: "xinput:0".into(),
            name: "Xbox Wireless Controller".into(),
            buttons: 0,
            axes: None,
            triggers: None,
        }],
        steam: override_(guide && input.home_override_steam),
        game_bar: override_(input.home_button_enabled && input.home_override_game_bar),
        clash: view_menu.then(|| {
            "Winhanced also opens its overlay on View + Menu: both would open. (mock)".to_string()
        }),
    }
}

/// A performance settings change, as a whole patch.
fn performance_patch(patch: PerformanceSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        performance: Some(patch),
        ..Default::default()
    }
}

impl Inner {
    fn log(&self, message: &str) {
        info!("[mock overlay] {message}");
    }

    fn settings(&self) -> Settings {
        (self.deps.settings)()
    }

    fn running_game_id(&self) -> Option<String> {
        (self.deps.running_game_id)()
    }

    fn running_game(&self) -> Option<Game> {
        let id = self.running_game_id()?;
        self.deps.games.lock().get(&id).cloned()
    }

    // --- home button --------------------------------------------------------------

    fn stop_capture(&self) {
        let timers = std::mem::take(&mut self.state.lock().capture_timers);
        for timer in timers {
            rt::clear_timeout(timer);
        }
    }

    fn start_capture(&self) {
        self.stop_capture();
        for (at_ms, event) in capture_steps() {
            let emitter = self.deps.emitter.clone();
            let timer = rt::set_timeout(at_ms, move || {
                emitter.emit(PlayOutEvent::HomeCapture(event));
            });
            self.state.lock().capture_timers.push(timer);
        }
    }

    // --- overlay --------------------------------------------------------------------

    fn is_open(&self) -> bool {
        self.state.lock().overlay.open
    }

    fn set_overlay(&self, open: bool) {
        let overlay = if open {
            let game_id = self.running_game_id();
            OverlayState {
                open,
                program: game_id.is_none().then(|| "explorer.exe".to_string()),
                game_id,
                ..Default::default()
            }
        } else {
            OverlayState::default()
        };
        self.state.lock().overlay = overlay.clone();
        self.deps.emitter.emit(PlayOutEvent::OverlayState(overlay));
    }

    // --- performance ----------------------------------------------------------------

    /// The helper came or went: the default (or the saved pick) goes on as it applies now.
    fn re_effect(&self) {
        let default_profile = self.settings().performance.default_profile;
        let mut state = self.state.lock();
        let ready = state.helper_ready();
        let follows_default = match state.source {
            Some(source) => source == PerformanceStatusSource::Default,
            None => state.chosen != PerformanceSettingsDefaultProfile::None,
        };
        if follows_default {
            state.chosen = default_profile;
            state.active = resolve_choice(default_profile, ready);
            state.source = state.active.map(|_| PerformanceStatusSource::Default);
        } else if state.source.is_some() {
            state.active = resolve_choice(state.chosen, ready);
        }
    }

    fn sim_tick(&self) {
        let game = self.running_game();
        let performance = self.settings().performance;
        let stopped = {
            let mut state = self.state.lock();
            if state.simulates(game.is_some()) {
                let target = state.target_fps(game.as_ref(), &performance) as f64;
                let band = sim_band(target);
                let sim = &mut state.sim;
                if sim.fps != 0.0 && sim.fps < target - band && sim.fps < 74.0 {
                    sim.watts = (sim.watts + 1.0).min(30.0);
                } else if sim.fps > target + band {
                    sim.watts = (sim.watts - 1.0).max(5.0);
                }
                sim.fps = (sim.watts * 4.2).min(75.0) * (0.97 + rand::random::<f64>() * 0.06);
                None
            } else {
                state.stop_sim()
            }
        };
        rt::clear_interval(stopped);
        self.push_performance();
    }

    /// Run the simulation while Dynamic TDP holds a game's frame rate, and only then.
    fn sync_sim(&self) {
        let game_runs = self.running_game().is_some();
        let (wanted, running) = {
            let state = self.state.lock();
            (state.simulates(game_runs), state.sim_timer.is_some())
        };
        if wanted && !running {
            let me = self.me.clone();
            let timer = rt::set_interval(1_000, move || {
                if let Some(inner) = me.upgrade() {
                    inner.sim_tick();
                }
            });
            self.state.lock().sim_timer = Some(timer);
        } else if !wanted && running {
            let timer = self.state.lock().stop_sim();
            rt::clear_interval(timer);
        }
    }

    fn performance_status(&self) -> PerformanceStatus {
        self.sync_sim();
        let game = self.running_game();
        let performance = self.settings().performance;
        let state = self.state.lock();
        let profile_watts = state
            .active
            .and_then(|active| active.profile_id())
            .and_then(|id| performance.profiles.get(&id))
            .and_then(|profile| profile.watts);
        let dynamic = state.dynamic_status(
            game.is_some(),
            state.target_fps(game.as_ref(), &performance),
        );
        // As the core: a fallback profile saved before the helper runs, and shows, as Dynamic TDP with it.
        let saved = game
            .as_ref()
            .and_then(|game| game.user.performance.as_ref())
            .map(|own| own.profile);
        let game_profile = saved.map(|saved| {
            if state.helper_ready() && is_fallback(saved) {
                PowerChoice::Dynamic
            } else {
                saved
            }
        });
        let mut watts = state.watts.clone();
        if state.helper_ready() {
            let set = dynamic.as_ref().and_then(|dynamic| dynamic.watts);
            watts.current_watts = Some(set.or(profile_watts).unwrap_or(15.0));
        }
        PerformanceStatus {
            active: state.active,
            source: state.source,
            game_id: game.as_ref().map(|game| game.id.clone()),
            game_profile,
            game_target_fps: game
                .as_ref()
                .filter(|_| game_profile == Some(PowerChoice::Dynamic))
                .and_then(own_target_fps),
            watts,
            helper: Some(if state.helper_ready() {
                PowerHelperState::Ready
            } else {
                PowerHelperState::Missing
            }),
            dynamic,
            error: None,
        }
    }

    fn push_performance(&self) -> PerformanceStatus {
        let status = self.performance_status();
        self.deps
            .emitter
            .emit(PlayOutEvent::PerformanceStatus(status.clone()));
        // The CPU boost tile follows the profile in effect.
        self.push_extras();
        status
    }

    // --- display --------------------------------------------------------------------

    fn display_status(&self) -> DisplayStatus {
        DisplayStatus {
            name: "Built-in display (mock)".into(),
            current: self.state.lock().current,
            modes: modes(),
        }
    }

    // --- overlay extras -------------------------------------------------------------------

    /// What the frame limit applies to: the running game, else the program the overlay is open over.
    fn extras_target(&self) -> Option<ExtrasTarget> {
        if let Some(game) = self.running_game() {
            return Some(ExtrasTarget {
                key: game.id.clone(),
                exe: mock_game_exe(&game.title),
                game_id: Some(game.id),
            });
        }
        let state = self.state.lock();
        let program = state.overlay.program.as_ref()?;
        (state.overlay.open && !program.is_empty()).then(|| ExtrasTarget {
            key: format!("exe:{}", program.to_lowercase()),
            exe: program.clone(),
            game_id: None,
        })
    }

    /// Why the frame limit cannot be changed now.
    fn limit_reason(&self) -> Option<String> {
        if !self.state.lock().helper_ready() {
            Some("Needs the power helper (Settings › System)".into())
        } else if self.extras_target().is_none() {
            Some("Start a game first".into())
        } else {
            None
        }
    }

    fn cpu_boost_status(&self) -> CpuBoostStatus {
        let performance = self.settings().performance;
        let active = self.state.lock().active;
        let unavailable = |reason: &str| CpuBoostStatus {
            enabled: false,
            available: false,
            reason: Some(reason.into()),
            profile: active,
            overridden: false,
        };
        let Some(choice) = active else {
            return unavailable("Choose a power profile first");
        };
        let Some(profile) = choice.profile_id() else {
            return unavailable("Managed by Dynamic TDP");
        };
        // Custom has no override: its own boost is edited.
        let own = BoostPresetId::from_profile(profile)
            .and_then(|preset| performance.boost_overrides.get(&preset).copied());
        CpuBoostStatus {
            enabled: own.unwrap_or_else(|| profile_boost(&performance, profile)),
            available: true,
            reason: None,
            profile: active,
            overridden: own.is_some(),
        }
    }

    fn extras_status(&self) -> OverlayExtrasStatus {
        let performance = self.settings().performance;
        let sync = performance.sync_fps_to_refresh;
        let target = self.extras_target();
        let reason = self.limit_reason();
        let cpu_boost = self.cpu_boost_status();
        let game_runs = self.running_game().is_some();
        let state = self.state.lock();
        let hz = js_round(state.current.hz) as i64;
        let chosen = target
            .as_ref()
            .and_then(|target| state.frame_limits.get(&target.key).copied())
            .unwrap_or(0);
        OverlayExtrasStatus {
            rtss: RtssStatus {
                state: RtssStatusState::Running,
                version: Some(MOCK_RTSS_VERSION.into()),
            },
            // The browser preview shows every tile (the app offers these only after the in-game check).
            rtss_tiles: true,
            osd_tile: true,
            frame_limit: FrameLimitStatus {
                available: reason.is_none(),
                reason: reason.clone(),
                fps: if sync && target.is_some() { hz } else { chosen },
                chosen,
                options: frame_limit_options(Some(state.current.hz)),
                exe: target.as_ref().map(|target| target.exe.clone()),
                game_id: target.and_then(|target| target.game_id),
            },
            sync: SyncRefreshStatus {
                enabled: sync,
                available: reason.is_none(),
                reason,
                hz: Some(hz),
            },
            perf_overlay: PerfOverlayStatus {
                level: performance.perf_overlay,
                available: true,
                reason: None,
                drawing: performance.perf_overlay != PerfOverlayLevel::Off && game_runs,
            },
            auto_hdr: AutoHdrStatus {
                enabled: Some(state.auto_hdr),
                hdr_on: Some(HDR_ON),
                available: HDR_ON,
                reason: None,
                note: AUTO_HDR_NOTE.into(),
            },
            cpu_boost,
            clash: Some(MOCK_CLASH.into()),
        }
    }

    /// Emit 'overlay:extras' when the status changed (like the core, which compares before emitting).
    fn push_extras(&self) -> OverlayExtrasStatus {
        let status = self.extras_status();
        let changed = {
            let mut state = self.state.lock();
            let changed = state.last_extras.as_ref() != Some(&status);
            if changed {
                state.last_extras = Some(status.clone());
            }
            changed
        };
        if changed {
            self.deps
                .emitter
                .emit(PlayOutEvent::OverlayExtras(status.clone()));
        }
        status
    }

    /// What the frame limit applies to, or why it cannot be changed now.
    fn require_target(&self) -> ApiResult<ExtrasTarget> {
        if let Some(reason) = self.limit_reason() {
            return Err(ApiError::new(reason));
        }
        self.extras_target()
            .ok_or_else(|| ApiError::new("Start a game first"))
    }

    fn save_performance(&self, patch: PerformanceSettingsPatch) {
        (self.deps.update_settings)(performance_patch(patch));
    }

    /// The game's frame rate: near the limit in effect (or about 90 without one), with a little jitter.
    fn live_stats(&self) -> LiveStats {
        if self.running_game().is_none() {
            return LiveStats {
                fps: None,
                frame_time_ms: None,
                fps_source: None,
                watts: None,
            };
        }
        let limit = self.extras_status().frame_limit.fps;
        let base = (if limit > 0 { limit } else { UNLIMITED_FPS }) as f64;
        let fps = js_round(base * (0.95 + rand::random::<f64>() * 0.05)).max(1.0);
        let perf = self.performance_status();
        let watts = if perf.watts.state == WattsBackendStatusState::Ready {
            let set = perf.dynamic.as_ref().and_then(|dynamic| dynamic.watts);
            set.or(perf.watts.current_watts)
        } else {
            None
        };
        LiveStats {
            fps: Some(fps),
            frame_time_ms: Some(js_round(10_000.0 / fps) / 10.0),
            fps_source: Some(LiveStatsFpsSource::Rtss),
            watts: watts.map(js_round),
        }
    }

    // --- memory (Settings › System, "Free up memory while PlayOut is running") ---------
    // A made-up pass: system-wide while the mock power helper is installed, this user's programs only without it.

    fn memory_status(&self) -> MemoryStatus {
        let enabled = self.settings().performance.memory.enabled;
        let state = self.state.lock();
        MemoryStatus {
            enabled,
            running: state.memory_run.is_some(),
            system_wide: if state.helper_ready() {
                MemorySystemTier::Ready
            } else {
                MemorySystemTier::Missing
            },
            last: state.memory_last.clone(),
        }
    }

    fn push_memory(&self) -> MemoryStatus {
        let status = self.memory_status();
        self.deps
            .emitter
            .emit(PlayOutEvent::MemoryStatus(status.clone()));
        status
    }

    fn mock_memory_pass(&self) -> MemoryPassResult {
        let system = self.state.lock().helper_ready();
        let before = 2_140.0;
        let freed = if system { 1_843.0 } else { 640.0 };
        let done = MemoryStep {
            state: MemoryStepState::Done,
            detail: None,
            ms: None,
        };
        let in_system = system.then(|| done.clone());
        MemoryPassResult {
            at: iso_now(),
            reason: MemoryPassReason::Manual,
            tier: if system {
                MemoryTier::System
            } else {
                MemoryTier::User
            },
            before_available_mb: before,
            after_available_mb: before + freed,
            freed_mb: freed,
            trimmed: if system { 96 } else { 41 },
            skipped: 118,
            denied: if system { 7 } else { 62 },
            steps: MemoryPassSteps {
                working_sets: done,
                modified_list: in_system.clone(),
                low_priority_standby: in_system.clone(),
                standby: system.then(|| MemoryStep {
                    state: MemoryStepState::Skipped,
                    detail: Some("enough memory is free".into()),
                    ms: None,
                }),
                combine: in_system,
            },
            duration_ms: None,
            error: None,
        }
    }

    /// Start a pass, or join the one that is running, as in the core.
    fn memory_run(&self) -> MemoryRun {
        let (done, run) = {
            let mut state = self.state.lock();
            if let Some(run) = &state.memory_run {
                return run.clone();
            }
            let (done, run) = oneshot::channel();
            let run = run.shared();
            state.memory_run = Some(run.clone());
            (done, run)
        };
        let me = self.me.clone();
        rt::set_timeout(MOCK_MEMORY_PASS_MS, move || {
            let Some(inner) = me.upgrade() else { return };
            let last = inner.mock_memory_pass();
            inner.log(&format!("freeMemoryNow() {} {}", last.tier, last.freed_mb));
            {
                let mut state = inner.state.lock();
                state.memory_last = Some(last);
                state.memory_run = None;
            }
            let _ = done.send(inner.push_memory());
        });
        run
    }

    // --- media -------------------------------------------------------------------------

    fn media_session(&self) -> MediaSession {
        let state = self.state.lock();
        let (title, artist, album) = MEDIA_TRACKS[state.media_index];
        MediaSession {
            app: "Spotify.exe".into(),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            status: state.media_status,
            art: Some(MEDIA_ART.clone()),
            can_next: true,
            can_previous: true,
        }
    }

    fn intel_status(&self) -> IntelGraphicsStatus {
        IntelGraphicsStatus {
            endurance_gaming: Some(IntelFeatureStatus {
                supported: true,
                value: Some(self.state.lock().endurance.clone()),
                options: MOCK_ENDURANCE_OPTIONS.clone(),
                reason: None,
                absent: None,
            }),
            frame_gen_override: None,
        }
    }
}

/// A profile's own CPU boost.
fn profile_boost(performance: &PerformanceSettings, profile: PowerProfileId) -> bool {
    performance
        .profiles
        .get(&profile)
        .is_some_and(|config| config.cpu_boost)
}

impl OverlayApi {
    pub async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus> {
        Ok(home_status(&self.inner.settings()))
    }

    pub async fn start_combo_capture(&self) -> ApiResult<()> {
        self.inner.start_capture();
        Ok(())
    }

    pub async fn stop_combo_capture(&self) -> ApiResult<()> {
        self.inner.stop_capture();
        Ok(())
    }

    pub async fn open_overlay(&self) -> ApiResult<()> {
        self.inner.set_overlay(true);
        Ok(())
    }

    pub async fn close_overlay(&self) -> ApiResult<()> {
        self.inner.set_overlay(false);
        Ok(())
    }

    pub async fn get_overlay_state(&self) -> ApiResult<OverlayState> {
        Ok(self.inner.state.lock().overlay.clone())
    }

    pub async fn show_play_out(&self) -> ApiResult<()> {
        self.inner
            .log("showPlayOut(): PlayOut would come to the front");
        if self.inner.is_open() {
            self.inner.set_overlay(false);
        }
        Ok(())
    }

    pub async fn quit_running_game(&self) -> ApiResult<bool> {
        let running = self.inner.running_game_id().is_some();
        if running {
            (self.inner.deps.end_session)();
        }
        if self.inner.is_open() {
            self.inner.set_overlay(false);
        }
        Ok(running)
    }

    pub async fn get_performance_status(&self) -> ApiResult<PerformanceStatus> {
        Ok(self.inner.performance_status())
    }

    pub async fn apply_power_profile(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus> {
        let inner = &self.inner;
        let choice = profile.profile().copied();
        let chosen = choice.map_or(
            PerformanceSettingsDefaultProfile::None,
            PerformanceSettingsDefaultProfile::from,
        );
        let helper_ready = {
            let mut state = inner.state.lock();
            let ready = state.helper_ready();
            state.active = resolve_choice(chosen, ready);
            state.chosen = chosen;
            state.source = state.active.map(|_| PerformanceStatusSource::Manual);
            ready
        };
        let wanted = options.and_then(|o| o.target_fps).map(i64::from);
        let kept = match (for_game.flatten(), choice) {
            (Some(id), Some(choice)) => {
                // With the helper a fallback profile is kept as Dynamic TDP (what it runs as).
                let saved = if helper_ready && is_fallback(choice) {
                    PowerChoice::Dynamic
                } else {
                    choice
                };
                let mut games = inner.deps.games.lock();
                let kept = games.get_mut(id).map(|game| {
                    let (had, unknown) = match game.user.performance.take() {
                        Some(before) => (before.target_fps, before.unknown),
                        None => (None, Default::default()),
                    };
                    game.user.performance = Some(GameUserDataPerformance {
                        profile: saved,
                        target_fps: wanted.or(had).filter(|_| saved == PowerChoice::Dynamic),
                        unknown,
                    });
                });
                kept
            }
            _ => None,
        };
        if kept.is_some() {
            inner.state.lock().source = Some(PerformanceStatusSource::Game);
        } else if for_game.is_none() && choice == Some(PowerChoice::Dynamic) && wanted.is_some() {
            inner.state.lock().manual_target = wanted;
        } else if for_game == Some(None) {
            if let Some(id) = inner.running_game_id() {
                if let Some(game) = inner.deps.games.lock().get_mut(&id) {
                    game.user.performance = None;
                }
            }
        }
        inner.log(&format!(
            "applyPowerProfile({chosen}, {})",
            match for_game {
                None => "undefined",
                Some(None) => "null",
                Some(Some(id)) => id,
            }
        ));
        Ok(inner.push_performance())
    }

    pub async fn install_power_helper(&self) -> ApiResult<PerformanceStatus> {
        rt::sleep_ms(HELPER_INSTALL_MS).await;
        {
            let mut state = self.inner.state.lock();
            state.watts.state = WattsBackendStatusState::Ready;
            state.watts.helper_version = Some(2);
        }
        // 'auto', 'dynamic' and a fallback profile run as Dynamic TDP once the helper is ready.
        self.inner.re_effect();
        self.inner.push_memory();
        Ok(self.inner.push_performance())
    }

    pub async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus> {
        {
            let mut state = self.inner.state.lock();
            state.watts.state = WattsBackendStatusState::NotInstalled;
            state.watts.helper_version = None;
        }
        // What ran as Dynamic TDP goes back to what it is without the helper (a fallback profile as itself).
        self.inner.re_effect();
        self.inner.push_memory();
        Ok(self.inner.push_performance())
    }

    pub async fn get_memory_status(&self) -> ApiResult<MemoryStatus> {
        Ok(self.inner.memory_status())
    }

    /// A PC with an Xbox Wireless Adapter and a controller paired to it; on when the setting is.
    pub async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus> {
        let adapter = vec!["Xbox Wireless Adapter for Windows".to_string()];
        let enabled = self.inner.settings().system.controller_wake;
        Ok(ControllerWakeStatus {
            enabled,
            capable: adapter.clone(),
            armed: if enabled { adapter.clone() } else { Vec::new() },
            programmable: adapter,
            readable: true,
            adapter: true,
            step: ControllerWakeStep::Idle,
        })
    }

    pub async fn free_memory_now(&self) -> ApiResult<MemoryStatus> {
        let run = self.inner.memory_run();
        self.inner.push_memory();
        // Err: the window closed under the pass.
        Ok(run
            .await
            .unwrap_or_else(|_canceled| self.inner.memory_status()))
    }

    pub async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>> {
        Ok(Some(self.inner.display_status()))
    }

    pub async fn set_display_mode(&self, mode: DisplayMode) -> ApiResult<Option<DisplayStatus>> {
        if modes().contains(&mode) {
            self.inner.state.lock().current = mode;
        }
        // Sync FPS + refresh: the limit follows the new rate.
        self.inner.push_extras();
        Ok(Some(self.inner.display_status()))
    }

    pub async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus> {
        Ok(self.inner.extras_status())
    }

    pub async fn get_live_stats(&self) -> ApiResult<LiveStats> {
        Ok(self.inner.live_stats())
    }

    // PORT-NOTE: TS also refused a negative or fractional limit; the argument is a whole number here.
    pub async fn set_frame_limit(&self, fps: u32) -> ApiResult<OverlayExtrasStatus> {
        let inner = &self.inner;
        let fps = i64::from(fps);
        if fps > FRAME_LIMIT_MAX {
            return Err(ApiError::new("Not a frame rate limit"));
        }
        let target = inner.require_target()?;
        // An explicit pick turns sync off, so the pick sticks.
        if inner.settings().performance.sync_fps_to_refresh {
            inner.save_performance(PerformanceSettingsPatch {
                sync_fps_to_refresh: Some(false),
                ..Default::default()
            });
        }
        inner.log(&format!("setFrameLimit({fps}) for {}", target.exe));
        {
            let mut state = inner.state.lock();
            if fps != 0 {
                state.frame_limits.insert(target.key, fps);
            } else {
                state.frame_limits.remove(&target.key);
            }
        }
        Ok(inner.push_extras())
    }

    pub async fn set_frame_limit_sync(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        if enabled {
            self.inner.require_target()?;
        }
        self.inner.save_performance(PerformanceSettingsPatch {
            sync_fps_to_refresh: Some(enabled),
            ..Default::default()
        });
        Ok(self.inner.push_extras())
    }

    // PORT-NOTE: TS refused a level outside PERF_OVERLAY_LEVELS; `PerfOverlayLevel` has no others.
    pub async fn set_perf_overlay_level(
        &self,
        level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus> {
        self.inner.save_performance(PerformanceSettingsPatch {
            perf_overlay: Some(level),
            ..Default::default()
        });
        Ok(self.inner.push_extras())
    }

    pub async fn set_auto_hdr(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        if !HDR_ON {
            return Err(ApiError::new(
                "Turn on HDR in Windows display settings first",
            ));
        }
        self.inner.state.lock().auto_hdr = enabled;
        Ok(self.inner.push_extras())
    }

    pub async fn set_cpu_boost(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        let inner = &self.inner;
        let boost = inner.cpu_boost_status();
        if !boost.available {
            return Err(ApiError::new(boost.reason.unwrap_or_default()));
        }
        let performance = inner.settings().performance;
        if let Some(profile) = boost.profile.and_then(|choice| choice.profile_id()) {
            let patch = if let Some(preset) = BoostPresetId::from_profile(profile) {
                let mut next = performance.boost_overrides.clone();
                // The preset's own value needs no override.
                if enabled == profile_boost(&performance, profile) {
                    next.shift_remove(&preset);
                } else {
                    next.insert(preset, enabled);
                }
                PerformanceSettingsPatch {
                    boost_overrides: Some(next),
                    ..Default::default()
                }
            } else {
                let mut profiles = performance.profiles.clone();
                if let Some(custom) = profiles.get_mut(&PowerProfileId::Custom) {
                    custom.cpu_boost = enabled;
                }
                PerformanceSettingsPatch {
                    profiles: Some(profiles),
                    ..Default::default()
                }
            };
            inner.save_performance(patch);
        }
        Ok(inner.push_extras())
    }

    pub async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus> {
        Ok(self.inner.intel_status())
    }

    pub async fn set_endurance_gaming(&self, value: &str) -> ApiResult<IntelGraphicsStatus> {
        if !MOCK_ENDURANCE_OPTIONS.iter().any(|o| o.key == value) {
            return Err(ApiError::new(format!(
                "This driver does not offer Endurance Gaming \"{value}\""
            )));
        }
        self.inner.state.lock().endurance = value.to_string();
        self.inner.log(&format!("setEnduranceGaming({value})"));
        Ok(self.inner.intel_status())
    }

    pub async fn get_media_session(&self) -> ApiResult<Option<MediaSession>> {
        Ok(Some(self.inner.media_session()))
    }

    pub async fn media_control(&self, action: MediaAction) -> ApiResult<Option<MediaSession>> {
        {
            let mut state = self.inner.state.lock();
            let count = MEDIA_TRACKS.len();
            match action {
                MediaAction::Next => state.media_index = (state.media_index + 1) % count,
                MediaAction::Previous => {
                    state.media_index = (state.media_index + count - 1) % count
                }
                MediaAction::Play => state.media_status = MediaSessionStatus::Playing,
                MediaAction::Pause => state.media_status = MediaSessionStatus::Paused,
                MediaAction::Toggle => {
                    state.media_status = if state.media_status == MediaSessionStatus::Playing {
                        MediaSessionStatus::Paused
                    } else {
                        MediaSessionStatus::Playing
                    }
                }
            }
        }
        Ok(Some(self.inner.media_session()))
    }

    pub async fn get_music_library(&self) -> ApiResult<MusicLibrary> {
        let folder = self.inner.settings().music.folder;
        let chosen = folder.as_deref().is_some_and(|folder| !folder.is_empty());
        Ok(MusicLibrary {
            folder,
            tracks: if chosen { music_tracks() } else { Vec::new() },
        })
    }

    pub async fn choose_music_folder(&self) -> ApiResult<Option<String>> {
        Ok(Some(MOCK_MUSIC_FOLDER.into()))
    }
}

impl OverlayMock {
    /// The mock's update_settings calls this: the home button's state follows settings.input, the extra tiles follow
    /// settings.performance. Without `patch` both are refreshed.
    pub fn settings_changed(&self, _next: &Settings, patch: Option<&SettingsPatch>) {
        let inner = &self.api.inner;
        let performance = patch.map(|patch| patch.performance.as_ref());
        // `None`: no patch, so everything is refreshed.
        if performance.map_or(true, |p| p.is_some()) {
            inner.push_extras();
        }
        if performance.map_or(true, |p| p.is_some_and(|p| p.memory.is_some())) {
            inner.push_memory();
        }
        if patch.is_some_and(|patch| patch.input.is_none()) {
            return;
        }
        let status = home_status(&inner.settings());
        let applied = status.steam.state == OverrideStatusState::Applied;
        let was_applied = inner.state.lock().steam_applied;
        // Steam's restart, as the real override does it: pending first, then applied.
        if applied && !was_applied {
            inner
                .deps
                .emitter
                .emit(PlayOutEvent::HomeStatus(HomeButtonStatus {
                    steam: OverrideStatus {
                        state: OverrideStatusState::Pending,
                        message: None,
                    },
                    ..status
                }));
            let me = inner.me.clone();
            rt::set_timeout(1_500, move || {
                if let Some(inner) = me.upgrade() {
                    let status = home_status(&inner.settings());
                    inner.deps.emitter.emit(PlayOutEvent::HomeStatus(status));
                }
            });
        } else {
            inner.deps.emitter.emit(PlayOutEvent::HomeStatus(status));
        }
        inner.state.lock().steam_applied = applied;
    }
}
