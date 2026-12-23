//! The overlay window's own state: the port of overlay/overlayStore.ts.
//!
//! Importing the module subscribed to 'overlay:state', 'performance:status' and 'overlay:extras': [`init`].

use std::cell::Cell;
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::sync::LazyLock;

use playout_shared::api::{ApiError, ApiResult, ApplyPowerProfileOptions};
use playout_shared::overlay::{DisplayMode, DisplayStatus, OverlayState, PerformanceStatus};
use playout_shared::overlay_extras::{
    IntelGraphicsStatus, LiveStats, OverlayExtrasStatus, PerfOverlayLevel,
};
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use regex::Regex;

use super::ingame::is_ingame_overlay;
use super::text::ProfileChoice;
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::t;
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::ui::{ToastKind, UI_STORE};
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("overlay");

/// The in-game overlay (overlay/ingame.rs) closes before anything that needs the desktop (an elevation prompt): inside
/// a full-screen game it would be hidden behind the game. The window overlay stays open.
///
/// When this returns the close was asked for, not done: as in the original, the caller's own call comes right after it.
/// (A spawned task alone would first run after the caller's call.)
async fn close_ingame_overlay() {
    if !is_ingame_overlay() {
        return;
    }
    let mut close = Box::pin(async {
        if let Err(err) = api().close_overlay().await {
            LOG.error(format_args!("closeOverlay failed: {err}"));
        }
    });
    if futures::poll!(close.as_mut()).is_pending() {
        rt::spawn_detached(close);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OverlayTab {
    Performance,
    Music,
    Display,
    Downloads,
    Friends,
    Peerparty,
    Settings,
    Power,
}

impl OverlayTab {
    pub const fn as_str(self) -> &'static str {
        match self {
            OverlayTab::Performance => "performance",
            OverlayTab::Music => "music",
            OverlayTab::Display => "display",
            OverlayTab::Downloads => "downloads",
            OverlayTab::Friends => "friends",
            OverlayTab::Peerparty => "peerparty",
            OverlayTab::Settings => "settings",
            OverlayTab::Power => "power",
        }
    }
}

impl fmt::Display for OverlayTab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OverlayTab {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        OVERLAY_TABS
            .iter()
            .chain(PEERPARTY_TABS)
            .copied()
            .find(|tab| tab.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("unknown OverlayTab value: {s:?}"))
    }
}

/// The rail's order, top to bottom: LB / RB step through it. PeerParty takes Friends' place (rail_tabs).
pub const OVERLAY_TABS: &[OverlayTab] = &[
    OverlayTab::Performance,
    OverlayTab::Music,
    OverlayTab::Display,
    OverlayTab::Downloads,
    OverlayTab::Friends,
    OverlayTab::Settings,
    OverlayTab::Power,
];
/// OVERLAY_TABS with PeerParty where Friends is.
const PEERPARTY_TABS: &[OverlayTab] = &[
    OverlayTab::Performance,
    OverlayTab::Music,
    OverlayTab::Display,
    OverlayTab::Downloads,
    OverlayTab::Peerparty,
    OverlayTab::Settings,
    OverlayTab::Power,
];

/// The rail's tabs: while the game under the overlay runs through PeerParty, its PeerParty tab stands where Friends
/// is (docs/home-overlay.md, "PeerParty"), and the Steam Friends tab is not shown.
pub fn rail_tabs(peer_party: bool) -> &'static [OverlayTab] {
    if peer_party {
        PEERPARTY_TABS
    } else {
        OVERLAY_TABS
    }
}

/// The tab to show when PeerParty's entry comes or goes: the user on one of the two is moved to the other.
pub fn tab_for_rail(tab: OverlayTab, peer_party: bool) -> OverlayTab {
    match (tab, peer_party) {
        (OverlayTab::Friends, true) => OverlayTab::Peerparty,
        (OverlayTab::Peerparty, false) => OverlayTab::Friends,
        _ => tab,
    }
}

