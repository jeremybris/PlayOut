//! Recompilations in the mock (the core's recomp/): a small catalog matched to two sample ROM games. Doom 64 (N64) has
//! two source ports, Doom64EX+ (recommended, installed, one release behind) and Doom64EX; Sonic the Hedgehog 2
//! (Genesis) has the RSDKv4 decompilation, a game inside a multi-game repo that needs the player's Data.rsdk before it
//! starts. Installs walk through the real phases with 'recomp:progress'; every change emits 'recomp:changed' and
//! rewrites the games' metadata.recomp (so the UP button follows), like the real service.
//!
//! Saves are copied to `<Emulation folder>/Recompilations Saves/<name>`; Doom64EX+ also has a suggested save folder (as
//! "Find automatically" leaves one) so the Add button shows.
//! `recomp=pinned` starts Doom64EX+ pinned to its older release (Pinned to v4.0.0.3, Back to latest) on both screens.
//! `recomp=conflict` starts Doom64EX+'s save copy in a conflict, so the banner and its two buttons can be checked.
//! Doom64EX+'s releases (Change version in Settings › Recompilations and on its Recompilation page) include a
//! pre-release and a hotfix published without a Windows build; picking an older one pins it there (no update offered)
//! until Back to latest. Doom64EX+'s folder holds several programs (two builds that could be the game, a tool, an
//! uninstaller, a crash reporter) so UP asks which one starts it and the Program picker has something to choose from;
//! Browse… "picks" a program outside the folder.
//!
//! "Delete the original disc image?" (the core's recomp/image_offer.rs) follows the core's rules: asked at the third
//! start of the same program, whether the player picked or confirmed it or PlayOut found it; never while a game file
//! the recompilation is started with is the ROM. The sample library has no disc image with a recompilation, so here any
//! ROM card is asked about (Sonic 2's decompilation reads Data.rsdk, not the ROM, so its third start asks); Delete
//! keeps the card (rom_removed) and Play then starts the recompilation.
//! Delete moves it aside first and starts the recompilation to check it runs without it (the core's test run,
//! held_files.rs): Sonic 2's decompilation "crashes" shortly after it starts (the Restore question shows), any other
//! recompilation passes once it ran MOCK_IMAGE_TEST_MS and its session ended (the file goes to the Recycle Bin, a toast
//! says so).
//!
//! The browser's Add (the core's add_validate.rs, metadata cloud) checks a made-up GitHub: any
//! github.com/`<owner>`/`<repo>` passes (a 'gitlab' link is not GitHub, a repo named 'missing' is not found, one named
//! 'nowin' has no Windows download, 'archived' / 'fork' in the name show those warnings, a catalog repository is listed
//! already); Paste reads https://github.com/Zelda64Recomp/Zelda64Recomp. An added one shows as "Added by you · awaiting
//! approval" and is "suggested" 2 s later (still awaiting approval); Remove asks whether to uninstall it too when it is
//! installed.
//!
//! PORT-NOTE: the original's functions kept a reference to a record across an `await`; here a record is looked up
//! again after every wait, so one uninstalled during the wait is an error instead of a change nobody sees.

mod catalog;
mod state;

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{
    AddRecompResult, ApiError, ApiResult, RecompAnswerResult, RecompFolderKind,
    RecompImageOfferAnswer, SaveConflictKeep,
};
use playout_shared::recomp::{
    AddedRecompState, GameFileAccepts, GameFileSource, GameFileState, GameRecomps, InstalledRecomp,
    InstalledRecompVerified, RecompAddInput, RecompBrowseEntry, RecompBrowseTitle,
    RecompBrowseView, RecompCatalogFetchedAt, RecompCatalogStatus, RecompCloudState, RecompEntry,
    RecompExeChosen, RecompExecutableSource, RecompExecutables, RecompHeldAnswer, RecompHeldImage,
    RecompHeldState, RecompImageOffer, RecompImportFailure, RecompImportPhase,
    RecompImportProgress, RecompImportRequest, RecompImportResult, RecompImportScan,
    RecompImported, RecompImportedFrom, RecompLaunchFailure, RecompLaunchResult, RecompNotSent,
    RecompProgress, RecompProgressPhase, RecompRelease, RecompRepoAsset, RecompRepoCheck,
    RecompRepoCheckOk, RecompRepoCheckRefused, RecompRepoRefusal, RecompSaveSource, RecompSaves,
    RecompSettingsView, RecompSource, RecompTitle, RECOMP_SAVES_FOLDER,
};
use playout_shared::types::{
    Game, GameRecompInfo, GameRomRemoved, LaunchSpec, LibraryChangedPayload, LibraryChangedReason,
    PlayOutEvent, RecompChangedPayload, RecompHeldImagesPayload, RecompHeldImagesPayloadNote,
    RecompImageOffersPayload,
};
use regex::Regex;
use tracing::warn;

use self::catalog::{
    empty_cloud, entry, expand_template, mock_add_consoles, re, readme_for, releases_for,
    safe_folder, DOCUMENTS, MB, MOCK_ADD_CONSOLES,
};
use self::state::{
    base_progress, count_start, file_name_of, folder_key, image_key, iso, js_round,
    library_files_for, now, recomp_card, resolved_saves, GameMap, HeldBefore, ImageOffer, MockHeld,
    OfferState, State, UnpackedState,
};
use super::emitter::MockEmitter;
use super::{MockGames, MockLog};
use crate::lib::platforms::locale_compare;
use crate::rt;

pub struct RecompMockDeps {
    pub emitter: MockEmitter,
    /// The library (the matched games get metadata.recomp).
    pub games: MockGames,
    /// Start a play session for the game (the mock's launch); returns an error message when it cannot.
    pub start_session: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    /// End the play session now (a recompilation that "crashes" in the test run after Delete).
    pub end_session: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The game whose play session runs now (the test run waits for it to close before its verdict).
    pub running_game_id: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// `recomp=conflict`: Doom64EX+'s saves start in a conflict with their copy.
    pub conflict: bool,
    /// `recomp=pinned`: Doom64EX+ starts pinned to v4.0.0.3 (kept by Change version: no update, Back to latest).
    pub pinned: bool,
    /// The Emulation folder in use (save copies go to its Recompilations Saves folder).
    pub emulation_dir: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    pub log: Option<MockLog>,
}

/// What [`create_recomp_mock`] returns.
#[derive(Clone)]
pub struct RecompMock {
    pub api: RecompApi,
}

impl RecompMock {
    /// A game outside this library (a host's) matched with the catalog: its metadata.recomp, or None. (It does not
    /// touch the library, so it may be called with its lock held.)
    pub fn recomp_for_game(&self, game: &Game) -> Option<GameRecompInfo> {
        self.api.inner.state.lock().recomp_for_game(game)
    }
}

pub const MOCK_RECOMP_ROOT: &str = "C:\\Games\\PlayOut\\Recompilations";

pub const DOOM64EX_PLUS: &str = "github:atsb/doom64ex-plus";
pub const DOOM64EX: &str = "github:svkaiser/doom64ex";
pub const SONIC2_DECOMP: &str = "github:rubberduckycooly/sonic-1-2-2013-decompilation#sonic-2";
const SONIC1_DECOMP: &str = "github:rubberduckycooly/sonic-1-2-2013-decompilation#sonic-1";
/// A setup-program recompilation (Burnout Revenge): installed, its game put elsewhere, its unpacked folder unused.
pub const XERENGE: &str = "github:shipa-2/xerenge";
/// The game folder PlayOut unpacked from the Burnout Revenge image for Xerenge's setup (the core's
/// recomp/game_folder.rs).
pub const XERENGE_UNPACKED: &str = "C:\\Users\\Player\\Games\\Burnout Revenge\\game";

/// A fake install: phase steps, with the download ticking DOWNLOAD_TICKS times.
const STEP_MS: u64 = 300;
const DOWNLOAD_TICKS: u64 = 10;
/// How long one mock install takes from 'checking' to 'done'.
pub const RECOMP_INSTALL_MS: u64 = STEP_MS * (4 + DOWNLOAD_TICKS);
const DIALOG_MS: u64 = 300;
/// The mock's test run after Delete: a recompilation still running this long after it started passes.
pub const MOCK_IMAGE_TEST_MS: u64 = 3000;
/// How long after it starts a recompilation that "crashes" in the mock's test run closes.
pub const MOCK_CRASH_AFTER_MS: u64 = 1500;
/// Recompilations that close right after they start without their disc image in the mock.
const CRASHING_RECOMPS: [&str; 1] = [SONIC2_DECOMP];
const UNVERIFIED_WARNING: &str =
    "This download has no published checksum, so PlayOut could not verify it.";
/// The Emulation folder when the deps give none.
const DEFAULT_EMULATION_DIR: &str = "C:\\Users\\Player\\AppData\\Roaming\\PlayOut\\Emulation";

fn fail<T>(message: impl Into<String>) -> ApiResult<T> {
    Err(ApiError::new(message))
}

fn answered(ok: bool, message: impl Into<String>) -> RecompAnswerResult {
    RecompAnswerResult {
        ok,
        message: message.into(),
    }
}

fn dedupe(paths: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    paths
        .iter()
        .filter(|path| seen.insert(path.as_str()))
        .cloned()
        .collect()
}

/// The project's name as the mock's folder pickers and searches spell it: letters, digits, `_` and spaces.
fn plain_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ' '))
        .collect()
}

/// `n.toString(36)` of a time.
fn base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(char::from(DIGITS[(n % 36) as usize]));
        n /= 36;
        if n == 0 {
            return out.into_iter().rev().collect();
        }
    }
}

