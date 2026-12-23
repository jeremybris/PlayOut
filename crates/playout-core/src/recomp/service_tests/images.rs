//! service.test.ts: "delete the original disc image".

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::{RecompAnswerResult, RecompImageOfferAnswer};
use playout_shared::recomp::{RecompExeIdentified, RecompOriginalImage, RecompRowOriginalImage};
use playout_shared::types::GameRomRemoved;
use serde_json::json;

use super::*;
use crate::launcher::launcher::SpawnError;
use crate::recomp::service::{ImagePlan, ImagePlanOptions, OriginalImageFiles};

#[derive(Debug, Clone, PartialEq)]
struct Trashed {
    game_id: String,
    recomp_id: String,
    recomp_running: bool,
}

/// `{ plan, trash }` for one image: planned, and moved to a "Recycle Bin" that only records it.
struct FakeImage {
    library: Arc<FakeLibrary>,
    iso: String,
    trash_ok: bool,
    trashed: Arc<Mutex<Vec<Trashed>>>,
}

#[async_trait]
impl OriginalImageFiles for FakeImage {
    async fn plan(&self, _game_id: &str, _options: ImagePlanOptions) -> anyhow::Result<ImagePlan> {
        Ok(ImagePlan::Plan {
            paths: vec![self.iso.clone()],
            total_bytes: Some(9),
        })
    }
    async fn trash(
        &self,
        game_id: &str,
        recomp_id: &str,
        options: ImagePlanOptions,
    ) -> anyhow::Result<RecompAnswerResult> {
        self.trashed.lock().push(Trashed {
            game_id: game_id.to_string(),
            recomp_id: recomp_id.to_string(),
            recomp_running: options.recomp_running,
        });
        if !self.trash_ok {
            return Ok(answered(false, "Nothing was deleted: busy."));
        }
        self.library.edit(game_id, |g| {
            g.rom_removed = Some(GameRomRemoved {
                at: "now".to_string(),
                recomp_id: recomp_id.to_string(),
                rom_path: self.iso.clone(),
                ..GameRomRemoved::default()
            });
            g.rom_path = None;
        });
        Ok(answered(true, "Moved mm.iso to the Recycle Bin"))
    }
    fn supports_folders(&self) -> bool {
        false
    }
    fn supports_hold(&self) -> bool {
        false
    }
    fn supports_hold_folder(&self) -> bool {
        false
    }
}

fn answered(ok: bool, message: &str) -> RecompAnswerResult {
    RecompAnswerResult {
        ok,
        message: message.to_string(),
    }
}

struct ImageOpts {
    trash_ok: bool,
    /// Zelda's own game file is an .iso (the library's image fits it).
    iso_need: bool,
    /// Every start fails while this is set.
    spawn_fails: Arc<AtomicBool>,
}

impl Default for ImageOpts {
    fn default() -> Self {
        ImageOpts {
            trash_ok: true,
            iso_need: false,
            spawn_fails: Arc::default(),
        }
    }
}

struct ImageHarness {
    h: Harness,
    iso: PathBuf,
    trashed: Arc<Mutex<Vec<Trashed>>>,
}

impl std::ops::Deref for ImageHarness {
    type Target = Harness;
    fn deref(&self) -> &Harness {
        &self.h
    }
}

/// A harness whose game is a disc image (mm.iso) and whose disc images are planned and trashed by fakes.
fn image_harness(env: &Env, opts: ImageOpts) -> ImageHarness {
    let iso = env.tmp().join("roms").join("mm.iso");
    write(&iso, "disc data");
    let trashed: Arc<Mutex<Vec<Trashed>>> = Arc::default();
    let (image, bin) = (s(&iso), trashed.clone());
    let h = harness(
        env,
        Opts {
            game: Some(json!({ "romPath": s(&iso) })),
            over: Some(Box::new(move |d, rec| {
                if opts.iso_need {
                    d.load_catalog = Some(catalog_fn(|| {
                        let mut c = catalog_fixture();
                        let zelda = c.entries.get_mut(ZELDA).unwrap();
                        zelda.needs[0].formats = vec![".iso".to_string()];
                        c
                    }));
                }
                let spawn = d.spawn.take().expect("the harness's spawn");
                let fails = opts.spawn_fails;
                d.spawn = Some(Arc::new(move |file, args, options| {
                    let child = spawn(file, args, options)?;
                    if fails.load(Ordering::SeqCst) {
                        return Err(SpawnError::new("", "cannot start"));
                    }
                    Ok(child)
                }));
                d.original_image = Some(Arc::new(FakeImage {
                    library: rec.library.clone(),
                    iso: image,
                    trash_ok: opts.trash_ok,
                    trashed: bin,
                }));
            })),
            ..Opts::default()
        },
    );
    ImageHarness { h, iso, trashed }
}

