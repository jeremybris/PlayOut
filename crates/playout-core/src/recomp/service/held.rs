// service.ts — "The test run after Delete" (services/held_files.rs) and the Recompilation page's "Delete…".
//
// A Delete answer moves the image (and/or the unpacked folder) aside into a hidden folder beside it, keeps the card,
// and starts the recompilation at once. Once the game is closed (its process, or the game a launcher it started
// handed over to) after at least IMAGE_TEST_MS with a normal exit: the files go to the Recycle Bin. It did not start,
// closed before, or exited with an error: the player is asked whether to restore them. A start refused for another
// reason (already running, a save conflict, which program…) judges nothing: the files stay aside and the player picks
// Restore, Test again or Delete anyway. A test PlayOut did not finish (it closed) is asked about at the next start.
// Nothing goes to the Recycle Bin untested or unasked.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::RecompAnswerResult;
use playout_shared::recomp::{
    GameFileState, RecompHeldAnswer, RecompHeldImage, RecompHeldState, RecompImageOffer,
    RecompLaunchFailure, RecompLaunchResult, RecompOriginalImage,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, PlayOutEvent, RecompHeldImagesPayload, RecompHeldImagesPayloadNote,
};
use tokio::time::Instant;

use crate::i18n::t_main;
use crate::launcher::types::{ChildExit, ChildProcess};
use crate::recomp::image_offer::{folder_offer_key, has_disc_image, image_offer_key};
use crate::recomp::state::{
    RecompHeldRecord, RecompHeldRecordState, RecompImageOfferRecord, RecompImageOfferRecordState,
    RecompManifest, RecompUnpackedFolderRecordState,
};
use crate::services::held_files::{new_hold_id, HeldEntry};
use crate::util::game_title::display_title;
use crate::util::paths::normalize_path;

use super::images::{folder_view, FolderCheck};
use super::launch::OnSpawn;
use super::{
    basename, detach, message, st_read, st_update, tm, tm_err, BeforeMove, HoldFolderOptions,
    HoldImageOptions, HoldResult, ImagePlan, ImagePlanOptions, Inner, RestoreCard, IMAGE_TEST_MS,
};

/// `hold_for_test`'s answer: moved aside (its hold runs a test next), or nothing (more) was moved and why.
pub(crate) enum HoldAttempt {
    Held { hold_id: String, message: String },
    Refused { message: String },
}

/// What a test run showed. (`None` where a verdict is asked: PlayOut is closing, no verdict.)
enum TestVerdict {
    Passed,
    Failed {
        state: RecompHeldRecordState,
        reason: String,
    },
}

/// A process that ended, and when.
#[derive(Clone)]
struct Exit {
    code: Option<i32>,
    signal: Option<String>,
    at: Instant,
}

impl Exit {
    fn now(exit: ChildExit) -> Self {
        Exit {
            code: exit.code,
            signal: exit.signal,
            at: Instant::now(),
        }
    }
}

/// What the start of a test told about the game's process.
#[derive(Default)]
struct Watched {
    spawned_at: Option<Instant>,
    exit: Option<Exit>,
}

fn answer(ok: bool, message: String) -> RecompAnswerResult {
    RecompAnswerResult { ok, message }
}

fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

/// What a hold moved aside, in words ("Burnout Revenge (USA).iso", "C:\…\game", or both).
fn held_what(r: &RecompHeldRecord) -> String {
    match (filled(&r.image).map(basename), filled(&r.folder)) {
        (Some(image), Some(folder)) => t_main(
            "mainRecomp.held.imageAndFolder",
            Some(&translate_vars! { "image" => image, "folder" => folder }),
        ),
        (Some(image), None) if !image.is_empty() => image,
        (_, Some(folder)) => folder.to_string(),
        _ => tm("mainRecomp.held.theFiles"),
    }
}

/// An exit code as Node reports it: Windows codes are unsigned (3221225477 for 0xC0000005, not -1073741819).
fn exit_code(code: i32) -> i64 {
    if cfg!(windows) {
        i64::from(code as u32)
    } else {
        i64::from(code)
    }
}

/// Seconds in words.
fn secs(lasted: Duration) -> String {
    // JS `Math.round(ms / 1000)`.
    format!("{} s", (lasted.as_millis() + 500) / 1000)
}

impl Inner {
    fn test_ms(&self) -> u64 {
        self.deps.image_test_ms.unwrap_or(IMAGE_TEST_MS)
    }