/// A deleted disc image or folder, planned under the locks before the wait (see `answer_recomp_image_offer`).
struct DeletePlan {
    recomp_id: String,
    game_id: String,
    /// The image to move aside, and its file name.
    image: Option<(String, String)>,
    /// The unpacked folder to move aside.
    folder: Option<String>,
    /// The question has a disc image.
    has_image: bool,
    /// The question has an unpacked folder.
    has_folder: bool,
    /// The question showed its disc image.
    saw_image: bool,
}

/// What pressing UP came to under the locks: start `name`, or nothing to start.
enum LaunchPlan {
    Start { id: String, name: String },
    Refused(RecompLaunchResult),
}

struct Inner {
    deps: RecompMockDeps,
    state: Mutex<State>,
}

/// The recompilations' part of the API (`Pick<PlayOutApi, 'getGameRecomps' | ... | 'cancelRecompImport'>`): the mock
/// API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct RecompApi {
    inner: Arc<Inner>,
}

impl RecompApi {
    /// Run `f` with this mock's state and the library locked (always the library first). `f` neither waits, nor
    /// emits, nor calls a dep.
    fn with<R>(&self, f: impl FnOnce(&mut State, &mut GameMap) -> R) -> R {
        let mut games = self.inner.deps.games.lock();
        let mut state = self.inner.state.lock();
        f(&mut state, &mut games)
    }

    fn emit(&self, event: PlayOutEvent) {
        self.inner.deps.emitter.emit(event);
    }

    fn log(&self, line: impl AsRef<str>) {
        if let Some(log) = &self.inner.deps.log {
            log(line.as_ref());
        }
    }

    fn saves_root(&self) -> String {
        let dir = match &self.inner.deps.emulation_dir {
            Some(emulation_dir) => emulation_dir(),
            None => DEFAULT_EMULATION_DIR.to_string(),
        };
        format!("{dir}\\{RECOMP_SAVES_FOLDER}")
    }

    fn emit_library(
        &self,
        reason: LibraryChangedReason,
        game_ids: Vec<String>,
        moved_to: Option<IndexMap<String, String>>,
    ) {
        self.emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
            reason,
            game_ids: Some(game_ids),
            moved_to,
        }));
    }

    fn emit_changed(&self, id: &str) {
        self.emit(PlayOutEvent::RecompChanged(RecompChangedPayload {
            ids: vec![id.into()],
        }));
    }

    /// Something of these recompilations changed: the library follows, then everyone hears of it.
    fn changed(&self, ids: Vec<String>) {
        let added = self.with(|state, games| state.sync_added_cards(games));
        if !added.is_empty() {
            self.emit_library(LibraryChangedReason::Metadata, added, None);
        }
        let matched = self.with(|state, games| state.sync_metadata(games));
        if !matched.is_empty() {
            self.emit_library(LibraryChangedReason::Metadata, matched, None);
        }
        let own = self.with(|state, games| state.sync_own_cards(games));
        if !own.removed.is_empty() {
            let moved_to = (!own.moved_to.is_empty()).then_some(own.moved_to);
            self.emit_library(LibraryChangedReason::Remove, own.removed, moved_to);
        }
        if !own.added.is_empty() {
            self.emit_library(LibraryChangedReason::Scan, own.added, None);
        }
        if !own.updated.is_empty() {
            self.emit_library(LibraryChangedReason::Metadata, own.updated, None);
        }
        self.emit(PlayOutEvent::RecompChanged(RecompChangedPayload { ids }));
    }

    fn change_one(&self, id: &str) {
        self.changed(vec![id.into()]);
    }

    fn set_executable(&self, id: &str, path: Option<&str>) -> ApiResult<RecompExecutables> {
        let line = self.with(|state, _| state.set_executable(id, path))?;
        self.log(line);
        self.change_one(id);
        self.with(|state, _| state.executables_view(id))
    }

    fn emit_offers(&self) {
        let offers = self.with(|state, games| state.pending_offers(games));
        self.emit(PlayOutEvent::RecompImageOffers(RecompImageOffersPayload {
            offers,
        }));
    }

    // --- The test run after Delete (the core's held_files.rs) ----------------------------------------------------------

    fn emit_held(&self, note: Option<RecompHeldImagesPayloadNote>) {
        let items = self.with(|state, games| state.held_list(games));
        self.emit(PlayOutEvent::RecompHeldImages(RecompHeldImagesPayload {
            items,
            note,
        }));
    }

    /// Start the recompilation and judge it (the core's test_start), then release the files or ask.
    fn start_held_test(&self, hold_id: &str) {
        let held = self.with(|state, _| {
            let held = state.held.get_mut(hold_id)?;
            held.state = RecompHeldState::Testing;
            held.reason = None;
            held.decided_at = None;
            Some(held.clone())
        });
        let Some(held) = held else {
            return;
        };
        self.emit_held(None);
        let api = self.clone();
        rt::spawn_detached(async move {
            if let Err(err) = api.run_held_test(&held).await {
                warn!(
                    "[mock] recomp {}: the test run failed: {err}",
                    held.recomp_id
                );
            }
        });
    }

    /// The test's verdict: the files stay aside and the question shows.
    fn decide_held(&self, held: &MockHeld, state: RecompHeldState, reason: String) {
        self.with(|s, _| {
            if let Some(held) = s.held.get_mut(&held.hold_id) {
                held.state = state;
                held.reason = Some(reason.clone());
                held.decided_at = Some(now());
            }
        });
        self.log(format!(
            "recomp {}: test without {}: {state} ({reason})",
            held.recomp_id,
            held.what()
        ));
        self.emit_held(None);
    }

    async fn run_held_test(&self, held: &MockHeld) -> ApiResult<()> {
        let id = held.recomp_id.as_str();
        let name = self.with(|state, _| state.name_or(id, "The recompilation").to_string());
        rt::sleep_ms(DIALOG_MS).await;
        let refused = match self.launch_recomp(&held.game_id, Some(id)).await? {
            RecompLaunchResult::Ok { .. } => None,
            RecompLaunchResult::Failed {
                reason: RecompLaunchFailure::Failed,
                message,
            } => Some((
                RecompHeldState::Crashed,
                format!("{name} did not start: {message}"),
            )),
            RecompLaunchResult::NeedsFiles { .. } => Some((
                RecompHeldState::Crashed,
                format!("{name} asks for its game files without it"),
            )),
            RecompLaunchResult::Failed { message, .. } => {
                Some((RecompHeldState::NotTested, message))
            }
            RecompLaunchResult::SaveConflict { .. } | RecompLaunchResult::ChooseExe { .. } => {
                Some((
                    RecompHeldState::NotTested,
                    "it was not started for another reason".into(),
                ))
            }
        };
        if let Some((state, reason)) = refused {
            self.decide_held(held, state, reason);
            return Ok(());
        }
        if CRASHING_RECOMPS.contains(&id) {
            rt::sleep_ms(MOCK_CRASH_AFTER_MS).await;
            if let Some(end_session) = &self.inner.deps.end_session {
                end_session();
            }
            self.decide_held(
                held,
                RecompHeldState::Crashed,
                format!(
                    "{name} closed {} s after it started (exit code 3221225477)",
                    js_round(MOCK_CRASH_AFTER_MS as f64 / 1000.0)
                ),
            );
            return Ok(());
        }
        rt::sleep_ms(MOCK_IMAGE_TEST_MS).await;
        // As the core: still running proves nothing; the verdict waits for the game to close (the mock's session ends
        // on its own after a few seconds, a normal exit).
        while self.running_game_id().as_deref() == Some(held.game_id.as_str()) {
            rt::sleep_ms(250).await;
        }
        self.with(|state, _| state.held.shift_remove(&held.hold_id));
        let what = held.what();
        self.log(format!(
            "recomp {id}: runs without {what}; moved it to the Recycle Bin"
        ));
        self.emit_held(Some(RecompHeldImagesPayloadNote {
            ok: true,
            message: format!("{name} started without {what}; it is now in the Recycle Bin."),
        }));
        self.change_one(id);
        Ok(())
    }

    fn running_game_id(&self) -> Option<String> {
        self.inner.deps.running_game_id.as_ref().and_then(|f| f())
    }

    /// Restore: back where it was, an ordinary ROM card again, and kept for this recompilation.
    fn restore_held(&self, held: &MockHeld) {
        let restored = self.with(|_, games| {
            let before = held.before.as_ref().filter(|_| held.image.is_some())?;
            let game = games
                .get_mut(&held.game_id)
                .filter(|game| game.rom_removed.is_some())?;
            game.rom_path = Some(before.rom_path.clone());
            if before.install_size.is_some() {
                game.install_size = before.install_size.clone();
            }
            if let LaunchSpec::Emulator { rom_path, .. } = &mut game.launch {
                *rom_path = before
                    .launch_rom_path
                    .clone()
                    .unwrap_or_else(|| before.rom_path.clone());
            }
            game.rom_removed = None;
            Some(game.id.clone())
        });
        if let Some(game_id) = restored {
            self.emit_library(LibraryChangedReason::Update, vec![game_id], None);
        }
        self.with(|state, _| {
            if let Some(image) = &held.image {
                if let Some(offer) = state.image_offers.get_mut(&held.offer_key) {
                    offer.state = OfferState::Kept;
                } else {
                    state.image_offers.insert(
                        image_key(&held.recomp_id, image),
                        ImageOffer {
                            state: OfferState::Kept,
                            recomp_id: held.recomp_id.clone(),
                            game_id: held.game_id.clone(),
                            image: Some(image.clone()),
                            folder: None,
                            at: held.at.clone(),
                        },
                    );
                }
            }
            if held.folder.is_some() {
                if let Some(unpacked) = state.unpacked.get_mut(&held.recomp_id) {
                    unpacked.state = UnpackedState::Kept;
                }
            }
        });
    }

    // --- installs -----------------------------------------------------------------

    fn report(&self, progress: RecompProgress) {
        self.with(|state, _| state.progress.insert(progress.id.clone(), progress.clone()));
        self.emit(PlayOutEvent::RecompProgress(progress));
    }

    /// Install `id` once the installs before it are done.
    fn enqueue(&self, id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.with(|state, _| {
            let name = &state.require_entry(id)?.name;
            if state.busy(id) {
                return fail(format!("{name} is already installing"));
            }
            Ok(())
        })?;
        self.report(base_progress(id));
        let start = self.with(|state, _| {
            state.queue.push_back((id.into(), tag.map(str::to_string)));
            !std::mem::replace(&mut state.installing, true)
        });
        if start {
            let api = self.clone();
            rt::spawn_detached(async move {
                while let Some((id, tag)) = api.next_queued() {
                    if let Err(err) = api.run_install(&id, tag.as_deref()).await {
                        api.report(RecompProgress {
                            phase: RecompProgressPhase::Failed,
                            // `String(err)` of a JS Error.
                            message: Some(format!("Error: {err}")),
                            ..base_progress(&id)
                        });
                    }
                }
            });
        }
        Ok(())
    }

    fn next_queued(&self) -> Option<(String, Option<String>)> {
        self.with(|state, _| {
            let next = state.queue.pop_front();
            state.installing = next.is_some();
            next
        })
    }

    async fn run_install(&self, id: &str, tag: Option<&str>) -> ApiResult<()> {
        let e = self.with(|state, _| state.require_entry(id).cloned())?;
        self.report(RecompProgress {
            phase: RecompProgressPhase::Checking,
            message: Some("Looking for the newest release…".into()),
            ..base_progress(id)
        });
        rt::sleep_ms(STEP_MS).await;
        let (release, updating) = self.with(|state, _| {
            let previous = state.installed.get(id);
            let release = match (tag, previous) {
                (Some(tag), _) => state.releases_of(id).iter().find(|r| r.tag == tag),
                (None, Some(record)) if record.pinned_tag.is_some() => state.newest_of(id),
                (None, previous) => state.latest_stable(id, previous.map(|p| p.tag.as_str())),
            };
            (release.cloned(), previous.is_some())
        });
        let found = release.and_then(|release| Some((release.asset.clone()?, release)));
        let Some((asset, release)) = found else {
            self.report(RecompProgress {
                phase: RecompProgressPhase::Failed,
                message: Some(match tag {
                    Some(tag) => format!("Release {tag} has no Windows download."),
                    None => format!("{} has no Windows download yet.", e.name),
                }),
                ..base_progress(id)
            });
            return Ok(());
        };
        let total = asset.size;
        let warning = asset
            .sha256
            .is_none()
            .then(|| UNVERIFIED_WARNING.to_string());
        for i in 1..=DOWNLOAD_TICKS {
            rt::sleep_ms(STEP_MS).await;
            self.report(RecompProgress {
                phase: RecompProgressPhase::Downloading,
                progress: Some(i as f64 / DOWNLOAD_TICKS as f64),
                bytes: Some(js_round((total * i) as f64 / DOWNLOAD_TICKS as f64)),
                total: Some(total),
                message: Some(format!("Downloading {}", asset.name)),
                warning: warning.clone(),
                ..base_progress(id)
            });
        }
        for phase in [
            RecompProgressPhase::Verifying,
            RecompProgressPhase::Extracting,
            RecompProgressPhase::Installing,
        ] {
            self.report(RecompProgress {
                phase,
                total: Some(total),
                warning: warning.clone(),
                ..base_progress(id)
            });
            rt::sleep_ms(STEP_MS).await;
        }
        self.with(|state, _| {
            // The record as it is now: what the player changed during the download carries over too.
            let previous = state.installed.get(id).filter(|_| updating).cloned();
            let record = installed_record(state, &e, &release, previous, tag.is_some());
            state.installed.insert(id.into(), record);
        });
        self.report(RecompProgress {
            phase: RecompProgressPhase::Done,
            progress: Some(1.0),
            bytes: Some(total),
            total: Some(total),
            message: Some(if updating {
                format!("Updated to {}", release.tag)
            } else {
                format!("Installed {}", release.tag)
            }),
            warning,
            ..base_progress(id)
        });
        self.log(format!(
            "recomp {id} {} at {}",
            if updating { "updated" } else { "installed" },
            release.tag
        ));
        self.change_one(id);
        Ok(())
    }
}