/// The player picks the program, then starts it until the disc image question comes (at the third start).
async fn pick_and_play_until_asked(h: &Harness, id: &str) -> RecompImageOffer {
    pick(h, id).await;
    assert_eq!(h.image_offers().await, vec![]);
    play_until_image_asked(h, id).await
}

async fn pick(h: &Harness, id: &str) {
    let picked = h.service.set_recomp_executable(id, Some(ZELDA_EXE)).await;
    picked.unwrap();
}

async fn counted(h: &Harness, id: &str) -> Option<RecompExeIdentified> {
    h.row_of(id).await.installed.exe_identified
}

/// Every question any event named.
fn any_asked(h: &Harness) -> bool {
    h.offer_events().iter().any(|offers| !offers.is_empty())
}

/// Wait for the last event to name one question.
async fn wait_asked(h: &Harness) -> RecompImageOffer {
    until("one question told", || async {
        h.offer_events().last().is_some_and(|o| o.len() == 1)
    })
    .await;
    h.offer_events().pop().unwrap().remove(0)
}

async fn answer(h: &Harness, key: &str, answer: RecompImageOfferAnswer) -> RecompAnswerResult {
    let done = h.service.answer_recomp_image_offer(key, answer).await;
    done.unwrap()
}

async fn page(h: &Harness) -> Option<RecompOriginalImage> {
    let view = h.service.get_game_recomps(&h.game_id).await.unwrap();
    view.expect("recompilations").original_image
}

#[tokio::test]
async fn asks_at_the_third_start_of_the_program_the_player_picked_not_at_the_pick_or_the_first_two_starts(
) {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    assert_eq!(h.offer_events().len(), 0);
    pick(&h, OTHER).await;
    // Picking it does not ask.
    assert!(!any_asked(&h));
    assert_eq!(h.image_offers().await, vec![]);
    let by_player = |starts: u32| json!({ "by": "player", "starts": starts });
    assert_matches(&counted(&h, OTHER).await, by_player(0));
    play_and_close(&h, OTHER).await;
    assert!(!any_asked(&h));
    play_and_close(&h, OTHER).await;
    assert!(!any_asked(&h));
    assert_matches(&counted(&h, OTHER).await, by_player(2));
    play_and_close(&h, OTHER).await;
    let told = wait_asked(&h).await;
    assert_matches(&counted(&h, OTHER).await, by_player(3));
    assert_matches(
        &told,
        json!({
            "recompId": OTHER,
            "recompName": "MM Port",
            "gameId": h.game_id,
            "fileName": "mm.iso",
            "files": ["mm.iso"],
            "totalBytes": 9
        }),
    );
    let asked = h.image_offers().await;
    assert_eq!(asked.len(), 1);
    // Asked once: picking again does not ask again (the waiting question is just checked again).
    let picked = h.service.set_recomp_executable(OTHER, None).await;
    picked.unwrap();
    assert_eq!(h.image_offers().await, asked);
    assert_eq!(h.offer_events().last(), Some(&asked));
}

#[tokio::test]
async fn never_asks_about_an_image_no_longer_on_disk_and_drops_a_waiting_question_once_its_image_is_gone(
) {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    // Asked while the image is there.
    pick_and_play_until_asked(&h, OTHER).await;
    // The player moved the image into the recompilation's folder by hand: the question goes, at every start.
    std::fs::remove_file(&h.iso).unwrap();
    assert_eq!(h.image_offers().await, vec![]);
    assert_eq!(*h.trashed.lock(), []);
}

