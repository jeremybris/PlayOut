//! service.test.ts: "the test run after Delete".

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::{RecompAnswerResult, RecompImageOfferAnswer};
use playout_shared::recomp::{RecompHeldAnswer, RecompHeldImage, RecompHeldState};
use playout_shared::types::{GameRomRemoved, RecompHeldImagesPayloadNote};
use regex::Regex;
use serde_json::json;

use super::*;
use crate::recomp::service::{
    HeldOutcome, HoldImageOptions, HoldResult, ImagePlan, ImagePlanOptions, OriginalImageFiles,
    RestoreCard,
};
use crate::recomp::state::{
    create_recomp_state, RecompHeldRecordState, RecompManifest, RecompState, RecompUpdateFn,
};
use crate::services::held_files::{
    held_path_for, move_aside, put_back, trash_held, DefaultHeldIo, HeldEntry, HeldFileIo, HeldIo,
    MoveAsideResult, HELD_DIR,
};

/// `{ ...defaultHeldIo, trash }`: the real file work, onto a Recycle Bin that records and removes.
struct BinIo {
    trashed: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl HeldFileIo for BinIo {
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        DefaultHeldIo.rename(from, to).await
    }
    async fn mkdir(&self, dir: &Path) -> anyhow::Result<()> {
        DefaultHeldIo.mkdir(dir).await
    }
    async fn rmdir(&self, dir: &Path) -> anyhow::Result<()> {
        DefaultHeldIo.rmdir(dir).await
    }
    async fn exists(&self, path: &Path) -> bool {
        DefaultHeldIo.exists(path).await
    }
}