/// The quick tiles' filter chips on the Performance tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TileFilter {
    All,
    Display,
    Game,
    Sound,
    System,
}

impl TileFilter {
    pub const fn as_str(self) -> &'static str {
        match self {
            TileFilter::All => "all",
            TileFilter::Display => "display",
            TileFilter::Game => "game",
            TileFilter::Sound => "sound",
            TileFilter::System => "system",
        }
    }
}

impl fmt::Display for TileFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TileFilter {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        [
            TileFilter::All,
            TileFilter::Display,
            TileFilter::Game,
            TileFilter::Sound,
            TileFilter::System,
        ]
        .into_iter()
        .find(|filter| filter.as_str() == s)
        .ok_or_else(|| anyhow::anyhow!("unknown TileFilter value: {s:?}"))
    }
}

/// The overlay window's own state: whether it is open (and over what), the tab, and the performance and display
/// readings it shows. PlayOut's other stores (settings, library, system) are shared with the main window's code.
///
/// PORT-NOTE: the original extends OverlayState; its fields are written out here, without `ingame`, which the store
/// never kept.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayStoreState {
    pub open: bool,
    /// The game the overlay opened over (PlayOut's game, when it is one).
    pub game_id: Option<String>,
    /// The foreground program it opened over (its exe name), when not a PlayOut game.
    pub program: Option<String>,
    /// That program is paused while the overlay is open (Settings › Controls › Pause the game).
    pub paused: Option<bool>,
    pub tab: OverlayTab,
    /// The game under the overlay runs through PeerParty: the rail shows PeerParty in Friends' place (rail_tabs).
    pub peer_party: bool,
    pub filter: TileFilter,
    pub performance: Option<PerformanceStatus>,
    pub display: Option<DisplayStatus>,
    /// get_display_status answered None (no display control on this PC) or failed.
    pub display_unavailable: bool,
    /// The Game tiles' state (frame limit, sync, performance overlay, Auto HDR, CPU boost); None until read.
    pub extras: Option<OverlayExtrasStatus>,
    /// The last get_overlay_extras failed and no reading came since (the Game group says so instead of "Checking…").
    pub extras_unavailable: bool,
    /// The header's live fps and watts, polled while the overlay is open; None when the last read failed.
    pub live: Option<LiveStats>,
    /// The Intel graphics driver's settings (Endurance Gaming); None until read or on a PC without the driver.
    pub intel: Option<IntelGraphicsStatus>,
}

fn toast_error(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

/// Bumped at every close: a get_live_stats answer from an earlier open is dropped.
static LIVE_GENERATION: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));
/// The get_live_stats call in flight (0: none): the next poll tick is skipped, so readings never land out of order.
/// Each call has its own number; only the newest one's answer is used.
static LIVE_CALL: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));
static LIVE_CALLS: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));
/// When the call in flight started (rt::date_now()).
static LIVE_CALL_AT: WindowLocal<Cell<i64>> = WindowLocal::new(|| Cell::new(0));

/// How long a get_live_stats call may stay unanswered before the next poll tick stops waiting for it (ms): a call that
/// never answers would otherwise end the polling for good. Its answer, should it still come, is dropped.
pub const LIVE_STATS_TIMEOUT_MS: i64 = 5000;

static REMOTE_METHOD_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Error invoking remote method '[^']*': (Error: )?").expect("a valid pattern")
});
static NOT_A_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\n{\[]|^(?-u:\w)*Error(?-u:\b)|^undefined$").expect("a valid pattern")
});

/// The main process rejects an extras change with a sentence for the user ("Needs RivaTuner Statistics Server"); show
/// it, or `fallback` when the error carries none.
///
/// PORT-NOTE: the original also showed the fallback for an Error of another class (a TypeError from a bug). An
/// ApiError is only a message; one that names an error class ("TypeError: ...", what Electron's IPC sent) is still
/// refused by its text.
fn toast_failure(fallback: &str, err: &ApiError) {
    // Electron wraps a rejected invoke: "Error invoking remote method 'x': Error: <message>".
    let message = REMOTE_METHOD_PREFIX.replace(err.message(), "");
    let message = message.trim();
    // Only a sentence reads well in a toast: a validation dump or a TypeError from a bug shows the fallback.
    let readable = !message.is_empty()
        && message.encode_utf16().count() <= 160
        && !NOT_A_SENTENCE.is_match(message);
    toast_error(if readable { message } else { fallback });
}