/// The record an install leaves: what the player set for `previous` carries over.
fn installed_record(
    state: &State,
    e: &RecompEntry,
    release: &RecompRelease,
    previous: Option<InstalledRecomp>,
    tag_chosen: bool,
) -> InstalledRecomp {
    let at = now();
    let (asset, size, sha256) = match &release.asset {
        Some(asset) => (asset.name.clone(), asset.size, asset.sha256.clone()),
        None => Default::default(),
    };
    let previous = previous.as_ref();
    let mut game_files = previous.map(|p| p.game_files.clone()).unwrap_or_default();
    for need in &e.needs {
        if let Some(pick) = state.picks.get(&format!("{}|{}", e.id, need.id)) {
            game_files
                .entry(need.id.clone())
                .or_insert_with(|| pick.clone());
        }
    }
    let auto_exe = if e.installer {
        Some(asset.clone())
    } else {
        e.exe.clone()
    };
    // The program the user chose carries over (the mock's files never go away).
    let chosen = previous
        .filter(|p| p.exe_chosen == Some(RecompExeChosen::User))
        .and_then(|p| p.exe.clone())
        .filter(|exe| !exe.is_empty());
    // (PlayOut's confirmed pick stays confirmed while the update keeps it, as the core's carry_exe_choice.)
    let still_confirmed = previous
        .is_some_and(|p| p.exe_chosen == Some(RecompExeChosen::Confirmed) && p.exe == auto_exe);
    InstalledRecomp {
        id: e.id.clone(),
        dir: previous.map_or_else(
            || format!("{MOCK_RECOMP_ROOT}\\{}", safe_folder(e)),
            |p| p.dir.clone(),
        ),
        tag: release.tag.clone(),
        published_at: release.published_at.clone(),
        asset,
        download_bytes: size,
        disk_bytes: Some(js_round(size as f64 * 3.4)),
        verified: match &sha256 {
            Some(_) if sha256 == e.scanned_sha256 => InstalledRecompVerified::Scanned,
            Some(_) => InstalledRecompVerified::Github,
            None => InstalledRecompVerified::Unverified,
        },
        sha256: sha256.unwrap_or_else(|| format!("{:0<64}", "c0ffee")),
        exe_chosen: if chosen.is_some() {
            Some(RecompExeChosen::User)
        } else {
            still_confirmed.then_some(RecompExeChosen::Confirmed)
        },
        auto_exe: chosen.is_some().then(|| auto_exe.clone()),
        exe: chosen.or(auto_exe),
        exe_identified: None,
        image_ask_after: None,
        installed_at: previous.map_or_else(|| at.clone(), |p| p.installed_at.clone()),
        updated_at: at,
        release_files: vec![e.exe.as_deref().unwrap_or("game.exe").to_lowercase()],
        auto_update: previous.is_some_and(|p| p.auto_update),
        game_files,
        save_paths: previous.map_or_else(|| e.save_paths.clone(), |p| p.save_paths.clone()),
        save_source: previous
            .and_then(|p| p.save_source)
            .or((!e.save_paths.is_empty()).then_some(RecompSaveSource::Catalog)),
        save_suggestions: previous.and_then(|p| p.save_suggestions.clone()),
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: previous.map_or_else(empty_cloud, |p| p.cloud.clone()),
        prev_tag: previous.and_then(|p| {
            if p.tag == release.tag {
                p.prev_tag.clone()
            } else {
                Some(p.tag.clone())
            }
        }),
        // An older release chosen for an installed recompilation (either screen) is pinned, as the core's run_install.
        pinned_tag: if tag_chosen && previous.is_some() {
            state.pin_of(&e.id, &release.tag)
        } else {
            None
        },
        imported: None,
    }
}

// --- the API ------------------------------------------------------------------

