//! PeerParty in the mock (the core's peerparty): an installed PC game with a multiplayer tag and no competitive tags
//! is offered LAN play when its store's multiplayer service is one PeerParty covers (Steam games use Steamworks and
//! Epic Online Services, Epic and EA games EOS, GOG games GOG Galaxy, Xbox app games the Xbox app). Helldivers 2 and
//! Elden Ring have anti-cheat in their folders, so they are not. A game's first status answers `checking` and the
//! scan's result follows as 'peerparty:status'. The first start downloads PeerParty (progress events), later ones
//! start at once; the game then runs as a normal session with a 'peerparty:session' beside it. The overlay's PeerParty
//! tab: a session started with `peerparty=1` has LAN play on with 2 players; one started from the game page is
//! "Starting…" for a few seconds, then on with 1 player. The LAN invite is "sent" while a session runs. Split-screen
//! (`mode: 'split'`) is offered for the same games and starts one player per controller the page counted (2 at least,
//! the game's maximum at most); its session says how many, and the overlay's tab shows them with PeerParty's keys
//! instead of the LAN board.
//!
//! Offline Mode (Settings › Library): turning it on "downloads" its PeerParty ('peerparty:offline', `offlinefail=1`
//! makes the download fail); with it on, Play starts an installed PC game through it (a 'peerparty:session' of mode
//! 'offline') unless the game has anti-cheat or a competitive tag, which starts normally with a
//! 'peerparty:offline-notice'. `offline=1` starts with Offline Mode on and its PeerParty downloaded.

use std::collections::HashSet;
use std::sync::Arc;

use futures::channel::oneshot;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::peerparty::{
    peer_party_block_tags, peer_party_has_multiplayer, split_screen_plan, OfflineModeStatus,
    PeerPartyBlock, PeerPartyCompatible, PeerPartyInviteResult, PeerPartyInviteResultResult,
    PeerPartyMode, PeerPartyOverlayStatus, PeerPartyOverlayStatusLan, PeerPartyPlayOptions,
    PeerPartyProgress, PeerPartyProgressPhase, PeerPartyService, PeerPartySession,
    PeerPartySessionMode, PeerPartyStatus, PeerPartyStatusOffline,
};
use playout_shared::types::{
    Game, LaunchError, LaunchErrorKind, LaunchResult, LaunchSpec, PeerpartySessionPayload,
    PlayOutEvent, PlayOutEventName, SourceId,
};

use super::emitter::MockEmitter;
use super::metadata_cloud::{iso_now, iso_time};
use super::{MockGames, MockLog};
use crate::rt;

pub struct PeerPartyMockDeps {
    pub emitter: MockEmitter,
    pub games: MockGames,
    /// Start a play session of the game; returns why it could not (another game runs), else None.
    pub start_session: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    /// `peerparty=1` with `overlay=1`: the game already running under the overlay preview runs through PeerParty.
    pub running_game_id: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    pub start_with_session: Option<bool>,
    /// With `start_with_session`: that session is split-screen, 3 players (`peerparty=split`).
    pub start_split: Option<bool>,
    /// Whether Settings › Library's Offline Mode is on.
    pub offline_mode: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// `offline=1`: Offline Mode's PeerParty is downloaded already.
    pub offline_installed: Option<bool>,
    /// `offlinefail=1`: Offline Mode's download fails.
    pub offline_fail: Option<bool>,
    pub log: Option<MockLog>,
}

/// The nightly build the mock "downloads" for Offline Mode.
pub const MOCK_OFFLINE_NAME: &str = "PeerParty Nightly (111f72c)";
const MOCK_OFFLINE_COMMIT: &str = "111f72c";

/// What [`mock_offline_verdict`] answers: whether Play starts the game through PeerParty, and why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockOfflineVerdict {
    pub through: bool,
    pub reason: Option<String>,
}

fn is_emulated(game: &Game) -> bool {
    game.source == SourceId::Rom || matches!(game.launch, LaunchSpec::Emulator { .. })
}

fn install_dir(game: &Game) -> Option<&str> {
    game.install_dir.as_deref().filter(|dir| !dir.is_empty())
}

/// Steam lists Valve Anti-Cheat for the game, or the mock "finds" anti-cheat in its folder.
fn has_anti_cheat(game: &Game) -> bool {
    let vac = game.metadata.steam_tags.as_ref().and_then(|t| t.vac);
    vac.unwrap_or(false) || !anti_cheat(&game.title).is_empty()
}