#[tokio::test]
async fn does_not_ask_at_all_when_the_library_names_an_image_that_is_already_gone() {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    std::fs::remove_file(&h.iso).unwrap();
    pick(&h, OTHER).await;
    for _ in 0..STARTS_BEFORE_IMAGE_ASK {
        play_and_close(&h, OTHER).await;
    }
    assert_matches(
        &counted(&h, OTHER).await,
        json!({ "starts": STARTS_BEFORE_IMAGE_ASK }),
    );
    assert!(!any_asked(&h));
    assert_eq!(h.image_offers().await, vec![]);
}

fn by_auto(starts: u32) -> Value {
    json!({ "by": "auto", "starts": starts })
}

#[tokio::test]
async fn asks_at_the_third_start_of_playouts_own_pick_not_at_identification_or_after_the_first_two()
{
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    assert_eq!(h.offer_events().len(), 0);
    for starts in 1..STARTS_BEFORE_IMAGE_ASK {
        play_and_close(&h, OTHER).await;
        assert_eq!(h.offer_events().len(), 0);
        assert_matches(&counted(&h, OTHER).await, by_auto(starts));
    }
    play_and_close(&h, OTHER).await;
    let told = wait_asked(&h).await;
    assert_matches(&counted(&h, OTHER).await, by_auto(3));
    assert_matches(&told, json!({ "recompId": OTHER, "fileName": "mm.iso" }));
}

#[tokio::test]
async fn keeps_the_count_when_the_player_picks_the_program_playout_was_already_counting() {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    play_and_close(&h, OTHER).await;
    play_and_close(&h, OTHER).await;
    assert_matches(&counted(&h, OTHER).await, by_auto(2));
    // The player confirms the same program: no question at the pick, and its two starts still count.
    pick(&h, OTHER).await;
    assert!(!any_asked(&h));
    assert_matches(
        &counted(&h, OTHER).await,
        json!({ "by": "player", "starts": 2 }),
    );
    play_and_close(&h, OTHER).await;
    let told = wait_asked(&h).await;
    assert_matches(&told, json!({ "recompId": OTHER, "fileName": "mm.iso" }));
}

#[tokio::test]
async fn does_not_count_a_start_that_failed() {
    let env = Env::new();
    let fail = Arc::new(AtomicBool::new(false));
    let h = image_harness(
        &env,
        ImageOpts {
            spawn_fails: fail.clone(),
            ..ImageOpts::default()
        },
    );
    install_and_wait(&h, OTHER).await;
    play_and_close(&h, OTHER).await;
    assert_matches(&counted(&h, OTHER).await, json!({ "starts": 1 }));
    fail.store(true, Ordering::SeqCst);
    assert_matches(
        &h.launch_id(OTHER).await,
        json!({ "ok": false, "reason": "failed" }),
    );
    assert_matches(&counted(&h, OTHER).await, json!({ "starts": 1 }));
    fail.store(false, Ordering::SeqCst);
    play_and_close(&h, OTHER).await;
    assert_eq!(h.offer_events().len(), 0);
    assert_matches(&counted(&h, OTHER).await, json!({ "starts": 2 }));
    play_and_close(&h, OTHER).await;
    wait_asked(&h).await;
    assert_matches(&counted(&h, OTHER).await, json!({ "starts": 3 }));
}