impl RecompApi {
    pub async fn scan_recomp_import(
        &self,
        paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>> {
        rt::sleep_ms(600).await;
        let picked = paths.map_or_else(
            || {
                vec![
                    "C:\\Recomp Library".to_string(),
                    "C:\\Users\\Player\\Desktop\\Quiver Launcher".to_string(),
                ]
            },
            <[String]>::to_vec,
        );
        Ok(Some(self.with(|state, _| {
            let mut catalog: Vec<_> = state
                .entries
                .values()
                .map(|e| state.import_choice(e))
                .collect();
            catalog.sort_by(|a, b| locale_compare(&a.name, &b.name));
            RecompImportScan {
                picked,
                items: state.import_items(),
                ignored: 2,
                catalog,
            }
        })))
    }

    pub async fn import_recomps(
        &self,
        items: &[RecompImportRequest],
    ) -> ApiResult<RecompImportResult> {
        let known = self.with(|state, _| {
            state.import_cancelled = false;
            state.import_items()
        });
        let mut result = RecompImportResult {
            imported: Vec::new(),
            failed: Vec::new(),
            not_started: Vec::new(),
        };
        for (i, req) in items.iter().enumerate() {
            let item = known.iter().find(|item| item.folder == req.folder);
            let (cancelled, e, installed) = self.with(|state, _| {
                (
                    state.import_cancelled,
                    state.entries.get(&req.recomp_id).cloned(),
                    state.installed.contains_key(&req.recomp_id),
                )
            });
            if cancelled {
                result.not_started.push(req.folder.clone());
                continue;
            }
            let refused = |message: String| RecompImportFailure {
                folder: req.folder.clone(),
                recomp_id: req.recomp_id.clone(),
                message,
            };
            let (Some(item), Some(e)) = (item, e) else {
                result.failed.push(refused(
                    "That folder was not in the list PlayOut found.".into(),
                ));
                continue;
            };
            if installed || item.blocked.is_some() {
                result.failed.push(refused(
                    item.blocked
                        .clone()
                        .unwrap_or_else(|| format!("{} is already installed in PlayOut.", e.name)),
                ));
                continue;
            }
            let bytes_total = item.bytes.unwrap_or(0);
            let progress = |phase: RecompImportPhase, bytes_done: u64| {
                PlayOutEvent::RecompImportProgress(RecompImportProgress {
                    index: i as u32 + 1,
                    total: items.len() as u32,
                    folder: req.folder.clone(),
                    name: e.name.clone(),
                    phase,
                    bytes_done,
                    bytes_total: Some(bytes_total),
                })
            };
            for phase in [
                RecompImportPhase::Checking,
                RecompImportPhase::Moving,
                RecompImportPhase::Switching,
            ] {
                self.emit(progress(phase, 0));
                rt::sleep_ms(STEP_MS).await;
            }
            let dir = format!("{MOCK_RECOMP_ROOT}\\{}", safe_folder(&e));
            let version_known = item.version.as_ref().is_some_and(|v| !v.is_empty());
            let at = now();
            let record = InstalledRecomp {
                id: e.id.clone(),
                dir: dir.clone(),
                tag: item.version.clone().unwrap_or_default(),
                published_at: None,
                asset: String::new(),
                download_bytes: 0,
                disk_bytes: item.bytes,
                sha256: String::new(),
                verified: InstalledRecompVerified::Unverified,
                exe: e.exe.clone(),
                exe_chosen: None,
                auto_exe: None,
                exe_identified: None,
                image_ask_after: None,
                installed_at: at.clone(),
                updated_at: at.clone(),
                release_files: Vec::new(),
                auto_update: false,
                game_files: IndexMap::new(),
                save_paths: Vec::new(),
                save_source: None,
                save_suggestions: None,
                save_copy_folder: None,
                old_copy_adopted: None,
                cloud: empty_cloud(),
                prev_tag: None,
                pinned_tag: None,
                imported: Some(RecompImportedFrom {
                    from: item.launcher,
                    at,
                    from_dir: req.folder.clone(),
                    version_known,
                }),
            };
            self.with(|state, _| state.installed.insert(e.id.clone(), record));
            self.emit(progress(RecompImportPhase::Done, bytes_total));
            result.imported.push(RecompImported {
                folder: req.folder.clone(),
                recomp_id: e.id.clone(),
                name: e.name.clone(),
                dir,
                renamed: true,
                left_in_old: 0,
                links_not_fixed: 0,
                version_known,
            });
        }
        if !result.imported.is_empty() {
            self.changed(
                result
                    .imported
                    .iter()
                    .map(|done| done.recomp_id.clone())
                    .collect(),
            );
        }
        self.log(format!("importRecomps {}", serde_json::to_string(&result)?));
        Ok(result)
    }

    pub async fn cancel_recomp_import(&self) -> ApiResult<()> {
        self.with(|state, _| state.import_cancelled = true);
        Ok(())
    }

    pub async fn get_game_recomps(&self, game_id: &str) -> ApiResult<Option<GameRecomps>> {
        Ok(self.with(|state, games| {
            let game = games.get(game_id)?;
            let title = state.title_for(game)?;
            let members: Vec<RecompEntry> = title
                .entries
                .iter()
                .filter_map(|id| state.entries.get(id).cloned())
                .collect();
            Some(GameRecomps {
                game_id: game_id.into(),
                title: title.clone(),
                installed: title
                    .entries
                    .iter()
                    .filter_map(|id| Some((id.clone(), state.installed.get(id)?.clone())))
                    .collect(),
                preferred: state.preferred_of(title),
                updates: title
                    .entries
                    .iter()
                    .filter_map(|id| Some((id.clone(), state.update_of(id)?)))
                    .collect(),
                game_files: members
                    .iter()
                    .map(|e| (e.id.clone(), state.game_file_states(games, e, game_id)))
                    .collect(),
                library_files: library_files_for(games, game_id),
                original_image: state.original_image_of(games, game, title),
                entries: members,
            })
        }))
    }

    pub async fn set_preferred_recomp(&self, game_id: &str, recomp_id: &str) -> ApiResult<()> {
        self.with(|state, games| {
            let key = games
                .get(game_id)
                .and_then(|game| state.title_for(game))
                .filter(|title| title.entries.iter().any(|id| id == recomp_id))
                .map(|title| title.key.clone())
                .ok_or_else(|| {
                    ApiError::new(format!("{recomp_id} is not a recompilation of this game"))
                })?;
            state.preferred.insert(key, recomp_id.into());
            Ok::<_, ApiError>(())
        })?;
        self.change_one(recomp_id);
        Ok(())
    }

    pub async fn install_recomp(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        // (An empty tag asked for the newest release, as in the original.)
        self.enqueue(recomp_id, tag.filter(|tag| !tag.is_empty()))
    }

    pub async fn update_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        self.with(|state, _| state.require_installed(recomp_id).map(|_| ()))?;
        self.enqueue(recomp_id, None)
    }

    pub async fn set_recomp_version(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.with(|state, _| {
            state.require_installed(recomp_id)?;
            state.require_idle(recomp_id)
        })?;
        let Some(tag) = tag else {
            return self.enqueue(recomp_id, None);
        };
        // The release in use already: only its pin may change.
        let in_use = self.with(|state, _| {
            let name = &state.require_entry(recomp_id)?.name;
            let Some(release) = state.releases_of(recomp_id).iter().find(|r| r.tag == tag) else {
                return fail(format!("{tag} is not a release of {name}."));
            };
            if release.asset.is_none() {
                return fail(format!("{tag} of {name} has no Windows download."));
            }
            let pin = state.pin_of(recomp_id, tag);
            let record = state.require_installed_mut(recomp_id)?;
            if record.tag != tag {
                return Ok(false);
            }
            record.pinned_tag = pin;
            Ok(true)
        })?;
        if in_use {
            self.change_one(recomp_id);
            return Ok(());
        }
        self.enqueue(recomp_id, Some(tag))
    }

    pub async fn update_all_recomps(&self) -> ApiResult<()> {
        for id in self.with(|state, _| state.all_updates()).keys() {
            if !self.with(|state, _| state.busy(id)) {
                self.enqueue(id, None)?;
            }
        }
        Ok(())
    }

    pub async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>> {
        rt::sleep_ms(STEP_MS).await;
        Ok(self.with(|state, _| state.all_updates()))
    }