/// Offline Mode for a game (as the core's 'offline' eligibility): None when it never applies (another PC's game, an
/// emulated one, one not installed), else whether Play starts it through PeerParty and why not.
pub fn mock_offline_verdict(game: &Game) -> Option<MockOfflineVerdict> {
    if game.remote.is_some() || is_emulated(game) {
        return None;
    }
    if !game.installed || install_dir(game).is_none() {
        return None;
    }
    let normally = |block: PeerPartyBlock| {
        Some(MockOfflineVerdict {
            through: false,
            reason: Some(reason(block).to_string()),
        })
    };
    if !peer_party_block_tags(game).is_empty() {
        return normally(PeerPartyBlock::Competitive);
    }
    if has_anti_cheat(game) {
        return normally(PeerPartyBlock::AntiCheat);
    }
    Some(MockOfflineVerdict {
        through: true,
        reason: None,
    })
}

/// The release tag the mock "downloads".
pub const MOCK_PEERPARTY_VERSION: &str = "v0.5.1";

/// How long a session started in the mock shows "Starting…" in the overlay's PeerParty tab.
const MOCK_LAN_STARTING_MS: i64 = 4000;

/// Anti-cheat the mock finds in these games' folders.
fn anti_cheat(title: &str) -> &'static [&'static str] {
    match title {
        "Helldivers 2" => &["GameGuard"],
        "Elden Ring" => &["Easy Anti-Cheat"],
        _ => &[],
    }
}

fn reason(block: PeerPartyBlock) -> &'static str {
    match block {
        PeerPartyBlock::Remote => "It is a game of another PC.",
        PeerPartyBlock::Rom => "It is played in an emulator.",
        PeerPartyBlock::Recomp => "It is a recompilation.",
        PeerPartyBlock::NotInstalled => "It is not installed.",
        PeerPartyBlock::NoFolder => "Its folder is not known.",
        PeerPartyBlock::Competitive => "It is a competitive online game.",
        PeerPartyBlock::NoMultiplayer => "It has no multiplayer.",
        PeerPartyBlock::AntiCheat => "It uses anti-cheat.",
        PeerPartyBlock::AntiCheatUnknown => "Its folder could not be checked for anti-cheat.",
        PeerPartyBlock::NoExe => "Its program was not found.",
        PeerPartyBlock::NoService => "It uses no multiplayer service PeerParty covers.",
    }
}

/// The multiplayer services the mock "finds" in a game's folder, by its store.
fn services_of(game: &Game) -> Vec<PeerPartyService> {
    match game.source {
        SourceId::Steam => vec![PeerPartyService::Steamworks, PeerPartyService::Eos],
        SourceId::Epic | SourceId::Ea => vec![PeerPartyService::Eos],
        SourceId::Gog => vec![PeerPartyService::Galaxy],
        SourceId::Xbox => vec![PeerPartyService::Xbox],
        _ => Vec::new(),
    }
}

/// Why the game is not offered PeerParty (the same order of checks as the core's eligibility), else None.
pub fn mock_peer_party_block(game: &Game) -> Option<PeerPartyBlock> {
    if game.remote.is_some() {
        Some(PeerPartyBlock::Remote)
    } else if is_emulated(game) {
        Some(PeerPartyBlock::Rom)
    } else if !game.installed {
        Some(PeerPartyBlock::NotInstalled)
    } else if install_dir(game).is_none() {
        Some(PeerPartyBlock::NoFolder)
    } else if !peer_party_block_tags(game).is_empty() {
        Some(PeerPartyBlock::Competitive)
    } else if !peer_party_has_multiplayer(game) {
        Some(PeerPartyBlock::NoMultiplayer)
    } else if has_anti_cheat(game) {
        Some(PeerPartyBlock::AntiCheat)
    } else if services_of(game).is_empty() {
        Some(PeerPartyBlock::NoService)
    } else {
        None
    }
}

/// The title a game is shown under: `game.user.titleOverride || game.title`.
fn shown_title(game: &Game) -> String {
    game.user
        .title_override
        .as_ref()
        .filter(|title| !title.is_empty())
        .unwrap_or(&game.title)
        .clone()
}

/// A progress with only its phase.
fn phase(
    game_id: Option<&str>,
    mode: Option<PeerPartySessionMode>,
    phase: PeerPartyProgressPhase,
) -> PeerPartyProgress {
    PeerPartyProgress {
        game_id: game_id.map(str::to_string),
        mode,
        phase,
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message: None,
    }
}