#[tokio::test]
async fn remembers_keep_it_and_asks_again_only_from_the_recompilation_page() {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    let offer = pick_and_play_until_asked(&h, OTHER).await;
    // Told too, so that the last event below is the answer's.
    wait_asked(&h).await;
    let kept = answer(&h, &offer.key, RecompImageOfferAnswer::Keep).await;
    assert!(kept.ok);
    assert_eq!(h.image_offers().await, vec![]);
    assert_eq!(h.offer_events().last(), Some(&vec![]));
    for _ in 0..STARTS_BEFORE_IMAGE_ASK {
        play_and_close(&h, OTHER).await;
    }
    assert_eq!(h.image_offers().await, vec![]);
    assert_eq!(*h.trashed.lock(), []);
    let image = RecompOriginalImage {
        recomp_id: OTHER.to_string(),
        file_name: Some("mm.iso".to_string()),
        kept: true,
        folder: None,
    };
    assert_eq!(page(&h).await, Some(image.clone()));
    // Settings › Recompilations offers the same for the recompilation's row, naming the game.
    let row_image = h.row_of(OTHER).await.original_image;
    assert_eq!(
        row_image,
        Some(RecompRowOriginalImage {
            image,
            game_id: h.game_id.clone()
        })
    );
    let again = h.service.ask_recomp_image_delete(&h.game_id, OTHER).await;
    assert_eq!(again.unwrap().key, offer.key);
    assert_eq!(h.image_offers().await.len(), 1);
}

#[tokio::test]
async fn moves_the_image_to_the_recycle_bin_on_delete_the_card_stays_matched() {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    let offer = pick_and_play_until_asked(&h, OTHER).await;
    let delete = RecompImageOfferAnswer::Delete;
    assert_eq!(
        answer(&h, &offer.key, delete).await,
        answered(true, "Moved mm.iso to the Recycle Bin")
    );
    assert_eq!(
        *h.trashed.lock(),
        [Trashed {
            game_id: h.game_id.clone(),
            recomp_id: OTHER.to_string(),
            recomp_running: false
        }]
    );
    assert_eq!(h.image_offers().await, vec![]);
    assert!(!answer(&h, &offer.key, delete).await.ok);
    // Matched by its image's name still (the record lost its romPath), and nothing more to offer.
    h.service.refresh_recomp_catalog().await.unwrap();
    assert_eq!(h.recomp().unwrap().title_key, key());
    assert_eq!(page(&h).await, None);
}

#[tokio::test]
async fn keeps_the_question_when_the_image_cannot_go_now() {
    let env = Env::new();
    let h = image_harness(
        &env,
        ImageOpts {
            trash_ok: false,
            ..ImageOpts::default()
        },
    );
    install_and_wait(&h, OTHER).await;
    let offer = pick_and_play_until_asked(&h, OTHER).await;
    assert_eq!(
        answer(&h, &offer.key, RecompImageOfferAnswer::Delete).await,
        answered(false, "Nothing was deleted: busy.")
    );
    assert_eq!(h.image_offers().await.len(), 1);
}

#[tokio::test]
async fn never_asks_for_a_recompilation_that_reads_the_image_at_every_start() {
    let env = Env::new();
    let h = image_harness(
        &env,
        ImageOpts {
            iso_need: true,
            ..ImageOpts::default()
        },
    );
    install_and_wait(&h, ZELDA).await;
    pick(&h, ZELDA).await;
    assert_eq!(h.offer_events().len(), 0);
    assert_eq!(page(&h).await, None);
    assert_eq!(h.row().await.original_image, None);
    assert_contains(
        &err_of(h.service.ask_recomp_image_delete(&h.game_id, ZELDA).await),
        "reads it at every start",
    );
}

/// ZELDA's game file (a .z64; the library's mm.iso does not fit it): a file of its own, picked.
async fn pick_z64(env: &Env, h: &Harness) {
    let z64 = env.tmp().join("roms").join("own.z64");
    write(&z64, "rom");
    pick_game_file(h, &z64).await;
}

async fn pick_game_file(h: &Harness, path: &Path) {
    let path = s(path);
    let picked = h
        .service
        .set_recomp_game_file(&h.game_id, ZELDA, "game", Some(&path))
        .await;
    picked.unwrap();
}