    pub async fn uninstall_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        self.with(|state, _| {
            state.require_installed(recomp_id)?;
            state.require_idle(recomp_id)?;
            state.installed.shift_remove(recomp_id);
            state.progress.shift_remove(recomp_id);
            Ok::<_, ApiError>(())
        })?;
        self.log(format!("recomp {recomp_id} uninstalled"));
        self.change_one(recomp_id);
        Ok(())
    }

    /// Whether UP can start the game's recompilation now, or why not.
    fn plan_launch(&self, game_id: &str, recomp_id: Option<&str>) -> ApiResult<LaunchPlan> {
        let refuse = |reason: RecompLaunchFailure, message: String| {
            Ok(LaunchPlan::Refused(RecompLaunchResult::Failed {
                reason,
                message,
            }))
        };
        self.with(|state, games| {
            let Some(title) = games.get(game_id).and_then(|game| state.title_for(game)) else {
                return refuse(
                    RecompLaunchFailure::NotInstalled,
                    "This game has no recompilation.".into(),
                );
            };
            let id = recomp_id.map_or_else(|| state.preferred_of(title), str::to_string);
            let e = state.require_entry(&id)?.clone();
            let Some(record) = state.installed.get(&id) else {
                return refuse(
                    RecompLaunchFailure::NotInstalled,
                    format!("{} is not installed.", e.name),
                );
            };
            if state.busy(&id) {
                return refuse(
                    RecompLaunchFailure::Running,
                    format!("{} is updating.", e.name),
                );
            }
            // Which program starts the game is unclear (the core's exe_unclear): nobody chose or confirmed it and
            // several could be the game (Doom64EX+ ships two builds), so UP asks first.
            let executables = state.executables_view(&id)?;
            let could_be_the_game = executables
                .candidates
                .iter()
                .filter(|candidate| candidate.note.is_none())
                .count();
            if !e.installer
                && record.exe_chosen.is_none()
                && executables.source == RecompExecutableSource::Auto
                && could_be_the_game > 1
            {
                return Ok(LaunchPlan::Refused(RecompLaunchResult::ChooseExe {
                    recomp_id: id,
                    executables,
                }));
            }
            let states = state.game_file_states(games, &e, game_id);
            if states.iter().any(|file| !file.ready) {
                return Ok(LaunchPlan::Refused(RecompLaunchResult::NeedsFiles {
                    needs: states.into_iter().filter(|file| !file.ready).collect(),
                }));
            }
            let record = state.require_installed_mut(&id)?;
            // Library files found for a need are remembered, as the core does when it auto-picks them.
            for file in states {
                let Some(path) = file.path.filter(|path| !path.is_empty()) else {
                    continue;
                };
                if file.source == Some(GameFileSource::Library) {
                    record.game_files.entry(file.need.id).or_insert(
                        playout_shared::recomp::RecompGameFileChoice {
                            path,
                            source: GameFileSource::Library,
                        },
                    );
                }
            }
            if let Some(conflict) = record
                .cloud
                .conflict
                .clone()
                .filter(|_| record.cloud.enabled)
            {
                return Ok(LaunchPlan::Refused(RecompLaunchResult::SaveConflict {
                    conflict,
                }));
            }
            Ok(LaunchPlan::Start { id, name: e.name })
        })
    }

    pub async fn launch_recomp(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult> {
        let (id, name) = match self.plan_launch(game_id, recomp_id)? {
            LaunchPlan::Start { id, name } => (id, name),
            LaunchPlan::Refused(result) => return Ok(result),
        };
        let error = (self.inner.deps.start_session)(game_id).filter(|error| !error.is_empty());
        if let Some(message) = error {
            return Ok(RecompLaunchResult::Failed {
                reason: RecompLaunchFailure::Running,
                message,
            });
        }
        let line = self.with(|state, _| {
            state.require_installed(&id).map(|record| {
                format!(
                    "launch recomp {name}: {}\\{}",
                    record.dir,
                    record.exe.as_deref().unwrap_or("?")
                )
            })
        })?;
        self.log(line);
        let asked = self.with(|state, games| {
            let record = state.require_installed_mut(&id)?;
            // PlayOut's pick started the game: confirmed, so UP never asks later (the core's confirm_exe).
            record.exe_chosen.get_or_insert(RecompExeChosen::Confirmed);
            Ok::<_, ApiError>(count_start(record) && state.offer_images(games, &id))
        })?;
        if asked {
            self.emit_offers();
        }
        let copied = self.with(|state, _| {
            let Some(record) = state.installed.get_mut(&id) else {
                return false;
            };
            if record.cloud.enabled {
                record.cloud.synced_at = Some(now());
                record.cloud.pending = false;
                record.cloud.error = None;
            }
            record.cloud.enabled
        });
        if copied {
            self.emit_changed(&id);
        }
        Ok(RecompLaunchResult::Ok { warning: None })
    }

    pub async fn get_recomp_releases(&self, recomp_id: &str) -> ApiResult<Vec<RecompRelease>> {
        self.with(|state, _| state.require_entry(recomp_id).map(|_| ()))?;
        rt::sleep_ms(STEP_MS).await;
        Ok(self.with(|state, _| {
            let newest = state.newest_of(recomp_id).map(|r| r.tag.as_str());
            state
                .releases_of(recomp_id)
                .iter()
                .map(|r| RecompRelease {
                    newest: Some(newest == Some(r.tag.as_str())),
                    pins: Some(r.asset.is_some() && state.pin_of(recomp_id, &r.tag).is_some()),
                    ..r.clone()
                })
                .collect()
        }))
    }

    pub async fn get_recomp_readme(&self, recomp_id: &str) -> ApiResult<String> {
        let e = self.with(|state, _| state.require_entry(recomp_id).cloned())?;
        rt::sleep_ms(STEP_MS).await;
        Ok(readme_for(&e))
    }

    fn set_choice(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        let states = self.with(|state, games| {
            state.set_choice(
                games,
                game_id,
                recomp_id,
                need_id,
                path,
                GameFileSource::Picked,
            )
        })?;
        self.emit_changed(recomp_id);
        Ok(states)
    }

    pub async fn pick_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
    ) -> ApiResult<Vec<GameFileState>> {
        let (game, need) = self.with(|state, _| {
            let e = state.require_entry(recomp_id)?;
            let need = e.needs.iter().find(|need| need.id == need_id);
            need.map(|need| (e.game.clone(), need.clone()))
                .ok_or_else(|| ApiError::new(format!("Unknown game file {need_id}")))
        })?;
        rt::sleep_ms(DIALOG_MS).await;
        let folder = format!("{DOCUMENTS}\\Games\\{game}");
        let data_file = need
            .file_name
            .as_deref()
            .filter(|name| !name.is_empty() && need.formats.iter().any(|f| f == ".rsdk"));
        let path = if need.accepts == GameFileAccepts::Folder {
            folder
        } else if let Some(name) = data_file {
            format!("{folder}\\{name}")
        } else {
            self.with(|_, games| library_files_for(games, game_id))
                .into_iter()
                .next()
                .unwrap_or_else(|| {
                    let format = need.formats.first().map_or("", String::as_str);
                    format!("{folder}{format}")
                })
        };
        self.set_choice(game_id, recomp_id, need_id, Some(&path))
    }

    pub async fn set_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        self.set_choice(game_id, recomp_id, need_id, path)
    }

    pub async fn list_recomp_executables(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        self.with(|state, _| state.executables_view(recomp_id))
    }

    pub async fn set_recomp_executable(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<RecompExecutables> {
        self.set_executable(recomp_id, path)
    }

    pub async fn pick_recomp_executable(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        let e = self.with(|state, _| {
            let e = state.require_entry(recomp_id)?.clone();
            state.require_installed(recomp_id)?;
            Ok::<_, ApiError>(e)
        })?;
        rt::sleep_ms(DIALOG_MS).await;
        let name = file_name_of(e.exe.as_deref().unwrap_or("Game.exe"));
        let path = format!("C:\\Users\\Player\\Games\\{}\\{name}", e.game);
        self.set_executable(recomp_id, Some(&path))
    }

    pub async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView> {
        let saves_dir = self.saves_root();
        Ok(self.with(|state, games| RecompSettingsView {
            catalog: state.catalog_status.clone(),
            root: MOCK_RECOMP_ROOT.into(),
            rows: state.rows(games, &saves_dir),
            busy: state
                .progress
                .values()
                .filter(|p| state.busy(&p.id))
                .cloned()
                .collect(),
            saves_dir,
        }))
    }

    pub async fn browse_recomps(&self) -> ApiResult<RecompBrowseView> {
        const DAY: i64 = 24 * 60 * 60 * 1000;
        /// 2026-11-14T12:00:00Z.
        const BASE: i64 = 1_794_657_600_000;
        const STARS: [u64; 4] = [420, 96, 1310, 870];
        Ok(self.with(|state, games| {
            let mut titles = Vec::new();
            let mut n: usize = 0;
            let mut new_count = 0;
            for title in state.titles.values() {
                let mut entries = Vec::new();
                for id in &title.entries {
                    let Some(e) = state.entries.get(id) else {
                        continue;
                    };
                    // Made-up dates and stars (the mock catalog has none), so every sort order shows a difference.
                    let is_new = n == 0;
                    if is_new {
                        new_count += 1;
                    }
                    let added = state.added_state.get(id).copied();
                    entries.push(RecompBrowseEntry {
                        id: id.clone(),
                        name: e.name.clone(),
                        repo: e.repo.clone(),
                        game: e.game.clone(),
                        author: e.author.clone(),
                        blurb: e.blurb.clone(),
                        tags: e.tags.clone(),
                        stars: Some(e.stars.unwrap_or(STARS[n % 4])),
                        added_at: Some(
                            e.added_at
                                .clone()
                                .unwrap_or_else(|| iso(BASE - n as i64 * 9 * DAY)),
                        ),
                        updated_at: Some(
                            e.updated_at
                                .clone()
                                .unwrap_or_else(|| iso(BASE - (n as i64 * 5 % 17) * DAY)),
                        ),
                        latest_tag: e.latest_tag.clone(),
                        download_bytes: e.download_bytes,
                        recommended: e.recommended,
                        archived: e.archived,
                        repo_url: e.repo_url.clone(),
                        installed: state.installed.contains_key(id),
                        is_new: is_new && added.is_none(),
                        favorite: state.favorites.contains(id),
                        library_game_id: state.added_card_of(games, id),
                        added,
                        awaiting: added.map(|added| {
                            matches!(
                                added,
                                AddedRecompState::Queued | AddedRecompState::Suggested
                            )
                        }),
                        // As the core: never scanned by a catalog (Install asks first); 'local' = not sent.
                        unscanned: added.map(|_| true),
                        not_sent: (added == Some(AddedRecompState::Local))
                            .then_some(RecompNotSent::Off),
                        refused_reason: None,
                    });
                    n += 1;
                }
                if entries.is_empty() {
                    continue;
                }
                titles.push(RecompBrowseTitle {
                    key: title.key.clone(),
                    game: title.game.clone(),
                    system_id: title.system_id.clone(),
                    console: title.console.clone(),
                    cover_url: entries
                        .iter()
                        .filter_map(|listed| state.entries.get(&listed.id)?.cover_url.clone())
                        .find(|url| !url.is_empty()),
                    entries,
                    game_ids: state
                        .games_for_title(games, &title.key)
                        .into_iter()
                        .map(|game| game.id.clone())
                        .collect(),
                });
            }
            RecompBrowseView {
                catalog: state.catalog_status.clone(),
                titles,
                new_count,
            }
        }))
    }

    pub async fn read_recomp_clipboard(&self) -> ApiResult<String> {
        Ok("https://github.com/Zelda64Recomp/Zelda64Recomp".into())
    }

    pub async fn check_recomp_repo(&self, url: &str) -> ApiResult<RecompRepoCheck> {
        static OTHER_HOST: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)gitlab|codeberg"));
        static REPO: LazyLock<Regex> = LazyLock::new(|| {
            re(r"^(?:https?://)?(?:www\.)?(?:github\.com/)?([A-Za-z0-9-]+)/([A-Za-z0-9._-]+)")
        });
        static DOT_GIT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\.git$"));
        static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"[-_.]+"));
        static CAMEL: LazyLock<Regex> = LazyLock::new(|| re(r"([a-z])([A-Z])"));
        static PORT_WORDS: LazyLock<Regex> =
            LazyLock::new(|| re(r"(?i)\b(?:recomp(?:iled)?|decomp|port|pc)\b"));
        static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));

        rt::sleep_ms(700).await;
        let refused = |reason: RecompRepoRefusal, message: String, existing_id: Option<String>| {
            Ok(RecompRepoCheck::Refused(RecompRepoCheckRefused {
                reason,
                message,
                existing_id,
            }))
        };
        // (JS trim: white space and the byte order mark.)
        let text = url.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if OTHER_HOST.is_match(text) {
            return refused(
                RecompRepoRefusal::NotGithub,
                "That is not a GitHub link. Only GitHub repositories can be added.".into(),
                None,
            );
        }
        let Some(m) = REPO.captures(text) else {
            return refused(
                RecompRepoRefusal::BadUrl,
                "That could not be read as a repository. Paste its address, such as github.com/owner/repo."
                    .into(),
                None,
            );
        };
        let name = &m[2];
        let repo = format!("{}/{}", &m[1], DOT_GIT.replace(name, ""));
        let lower = repo.to_lowercase();
        let listed = self.with(|state, _| {
            state
                .entries
                .values()
                .find(|e| e.repo.to_lowercase() == lower)
                .map(|e| e.id.clone())
        });
        if listed.is_some() {
            return refused(
                RecompRepoRefusal::AlreadyListed,
                format!("{repo} is in the browser already."),
                listed,
            );
        }
        if lower.contains("missing") {
            return refused(
                RecompRepoRefusal::NotFound,
                "No public repository was found there. It may be private, renamed or removed."
                    .into(),
                None,
            );
        }
        if lower.contains("nowin") {
            return refused(
                RecompRepoRefusal::NoWindows,
                "None of that repository’s releases has a Windows download.".into(),
                None,
            );
        }
        let game = CAMEL.replace_all(name, "${1} ${2}");
        let game = SEPARATORS.replace_all(&game, " ");
        let game = PORT_WORDS.replace_all(&game, "");
        let game = SPACES.replace_all(&game, " ");
        let game = game.trim();
        Ok(RecompRepoCheck::Ok(RecompRepoCheckOk {
            id: format!("github:{lower}"),
            repo_url: format!("https://github.com/{repo}"),
            description: format!("A native PC port of {}.", SEPARATORS.replace_all(name, " ")),
            stars: Some(1234),
            license: Some("MIT".into()),
            archived: lower.contains("archived"),
            fork: lower.contains("fork"),
            tag: "v1.2.0".into(),
            asset: RecompRepoAsset {
                name: format!("{name}-v1.2.0-windows-x64.zip"),
                size: 42 * MB,
            },
            game: if game.is_empty() { name } else { game }.to_string(),
            consoles: mock_add_consoles(),
            repo,
        }))
    }

    pub async fn add_recomp(&self, input: RecompAddInput) -> ApiResult<AddRecompResult> {
        static NOT_IN_KEYS: LazyLock<Regex> = LazyLock::new(|| re(r"[^a-z0-9]+"));
        rt::sleep_ms(300).await;
        let RecompAddInput {
            id,
            game,
            system_id,
        } = input;
        let repo = id.strip_prefix("github:").unwrap_or(&id).to_string();
        let title_key = self.with(|state, _| {
            if state.entries.contains_key(&id) {
                return fail(format!("{repo} is in the browser already."));
            }
            let console = MOCK_ADD_CONSOLES
                .iter()
                .find(|(console, _)| *console == system_id)
                .map_or("Other", |(_, name)| name);
            let name = repo.split('/').nth(1).unwrap_or(&repo);
            let e = RecompEntry {
                system_id: system_id.clone(),
                console: console.into(),
                blurb: format!("A native PC port of {game}."),
                stars: Some(1234),
                completeness: None,
                added_at: Some(now()),
                sources: vec![RecompSource::User],
                ..entry(&id, name, &game)
            };
            state.releases.insert(id.clone(), releases_for(&e));
            state.entries.insert(id.clone(), e);
            let lower = game.to_lowercase();
            let title = state
                .titles
                .values_mut()
                .find(|title| title.system_id == system_id && title.game.to_lowercase() == lower);
            if let Some(title) = title {
                title.entries.push(id.clone());
            } else {
                let key = format!("{system_id}:{}", NOT_IN_KEYS.replace_all(&lower, ""));
                state.titles.insert(
                    key.clone(),
                    RecompTitle {
                        key,
                        game: game.clone(),
                        system_id: system_id.clone(),
                        console: console.into(),
                        aliases: None,
                        entries: vec![id.clone()],
                    },
                );
            }
            state
                .added_state
                .insert(id.clone(), AddedRecompState::Queued);
            Ok(state
                .title_of_entry(&id)
                .map(|title| title.key.clone())
                .unwrap_or_default())
        })?;
        self.log(format!("recomp {id} added"));
        self.change_one(&id);
        // Sent for approval a moment later (the core's metadata cloud).
        let (api, added) = (self.clone(), id.clone());
        rt::set_timeout(2000, move || {
            let sent = api.with(|state, _| {
                state
                    .added_state
                    .get_mut(&added)
                    .map(|state| *state = AddedRecompState::Suggested)
            });
            if sent.is_some() {
                api.change_one(&added);
            }
        });
        Ok(AddRecompResult { id, title_key })
    }

    pub async fn remove_added_recomp(&self, recomp_id: &str, uninstall: bool) -> ApiResult<()> {
        if !self.with(|state, _| state.added_state.contains_key(recomp_id)) {
            return fail("That recompilation was not added on this PC.");
        }
        rt::sleep_ms(200).await;
        self.with(|state, _| {
            if uninstall && state.installed.contains_key(recomp_id) {
                state.require_idle(recomp_id)?;
                state.installed.shift_remove(recomp_id);
                state.progress.shift_remove(recomp_id);
            }
            state.added_state.remove(recomp_id);
            state.titles.retain(|_, title| {
                let members = title.entries.len();
                title.entries.retain(|id| id != recomp_id);
                title.entries.len() == members || !title.entries.is_empty()
            });
            if !state.installed.contains_key(recomp_id) {
                state.entries.shift_remove(recomp_id);
                state.releases.remove(recomp_id);
            }
            Ok::<_, ApiError>(())
        })?;
        self.log(format!("recomp {recomp_id} removed from the browser"));
        self.change_one(recomp_id);
        Ok(())
    }

    pub async fn set_recomp_favorite(&self, recomp_id: &str, favorite: bool) -> ApiResult<()> {
        let card = self.with(|state, games| {
            if favorite {
                state.favorites.insert(recomp_id.into());
            } else {
                state.favorites.remove(recomp_id);
            }
            let id = state.added_card_of(games, recomp_id)?;
            let card = games
                .get_mut(&id)
                .filter(|card| card.favorite != favorite)?;
            card.favorite = favorite;
            Some(id)
        });
        if let Some(card) = card {
            self.emit_library(LibraryChangedReason::Update, vec![card], None);
        }
        self.change_one(recomp_id);
        Ok(())
    }

    pub async fn add_recomp_to_library(&self, recomp_id: &str) -> ApiResult<String> {
        static NOT_IN_IDS: LazyLock<Regex> = LazyLock::new(|| re(r"[^A-Za-z0-9]+"));
        // The card's id, and whether it is new.
        let (id, new) = self.with(|state, games| {
            if let Some(existing) = state.added_card_of(games, recomp_id) {
                return Ok((existing, false));
            }
            let e = state.require_entry(recomp_id)?;
            let id = format!(
                "rom:{}:added-{}",
                e.system_id,
                NOT_IN_IDS.replace_all(recomp_id, "-")
            );
            let mut card = recomp_card(
                id.clone(),
                format!("Recompilations/added/{recomp_id}"),
                &e.system_id,
                &e.name,
                ("recompAdded", recomp_id),
            );
            card.favorite = state.favorites.contains(recomp_id);
            card.metadata.description = Some(if e.description.is_empty() {
                e.blurb.clone()
            } else {
                e.description.clone()
            });
            card.metadata.developers = Some(vec![e.author.clone()]);
            card.metadata.recomp = Some(GameRecompInfo {
                title_key: state.title_of_entry(recomp_id).map_or_else(
                    || format!("{}:{}", e.system_id, e.game.to_lowercase()),
                    |title| title.key.clone(),
                ),
                count: 1,
                installed: state
                    .installed
                    .contains_key(recomp_id)
                    .then(|| recomp_id.to_string())
                    .into_iter()
                    .collect(),
                preferred: recomp_id.into(),
                achievements: None,
                updated_at: now(),
            });
            // (The hero goes only with a cover.)
            if let Some(cover) = e.cover_url.clone().filter(|url| !url.is_empty()) {
                card.media.cover = Some(cover);
                card.media.hero = e.hero_url.clone().filter(|url| !url.is_empty());
            }
            games.insert(id.clone(), card);
            Ok::<_, ApiError>((id, true))
        })?;
        if new {
            self.emit_library(LibraryChangedReason::Scan, vec![id.clone()], None);
            self.change_one(recomp_id);
        }
        Ok(id)
    }

    pub async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus> {
        self.with(|state, _| state.catalog_status.refreshing = true);
        rt::sleep_ms(800).await;
        self.with(|state, _| {
            let at = now();
            state.catalog_status.fetched_at = RecompCatalogFetchedAt {
                decomp_buddy: Some(at.clone()),
                recomplauncher: Some(at),
            };
            state.catalog_status.offline = Vec::new();
            state.catalog_status.refreshing = false;
        });
        self.changed(Vec::new());
        Ok(self.with(|state, _| state.catalog_status.clone()))
    }

    pub async fn set_recomp_auto_update(&self, recomp_id: &str, on: bool) -> ApiResult<()> {
        self.with(|state, _| {
            state
                .require_installed_mut(recomp_id)
                .map(|record| record.auto_update = on)
        })?;
        self.emit_changed(recomp_id);
        Ok(())
    }

    pub async fn set_recomp_save_paths(
        &self,
        recomp_id: &str,
        paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>> {
        let saves = self.with(|state, _| {
            state.require_installed(recomp_id)?;
            let (save_paths, source) = match paths {
                None => {
                    let catalog = state.require_entry(recomp_id)?.save_paths.clone();
                    let source = (!catalog.is_empty()).then_some(RecompSaveSource::Catalog);
                    (catalog, source)
                }
                Some(paths) => (dedupe(paths), Some(RecompSaveSource::User)),
            };
            let record = state.require_installed_mut(recomp_id)?;
            record.save_paths = save_paths;
            record.save_source = source;
            let in_use = resolved_saves(record);
            let dir = record.dir.clone();
            record
                .save_suggestions
                .get_or_insert_default()
                .retain(|template| !in_use.contains(&expand_template(template, &dir)));
            Ok::<_, ApiError>(record.save_paths.clone())
        })?;
        self.emit_changed(recomp_id);
        Ok(saves)
    }

    pub async fn add_recomp_save_folder(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<String>> {
        static TOO_BROAD: LazyLock<Regex> = LazyLock::new(|| {
            re(
                r"(?i)^[a-z]:\\(?:users\\[^\\]+(?:\\(?:appdata(?:\\(?:roaming|local))?|documents))?)?$",
            )
        });
        let name = self.with(|state, _| {
            state.require_installed(recomp_id)?;
            state.require_entry(recomp_id).map(|e| e.name.clone())
        })?;
        if path.is_none_or(str::is_empty) {
            rt::sleep_ms(DIALOG_MS).await;
        }
        let folder = path.map_or_else(
            || format!("{DOCUMENTS}\\My Games\\{}", plain_name(&name)),
            str::to_string,
        );
        if TOO_BROAD.is_match(&folder) {
            return fail("That folder is too broad to copy (pick the game’s own save folder).");
        }
        let saves = self.with(|state, _| {
            let record = state.require_installed_mut(recomp_id)?;
            let mut resolved = resolved_saves(record);
            if !resolved.contains(&folder) {
                resolved.push(folder.clone());
                record.save_paths = resolved;
            }
            record.save_source = Some(RecompSaveSource::User);
            let dir = record.dir.clone();
            record
                .save_suggestions
                .get_or_insert_default()
                .retain(|template| expand_template(template, &dir) != folder);
            Ok::<_, ApiError>(record.save_paths.clone())
        })?;
        self.emit_changed(recomp_id);
        Ok(saves)
    }

    pub async fn get_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        let saves_root = self.saves_root();
        self.with(|state, _| state.saves_of(recomp_id, &saves_root))
    }

    pub async fn find_recomp_save_folders(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        self.with(|state, _| state.require_installed(recomp_id).map(|_| ()))?;
        rt::sleep_ms(STEP_MS * 2).await;
        self.with(|state, _| {
            let name = plain_name(&state.require_entry(recomp_id)?.name);
            let record = state.require_installed_mut(recomp_id)?;
            if record.save_paths.is_empty() {
                // One folder found while none was known: it is used.
                record.save_paths = vec![format!("%LOCALAPPDATA%\\{name}")];
                record.save_source = Some(RecompSaveSource::Detected);
                record.save_suggestions = Some(Vec::new());
            } else {
                record.save_suggestions = Some(vec![format!("{{documents}}\\My Games\\{name}")]);
            }
            Ok::<_, ApiError>(())
        })?;
        self.emit_changed(recomp_id);
        self.get_recomp_saves(recomp_id).await
    }

    pub async fn set_recomp_cloud(&self, recomp_id: &str, enabled: bool) -> ApiResult<()> {
        self.with(|state, _| {
            let cloud = &mut state.require_installed_mut(recomp_id)?.cloud;
            cloud.enabled = enabled;
            cloud.error = None;
            cloud.pending = false;
            if enabled && cloud.conflict.is_none() {
                cloud.synced_at = Some(now());
            }
            Ok::<_, ApiError>(())
        })?;
        self.emit_changed(recomp_id);
        Ok(())
    }

    /// Both sides are the same from now on, with `hash`.
    fn cloud_in_step(cloud: &mut RecompCloudState, hash: &str) {
        cloud.synced_at = Some(now());
        cloud.synced_hash = Some(hash.into());
        cloud.local_hash = Some(hash.into());
        cloud.pending = false;
        cloud.error = None;
    }

    pub async fn sync_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompCloudState> {
        self.with(|state, _| state.require_installed(recomp_id).map(|_| ()))?;
        rt::sleep_ms(STEP_MS * 2).await;
        let cloud = self.with(|state, _| {
            let cloud = &mut state.require_installed_mut(recomp_id)?.cloud;
            if cloud.conflict.is_none() {
                Self::cloud_in_step(cloud, "h2");
            }
            Ok::<_, ApiError>(cloud.clone())
        })?;
        if cloud.conflict.is_none() {
            self.emit_changed(recomp_id);
        }
        Ok(cloud)
    }

    pub async fn resolve_recomp_conflict(
        &self,
        recomp_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState> {
        let cloud = self.with(|state, _| {
            let cloud = &mut state.require_installed_mut(recomp_id)?.cloud;
            // As the core: Start fresh only answers "the saves are gone".
            let gone = cloud
                .conflict
                .as_ref()
                .is_some_and(|conflict| conflict.gone == Some(true));
            if keep == SaveConflictKeep::Fresh && !gone {
                return fail("The saves came back meanwhile. Choose again.");
            }
            cloud.conflict = None;
            Self::cloud_in_step(cloud, &format!("h-{keep}"));
            Ok(cloud.clone())
        })?;
        self.log(format!("recomp {recomp_id}: kept the {keep} saves"));
        self.emit_changed(recomp_id);
        Ok(cloud)
    }

    pub async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>> {
        Ok(self.with(|state, games| state.pending_offers(games)))
    }

    /// Check an answer to a disc-image question; `Err`: nothing is deleted, with whether the questions changed.
    fn plan_delete(
        state: &mut State,
        games: &GameMap,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> Result<DeletePlan, (bool, RecompAnswerResult)> {
        let pending = state
            .image_offers
            .get(key)
            .filter(|offer| offer.state == OfferState::Pending);
        let Some(offer) = pending.cloned() else {
            return Err((
                false,
                answered(false, "That question was already answered."),
            ));
        };
        let recomp_id = offer.recomp_id.as_str();
        let name = offer
            .image
            .as_deref()
            .map_or_else(|| "the unpacked game folder".to_string(), file_name_of);
        // An item is remembered as kept only when the question showed it (as the core does): a question showing the
        // folder alone gives its image part back (asked again later).
        let shown = state.offer_view(games, key);
        let saw_image = offer.image.is_some()
            && shown
                .as_ref()
                .is_some_and(|shown| shown.file_name.is_some());
        let set_state = |state: &mut State, to: OfferState| {
            if let Some(offer) = state.image_offers.get_mut(key) {
                offer.state = to;
            }
        };
        if answer == RecompImageOfferAnswer::Keep {
            if offer.image.is_some()
                && !saw_image
                && shown.is_some_and(|shown| shown.folder.is_some())
            {
                state.image_offers.shift_remove(key);
            } else {
                set_state(state, OfferState::Kept);
            }
            if offer.folder.is_some() {
                keep_unpacked(state, recomp_id);
            }
            let what = match (&offer.image, &offer.folder) {
                (None, Some(folder)) => folder.clone(),
                _ => name,
            };
            return Err((true, answered(true, format!("Kept {what}"))));
        }
        let want_image = matches!(
            answer,
            RecompImageOfferAnswer::Delete | RecompImageOfferAnswer::DeleteBoth
        );
        let want_folder = matches!(
            answer,
            RecompImageOfferAnswer::DeleteFolder | RecompImageOfferAnswer::DeleteBoth
        );
        if want_folder && offer.folder.is_none() {
            return Err((
                false,
                answered(
                    false,
                    "Nothing was deleted: this question offers no game folder.",
                ),
            ));
        }
        if want_image && offer.image.is_none() {
            return Err((
                false,
                answered(
                    false,
                    "Nothing was deleted: this question offers no disc image.",
                ),
            ));
        }
        if want_image {
            let game = games
                .get(&offer.game_id)
                .filter(|game| game.rom_removed.is_none() && game.rom_path == offer.image);
            // Asked a while ago: what holds now decides (the core's offer_stale and folder_of).
            let refused = match (game, state.entries.get(recomp_id)) {
                (None, _) => Some(format!("{name} is no longer in your library.")),
                (Some(game), e) => {
                    let why = match e.filter(|_| state.installed.contains_key(recomp_id)) {
                        None => Some("the recompilation is no longer installed".to_string()),
                        Some(e) if state.still_setup(recomp_id) => {
                            Some(format!("{} still installs from it", e.name))
                        }
                        Some(e) => state.image_needed(games, e, game),
                    };
                    why.map(|why| format!("Nothing was deleted: {name} must stay ({why})."))
                }
            };
            if let Some(message) = refused {
                if offer.folder.is_none() {
                    state.image_offers.shift_remove(key);
                }
                return Err((true, answered(false, message)));
            }
        }
        let folder = offer.folder.as_ref().filter(|_| want_folder);
        if let Some(folder) = folder {
            let may_go = state
                .folder_of(recomp_id)
                .is_some_and(|found| found.path.to_lowercase() == folder.to_lowercase());
            if !may_go {
                return Err((
                    true,
                    answered(
                        false,
                        format!(
                            "Nothing was deleted: {folder} must stay (the game is installed around it and reads its \
                             game data from it)."
                        ),
                    ),
                ));
            }
        }
        Ok(DeletePlan {
            image: offer
                .image
                .clone()
                .filter(|_| want_image)
                .map(|image| (image, name)),
            folder: folder.cloned(),
            has_image: offer.image.is_some(),
            has_folder: offer.folder.is_some(),
            saw_image,
            recomp_id: offer.recomp_id,
            game_id: offer.game_id,
        })
    }

    pub async fn answer_recomp_image_offer(
        &self,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        let plan = match self.with(|state, games| Self::plan_delete(state, games, key, answer)) {
            Ok(plan) => plan,
            Err((offers_changed, result)) => {
                if offers_changed {
                    self.emit_offers();
                }
                return Ok(result);
            }
        };
        let recomp_id = plan.recomp_id.as_str();
        rt::sleep_ms(DIALOG_MS).await;
        // Moved aside (the core's hold_for_test), not to the Recycle Bin: the recompilation is started to check it
        // first.
        let mut held = self.with(|state, _| {
            let seq = state.held_seq;
            state.held_seq += 1;
            MockHeld {
                hold_id: format!("{}-{seq:06x}", base36(rt::date_now().max(0) as u64)),
                recomp_id: plan.recomp_id.clone(),
                game_id: plan.game_id.clone(),
                offer_key: key.into(),
                image: None,
                folder: None,
                at: now(),
                state: RecompHeldState::Testing,
                reason: None,
                decided_at: None,
                before: None,
            }
        });
        if let Some(folder) = &plan.folder {
            let moved = self.with(|state, _| {
                state
                    .unpacked
                    .get_mut(recomp_id)
                    .map(|unpacked| unpacked.state = UnpackedState::Deleted)
            });
            if moved.is_some() {
                held.folder = Some(folder.clone());
                self.log(format!("recomp {recomp_id}: {folder} moved aside"));
            }
        }
        if let Some((image, _)) = &plan.image {
            held.before = self.with(|_, games| {
                let game = games.get_mut(&plan.game_id)?;
                let launch_rom_path = match &mut game.launch {
                    LaunchSpec::Emulator { rom_path, .. } => Some(std::mem::take(rom_path)),
                    _ => None,
                };
                game.rom_removed = Some(GameRomRemoved {
                    at: now(),
                    recomp_id: recomp_id.into(),
                    rom_path: image.clone(),
                    launch_rom_path: None,
                    install_size: None,
                });
                game.rom_path = None;
                Some(HeldBefore {
                    rom_path: image.clone(),
                    launch_rom_path,
                    install_size: game.install_size.take(),
                })
            });
            if held.before.is_some() {
                held.image = Some(image.clone());
                self.log(format!("recomp {recomp_id}: {image} moved aside"));
                self.emit_library(
                    LibraryChangedReason::Update,
                    vec![plan.game_id.clone()],
                    None,
                );
            }
        }
        // The image first, then the folder.
        let moved: Vec<String> = plan
            .image
            .iter()
            .filter(|_| held.image.is_some())
            .map(|(_, name)| name.clone())
            .chain(held.folder.clone())
            .collect();
        let hold_id = held.hold_id.clone();
        let name = self.with(|state, _| {
            state.held.insert(hold_id.clone(), held);
            // The item a delete left out is remembered as kept (as the core does).
            let image_left = answer == RecompImageOfferAnswer::DeleteFolder && plan.has_image;
            if image_left && !plan.saw_image {
                state.image_offers.shift_remove(key);
            } else if let Some(offer) = state.image_offers.get_mut(key) {
                offer.state = if image_left {
                    OfferState::Kept
                } else {
                    OfferState::Deleted
                };
            }
            if answer == RecompImageOfferAnswer::Delete && plan.has_folder {
                keep_unpacked(state, recomp_id);
            }
            state.name_or(recomp_id, "the recompilation").to_string()
        });
        self.emit_offers();
        self.change_one(recomp_id);
        self.start_held_test(&hold_id);
        Ok(answered(
            true,
            format!(
                "Moved {} aside. Starting {name} to check it runs without it; it goes to the Recycle Bin once you \
                 close the game and it ran fine.",
                moved.join(" and ")
            ),
        ))
    }

    pub async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>> {
        Ok(self.with(|state, games| state.held_list(games)))
    }

    pub async fn answer_recomp_held_image(
        &self,
        hold_id: &str,
        answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        let Some(held) = self.with(|state, _| state.held.get(hold_id).cloned()) else {
            return Ok(answered(false, "That question was already answered."));
        };
        if held.state == RecompHeldState::Testing {
            return Ok(answered(
                false,
                "PlayOut is still checking it; wait for the result.",
            ));
        }
        let id = held.recomp_id.as_str();
        let what = held.what();
        if answer == RecompHeldAnswer::Retry {
            self.start_held_test(hold_id);
            let name = self.with(|state, _| state.name_or(id, "the recompilation").to_string());
            return Ok(answered(
                true,
                format!("Starting {name} again to check it runs without {what}"),
            ));
        }
        rt::sleep_ms(DIALOG_MS).await;
        self.with(|state, _| state.held.shift_remove(hold_id));
        if answer == RecompHeldAnswer::Delete {
            self.log(format!(
                "recomp {id}: {what} moved to the Recycle Bin (Delete anyway)"
            ));
            self.emit_held(None);
            return Ok(answered(true, format!("Moved {what} to the Recycle Bin")));
        }
        self.restore_held(&held);
        self.log(format!("recomp {id}: restored {what}"));
        self.emit_held(None);
        self.emit_offers();
        self.change_one(id);
        Ok(answered(true, format!("Restored {what}")))
    }

    pub async fn ask_recomp_image_delete(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> ApiResult<RecompImageOffer> {
        let key = self.with(|state, games| {
            let Some(game) = games.get(game_id) else {
                return fail("Unknown game");
            };
            let e = state.require_entry(recomp_id)?;
            state.require_installed(recomp_id)?;
            let folder = state.folder_of(recomp_id).map(|folder| folder.path);
            let rom = game
                .rom_path
                .as_deref()
                .filter(|path| !path.is_empty() && game.rom_removed.is_none());
            // The image, or why it must stay.
            let image = match rom {
                None => Err("This game has no disc image on this PC.".to_string()),
                Some(path) => {
                    let why = if state.still_setup(recomp_id) {
                        Some(format!("{} still installs from it", e.name))
                    } else {
                        state.image_needed(games, e, game)
                    };
                    match why {
                        Some(why) => Err(format!("{} must stay: {why}.", file_name_of(path))),
                        None => Ok(path.to_string()),
                    }
                }
            };
            let key = match (&image, &folder) {
                (Ok(image), _) => image_key(recomp_id, image),
                (Err(_), Some(folder)) => folder_key(recomp_id, folder),
                (Err(why), None) => return fail(why.as_str()),
            };
            state.image_offers.insert(
                key.clone(),
                ImageOffer {
                    state: OfferState::Pending,
                    recomp_id: recomp_id.into(),
                    game_id: game_id.into(),
                    image: image.ok(),
                    folder,
                    at: now(),
                },
            );
            Ok(key)
        })?;
        self.emit_offers();
        self.with(|state, games| state.offer_view(games, &key))
            .ok_or_else(|| ApiError::new("Unknown game"))
    }

    pub async fn open_recomp_folder(
        &self,
        recomp_id: &str,
        which: RecompFolderKind,
    ) -> ApiResult<()> {
        let saves_root = self.saves_root();
        let path = self.with(|state, _| {
            let record = state.require_installed(recomp_id)?;
            Ok::<_, ApiError>(match which {
                RecompFolderKind::Install => record.dir.clone(),
                RecompFolderKind::Copies => state.copies_of(recomp_id, &saves_root),
                RecompFolderKind::Saves => resolved_saves(record)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| record.dir.clone()),
            })
        })?;
        self.log(format!("openRecompFolder({which}): {path}"));
        Ok(())
    }
}

/// The folder unpacked for `recomp_id` stays: remembered, unless it was answered (or went) before.
fn keep_unpacked(state: &mut State, recomp_id: &str) {
    if let Some(unpacked) = state.unpacked.get_mut(recomp_id) {
        if unpacked.state == UnpackedState::Unpacked {
            unpacked.state = UnpackedState::Kept;
        }
    }
}

/// The recompilations of one mock API; the matched games of `deps.games` get their metadata.recomp at once.
pub fn create_recomp_mock(deps: RecompMockDeps) -> RecompMock {
    let state = Mutex::new(State::new(deps.conflict, deps.pinned));
    let api = RecompApi {
        inner: Arc::new(Inner { deps, state }),
    };
    api.with(|state, games| state.sync_metadata(games));
    RecompMock { api }
}