/// `useOverlayStore`.
pub static OVERLAY_STORE: StoreApi<OverlayStoreState> = create(|| OverlayStoreState {
    open: false,
    game_id: None,
    program: None,
    paused: None,
    tab: OverlayTab::Performance,
    peer_party: false,
    filter: TileFilter::All,
    performance: None,
    display: None,
    display_unavailable: false,
    extras: None,
    extras_unavailable: false,
    live: None,
    intel: None,
});

/// `useOverlayStore(selector)`.
pub fn use_overlay_store<S: PartialEq + 'static>(
    selector: impl Fn(&OverlayStoreState) -> S + 'static,
) -> S {
    OVERLAY_STORE.use_select(selector)
}

impl StoreApi<OverlayStoreState> {
    /// Run an extras change: keep the status it answers, or toast why it failed.
    async fn change_extras(
        &'static self,
        what: String,
        fallback: String,
        run: impl Future<Output = ApiResult<OverlayExtrasStatus>>,
    ) {
        match run.await {
            Ok(extras) => self.set_state(|s| s.extras = Some(extras)),
            Err(err) => {
                LOG.error(format_args!("{what} failed: {err}"));
                toast_failure(&fallback, &err);
            }
        }
    }

    /// The original's `setState(state)` action: the overlay opened or closed.
    ///
    /// PORT-NOTE: renamed, because `set_state` is the store's own.
    pub fn set_overlay_state(&'static self, incoming: OverlayState) {
        // Each page shows only its own overlay: the window overlay's page stays closed while the overlay is drawn
        // inside a game, and the in-game page while the window overlay is up.
        let mine = is_ingame_overlay() == (incoming.ingame == Some(true));
        let state = if mine {
            incoming
        } else {
            OverlayState::default()
        };
        let open = state.open;
        let opening = open && !self.with(|s| s.open);
        // Replace the whole OverlayState: a program the overlay opened over last time must not linger.
        self.set_state(|s| {
            s.open = state.open;
            s.game_id = state.game_id;
            s.program = state.program;
            s.paused = Some(state.paused == Some(true));
        });
        // Closing ends every dialog (Quit game, Shut down, Restart): one left open would come back at the next open,
        // over a different game, and act on it. The drawers and the Custom editor live in the panel, which unmounts.
        if !open {
            UI_STORE.close_all();
        }
        // Each open: the Game tiles' state, alongside the performance and display readings OverlayApp fetches.
        if opening {
            rt::spawn_detached(self.refresh_extras());
            rt::spawn_detached(self.refresh_intel());
        }
        // A reading from the last open must not show in the chips before the first poll answers, nor arrive after it.
        if !open {
            LIVE_GENERATION.set(LIVE_GENERATION.get() + 1);
            self.set_state(|s| s.live = None);
        }
    }

    pub fn set_tab(&'static self, tab: OverlayTab) {
        // A tab the rail does not show (Friends while PeerParty stands in its place) shows its stand-in.
        self.set_state(|s| s.tab = tab_for_rail(tab, s.peer_party));
    }

    /// A PeerParty session starting or ending under the overlay (OverlayApp follows 'peerparty:session').
    pub fn set_peer_party(&'static self, active: bool) {
        self.set_state(|s| {
            s.peer_party = active;
            s.tab = tab_for_rail(s.tab, active);
        });
    }

    pub fn set_filter(&'static self, filter: TileFilter) {
        self.set_state(|s| s.filter = filter);
    }

    pub async fn refresh_performance(&'static self) {
        match api().get_performance_status().await {
            Ok(performance) => self.set_state(|s| s.performance = Some(performance)),
            Err(err) => LOG.error(format_args!("getPerformanceStatus failed: {err}")),
        }
    }