/// The progress of a download of `total` bytes at `percent`.
fn downloading(
    game_id: Option<&str>,
    mode: Option<PeerPartySessionMode>,
    percent: i64,
    total: i64,
) -> PeerPartyProgress {
    PeerPartyProgress {
        percent: Some(percent as f64),
        bytes_done: Some((total as f64 * percent as f64 / 100.0).round() as i64),
        bytes_total: Some(total),
        ..phase(game_id, mode, PeerPartyProgressPhase::Downloading)
    }
}

fn launch_failed(message: String) -> LaunchResult {
    LaunchResult {
        ok: false,
        error: Some(LaunchError {
            kind: LaunchErrorKind::Failed,
            message,
            emulator_id: None,
            core_file: None,
        }),
        started_at: None,
    }
}

/// A download of Offline Mode's PeerParty that everyone who asks meanwhile waits for.
type OfflineRun = Shared<oneshot::Receiver<OfflineModeStatus>>;

struct State {
    scanned: HashSet<String>,
    installed_version: Option<String>,
    busy: Option<PeerPartyProgress>,
    session: Option<PeerPartySession>,
    /// Players the overlay's PeerParty tab counts for the session (`peerparty=1`: 2).
    players: i64,
    offline: OfflineModeStatus,
    offline_run: Option<OfflineRun>,
    /// `deps.offline_fail`, until Try again is pressed.
    offline_fail: bool,
}

struct Inner {
    deps: PeerPartyMockDeps,
    state: Mutex<State>,
}

/// PeerParty's part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct PeerPartyApi {
    inner: Arc<Inner>,
}

/// What [`create_peer_party_mock`] returns.
#[derive(Clone)]
pub struct PeerPartyMock {
    pub api: PeerPartyApi,
}

pub fn create_peer_party_mock(deps: PeerPartyMockDeps) -> PeerPartyMock {
    let offline_installed = deps.offline_installed.unwrap_or(false);
    let offline = OfflineModeStatus {
        installed: offline_installed,
        name: offline_installed.then(|| MOCK_OFFLINE_NAME.to_string()),
        commit: offline_installed.then(|| MOCK_OFFLINE_COMMIT.to_string()),
        checked_at: offline_installed.then(iso_now),
        progress: None,
        error: None,
    };
    let inner = Arc::new(Inner {
        state: Mutex::new(State {
            scanned: HashSet::new(),
            installed_version: None,
            busy: None,
            session: None,
            players: 1,
            offline,
            offline_run: None,
            offline_fail: deps.offline_fail.unwrap_or(false),
        }),
        deps,
    });

    // The game's session ended (the mock's sessions end on their own): PeerParty ends with it.
    let weak = Arc::downgrade(&inner);
    let _ = inner
        .deps
        .emitter
        .on(PlayOutEventName::SessionEnded, move |event| {
            let (Some(inner), PlayOutEvent::SessionEnded(ended)) = (weak.upgrade(), event) else {
                return;
            };
            if inner.runs(&ended.game_id) {
                inner.set_session(None);
            }
        });

    if inner.deps.start_with_session.unwrap_or(false) {
        inner.start_with_session();
    }
    PeerPartyMock {
        api: PeerPartyApi { inner },
    }
}

impl Inner {
    fn log(&self, message: &str) {
        if let Some(log) = &self.deps.log {
            log(message);
        }
    }

    fn game(&self, game_id: &str) -> Option<Game> {
        self.deps.games.lock().get(game_id).cloned()
    }

    /// The game as the library has it now (TS kept the library's own object).
    fn latest(&self, game: &Game) -> Game {
        self.game(&game.id).unwrap_or_else(|| game.clone())
    }

    fn known_game(&self, game_id: &str) -> ApiResult<Game> {
        self.game(game_id)
            .ok_or_else(|| ApiError::new(format!("Unknown game: {game_id}")))
    }

    fn offline_on(&self) -> bool {
        self.deps.offline_mode.as_ref().is_some_and(|on| on())
    }

    /// The game runs through PeerParty now.
    fn runs(&self, game_id: &str) -> bool {
        let state = self.state.lock();
        state.session.as_ref().is_some_and(|s| s.game_id == game_id)
    }