    fn test_poll_ms(&self) -> u64 {
        self.deps.image_test_poll_ms.unwrap_or(1000)
    }

    fn hold_active(&self, hold_id: &str) -> bool {
        self.m.lock().active_holds.contains(hold_id)
    }

    fn release_hold(&self, hold_id: &str) {
        self.m.lock().active_holds.remove(hold_id);
    }

    /// The test run is available (the file work can hold, release and restore; and hold a folder when one goes).
    pub(crate) fn hold_mode(&self, with_folder: bool) -> bool {
        self.deps
            .original_image
            .as_ref()
            .is_some_and(|f| f.supports_hold() && (!with_folder || f.supports_hold_folder()))
    }

    fn recomp_name_of(&self, id: &str, m: &RecompManifest) -> String {
        self.entry_of(id, m.installed.get(id))
            .map(|e| e.name)
            .unwrap_or_else(|| tm("mainRecomp.launch.defaultName"))
    }

    async fn set_held(
        &self,
        hold_id: &str,
        patch: impl FnOnce(&mut RecompHeldRecord) + Send,
    ) -> anyhow::Result<()> {
        let st = self.state().await?;
        st_update(&st, |mm| {
            if let Some(r) = mm.held_images.get_mut(hold_id) {
                patch(r);
            }
        })
        .await?;
        Ok(())
    }

    fn held_view(&self, r: &RecompHeldRecord, m: &RecompManifest) -> RecompHeldImage {
        let game = self.deps.library.get_game(&r.game_id);
        let state = match r.state {
            RecompHeldRecordState::Holding | RecompHeldRecordState::Testing => {
                if self.hold_active(&r.hold_id) {
                    RecompHeldState::Testing
                } else {
                    RecompHeldState::Interrupted
                }
            }
            RecompHeldRecordState::Crashed => RecompHeldState::Crashed,
            RecompHeldRecordState::NotTested => RecompHeldState::NotTested,
            RecompHeldRecordState::Passed => RecompHeldState::Passed,
        };
        let image = filled(&r.image).map(normalize_path);
        let mut files: Vec<String> = r.entries.iter().map(|e| basename(&e.original)).collect();
        let main = r
            .entries
            .iter()
            .position(|e| Some(normalize_path(&e.original)) == image);
        if let Some(main) = main.filter(|i| *i > 0) {
            let first = files.remove(main);
            files.insert(0, first);
        }
        RecompHeldImage {
            hold_id: r.hold_id.clone(),
            recomp_id: r.recomp_id.clone(),
            recomp_name: self.recomp_name_of(&r.recomp_id, m),
            game_id: r.game_id.clone(),
            game_title: match &game {
                Some(game) => display_title(game),
                None => basename(
                    r.image
                        .as_deref()
                        .or(r.folder.as_deref())
                        .unwrap_or(&r.game_id),
                ),
            },
            file_name: filled(&r.image).map(basename),
            files,
            folder: r.folder.clone(),
            state,
            reason: match state {
                RecompHeldState::Interrupted => Some(
                    r.reason
                        .clone()
                        .unwrap_or_else(|| tm("mainRecomp.held.interrupted")),
                ),
                RecompHeldState::Testing => None,
                _ => r.reason.clone(),
            },
            at: r.at.clone(),
            decided_at: if state == RecompHeldState::Interrupted {
                Some(r.decided_at.clone().unwrap_or_else(|| r.at.clone()))
            } else {
                r.decided_at.clone()
            },
        }
    }