    fn set_display(&'static self, display: Option<DisplayStatus>) {
        self.set_state(|s| {
            s.display_unavailable = display.is_none();
            s.display = display;
        });
    }

    pub async fn refresh_display(&'static self) {
        match api().get_display_status().await {
            Ok(display) => self.set_display(display),
            Err(err) => {
                LOG.error(format_args!("getDisplayStatus failed: {err}"));
                self.set_state(|s| s.display_unavailable = true);
            }
        }
    }

    pub async fn refresh_extras(&'static self) {
        match api().get_overlay_extras().await {
            Ok(extras) => self.set_state(|s| {
                s.extras = Some(extras);
                s.extras_unavailable = false;
            }),
            Err(err) => {
                LOG.error(format_args!("getOverlayExtras failed: {err}"));
                self.set_state(|s| s.extras_unavailable = true);
            }
        }
    }

    /// Read the header's live fps and watts, unless a read is still in flight.
    ///
    /// Not an `async fn`: the read counts as in flight from the call on, as in the original, not from when it is first
    /// awaited.
    pub fn refresh_live(&'static self) -> impl Future<Output = ()> + 'static {
        let started = start_live_call();
        async move {
            let Some((call, generation)) = started else {
                return;
            };
            let answer = api().get_live_stats().await;
            // An answer that came after its call was given up is dropped: a newer call's reading is (or will be) shown.
            let wanted = call == LIVE_CALL.get() && generation == LIVE_GENERATION.get();
            match answer {
                Ok(live) => {
                    if wanted && self.with(|s| s.open) {
                        self.set_state(|s| s.live = Some(live));
                    }
                }
                Err(err) => {
                    LOG.error(format_args!("getLiveStats failed: {err}"));
                    if wanted {
                        self.set_state(|s| s.live = None);
                    }
                }
            }
            if call == LIVE_CALL.get() {
                LIVE_CALL.set(0);
            }
        }
    }

    pub async fn refresh_intel(&'static self) {
        match api().get_intel_graphics().await {
            Ok(intel) => self.set_state(|s| s.intel = Some(intel)),
            Err(err) => LOG.error(format_args!("getIntelGraphics failed: {err}")),
        }
    }

    /// `for_game`: None = not said, `Some(None)` = clear the game's own profile (null).
    pub async fn apply_profile(
        &'static self,
        profile: ProfileChoice,
        for_game: Option<Option<String>>,
        options: Option<ApplyPowerProfileOptions>,
    ) {
        let for_game = for_game.as_ref().map(Option::as_deref);
        match api()
            .apply_power_profile(profile.into(), for_game, options)
            .await
        {
            Ok(performance) => self.set_state(|s| s.performance = Some(performance)),
            Err(err) => {
                LOG.error(format_args!("applyPowerProfile({profile}) failed: {err}"));
                toast_error(&t("overlay.profiles.failed"));
            }
        }
    }

    pub async fn install_helper(&'static self) {
        // Windows' elevation prompt needs the desktop: inside a full-screen game the overlay closes first.
        close_ingame_overlay().await;
        match api().install_power_helper().await {
            Ok(performance) => self.set_state(|s| s.performance = Some(performance)),
            Err(err) => {
                LOG.error(format_args!("installPowerHelper failed: {err}"));
                toast_error(&t("overlay.profiles.installFailed"));
            }
        }
    }

    pub async fn remove_helper(&'static self) {
        close_ingame_overlay().await;
        match api().remove_power_helper().await {
            Ok(performance) => self.set_state(|s| s.performance = Some(performance)),
            Err(err) => {
                LOG.error(format_args!("removePowerHelper failed: {err}"));
                toast_error(&t("overlay.profiles.removeFailed"));
            }
        }
    }

    pub async fn set_display_mode(&'static self, mode: DisplayMode) {
        match api().set_display_mode(mode).await {
            Ok(display) => self.set_display(display),
            Err(err) => {
                LOG.error(format_args!("setDisplayMode failed: {err}"));
                toast_error(&t("overlay.display.failed"));
            }
        }
    }

    /// 0 = unlimited.
    pub async fn set_frame_limit(&'static self, fps: i64) {
        self.change_extras(
            format!("setFrameLimit({fps})"),
            t("overlay.extras.frameLimit.failed"),
            async move {
                let fps = u32::try_from(fps)
                    .map_err(|_| ApiError::new(format!("Error: not a frame limit: {fps}")))?;
                api().set_frame_limit(fps).await
            },
        )
        .await;
    }

    pub async fn set_frame_limit_sync(&'static self, enabled: bool) {
        self.change_extras(
            format!("setFrameLimitSync({enabled})"),
            t("overlay.extras.sync.failed"),
            async move { api().set_frame_limit_sync(enabled).await },
        )
        .await;
    }

    pub async fn set_perf_overlay_level(&'static self, level: PerfOverlayLevel) {
        self.change_extras(
            format!("setPerfOverlayLevel({})", level.as_u8()),
            t("overlay.extras.perfOverlay.failed"),
            async move { api().set_perf_overlay_level(level).await },
        )
        .await;
    }

    pub async fn set_auto_hdr(&'static self, enabled: bool) {
        self.change_extras(
            format!("setAutoHdr({enabled})"),
            t("overlay.extras.autoHdr.failed"),
            async move { api().set_auto_hdr(enabled).await },
        )
        .await;
    }

    pub async fn set_cpu_boost(&'static self, enabled: bool) {
        self.change_extras(
            format!("setCpuBoost({enabled})"),
            t("overlay.extras.cpuBoost.failed"),
            async move { api().set_cpu_boost(enabled).await },
        )
        .await;
    }

    /// One of intel.endurance_gaming.options[].key.
    pub async fn set_endurance_gaming(&'static self, value: String) {
        match api().set_endurance_gaming(&value).await {
            Ok(intel) => {
                let reason = intel
                    .endurance_gaming
                    .as_ref()
                    .and_then(|eg| eg.reason.clone())
                    .filter(|reason| !reason.is_empty());
                self.set_state(|s| s.intel = Some(intel));
                if let Some(reason) = reason {
                    toast_error(&reason);
                }
            }
            Err(err) => {
                LOG.error(format_args!("setEnduranceGaming({value}) failed: {err}"));
                toast_failure(&t("overlay.extras.endurance.failed"), &err);
            }
        }
    }
}

/// The start of [`StoreApi::refresh_live`]: the new call's number and generation, or None while another is in flight.
fn start_live_call() -> Option<(u64, u64)> {
    let now = rt::date_now();
    if LIVE_CALL.get() != 0 {
        if now - LIVE_CALL_AT.get() < LIVE_STATS_TIMEOUT_MS {
            return None;
        }
        LOG.warn("getLiveStats did not answer in time; polling again");
    }
    let call = LIVE_CALLS.get() + 1;
    LIVE_CALLS.set(call);
    LIVE_CALL.set(call);
    LIVE_CALL_AT.set(now);
    Some((call, LIVE_GENERATION.get()))
}

/// What importing this module did in the renderer. Called once per window by `entry`.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    let _ = api_ctx::on(PlayOutEventName::OverlayState, |event| {
        if let PlayOutEvent::OverlayState(state) = event {
            OVERLAY_STORE.set_overlay_state(state.clone());
        }
    });
    let _ = api_ctx::on(PlayOutEventName::PerformanceStatus, |event| {
        if let PlayOutEvent::PerformanceStatus(performance) = event {
            OVERLAY_STORE.set_state(|s| s.performance = Some(performance.clone()));
        }
    });
    let _ = api_ctx::on(PlayOutEventName::OverlayExtras, |event| {
        if let PlayOutEvent::OverlayExtras(extras) = event {
            OVERLAY_STORE.set_state(|s| {
                s.extras = Some(extras.clone());
                s.extras_unavailable = false;
            });
        }
    });
}