    /// The overlay preview's game already runs through PeerParty.
    fn start_with_session(&self) {
        let game_id = self.deps.running_game_id.as_ref().and_then(|id| id());
        let Some(game) = game_id.and_then(|id| self.game(&id)) else {
            return;
        };
        let split = self.deps.start_split.unwrap_or(false);
        let session = PeerPartySession {
            game_id: game.id.clone(),
            title: shown_title(&game),
            // Started a minute ago: LAN play is on already.
            started_at: iso_time(rt::date_now() - 60_000),
            exe: self.exe_of(&game),
            pid: None,
            mode: Some(if split {
                PeerPartySessionMode::Split
            } else {
                PeerPartySessionMode::Lan
            }),
            players: split.then_some(3),
        };
        let mut state = self.state.lock();
        state.installed_version = Some(MOCK_PEERPARTY_VERSION.to_string());
        state.session = Some(session);
        state.players = 2;
    }

    fn exe_of(&self, game: &Game) -> String {
        self.status_of(game)
            .exe
            .unwrap_or_else(|| "Game.exe".into())
    }

    fn status_of(&self, game: &Game) -> PeerPartyStatus {
        let blocked = mock_peer_party_block(game);
        let offline = if self.offline_on() {
            mock_offline_verdict(game).map(|verdict| PeerPartyStatusOffline {
                through: verdict.through,
                checking: false,
                reason: verdict.reason,
            })
        } else {
            None
        };
        let exe = install_dir(game).map(|dir| {
            let name: String = game
                .title
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            format!("{dir}\\{name}.exe")
        });
        let running = self.runs(&game.id);
        let state = self.state.lock();
        PeerPartyStatus {
            game_id: game.id.clone(),
            supported: blocked.is_none(),
            checking: false,
            services: match blocked {
                None | Some(PeerPartyBlock::AntiCheat) => services_of(game),
                _ => Vec::new(),
            },
            blocked,
            reason: blocked.map(|block| reason(block).to_string()),
            anti_cheat: anti_cheat(&game.title)
                .iter()
                .map(|name| name.to_string())
                .collect(),
            exe,
            installed_version: state.installed_version.clone(),
            busy: state
                .busy
                .clone()
                .filter(|busy| busy.game_id.as_deref() == Some(game.id.as_str())),
            running,
            offline,
        }
    }

    fn emit_status(&self, game: &Game) {
        let status = self.status_of(&self.latest(game));
        self.deps
            .emitter
            .emit(PlayOutEvent::PeerpartyStatus(status));
    }

    fn progress(&self, progress: PeerPartyProgress) {
        let over = matches!(
            progress.phase,
            PeerPartyProgressPhase::Done | PeerPartyProgressPhase::Failed
        );
        self.state.lock().busy = (!over).then(|| progress.clone());
        self.deps
            .emitter
            .emit(PlayOutEvent::PeerpartyProgress(progress));
    }

    fn set_session(&self, next: Option<PeerPartySession>) {
        self.state.lock().session = next.clone();
        self.deps
            .emitter
            .emit(PlayOutEvent::PeerpartySession(PeerpartySessionPayload {
                session: next,
            }));
    }

    fn offline_status(&self) -> OfflineModeStatus {
        self.state.lock().offline.clone()
    }

    fn set_offline(&self, change: impl FnOnce(&mut OfflineModeStatus)) {
        let status = {
            let mut state = self.state.lock();
            change(&mut state.offline);
            state.offline.clone()
        };
        self.deps
            .emitter
            .emit(PlayOutEvent::PeerpartyOffline(status));
    }

    /// The "download" of Offline Mode's PeerParty, after its first progress was reported.
    async fn download_offline(&self) -> OfflineModeStatus {
        rt::sleep_ms(300).await;
        let total = 40_478_208;
        let stop = if self.state.lock().offline_fail {
            40
        } else {
            100
        };
        for percent in (0..=stop).step_by(10) {
            self.set_offline(|o| o.progress = Some(downloading(None, None, percent, total)));
            rt::sleep_ms(150).await;
        }
        let fail = self.state.lock().offline_fail;
        if fail {
            self.set_offline(|o| {
                o.progress = None;
                o.error =
                    Some("PeerParty for Offline Mode could not be downloaded: HTTP 503".into());
            });
        } else {
            self.set_offline(|o| {
                o.progress = Some(phase(None, None, PeerPartyProgressPhase::Verifying))
            });
            rt::sleep_ms(250).await;
            self.set_offline(|o| {
                o.progress = None;
                o.installed = true;
                o.name = Some(MOCK_OFFLINE_NAME.into());
                o.commit = Some(MOCK_OFFLINE_COMMIT.into());
                o.checked_at = Some(iso_now());
            });
        }
        let status = self.offline_status();
        self.log(&format!(
            "peerparty offline: {}",
            if status.installed {
                "downloaded"
            } else {
                "download failed"
            }
        ));
        status
    }
}