    pub(crate) async fn held_images(&self) -> anyhow::Result<Vec<RecompHeldImage>> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let mut records: Vec<&RecompHeldRecord> = m.held_images.values().collect();
        records.sort_by(|a, b| a.at.cmp(&b.at));
        Ok(records.into_iter().map(|r| self.held_view(r, &m)).collect())
    }

    async fn emit_held(&self, note: Option<RecompHeldImagesPayloadNote>) -> anyhow::Result<()> {
        let items = self.held_images().await?;
        self.deps
            .events
            .emit(PlayOutEvent::RecompHeldImages(RecompHeldImagesPayload {
                items,
                note,
            }));
        Ok(())
    }

    /// A hold that failed: keep only what is still aside (asked about), or forget the record.
    ///
    /// PORT-NOTE: the hold leaves `active_holds` even when the manifest could not be written (TS left it there, so
    /// the files still aside showed as "testing" and could not be answered until PlayOut restarted).
    async fn settle_hold(
        &self,
        record: &RecompHeldRecord,
        still: Vec<HeldEntry>,
        why: &str,
    ) -> anyhow::Result<()> {
        let hold_id = &record.hold_id;
        let decided_at = self.now_iso();
        let written: anyhow::Result<()> = async {
            let st = self.state().await?;
            st_update(&st, |mm| {
                if still.is_empty() {
                    mm.held_images.shift_remove(hold_id);
                    return;
                }
                let r = mm
                    .held_images
                    .entry(hold_id.clone())
                    .or_insert_with(|| record.clone());
                r.entries = still;
                r.state = RecompHeldRecordState::NotTested;
                r.reason = Some(why.to_string());
                r.decided_at = Some(decided_at);
            })
            .await?;
            Ok(())
        }
        .await;
        self.release_hold(hold_id);
        written?;
        self.emit_held(None).await
    }

    /// Move what a Delete answer picked aside (the folder first, then the image), recorded before anything moves. On
    /// a failure what moved goes back; anything that cannot stays recorded and is asked about. On success the hold
    /// stays in active_holds for run_test.
    pub(crate) async fn hold_for_test(
        &self,
        key: &str,
        offer: &RecompImageOfferRecord,
        game: Option<&Game>,
        folder: Option<&str>,
    ) -> anyhow::Result<HoldAttempt> {
        let st = self.state().await?;
        let hold_id = new_hold_id(Some(self.now().timestamp_millis()), None);
        let record = RecompHeldRecord {
            hold_id: hold_id.clone(),
            recomp_id: offer.recomp_id.clone(),
            game_id: offer.game_id.clone(),
            offer_key: key.to_string(),
            image: if game.is_some() {
                offer.image.clone()
            } else {
                None
            },
            folder: folder.map(str::to_string),
            entries: Vec::new(),
            at: self.now_iso(),
            state: RecompHeldRecordState::Holding,
            reason: None,
            decided_at: None,
        };
        // What is aside for sure (the next move's record keeps it too).
        let committed: Arc<Mutex<Vec<HeldEntry>>> = Arc::new(Mutex::new(Vec::new()));
        self.m.lock().active_holds.insert(hold_id.clone());
        let moved = self
            .move_for_test(&record, offer, game, folder, &committed)
            .await;
        match moved {
            Ok(None) => {}
            Ok(Some(why)) => return Ok(HoldAttempt::Refused { message: why }),
            Err(err) => {
                let why = message(&err);
                let still = committed.lock().clone();
                let _ = self.settle_hold(&record, still, &why).await;
                return Ok(HoldAttempt::Refused {
                    message: t_main(
                        "mainRecomp.held.nothingMoreMoved",
                        Some(&translate_vars! { "error" => why }),
                    ),
                });
            }
        }
        // PORT-NOTE: TS let an unreadable manifest fail the whole answer here, after the files had moved aside: the
        // hold was then never tested. The name falls back instead, and the test runs.
        let name = match st_read(&st).await {
            Ok(m) => self.recomp_name_of(&offer.recomp_id, &m),
            Err(_) => tm("mainRecomp.launch.defaultName"),
        };
        let what = held_what(&record);
        self.log().info(format!(
            "recomp: {}: {what} moved aside; starting it to check it runs without",
            offer.recomp_id
        ));
        Ok(HoldAttempt::Held {
            hold_id,
            message: t_main(
                "mainRecomp.held.movedAside",
                Some(&translate_vars! { "what" => what, "name" => name }),
            ),
        })
    }

    /// The moves of hold_for_test (its `try` block): None once everything is aside, else why not (settled already).
    async fn move_for_test(
        &self,
        record: &RecompHeldRecord,
        offer: &RecompImageOfferRecord,
        game: Option<&Game>,
        folder: Option<&str>,
        committed: &Arc<Mutex<Vec<HeldEntry>>>,
    ) -> anyhow::Result<Option<String>> {
        let hold_id = record.hold_id.as_str();
        let files = self
            .deps
            .original_image
            .clone()
            .ok_or_else(|| tm_err("mainRecomp.offer.noFiles"))?;
        let st = self.state().await?;
        let before_move: BeforeMove = {
            let record = record.clone();
            let committed = committed.clone();
            Arc::new(move |entries: Vec<HeldEntry>| {
                let st = st.clone();
                let record = record.clone();
                let mut all = committed.lock().clone();
                all.extend(entries);
                async move {
                    st_update(&st, |mm| {
                        mm.held_images
                            .entry(record.hold_id.clone())
                            .or_insert_with(|| record.clone())
                            .entries = all;
                    })
                    .await?;
                    Ok(())
                }
                .boxed()
            })
        };
        if let Some(folder) = folder {
            let options = HoldFolderOptions {
                before_move: before_move.clone(),
            };
            match files
                .hold_folder(Path::new(folder), hold_id, options)
                .await?
            {
                HoldResult::Failed { message, stuck } => {
                    self.settle_hold(record, stuck, &message).await?;
                    return Ok(Some(message));
                }
                HoldResult::Ok { entries, .. } => *committed.lock() = entries,
            }
        }
        if let Some(game) = game {
            let options = HoldImageOptions {
                recomp_running: self.recomp_running_for(&game.id),
                before_move,
            };
            match files
                .hold(&game.id, &offer.recomp_id, hold_id, options)
                .await?
            {
                HoldResult::Failed { message, stuck } => {
                    // The folder went aside already: it goes back (nothing deleted), else it stays asked about.
                    let aside = committed.lock().clone();
                    let mut still = aside.clone();
                    if !aside.is_empty() {
                        still = files.restore(&aside, hold_id, None).await?.left;
                    }
                    still.extend(stuck);
                    self.settle_hold(record, still, &message).await?;
                    return Ok(Some(message));
                }
                HoldResult::Ok { entries, .. } => committed.lock().extend(entries),
            }
        }
        let all = committed.lock().clone();
        self.set_held(hold_id, |r| {
            r.state = RecompHeldRecordState::Testing;
            r.entries = all;
        })
        .await?;
        Ok(None)
    }

    /// A start refused: whether that says anything about the image ('crashed') or not ('not-tested').
    fn refusal_verdict(&self, result: RecompLaunchResult, name: &str) -> Option<TestVerdict> {
        let named = translate_vars! { "name" => name };
        let (state, reason) = match result {
            // Not a refusal; test_start never asks about one.
            RecompLaunchResult::Ok { .. } => return None,
            RecompLaunchResult::Failed {
                reason: RecompLaunchFailure::Failed,
                message,
            } => {
                if self.disposed() {
                    return None;
                }
                (
                    RecompHeldRecordState::Crashed,
                    t_main(
                        "mainRecomp.test.didNotStart",
                        Some(&translate_vars! { "name" => name, "error" => message }),
                    ),
                )
            }
            RecompLaunchResult::NeedsFiles { .. } => (
                RecompHeldRecordState::Crashed,
                t_main("mainRecomp.test.asksForFiles", Some(&named)),
            ),
            RecompLaunchResult::SaveConflict { .. } => (
                RecompHeldRecordState::NotTested,
                tm("mainRecomp.test.saveConflict"),
            ),
            RecompLaunchResult::ChooseExe { .. } => (
                RecompHeldRecordState::NotTested,
                t_main("mainRecomp.test.chooseExe", Some(&named)),
            ),
            RecompLaunchResult::Failed { message, .. } => {
                (RecompHeldRecordState::NotTested, message)
            }
        };
        Some(TestVerdict::Failed { state, reason })
    }

    /// Start the recompilation and judge it once it has closed (None: PlayOut is closing, no verdict). Still running
    /// proves nothing: a recompilation that cannot find its disc image often waits on an error box or a "select your
    /// ISO" picker. So the verdict waits for the end of the play session (its process, or the game a launcher it
    /// started handed over to). Passed: the session lasted at least IMAGE_TEST_MS and the process exited normally
    /// (exit code 0). Crashed: it did not start, it closed before IMAGE_TEST_MS, or it exited with an error code or a
    /// signal (asked about: the player may still answer Delete anyway).
    async fn test_start(&self, r: &RecompHeldRecord, name: &str) -> Option<TestVerdict> {
        let watched: Arc<Mutex<Watched>> = Arc::default();
        let on_spawn: OnSpawn = {
            let watched = watched.clone();
            Box::new(move |child: ChildProcess| {
                let mut seen = watched.lock();
                seen.spawned_at = Some(Instant::now());
                // It may have exited while the start was still being noted.
                if let Some(exit) = child.exit() {
                    seen.exit = Some(Exit::now(exit));
                    return;
                }
                drop(seen);
                detach(async move {
                    let exit = Exit::now(child.exited().await);
                    watched.lock().exit.get_or_insert(exit);
                });
            })
        };
        let result = match self
            .launch(&r.game_id, Some(&r.recomp_id), Some(on_spawn))
            .await
        {
            Ok(result) => result,
            Err(err) => RecompLaunchResult::Failed {
                reason: RecompLaunchFailure::Failed,
                message: message(&err),
            },
        };
        if self.disposed() {
            return None;
        }
        if !matches!(result, RecompLaunchResult::Ok { .. }) {
            return self.refusal_verdict(result, name);
        }
        let spawned_at = watched.lock().spawned_at;
        let Some(spawned_at) = spawned_at else {
            return Some(TestVerdict::Failed {
                state: RecompHeldRecordState::NotTested,
                reason: t_main(
                    "mainRecomp.test.notWatched",
                    Some(&translate_vars! { "name" => name }),
                ),
            });
        };
        let grace = Duration::from_millis(self.test_ms());
        // The last time the play session was seen going on after the process exited (a launcher handed over to the
        // game).
        let mut session_seen_at: Option<Instant> = None;
        loop {
            if self.disposed() {
                return None;
            }
            let ended = watched.lock().exit.clone();
            let session = self
                .deps
                .launcher
                .running()
                .is_some_and(|g| g.game_id == r.game_id);
            if let Some(ended) = ended {
                if !session {
                    let until = session_seen_at.map_or(ended.at, |seen| seen.max(ended.at));
                    let lasted = until.saturating_duration_since(spawned_at);
                    return Some(Self::exit_verdict(&ended, lasted, grace, name));
                }
                session_seen_at = Some(Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(self.test_poll_ms())).await;
        }
    }

    /// What the end of a test's play session says, in one whole sentence per case (how long it ran, and the signal or
    /// exit code when there is one).
    fn exit_verdict(ended: &Exit, lasted: Duration, grace: Duration, name: &str) -> TestVerdict {
        let late = lasted >= grace;
        let signal = filled(&ended.signal);
        if late && signal.is_none() && ended.code == Some(0) {
            return TestVerdict::Passed;
        }
        let mut vars = translate_vars! { "name" => name, "time" => secs(lasted) };
        let key = if let Some(signal) = signal {
            vars.insert("signal".to_string(), signal.into());
            if late {
                "mainRecomp.test.closedWithErrorSignal"
            } else {
                "mainRecomp.test.closedEarlySignal"
            }
        } else if let Some(code) = ended.code.filter(|c| *c != 0) {
            vars.insert("code".to_string(), exit_code(code).into());
            if late {
                "mainRecomp.test.closedWithErrorCode"
            } else {
                "mainRecomp.test.closedEarlyCode"
            }
        } else if late {
            "mainRecomp.test.closedWithError"
        } else {
            "mainRecomp.test.closedEarly"
        };
        TestVerdict::Failed {
            state: RecompHeldRecordState::Crashed,
            reason: t_main(key, Some(&vars)),
        }
    }

    /// Run (or run again) the test of a hold. `reserved`: the caller holds it in active_holds already.
    pub(crate) async fn run_test(&self, hold_id: &str, reserved: bool) {
        if !reserved && !self.m.lock().active_holds.insert(hold_id.to_string()) {
            return;
        }
        if let Err(err) = self.run_test_steps(hold_id).await {
            let why = message(&err);
            self.log()
                .warn(format!("recomp: the test run of {hold_id} failed: {why}"));
            let decided_at = self.now_iso();
            let _ = self
                .set_held(hold_id, |r| {
                    r.state = RecompHeldRecordState::NotTested;
                    r.reason = Some(t_main(
                        "mainRecomp.test.couldNotCheck",
                        Some(&translate_vars! { "error" => why }),
                    ));
                    r.decided_at = Some(decided_at);
                })
                .await;
            self.release_hold(hold_id);
            let _ = self.emit_held(None).await;
        }
        self.release_hold(hold_id);
    }

    async fn run_test_steps(&self, hold_id: &str) -> anyhow::Result<()> {
        let st = self.state().await?;
        let Some(r) = st_read(&st).await?.held_images.get(hold_id).cloned() else {
            return Ok(());
        };
        if self.disposed() {
            return Ok(());
        }
        self.set_held(hold_id, |r| {
            r.state = RecompHeldRecordState::Testing;
            r.reason = None;
            r.decided_at = None;
        })
        .await?;
        self.emit_held(None).await?;
        let name = self.recomp_name_of(&r.recomp_id, &st_read(&st).await?);
        // PlayOut is closing: the record stays 'testing' and is asked about at the next start.
        let Some(verdict) = self.test_start(&r, &name).await else {
            return Ok(());
        };
        if self.disposed() {
            return Ok(());
        }
        let decided_at = self.now_iso();
        let what = held_what(&r);
        match verdict {
            TestVerdict::Passed => {
                let current = st_read(&st)
                    .await?
                    .held_images
                    .get(hold_id)
                    .cloned()
                    .unwrap_or_else(|| r.clone());
                let files = self
                    .deps
                    .original_image
                    .clone()
                    .ok_or_else(|| tm_err("mainRecomp.held.cannotMove"))?;
                let out = files.release(&current.entries, hold_id).await?;
                if out.ok {
                    st_update(&st, |mm| {
                        mm.held_images.shift_remove(hold_id);
                    })
                    .await?;
                    self.log().info(format!(
                        "recomp: {}: runs without {what}; moved it to the Recycle Bin",
                        r.recomp_id
                    ));
                    self.release_hold(hold_id);
                    self.emit_held(Some(RecompHeldImagesPayloadNote {
                        ok: true,
                        message: t_main(
                            "mainRecomp.test.passedMoved",
                            Some(&translate_vars! { "name" => name, "what" => what }),
                        ),
                    }))
                    .await?;
                    self.changed(vec![r.recomp_id.clone()]);
                    return Ok(());
                }
                self.set_held(hold_id, |held| {
                    held.state = RecompHeldRecordState::Passed;
                    held.entries = out.left;
                    held.reason = Some(t_main(
                        "mainRecomp.test.passedButNot",
                        Some(&translate_vars! { "name" => name, "error" => out.message }),
                    ));
                    held.decided_at = Some(decided_at);
                })
                .await?;
            }
            TestVerdict::Failed { state, reason } => {
                self.log().info(format!(
                    "recomp: {}: test without {what}: {} ({reason})",
                    r.recomp_id,
                    if state == RecompHeldRecordState::Crashed {
                        "crashed"
                    } else {
                        "not-tested"
                    }
                ));
                self.set_held(hold_id, |held| {
                    held.state = state;
                    held.reason = Some(reason);
                    held.decided_at = Some(decided_at);
                })
                .await?;
            }
        }
        self.release_hold(hold_id);
        self.emit_held(None).await
    }

    /// Answer a held image's question (RecompHeldAnswer).
    pub(crate) async fn answer_held(
        &self,
        hold_id: &str,
        choice: RecompHeldAnswer,
    ) -> anyhow::Result<RecompAnswerResult> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let Some(r) = m.held_images.get(hold_id).cloned() else {
            return Ok(answer(false, tm("mainRecomp.offer.answered")));
        };
        if self.hold_active(hold_id) {
            return Ok(answer(false, tm("mainRecomp.held.stillChecking")));
        }
        let files = match &self.deps.original_image {
            Some(files) if files.supports_hold() => files.clone(),
            _ => return Ok(answer(false, tm("mainRecomp.held.cannotMove"))),
        };
        let what = held_what(&r);
        if choice == RecompHeldAnswer::Retry {
            let name = self.recomp_name_of(&r.recomp_id, &m);
            // Reserved here, as the TS run_test did before its first await: a second answer finds it taken.
            if self.m.lock().active_holds.insert(hold_id.to_string()) {
                if let Some(me) = self.arc() {
                    let hold_id = hold_id.to_string();
                    detach(async move { me.run_test(&hold_id, true).await });
                }
            }
            return Ok(answer(
                true,
                t_main(
                    "mainRecomp.held.startingAgain",
                    Some(&translate_vars! { "name" => name, "what" => what }),
                ),
            ));
        }
        // Checked again as it is reserved: another answer may have taken it since.
        if !self.m.lock().active_holds.insert(hold_id.to_string()) {
            return Ok(answer(false, tm("mainRecomp.held.stillChecking")));
        }
        let answered = self.settle_answer(&*files, &r, &what, choice).await;
        self.release_hold(hold_id);
        let _ = self.emit_held(None).await;
        let _ = self.emit_image_offers().await;
        self.changed(vec![r.recomp_id.clone()]);
        answered
    }

    /// Delete anyway or Restore (the `try` block of answer_held).
    async fn settle_answer(
        &self,
        files: &dyn super::OriginalImageFiles,
        r: &RecompHeldRecord,
        what: &str,
        choice: RecompHeldAnswer,
    ) -> anyhow::Result<RecompAnswerResult> {
        let hold_id = r.hold_id.as_str();
        let st = self.state().await?;
        if choice == RecompHeldAnswer::Delete {
            let out = files.release(&r.entries, hold_id).await?;
            if !out.ok {
                let (left, why) = (out.left, out.message.clone());
                self.set_held(hold_id, |held| {
                    held.entries = left;
                    held.reason = Some(why);
                })
                .await?;
                return Ok(answer(false, out.message));
            }
            st_update(&st, |mm| {
                mm.held_images.shift_remove(hold_id);
            })
            .await?;
            self.log().info(format!(
                "recomp: {}: {what} moved to the Recycle Bin (Delete anyway)",
                r.recomp_id
            ));
            return Ok(answer(
                true,
                t_main(
                    "mainRecomp.held.moved",
                    Some(&translate_vars! { "what" => what }),
                ),
            ));
        }
        let card = filled(&r.image).map(|image| RestoreCard {
            game_id: r.game_id.clone(),
            image: image.to_string(),
        });
        let out = files.restore(&r.entries, hold_id, card).await?;
        if !out.left.is_empty() {
            let (left, why) = (out.left, out.message.clone());
            self.set_held(hold_id, |held| {
                held.entries = left;
                held.reason = Some(why);
            })
            .await?;
            return Ok(answer(false, out.message));
        }
        // Back: the image (and folder) is remembered as kept for this recompilation (not offered again).
        st_update(&st, |mm| {
            mm.held_images.shift_remove(hold_id);
            if let Some(image) = filled(&r.image) {
                let own = mm
                    .image_offers
                    .get(&r.offer_key)
                    .and_then(|o| filled(&o.image))
                    .is_some_and(|i| normalize_path(i) == normalize_path(image));
                let key = if own {
                    r.offer_key.clone()
                } else {
                    image_offer_key(&r.recomp_id, image)
                };
                mm.image_offers
                    .entry(key)
                    .or_insert_with(|| RecompImageOfferRecord {
                        state: RecompImageOfferRecordState::Kept,
                        recomp_id: r.recomp_id.clone(),
                        game_id: r.game_id.clone(),
                        image: Some(image.to_string()),
                        folder: None,
                        at: r.at.clone(),
                    })
                    .state = RecompImageOfferRecordState::Kept;
            }
            if let Some(folder) = filled(&r.folder) {
                if let Some(f) = mm.unpacked_folders.get_mut(&normalize_path(folder)) {
                    f.state = RecompUnpackedFolderRecordState::Kept;
                }
            }
        })
        .await?;
        self.log()
            .info(format!("recomp: {}: restored {what}", r.recomp_id));
        Ok(answer(
            true,
            if out.ok {
                format!("Restored {what}")
            } else {
                out.message
            },
        ))
    }

    /// The Recompilation page's "Delete…": ask about the game's disc image and/or the game folder PlayOut unpacked for
    /// the recompilation's setup program again, even after Keep it. Fails when neither may go (the image's reason
    /// first).
    pub(crate) async fn ask_image_again(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> anyhow::Result<RecompImageOffer> {
        let game = self.game_of(game_id)?;
        self.ensure_catalog().await;
        if !self
            .title_for_game(&game)
            .is_some_and(|t| t.entries.iter().any(|e| e == recomp_id))
        {
            return Err(tm_err("mainRecomp.image.notThisGame"));
        }
        let rec = self.require_installed(recomp_id).await?;
        let entry = self
            .effective_entry(recomp_id, Some(&rec))
            .await
            .unwrap_or_else(|| self.entry_or_stub(recomp_id, &rec));
        let Some(files) = self.deps.original_image.clone() else {
            return Err(tm_err("mainRecomp.image.cannotDelete"));
        };
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let (folder, folder_why) = match self.folder_of(recomp_id, &m, Some(&game), None).await? {
            Some(FolderCheck::Ok(f)) => (Some(f), None),
            Some(FolderCheck::Why(why)) => (None, Some(why)),
            None => (None, None),
        };
        let mut image: Option<String> = None;
        let mut image_why = tm("mainRecomp.image.none");
        let disc = game.rom_path.clone().filter(|_| has_disc_image(&game));
        if let Some(disc) = &disc {
            let options = ImagePlanOptions {
                recomp_running: self.recomp_running_for(&game.id),
            };
            match files.plan(&game.id, options).await? {
                ImagePlan::Refusal { refusal } => image_why = refusal,
                ImagePlan::Plan { paths, .. } => {
                    let mut set = vec![disc.clone()];
                    set.extend(paths);
                    match self.image_needed(&rec, &entry, &game, &set, None).await {
                        Some(why) => {
                            image_why = t_main(
                                "mainRecomp.image.mustStay",
                                Some(&translate_vars! { "file" => basename(disc), "why" => why }),
                            )
                        }
                        None => image = Some(disc.clone()),
                    }
                }
            }
        }
        let key = match (&image, &folder) {
            (Some(image), _) => image_offer_key(recomp_id, image),
            (None, Some(f)) => folder_offer_key(recomp_id, &f.record.folder),
            (None, None) => {
                let unpacked = self.unpacked_record_of(&m, recomp_id);
                return Err(match (folder_why, unpacked) {
                    (Some(why), Some(unpacked)) if disc.is_none() => anyhow!(t_main(
                        "mainRecomp.image.folderMustStay",
                        Some(&translate_vars! { "folder" => &unpacked.folder, "why" => why }),
                    )),
                    _ => anyhow!(image_why),
                });
            }
        };
        let record = RecompImageOfferRecord {
            state: RecompImageOfferRecordState::Pending,
            recomp_id: recomp_id.to_string(),
            game_id: game_id.to_string(),
            image: image.clone(),
            folder: folder.as_ref().map(|f| f.record.folder.clone()),
            at: self.now_iso(),
        };
        let after = st_update(&st, |mm| {
            mm.image_offers.insert(key.clone(), record.clone());
        })
        .await?;
        self.emit_image_offers().await?;
        Ok(self
            .image_offer_view(
                &key,
                &record,
                image.is_some().then_some(&game),
                &rec,
                folder.as_ref().map(|f| folder_view(f, &after)),
            )
            .await)
    }

    /// The Recompilation page's "Delete…" section: this game's image when an installed recompilation can do without
    /// it, and the game folder PlayOut unpacked for that recompilation's setup program when it no longer uses it.
    pub(crate) async fn original_image_of(
        &self,
        game: &Game,
        m: &RecompManifest,
        order: &[String],
        game_files: &IndexMap<String, Vec<GameFileState>>,
    ) -> Option<RecompOriginalImage> {
        let original = self.deps.original_image.clone()?;
        let image = game.rom_path.clone().filter(|_| has_disc_image(game));
        // Its whole file set (cue/bin tracks, m3u discs), as the button checks it; just the image while it is in use.
        let mut files: Vec<String> = Vec::new();
        if let Some(image) = &image {
            files.push(image.clone());
            let options = ImagePlanOptions {
                recomp_running: self.recomp_running_for(&game.id),
            };
            if let Ok(ImagePlan::Plan { paths, .. }) = original.plan(&game.id, options).await {
                files.extend(paths);
            }
        }
        for id in order {
            let Some(rec) = m.installed.get(id) else {
                continue;
            };
            let Some(entry) = self.effective_entry(id, Some(rec)).await else {
                continue;
            };
            let states = game_files.get(id).map(Vec::as_slice);
            let free_image = match &image {
                Some(image)
                    if self
                        .image_needed(rec, &entry, game, &files, states)
                        .await
                        .is_none() =>
                {
                    Some(image)
                }
                _ => None,
            };
            let folder = self
                .folder_of(id, m, Some(game), states)
                .await
                .ok()
                .flatten()
                .and_then(FolderCheck::ok)
                .map(|f| folder_view(&f, m));
            if free_image.is_none() && folder.is_none() {
                continue;
            }
            let kept = free_image
                .and_then(|image| m.image_offers.get(&image_offer_key(id, image)))
                .is_some_and(|o| o.state == RecompImageOfferRecordState::Kept);
            return Some(RecompOriginalImage {
                recomp_id: id.clone(),
                file_name: free_image.map(|image| basename(image)),
                kept,
                folder,
            });
        }
        None
    }
}