#[async_trait]
impl HeldIo for BinIo {
    async fn trash(&self, path: &Path) -> anyhow::Result<()> {
        self.trashed.lock().push(s(path));
        if path.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

/// The disc image set (mm.cue listing mm.bin) moved aside, released and restored by the real held_files.rs helpers.
struct HeldFiles {
    library: Arc<FakeLibrary>,
    cue: String,
    bin: String,
    io: BinIo,
}

#[async_trait]
impl OriginalImageFiles for HeldFiles {
    async fn plan(&self, _game_id: &str, _options: ImagePlanOptions) -> anyhow::Result<ImagePlan> {
        Ok(ImagePlan::Plan {
            paths: vec![self.bin.clone(), self.cue.clone()],
            total_bytes: Some(9),
        })
    }
    async fn trash(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _options: ImagePlanOptions,
    ) -> anyhow::Result<RecompAnswerResult> {
        Err(anyhow!("a Delete answer must not trash at once"))
    }
    fn supports_folders(&self) -> bool {
        false
    }
    fn supports_hold_folder(&self) -> bool {
        false
    }
    async fn hold(
        &self,
        game_id: &str,
        recomp_id: &str,
        hold_id: &str,
        options: HoldImageOptions,
    ) -> anyhow::Result<HoldResult> {
        let entries: Vec<HeldEntry> = [&self.bin, &self.cue]
            .into_iter()
            .map(|p| HeldEntry {
                original: p.clone(),
                held: held_path_for(p, hold_id),
            })
            .collect();
        (options.before_move)(entries.clone()).await?;
        if let MoveAsideResult::Failed { message, stuck } =
            move_aside(&entries, hold_id, &self.io).await
        {
            return Ok(HoldResult::Failed { message, stuck });
        }
        self.library.edit(game_id, |g| {
            g.rom_removed = Some(GameRomRemoved {
                at: "now".to_string(),
                recomp_id: recomp_id.to_string(),
                rom_path: self.cue.clone(),
                ..GameRomRemoved::default()
            });
            g.rom_path = None;
        });
        Ok(HoldResult::Ok {
            message: "Moved mm.cue aside".to_string(),
            entries,
        })
    }
    async fn release(&self, entries: &[HeldEntry], hold_id: &str) -> anyhow::Result<HeldOutcome> {
        let r = trash_held(entries, hold_id, &self.io).await;
        Ok(HeldOutcome {
            ok: r.ok,
            message: r.message,
            left: r.left,
        })
    }
    async fn restore(
        &self,
        entries: &[HeldEntry],
        hold_id: &str,
        card: Option<RestoreCard>,
    ) -> anyhow::Result<HeldOutcome> {
        let r = put_back(entries, hold_id, &self.io).await;
        if let Some(card) = card {
            if r.restored.iter().any(|e| e.original == card.image) {
                self.library.edit(GAME_ID, |g| {
                    if let Some(removed) = g.rom_removed.take() {
                        g.rom_path = Some(removed.rom_path);
                    }
                });
            }
        }
        Ok(HeldOutcome {
            ok: r.ok,
            message: r.message,
            left: r.left,
        })
    }
}

/// The manifest, failing one write: the first after a held image was recorded as moved aside.
///
/// PORT-NOTE: TS made the 'recomp:image-offers' event of that write throw. An event cannot fail here (EventBus.emit
/// catches what a listener does), so the write itself fails, which is what the TS test stood for.
struct LockedOnce {
    inner: Arc<dyn RecompState>,
    failed: AtomicBool,
}

#[async_trait]
impl RecompState for LockedOnce {
    async fn read(&self) -> anyhow::Result<RecompManifest> {
        self.inner.read().await
    }
    async fn update_boxed<'f>(&self, f: RecompUpdateFn<'f>) -> anyhow::Result<RecompManifest> {
        let manifest = self.inner.read().await?;
        let mut held = manifest.held_images.values();
        if held.any(|r| r.state == RecompHeldRecordState::Testing)
            && !self.failed.swap(true, Ordering::SeqCst)
        {
            return Err(anyhow!("the manifest is locked"));
        }
        self.inner.update_boxed(f).await
    }
}

/// How the fake launcher's play session follows the game's process.
#[derive(Clone, Copy, PartialEq)]
enum Follows {
    /// It ends with the process.
    Child,
    /// It goes on (a launcher handed over to the game).
    Sticky,
}

struct Session {
    game_id: String,
    child: ChildProcess,
    ended: bool,
}

struct HeldOpts {
    session: Follows,
    write_files: bool,
    test_ms: u64,
    fail_after_hold: bool,
}

impl Default for HeldOpts {
    fn default() -> Self {
        HeldOpts {
            session: Follows::Child,
            write_files: true,
            test_ms: 80,
            fail_after_hold: false,
        }
    }
}

struct HeldHarness {
    h: Harness,
    cue: PathBuf,
    bin: PathBuf,
    trashed: Arc<Mutex<Vec<String>>>,
    session: Arc<Mutex<Option<Session>>>,
    /// How often the service has asked the launcher whether a play session is going on.
    session_asked: Arc<AtomicUsize>,
}

impl std::ops::Deref for HeldHarness {
    type Target = Harness;
    fn deref(&self) -> &Harness {
        &self.h
    }
}

fn held_harness(env: &Env, opts: HeldOpts) -> HeldHarness {
    let cue = env.tmp().join("roms").join("mm.cue");
    let bin = env.tmp().join("roms").join("mm.bin");
    if opts.write_files {
        write(&cue, "FILE \"mm.bin\" BINARY");
        write(&bin, "disc data");
    }
    let trashed: Arc<Mutex<Vec<String>>> = Arc::default();
    let session: Arc<Mutex<Option<Session>>> = Arc::default();
    let session_asked: Arc<AtomicUsize> = Arc::default();
    let (cue_text, bin_text) = (s(&cue), s(&bin));
    let (to_bin, now, asked) = (trashed.clone(), session.clone(), session_asked.clone());
    let follows = opts.session;
    let test_ms = opts.test_ms;
    let h = harness(
        env,
        Opts {
            game: Some(json!({ "romPath": s(&cue) })),
            over: Some(Box::new(move |d, rec| {
                d.image_test_ms = Some(test_ms);
                d.image_test_poll_ms = Some(5);
                let tracked = rec.tracked.clone();
                let started = now.clone();
                d.launcher = Arc::new(FakeLauncher {
                    on_track: Box::new(move |game, child| {
                        tracked.lock().push((game.clone(), child.clone()));
                        *started.lock() = Some(Session {
                            game_id: game.id.clone(),
                            child: child.clone(),
                            ended: false,
                        });
                    }),
                    running: Box::new(move || {
                        asked.fetch_add(1, Ordering::SeqCst);
                        let session = now.lock();
                        let session = session.as_ref()?;
                        let closed = follows == Follows::Child && session.child.has_exited();
                        (!session.ended && !closed).then(|| RunningGame {
                            game_id: session.game_id.clone(),
                            started_at: "now".to_string(),
                            ..RunningGame::default()
                        })
                    }),
                });
                d.original_image = Some(Arc::new(HeldFiles {
                    library: rec.library.clone(),
                    cue: cue_text,
                    bin: bin_text,
                    io: BinIo { trashed: to_bin },
                }));
            })),
            ..Opts::default()
        },
    );
    if opts.fail_after_hold {
        h.service.set_state(Arc::new(LockedOnce {
            inner: create_recomp_state(&h.root),
            failed: AtomicBool::new(false),
        }));
    }
    HeldHarness {
        h,
        cue,
        bin,
        trashed,
        session,
        session_asked,
    }
}

impl HeldHarness {
    fn trashed(&self) -> Vec<String> {
        self.trashed.lock().clone()
    }
    /// The trashed files' names, in order.
    fn trashed_names(&self) -> Vec<String> {
        let names = |p: &String| s(Path::new(p).file_name().expect("a file name"));
        self.trashed.lock().iter().map(names).collect()
    }
    /// What the last 'recomp:held-images' event told.
    fn held(&self) -> Vec<RecompHeldImage> {
        let all = self.events().into_iter().rev();
        all.filter_map(|e| match e {
            PlayOutEvent::RecompHeldImages(p) => Some(p.items),
            _ => None,
        })
        .next()
        .unwrap_or_default()
    }
    fn first_held(&self) -> RecompHeldImage {
        self.held().into_iter().next().expect("a held image")
    }
    fn reason(&self) -> String {
        self.first_held().reason.expect("a reason")
    }
    fn notes(&self) -> Vec<RecompHeldImagesPayloadNote> {
        let all = self.events().into_iter();
        all.filter_map(|e| match e {
            PlayOutEvent::RecompHeldImages(p) => p.note,
            _ => None,
        })
        .collect()
    }
    fn end_session(&self) {
        if let Some(session) = self.session.lock().as_mut() {
            session.ended = true;
        }
    }
    async fn wait_held(&self, state: RecompHeldState) {
        until_eq(Some(state), || async {
            self.held().first().map(|r| r.state)
        })
        .await;
    }
    async fn wait_note(&self) -> RecompHeldImagesPayloadNote {
        until_eq(1, || async { self.notes().len() }).await;
        self.notes().remove(0)
    }
    async fn held_images(&self) -> Vec<RecompHeldImage> {
        self.service.get_recomp_held_images().await.unwrap()
    }
    async fn answer_held(&self, hold_id: &str, answer: RecompHeldAnswer) -> RecompAnswerResult {
        let done = self.service.answer_recomp_held_image(hold_id, answer).await;
        done.unwrap()
    }
    async fn delete(&self, offer: &RecompImageOffer) -> anyhow::Result<RecompAnswerResult> {
        let delete = RecompImageOfferAnswer::Delete;
        self.service
            .answer_recomp_image_offer(&offer.key, delete)
            .await
    }
    /// Install OTHER, pick its program and start it until the disc image question comes (its third start), each start
    /// closing with its play session.
    async fn ask_it(&self) -> RecompImageOffer {
        install_and_wait(self, OTHER).await;
        let picked = self
            .service
            .set_recomp_executable(OTHER, Some(ZELDA_EXE))
            .await;
        picked.unwrap();
        let offer = play_until_image_asked_then(self, OTHER, &|| self.end_session()).await;
        assert_eq!(offer.file_name.as_deref(), Some("mm.cue"));
        offer
    }
    /// Ask (ask_it) and answer Delete.
    async fn delete_it(&self) -> anyhow::Result<RecompAnswerResult> {
        let offer = self.ask_it().await;
        self.delete(&offer).await
    }
}

/// The program count of the test run's start: the starts before the question came, then the test run.
const TEST_RUN: usize = STARTS_BEFORE_IMAGE_ASK as usize + 1;
/// 0xC0000005 (3221225477) as the exit code of a ChildProcess.
const ACCESS_VIOLATION: i32 = 0xC000_0005_u32 as i32;

fn answered(ok: bool, message: &str) -> RecompAnswerResult {
    RecompAnswerResult {
        ok,
        message: message.to_string(),
    }
}

fn held_dir(env: &Env) -> PathBuf {
    env.tmp().join("roms").join(HELD_DIR)
}

#[track_caller]
fn assert_like(text: &str, pattern: &str) {
    let re = Regex::new(pattern).unwrap();
    assert!(re.is_match(text), "{text:?} is not like {pattern}");
}

#[tokio::test]
async fn moves_the_image_aside_starts_the_recompilation_and_trashes_it_once_it_ran_fine_and_closed()
{
    let env = Env::new();
    let h = held_harness(&env, HeldOpts::default());
    let answer = h.delete_it().await.unwrap();
    assert!(answer.ok);
    assert_contains(&answer.message, "aside");
    // Moved aside into the hidden folder beside it (not deleted), the card kept, the recompilation started at once.
    assert!(!exists(&h.cue));
    assert!(!exists(&h.bin));
    let item = h.held_images().await.remove(0);
    assert_matches(
        &item,
        json!({ "recompId": OTHER, "fileName": "mm.cue", "state": "testing" }),
    );
    assert_eq!(item.files, ["mm.cue", "mm.bin"]);
    assert_eq!(h.game().rom_removed.unwrap().recomp_id, OTHER);
    started(&h, TEST_RUN).await;
    assert_eq!(h.trashed(), Vec::<String>::new());
    // Still running after the grace period proves nothing (it may sit on a "disc image not found" box): kept aside.
    sleep_ms(200).await;
    assert_eq!(h.trashed(), Vec::<String>::new());
    assert_eq!(h.held_images().await[0].state, RecompHeldState::Testing);
    // Closed normally after it ran past the grace period: the files go to the Recycle Bin, and a note says so.
    h.child(TEST_RUN - 1).emit_exit(Some(0), None);
    let note = h.wait_note().await;
    assert!(note.ok);
    assert_eq!(
        note.message,
        "MM Port started without mm.cue; it is now in the Recycle Bin."
    );
    assert_eq!(h.trashed_names(), ["mm.bin", "mm.cue"]);
    assert!(h.trashed().iter().all(|p| p.contains(HELD_DIR)));
    assert_eq!(h.held_images().await, vec![]);
    assert!(!exists(held_dir(&env)));
    assert_eq!(h.image_offers().await, vec![]);
}

#[tokio::test]
async fn asks_when_it_closes_right_after_it_starts_and_restore_puts_every_file_back_exactly() {
    // A grace period this test cannot outlast: with the 80 ms of the other tests, a loaded PC gets to the exit below
    // after it, and the reason then reads "closed after … with an error" instead.
    let env = Env::new();
    let h = held_harness(
        &env,
        HeldOpts {
            test_ms: 60_000,
            ..HeldOpts::default()
        },
    );
    h.delete_it().await.unwrap();
    let child = started(&h, TEST_RUN).await;
    child.emit_exit(Some(ACCESS_VIOLATION), None);
    h.wait_held(RecompHeldState::Crashed).await;
    let item = h.held_images().await.remove(0);
    assert_matches(&item, json!({ "state": "crashed", "fileName": "mm.cue" }));
    assert_like(
        item.reason.as_deref().unwrap(),
        r"^MM Port closed \d+ s after it started \(exit code 3221225477\)$",
    );
    assert!(item.decided_at.is_some_and(|at| !at.is_empty()));
    assert_eq!(h.trashed(), Vec::<String>::new());
    assert!(!exists(&h.cue));

    let restore = RecompHeldAnswer::Restore;
    assert_eq!(
        h.answer_held(&item.hold_id, restore).await,
        answered(true, "Restored mm.cue")
    );
    assert_eq!(read(&h.cue), "FILE \"mm.bin\" BINARY");
    assert_eq!(read(&h.bin), "disc data");
    assert!(!exists(held_dir(&env)));
    assert_eq!(h.game().rom_removed, None);
    assert_eq!(h.game().rom_path, Some(s(&h.cue)));
    assert_eq!(h.held_images().await, vec![]);
    // Kept for that recompilation: never offered again (the page shows it as kept).
    assert_eq!(h.image_offers().await, vec![]);
    let view = h.service.get_game_recomps(&h.game_id).await.unwrap();
    assert_matches(
        &view.unwrap().original_image,
        json!({ "recompId": OTHER, "fileName": "mm.cue", "kept": true }),
    );
    assert_eq!(h.trashed(), Vec::<String>::new());
}

#[tokio::test]
async fn a_start_that_fails_is_a_crash_too_delete_anyway_trashes_the_held_files() {
    let env = Env::new();
    let h = held_harness(&env, HeldOpts::default());
    let offer = h.ask_it().await;
    // The program is gone: the start fails.
    let dir = PathBuf::from(h.row().await.installed.dir);
    std::fs::remove_file(dir.join(ZELDA_EXE)).unwrap();
    h.delete(&offer).await.unwrap();
    h.wait_held(RecompHeldState::Crashed).await;
    assert_like(&h.reason(), "^MM Port did not start: ");
    let hold_id = h.first_held().hold_id;
    assert_eq!(
        h.answer_held(&hold_id, RecompHeldAnswer::Delete).await,
        answered(true, "Moved mm.cue to the Recycle Bin")
    );
    assert_eq!(h.trashed_names(), ["mm.bin", "mm.cue"]);
    assert_eq!(h.held_images().await, vec![]);
    assert_eq!(h.game().rom_removed.unwrap().recomp_id, OTHER);
}

#[tokio::test]
async fn a_launcher_that_hands_over_to_the_game_its_process_exits_the_session_goes_on_passes() {
    let env = Env::new();
    let h = held_harness(
        &env,
        HeldOpts {
            session: Follows::Sticky,
            ..HeldOpts::default()
        },
    );
    h.delete_it().await.unwrap();
    started(&h, TEST_RUN).await.emit_exit(Some(0), None);
    // The game it handed over to keeps running: nothing judged yet.
    sleep_ms(200).await;
    assert_eq!(h.trashed(), Vec::<String>::new());
    // The check has to see the session going on past the grace period, and it asks only once the start is noted (a
    // file write: on a loaded PC that can take longer than the wait above, and a session that ended before the check
    // first asked reads as "closed right after it started"). Three more answers: the after-play wait asks too, in
    // turn with the check, so one of them is the check's.
    let asked = h.session_asked.load(Ordering::SeqCst);
    until("the session to be asked about", || async {
        h.session_asked.load(Ordering::SeqCst) >= asked + 3
    })
    .await;
    h.end_session();
    assert!(h.wait_note().await.ok);
    assert_eq!(h.trashed().len(), 2);
}

#[tokio::test]
async fn still_running_past_the_grace_period_then_closing_with_an_error_code_is_a_crash_asked_not_trashed(
) {
    let env = Env::new();
    let h = held_harness(&env, HeldOpts::default());
    h.delete_it().await.unwrap();
    let child = started(&h, TEST_RUN).await;
    // A "disc image not found" box keeps it open past the grace period.
    sleep_ms(200).await;
    assert_eq!(h.trashed(), Vec::<String>::new());
    child.emit_exit(Some(1), None);
    h.wait_held(RecompHeldState::Crashed).await;
    assert_like(
        &h.reason(),
        r"^MM Port closed after \d+ s with an error \(exit code 1\)$",
    );
    assert_eq!(h.trashed(), Vec::<String>::new());
    assert!(h.notes().is_empty());
    assert!(!exists(&h.cue));
}

#[tokio::test]
async fn a_manifest_write_that_fails_after_the_move_aside_still_runs_the_check_never_stuck_as_testing(
) {
    let env = Env::new();
    let h = held_harness(
        &env,
        HeldOpts {
            fail_after_hold: true,
            ..HeldOpts::default()
        },
    );
    assert_contains(&err_of(h.delete_it().await), "the manifest is locked");
    // The test still starts, and its verdict is asked about as usual.
    let child = started(&h, TEST_RUN).await;
    child.emit_exit(Some(ACCESS_VIOLATION), None);
    h.wait_held(RecompHeldState::Crashed).await;
    let hold_id = h.first_held().hold_id;
    let restored = h.answer_held(&hold_id, RecompHeldAnswer::Restore).await;
    assert!(restored.ok, "{}", restored.message);
    assert_eq!(read(&h.cue), "FILE \"mm.bin\" BINARY");
    assert!(!exists(held_dir(&env)));
}

#[tokio::test]
async fn a_start_refused_for_another_reason_judges_nothing_kept_aside_until_restore_test_again_or_delete_anyway(
) {
    let env = Env::new();
    let h = held_harness(&env, HeldOpts::default());
    let offer = h.ask_it().await;
    // Already being played: the check cannot start it.
    assert_eq!(h.launch_id(OTHER).await, started_ok());
    h.delete(&offer).await.unwrap();
    h.wait_held(RecompHeldState::NotTested).await;
    assert_eq!(h.reason(), "MM Port is already running.");
    assert_eq!(h.trashed(), Vec::<String>::new());
    // Closed (its after-play work done): Test again starts it and it passes.
    let changes = h.changes();
    h.child(TEST_RUN - 1).emit_exit(Some(0), None);
    changed_since(&h, changes).await;
    let hold_id = h.first_held().hold_id;
    let again = h.answer_held(&hold_id, RecompHeldAnswer::Retry).await;
    assert!(again.ok, "{}", again.message);
    let child = started(&h, TEST_RUN + 1).await;
    sleep_ms(120).await;
    child.emit_exit(Some(0), None);
    h.wait_note().await;
    assert_eq!(h.trashed().len(), 2);
}

#[tokio::test]
async fn a_check_playout_did_not_finish_is_asked_about_at_the_next_start_and_restore_still_works() {
    let env = Env::new();
    let first = held_harness(
        &env,
        HeldOpts {
            test_ms: 60_000,
            ..HeldOpts::default()
        },
    );
    first.delete_it().await.unwrap();
    started(&first, TEST_RUN).await;
    let testing = first.held_images().await;
    assert_eq!(testing[0].state, RecompHeldState::Testing);
    // PlayOut closes during the check: nothing is trashed, nothing is put back.
    first.service.dispose();
    sleep_ms(30).await;
    assert_eq!(first.trashed(), Vec::<String>::new());
    assert!(!exists(&first.cue));

    let again = held_harness(
        &env,
        HeldOpts {
            write_files: false,
            ..HeldOpts::default()
        },
    );
    let item = again.held_images().await.remove(0);
    assert_matches(
        &item,
        json!({ "state": "interrupted", "fileName": "mm.cue" }),
    );
    assert_eq!(
        item.reason.as_deref(),
        Some("PlayOut closed before the check finished")
    );
    let restore = RecompHeldAnswer::Restore;
    assert!(again.answer_held(&item.hold_id, restore).await.ok);
    assert_eq!(read(&again.cue), "FILE \"mm.bin\" BINARY");
    assert_eq!(read(&again.bin), "disc data");
    assert_eq!(again.held_images().await, vec![]);
}

#[tokio::test]
async fn restore_never_overwrites_a_file_that_is_at_the_original_path_now() {
    let env = Env::new();
    let h = held_harness(&env, HeldOpts::default());
    h.delete_it().await.unwrap();
    started(&h, TEST_RUN).await.emit_exit(Some(1), None);
    h.wait_held(RecompHeldState::Crashed).await;
    write(&h.cue, "a new file");
    let hold_id = h.first_held().hold_id;
    let result = h.answer_held(&hold_id, RecompHeldAnswer::Restore).await;
    assert!(!result.ok);
    assert_contains(&result.message, "never overwrites");
    assert_eq!(read(&h.cue), "a new file");
    assert!(!exists(&h.bin));
    // Still asked about, still held.
    assert_eq!(h.held_images().await.len(), 1);
    assert!(h.game().rom_removed.is_some());
}

#[tokio::test]
async fn refuses_an_answer_while_the_check_runs_and_an_unknown_hold() {
    let env = Env::new();
    let h = held_harness(
        &env,
        HeldOpts {
            test_ms: 60_000,
            ..HeldOpts::default()
        },
    );
    h.delete_it().await.unwrap();
    let hold_id = h.held_images().await.remove(0).hold_id;
    let delete = RecompHeldAnswer::Delete;
    assert!(!h.answer_held(&hold_id, delete).await.ok);
    assert_eq!(
        h.answer_held("nothing-here", RecompHeldAnswer::Restore)
            .await,
        answered(false, "That question was already answered.")
    );
    assert_eq!(h.trashed(), Vec::<String>::new());
}