#[tokio::test]
async fn does_not_ask_while_a_game_file_it_needs_is_not_picked_and_asks_at_the_third_start_once_it_is(
) {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, ZELDA).await;
    pick(&h, ZELDA).await;
    assert_eq!(h.offer_events().len(), 0);
    assert_eq!(page(&h).await, None);
    assert_contains(
        &err_of(h.service.ask_recomp_image_delete(&h.game_id, ZELDA).await),
        "still needs its game files",
    );
    pick_z64(&env, &h).await;
    assert_eq!(h.offer_events().len(), 0);
    // Once the game file is picked, the program's third start asks.
    let zelda = json!({ "recompId": ZELDA, "fileName": "mm.iso" });
    let offer = play_until_image_asked(&h, ZELDA).await;
    assert_matches(&offer, zelda.clone());
    assert_matches(&wait_asked(&h).await, zelda);
}

#[tokio::test]
async fn drops_a_waiting_question_once_the_recompilation_reads_the_image_and_delete_checks_again() {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, ZELDA).await;
    pick_z64(&env, &h).await;
    let offer = pick_and_play_until_asked(&h, ZELDA).await;
    assert_eq!(offer.recomp_id, ZELDA);
    wait_asked(&h).await;
    // Now the image itself is its game file (passed with --rom at every start).
    pick_game_file(&h, &h.iso).await;
    assert_eq!(h.offer_events().last(), Some(&vec![]));
    assert_eq!(h.image_offers().await, vec![]);
    let deleted = answer(&h, &offer.key, RecompImageOfferAnswer::Delete).await;
    assert!(!deleted.ok);
    assert_eq!(*h.trashed.lock(), []);
}

#[tokio::test]
async fn never_deletes_for_a_question_answered_after_the_recompilation_was_uninstalled() {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_and_wait(&h, OTHER).await;
    let offer = pick_and_play_until_asked(&h, OTHER).await;
    h.service.uninstall_recomp(OTHER).await.unwrap();
    let deleted = answer(&h, &offer.key, RecompImageOfferAnswer::Delete).await;
    assert!(!deleted.ok);
    assert_contains(&deleted.message, "no longer installed");
    assert_eq!(*h.trashed.lock(), []);
}

#[tokio::test]
async fn keeps_the_start_count_over_an_update_of_the_recompilation() {
    let env = Env::new();
    let h = image_harness(&env, ImageOpts::default());
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    pick_z64(&env, &h).await;
    play_and_close(&h, ZELDA).await;
    play_and_close(&h, ZELDA).await;
    assert_matches(&counted(&h, ZELDA).await, by_auto(2));
    let from = h.rec.events.lock().len();
    h.service.update_recomp(ZELDA).await.unwrap();
    until_eq("v2.0.0".to_string(), || async {
        h.row().await.installed.tag
    })
    .await;
    assert_matches(&counted(&h, ZELDA).await, by_auto(2));
    assert_eq!(h.offer_events().len(), 0);
    // The record is stored a moment before the update stops being busy (and refusing a start).
    install_finished(&h, ZELDA, from).await;
    play_and_close(&h, ZELDA).await;
    wait_asked(&h).await;
}

/// `{ plan, trash }` that know no file.
struct NoFiles;

#[async_trait]
impl OriginalImageFiles for NoFiles {
    async fn plan(&self, _: &str, _: ImagePlanOptions) -> anyhow::Result<ImagePlan> {
        Ok(ImagePlan::Plan {
            paths: Vec::new(),
            total_bytes: Some(0),
        })
    }
    async fn trash(
        &self,
        _: &str,
        _: &str,
        _: ImagePlanOptions,
    ) -> anyhow::Result<RecompAnswerResult> {
        Ok(answered(true, ""))
    }
    fn supports_folders(&self) -> bool {
        false
    }
    fn supports_hold(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn never_asks_about_a_cartridge_rom() {
    let env = Env::new();
    let h = harness(
        &env,
        over(|d, _| d.original_image = Some(Arc::new(NoFiles))),
    );
    install_and_wait(&h, OTHER).await;
    pick(&h, OTHER).await;
    for _ in 0..STARTS_BEFORE_IMAGE_ASK {
        play_and_close(&h, OTHER).await;
    }
    assert_eq!(h.offer_events().len(), 0);
}