/// See [`PeerPartyMock::refresh_offline`].
fn refresh_offline(inner: &Arc<Inner>) -> BoxFuture<'static, ApiResult<OfflineModeStatus>> {
    let (run, start) = {
        let mut state = inner.state.lock();
        if state.offline.installed {
            return futures::future::ready(Ok(state.offline.clone())).boxed();
        }
        match &state.offline_run {
            Some(run) => (run.clone(), None),
            None => {
                let (done, run) = oneshot::channel();
                let run = run.shared();
                state.offline_run = Some(run.clone());
                (run, Some(done))
            }
        }
    };
    if let Some(done) = start {
        inner.set_offline(|o| {
            o.error = None;
            o.progress = Some(phase(None, None, PeerPartyProgressPhase::Checking));
        });
        let inner = Arc::clone(inner);
        rt::spawn_detached(async move {
            let status = inner.download_offline().await;
            inner.state.lock().offline_run = None;
            let _ = done.send(status);
        });
    }
    let inner = Arc::clone(inner);
    async move {
        match run.await {
            Ok(status) => Ok(status),
            // The window closed under the download.
            Err(oneshot::Canceled) => Ok(inner.offline_status()),
        }
    }
    .boxed()
}

impl PeerPartyMock {
    /// Offline Mode was turned on: its PeerParty "downloads" when it is not there yet.
    ///
    /// The download starts at once, as calling the TS async function did: the future is only needed for its result.
    pub fn refresh_offline(&self) -> BoxFuture<'static, ApiResult<OfflineModeStatus>> {
        refresh_offline(&self.api.inner)
    }

    /// A Play with Offline Mode on, once the game's session began: the notice to show when it started normally, else
    /// None (it runs through Offline Mode's PeerParty: a session of mode 'offline').
    pub fn started_with_offline_mode(&self, game: &Game) -> Option<String> {
        let inner = &self.api.inner;
        let verdict = mock_offline_verdict(game)?;
        let title = shown_title(game);
        let offline = inner.offline_status();
        if !verdict.through || !offline.installed {
            let reason = if verdict.through {
                offline.error.unwrap_or_else(|| {
                    "PeerParty for Offline Mode is not downloaded yet.".to_string()
                })
            } else {
                verdict.reason.unwrap_or_default()
            };
            if verdict.through {
                let _ = self.refresh_offline();
            }
            inner.log(&format!(
                "peerparty offline: {title} started normally: {reason}"
            ));
            return Some(format!(
                "{title} started normally, without Offline Mode. {reason}"
            ));
        }
        inner.set_session(Some(PeerPartySession {
            game_id: game.id.clone(),
            title: title.clone(),
            started_at: iso_now(),
            exe: inner.exe_of(game),
            pid: None,
            mode: Some(PeerPartySessionMode::Offline),
            players: None,
        }));
        inner.log(&format!(
            "peerparty offline: started {title} through {MOCK_OFFLINE_NAME}"
        ));
        None
    }
}

impl PeerPartyApi {
    pub async fn peer_party_status(&self, game_id: &str) -> ApiResult<PeerPartyStatus> {
        let game = self.inner.known_game(game_id)?;
        let status = self.inner.status_of(&game);
        // The first look at an eligible-looking game scans its folder: `checking` now, the result shortly.
        let first = game.remote.is_none()
            && game.installed
            && self.inner.state.lock().scanned.insert(game_id.to_string());
        if first {
            let weak = Arc::downgrade(&self.inner);
            rt::set_timeout(600, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.emit_status(&game);
                }
            });
            return Ok(PeerPartyStatus {
                supported: false,
                checking: true,
                blocked: None,
                reason: None,
                ..status
            });
        }
        Ok(status)
    }

    pub async fn play_with_peer_party(
        &self,
        game_id: &str,
        options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult> {
        let inner = &self.inner;
        let game = inner.known_game(game_id)?;
        let title = shown_title(&game);
        let mode = options.as_ref().map_or(PeerPartyMode::Lan, |o| o.mode);
        let pads = options.as_ref().and_then(|o| o.pads).unwrap_or(0);
        let split = (mode == PeerPartyMode::Split).then(|| split_screen_plan(pads as f64, &game));
        let mode = Some(PeerPartySessionMode::from(mode));
        if let Some(blocked) = mock_peer_party_block(&game) {
            return Ok(launch_failed(format!(
                "{title} cannot use PeerParty. {}",
                reason(blocked)
            )));
        }
        let id = Some(game_id);
        let downloaded = inner.state.lock().installed_version.is_some();
        if !downloaded {
            inner.progress(phase(id, mode, PeerPartyProgressPhase::Checking));
            rt::sleep_ms(300).await;
            for percent in (0..=100).step_by(10) {
                inner.progress(downloading(id, mode, percent, 33_460_224));
                rt::sleep_ms(150).await;
            }
            inner.progress(phase(id, mode, PeerPartyProgressPhase::Verifying));
            rt::sleep_ms(300).await;
            inner.progress(phase(id, mode, PeerPartyProgressPhase::Installing));
            rt::sleep_ms(200).await;
            inner.state.lock().installed_version = Some(MOCK_PEERPARTY_VERSION.to_string());
        }
        inner.progress(phase(id, mode, PeerPartyProgressPhase::Starting));
        rt::sleep_ms(400).await;
        if let Some(problem) = (inner.deps.start_session)(game_id) {
            inner.progress(PeerPartyProgress {
                message: Some(problem.clone()),
                ..phase(id, mode, PeerPartyProgressPhase::Failed)
            });
            return Ok(launch_failed(problem));
        }
        let started_at = iso_now();
        inner.progress(phase(id, mode, PeerPartyProgressPhase::Done));
        inner.set_session(Some(PeerPartySession {
            game_id: game_id.to_string(),
            title: title.clone(),
            started_at: started_at.clone(),
            exe: inner.exe_of(&inner.latest(&game)),
            pid: None,
            mode,
            players: split.map(|plan| plan.players),
        }));
        inner.emit_status(&game);
        inner.log(&match split {
            Some(plan) => format!(
                "peerparty: started {title} in split-screen, {} players{}",
                plan.players,
                if plan.keyboard_mouse {
                    " (player 1 on keyboard and mouse)"
                } else {
                    ""
                }
            ),
            None => format!("peerparty: started {title}"),
        });
        Ok(LaunchResult {
            ok: true,
            error: None,
            started_at: Some(started_at),
        })
    }

    pub async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible> {
        // The mock "scans" every folder at once.
        let games = self.inner.deps.games.lock();
        Ok(PeerPartyCompatible {
            ids: games
                .values()
                .filter(|game| mock_peer_party_block(game).is_none())
                .map(|game| game.id.clone())
                .collect(),
            scanning: false,
        })
    }

    pub async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>> {
        Ok(self.inner.state.lock().session.clone())
    }

    pub async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus> {
        Ok(self.inner.offline_status())
    }

    pub async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus> {
        // Try again after a failure: the next try works (as it would once GitHub answers again).
        self.inner.state.lock().offline_fail = false;
        refresh_offline(&self.inner).await
    }

    pub async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus> {
        let state = self.inner.state.lock();
        let status = |lan: PeerPartyOverlayStatusLan| PeerPartyOverlayStatus {
            active: state.session.is_some(),
            game_title: state.session.as_ref().map(|s| s.title.clone()),
            lan,
            players: None,
            mode: None,
            split_players: None,
        };
        let Some(session) = &state.session else {
            return Ok(status(PeerPartyOverlayStatusLan::Off));
        };
        if session.mode == Some(PeerPartySessionMode::Split) {
            return Ok(PeerPartyOverlayStatus {
                mode: Some(PeerPartyMode::Split),
                split_players: session.players.filter(|players| *players != 0),
                ..status(PeerPartyOverlayStatusLan::Off)
            });
        }
        // Every start time here is one iso_time() wrote.
        let started = playout_shared::js_date::date_parse_ms(&session.started_at).unwrap_or(0);
        if rt::date_now() - started < MOCK_LAN_STARTING_MS {
            Ok(status(PeerPartyOverlayStatusLan::Starting))
        } else {
            Ok(PeerPartyOverlayStatus {
                players: Some(state.players),
                ..status(PeerPartyOverlayStatusLan::On)
            })
        }
    }

    pub async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult> {
        rt::sleep_ms(500).await;
        let lan = {
            let state = self.inner.state.lock();
            state
                .session
                .as_ref()
                .is_some_and(|s| s.mode != Some(PeerPartySessionMode::Split))
        };
        self.inner.log(&format!(
            "peerparty: invite {}",
            if lan { "sent" } else { "not taken" }
        ));
        Ok(PeerPartyInviteResult {
            result: if lan {
                PeerPartyInviteResultResult::Sent
            } else {
                PeerPartyInviteResultResult::None
            },
            message: None,
        })
    }
}
