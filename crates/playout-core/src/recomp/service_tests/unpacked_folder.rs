//! service.test.ts: "delete the unpacked game folder".

use std::sync::{Arc, OnceLock, Weak};

use parking_lot::Mutex;
use playout_shared::api::{RecompAnswerResult, RecompImageOfferAnswer};
use playout_shared::recomp::{RecompOriginalImage, RecompRowOriginalImage, RecompUnpackedFolder};
use playout_shared::types::GameRomRemoved;
use serde_json::json;

use super::*;
use crate::recomp::game_folder::UnpackedGameSetup;
use crate::recomp::service::{ImagePlan, ImagePlanOptions, OriginalImageFiles, UnpackedFolderPlan};

const FOLDER_GAME: &str = "rom:xbox360:setup";
const IMAGE_NAME: &str = "Setup Game.xiso.iso";

fn home(env: &Env) -> PathBuf {
    env.tmp().join("home")
}

fn setup_dir(env: &Env) -> PathBuf {
    home(env).join("Games").join("Setup Game")
}

/// The folder PlayOut unpacks the game into.
fn game_dir(env: &Env) -> PathBuf {
    setup_dir(env).join("game")
}

/// Where the setup installs the game by default: around PlayOut's unpacked folder (as Xerenge does).
fn around(env: &Env) -> PathBuf {
    setup_dir(env).join("bin").join("game.exe")
}

/// The game installed somewhere else than around PlayOut's unpacked folder.
fn elsewhere(env: &Env) -> PathBuf {
    let dir = env.tmp().join("Elsewhere").join("Setup Game");
    dir.join("bin").join("game.exe")
}

fn answered(ok: bool, message: impl Into<String>) -> RecompAnswerResult {
    RecompAnswerResult {
        ok,
        message: message.into(),
    }
}

/// What the start asked for while the folder was being moved answered (`start_during_trash`).
type StartDuring = Arc<Mutex<Option<RecompLaunchResult>>>;

/// The image's and folder's file work, onto a fake Recycle Bin (a folder in the test's own temp folder).
struct FolderFiles {
    library: Arc<FakeLibrary>,
    image: String,
    /// What went to the (fake) Recycle Bin, in order: 'image' or the folder's path.
    trashed: Arc<Mutex<Vec<String>>>,
    tmp: PathBuf,
    folder_trash_fails: bool,
    /// Start the recompilation while the folder is being moved (before it has moved).
    start_during_trash: Option<StartDuring>,
    service: Arc<OnceLock<Weak<RecompService>>>,
}

#[async_trait]
impl OriginalImageFiles for FolderFiles {
    async fn plan(&self, game_id: &str, _options: ImagePlanOptions) -> anyhow::Result<ImagePlan> {
        Ok(if self.library.game(game_id).rom_path.is_some() {
            ImagePlan::Plan {
                paths: vec![self.image.clone()],
                total_bytes: Some(4),
            }
        } else {
            ImagePlan::Refusal {
                refusal: "no disc image".to_string(),
            }
        })
    }
    async fn trash(
        &self,
        game_id: &str,
        recomp_id: &str,
        _options: ImagePlanOptions,
    ) -> anyhow::Result<RecompAnswerResult> {
        self.trashed.lock().push("image".to_string());
        self.library.edit(game_id, |g| {
            g.rom_removed = Some(GameRomRemoved {
                at: "now".to_string(),
                recomp_id: recomp_id.to_string(),
                rom_path: self.image.clone(),
                ..GameRomRemoved::default()
            });
            g.rom_path = None;
        });
        let message = "Moved Setup Game.xiso.iso to the Recycle Bin";
        Ok(answered(true, message))
    }
    fn supports_hold(&self) -> bool {
        false
    }
    fn supports_hold_folder(&self) -> bool {
        false
    }
    async fn folder_plan(&self, dir: &Path) -> anyhow::Result<UnpackedFolderPlan> {
        Ok(if dir.is_dir() {
            UnpackedFolderPlan::Plan {
                total_bytes: Some(3),
            }
        } else {
            UnpackedFolderPlan::Refusal {
                refusal: format!("{} is not there any more", dir.display()),
            }
        })
    }
    async fn trash_folder(&self, dir: &Path) -> anyhow::Result<RecompAnswerResult> {
        if self.folder_trash_fails {
            return Ok(answered(false, "Nothing was deleted: no bin."));
        }
        if let Some(start) = &self.start_during_trash {
            let service = self.service.get().and_then(Weak::upgrade);
            let service = service.expect("the service");
            let result = service.launch_recomp(FOLDER_GAME, Some(SETUP)).await;
            *start.lock() = Some(result);
        }
        let count = {
            let mut trashed = self.trashed.lock();
            trashed.push(s(dir));
            trashed.len()
        };
        std::fs::rename(dir, self.tmp.join(format!("binned-{count}")))?;
        let message = format!("Moved {} to the Recycle Bin", dir.display());
        Ok(answered(true, message))
    }
}

#[derive(Default)]
struct FolderOpts {
    pre_unpacked: bool,
    folder_trash_fails: bool,
    start_during_trash: Option<StartDuring>,
}

struct FolderHarness {
    h: Harness,
    image: PathBuf,
    trashed: Arc<Mutex<Vec<String>>>,
}

impl std::ops::Deref for FolderHarness {
    type Target = Harness;
    fn deref(&self) -> &Harness {
        &self.h
    }
}

/// The fixture with the setup recompilation as one of an Xbox 360 game (as Xerenge is), so the library's image
/// matches it.
fn x360_setup_catalog() -> RecompCatalog {
    let mut c = catalog_fixture();
    let pc = title_key_of("pc", "Setup Game");
    let key = title_key_of("xbox360", "Setup Game");
    let mut title = c.titles.shift_remove(&pc).unwrap();
    title.key = key.clone();
    title.system_id = "xbox360".to_string();
    title.console = "Xbox 360".to_string();
    c.titles.insert(key, title);
    c.entries.get_mut(SETUP).unwrap().system_id = "xbox360".to_string();
    c
}

/// A setup-type recompilation of an Xbox 360 image PlayOut unpacks; files go to a fake Recycle Bin.
async fn folder_harness(env: &Env, opts: FolderOpts) -> FolderHarness {
    let image = env.tmp().join("roms").join(IMAGE_NAME);
    write(&image, "xiso");
    let trashed: Arc<Mutex<Vec<String>>> = Arc::default();
    let service: Arc<OnceLock<Weak<RecompService>>> = Arc::default();
    let (home, tmp) = (home(env), env.tmp().to_path_buf());
    let (image_path, bin, told) = (s(&image), trashed.clone(), service.clone());
    let h = harness(
        env,
        Opts {
            game: Some(json!({
                "id": FOLDER_GAME,
                "source": "rom",
                "platformId": "xbox360",
                "title": "Setup Game",
                "romPath": s(&image)
            })),
            releases: with_releases(vec![release_of(
                "v1",
                "2026-01-01T00:00:00Z",
                "game-setup.msi",
            )]),
            over: Some(Box::new(move |d, rec| {
                d.load_catalog = Some(catalog_fn(x360_setup_catalog));
                d.homedir = Some(Arc::new(move || home.clone()));
                d.extract_xbox_image = Some(Arc::new(|_, out: PathBuf, _, _| {
                    async move {
                        write(out.join("default.xex"), "xex");
                        Ok(())
                    }
                    .boxed()
                }));
                d.unpacked_game_setups = Some(vec![UnpackedGameSetup {
                    recomp_id: SETUP.to_string(),
                    game: "Setup Game".to_string(),
                    platform: "xbox360".to_string(),
                    home_relative: ["Games", "Setup Game", "game"].map(str::to_string).to_vec(),
                    marker: "default.xex".to_string(),
                    known_marker_sha256: None,
                }]);
                d.original_image = Some(Arc::new(FolderFiles {
                    library: rec.library.clone(),
                    image: image_path,
                    trashed: bin,
                    tmp,
                    folder_trash_fails: opts.folder_trash_fails,
                    start_during_trash: opts.start_during_trash,
                    service: told,
                }));
            })),
            ..Opts::default()
        },
    );
    let _ = service.set(Arc::downgrade(&h.service));
    install_and_wait(&h, SETUP).await;
    if opts.pre_unpacked {
        write(game_dir(env).join("default.xex"), "xex");
    }
    FolderHarness { h, image, trashed }
}

impl FolderHarness {
    fn trashed(&self) -> Vec<String> {
        self.trashed.lock().clone()
    }
    async fn choose(&self, program: &Path) {
        write(program, "MZ");
        let program = s(program);
        let chosen = self
            .service
            .set_recomp_executable(SETUP, Some(&program))
            .await;
        chosen.unwrap();
    }
    /// Run the setup program and let it exit.
    async fn run_setup(&self) {
        assert_eq!(self.launch_id(SETUP).await, started_ok());
        self.last_child().emit_exit(Some(0), None);
        // PORT-NOTE: added wait. The service notes the setup's exit in a task of its own (Node: in the exit event).
        sleep_ms(10).await;
    }
    fn last_child(&self) -> ChildProcess {
        self.spawned().pop().expect("a started program").child
    }
    /// Unpack and run the setup (it exits), then the player picks the installed program at `program` and starts it
    /// until the disc image question comes (its third start), which is answered here.
    async fn install_game(&self, program: &Path) -> RecompImageOffer {
        self.run_setup().await;
        self.choose(program).await;
        play_until_image_asked(self, SETUP).await
    }
    async fn page(&self) -> Option<RecompOriginalImage> {
        let view = self.service.get_game_recomps(&self.game_id).await;
        view.unwrap().expect("recompilations").original_image
    }
    async fn answer(&self, key: &str, answer: RecompImageOfferAnswer) -> RecompAnswerResult {
        let done = self.service.answer_recomp_image_offer(key, answer).await;
        done.unwrap()
    }
    async fn ask(&self) -> anyhow::Result<RecompImageOffer> {
        self.service
            .ask_recomp_image_delete(&self.game_id, SETUP)
            .await
    }
    /// The image leaves the library, or comes back.
    fn set_rom_path(&self, path: Option<String>) {
        self.rec.library.edit(FOLDER_GAME, |g| g.rom_path = path);
    }
}

fn folder(env: &Env, kept: bool) -> RecompUnpackedFolder {
    RecompUnpackedFolder {
        path: s(game_dir(env)),
        total_bytes: Some(3),
        kept,
    }
}

fn original(
    file_name: Option<&str>,
    kept: bool,
    folder: Option<RecompUnpackedFolder>,
) -> RecompOriginalImage {
    RecompOriginalImage {
        recomp_id: SETUP.to_string(),
        file_name: file_name.map(str::to_string),
        kept,
        folder,
    }
}

fn folder_key(env: &Env) -> String {
    format!("{SETUP}|folder|{}", s(game_dir(env)).to_lowercase())
}

#[tokio::test]
async fn offers_the_folder_playout_unpacked_with_the_image_once_the_game_is_installed_elsewhere() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    assert_eq!(offer.recomp_id, SETUP);
    assert_eq!(offer.file_name.as_deref(), Some(IMAGE_NAME));
    assert_eq!(offer.folder, Some(folder(&env, false)));
    let image = original(Some(IMAGE_NAME), false, Some(folder(&env, false)));
    assert_eq!(h.page().await, Some(image.clone()));
    // Settings › Recompilations' row offers the same, for the matched game.
    assert_eq!(
        h.row_of(SETUP).await.original_image,
        Some(RecompRowOriginalImage {
            image,
            game_id: h.game_id.clone()
        })
    );
}

#[tokio::test]
async fn never_offers_a_folder_playout_did_not_unpack() {
    let env = Env::new();
    let opts = FolderOpts {
        pre_unpacked: true,
        ..FolderOpts::default()
    };
    let h = folder_harness(&env, opts).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    assert_eq!(offer.file_name.as_deref(), Some(IMAGE_NAME));
    assert_eq!(offer.folder, None);
    assert_eq!(h.page().await.expect("the image").folder, None);
}

#[tokio::test]
async fn never_offers_the_folder_while_the_game_installed_around_it_reads_it_xerenge_bin_beside_game(
) {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&around(&env)).await;
    assert_eq!(offer.file_name.as_deref(), Some(IMAGE_NAME));
    assert_eq!(offer.folder, None);
    let done = h
        .answer(&offer.key, RecompImageOfferAnswer::DeleteFolder)
        .await;
    assert!(!done.ok);
    assert_contains(&done.message, "offers no game folder");
    assert_eq!(h.trashed(), Vec::<String>::new());
    assert_eq!(h.page().await.expect("the image").folder, None);
}

#[tokio::test]
async fn never_offers_the_folder_when_the_program_is_inside_it() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&game_dir(&env).join("game.exe")).await;
    assert_eq!(offer.folder, None);
}

#[tokio::test]
async fn never_offers_the_folder_while_the_setup_program_is_still_what_starts_the_recompilation() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    h.run_setup().await;
    assert_eq!(h.page().await, None);
    assert_contains(&err_of(h.ask().await), "still installs from it");
}

#[tokio::test]
async fn does_not_offer_the_folder_while_the_setup_program_runs() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    assert_eq!(h.launch_id(SETUP).await, started_ok());
    h.choose(&elsewhere(&env)).await;
    // Picking the program does not ask; asked from the Recompilation page while the setup still runs: no folder.
    assert_eq!(h.image_offers().await, vec![]);
    assert_eq!(h.ask().await.unwrap().folder, None);
    assert_eq!(h.image_offers().await[0].folder, None);
    h.last_child().emit_exit(Some(0), None);
    // Asked again from the Recompilation page once it closed.
    until_eq(Some(s(game_dir(&env))), || async {
        h.ask().await.unwrap().folder.map(|f| f.path)
    })
    .await;
}

#[tokio::test]
async fn delete_the_disc_image_moves_the_image_only_and_remembers_the_folder_as_kept() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    let (delete, delete_folder) = (
        RecompImageOfferAnswer::Delete,
        RecompImageOfferAnswer::DeleteFolder,
    );
    assert!(h.answer(&offer.key, delete).await.ok);
    assert_eq!(h.trashed(), ["image"]);
    assert!(game_dir(&env).is_dir());
    assert_eq!(h.image_offers().await, vec![]);
    // No image left: the page still offers the folder (kept before), in a question of its own.
    assert_eq!(
        h.page().await,
        Some(original(None, false, Some(folder(&env, true))))
    );
    let again = h.ask().await.unwrap();
    assert_matches(
        &again,
        json!({ "fileName": null, "files": [], "folder": { "path": s(game_dir(&env)) } }),
    );
    assert_eq!(again.key, folder_key(&env));
    let refused = h.answer(&again.key, delete).await;
    assert!(!refused.ok);
    assert_contains(&refused.message, "offers no disc image");
    assert!(h.answer(&again.key, delete_folder).await.ok);
    assert_eq!(h.trashed(), ["image".to_string(), s(game_dir(&env))]);
    assert_eq!(h.page().await, None);
}

#[tokio::test]
async fn delete_the_unpacked_game_folder_moves_the_folder_only_and_remembers_the_image_as_kept() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    let dir = s(game_dir(&env));
    let done = h
        .answer(&offer.key, RecompImageOfferAnswer::DeleteFolder)
        .await;
    assert_eq!(
        done,
        answered(true, format!("Moved {dir} to the Recycle Bin"))
    );
    assert_eq!(h.trashed(), [dir]);
    assert_eq!(h.game().rom_path, Some(s(&h.image)));
    assert_eq!(h.image_offers().await, vec![]);
    assert_eq!(h.page().await, Some(original(Some(IMAGE_NAME), true, None)));
}

#[tokio::test]
async fn delete_both_moves_the_folder_first_then_the_image() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    let dir = s(game_dir(&env));
    let done = h
        .answer(&offer.key, RecompImageOfferAnswer::DeleteBoth)
        .await;
    assert_eq!(
        done,
        answered(
            true,
            format!("Moved {IMAGE_NAME} and {dir} to the Recycle Bin")
        )
    );
    assert_eq!(h.trashed(), [dir, "image".to_string()]);
    assert_eq!(h.page().await, None);
}

#[tokio::test]
async fn moves_nothing_when_the_folder_cannot_go_to_the_recycle_bin() {
    let env = Env::new();
    let opts = FolderOpts {
        folder_trash_fails: true,
        ..FolderOpts::default()
    };
    let h = folder_harness(&env, opts).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    let done = h
        .answer(&offer.key, RecompImageOfferAnswer::DeleteBoth)
        .await;
    assert_eq!(done, answered(false, "Nothing was deleted: no bin."));
    assert_eq!(h.trashed(), Vec::<String>::new());
    assert_eq!(h.game().rom_path, Some(s(&h.image)));
    assert_eq!(h.image_offers().await.len(), 1);
}

#[tokio::test]
async fn keep_it_remembers_both_and_they_are_not_asked_again() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    let keep = RecompImageOfferAnswer::Keep;
    assert!(h.answer(&offer.key, keep).await.ok);
    let automatic = h.service.set_recomp_executable(SETUP, None).await;
    automatic.unwrap();
    h.choose(&elsewhere(&env)).await;
    for _ in 0..STARTS_BEFORE_IMAGE_ASK {
        play_and_close(&h, SETUP).await;
    }
    assert_eq!(h.image_offers().await, vec![]);
    assert_eq!(h.trashed(), Vec::<String>::new());
    assert_matches(
        &h.page().await,
        json!({ "kept": true, "folder": { "kept": true } }),
    );
}

#[tokio::test]
async fn checks_again_when_answering_nothing_moves_once_the_game_is_installed_around_the_folder() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    h.choose(&around(&env)).await;
    let done = h
        .answer(&offer.key, RecompImageOfferAnswer::DeleteBoth)
        .await;
    assert!(!done.ok);
    assert_contains(&done.message, "must stay (the game is installed around it");
    assert_eq!(h.trashed(), Vec::<String>::new());
    // The image part is still asked about.
    let asked = &h.image_offers().await[0];
    assert_eq!(asked.file_name.as_deref(), Some(IMAGE_NAME));
    assert_eq!(asked.folder, None);
}

#[tokio::test]
async fn asks_about_the_folder_on_its_own_once_it_is_unused_after_the_image_was_answered() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let keep = RecompImageOfferAnswer::Keep;
    let first = h.install_game(&around(&env)).await;
    assert_eq!(first.folder, None);
    h.answer(&first.key, keep).await;
    // Then the player installs the game elsewhere: the folder is asked about in a question of its own, at that
    // program's third start.
    h.choose(&elsewhere(&env)).await;
    let offer = play_until_image_asked(&h, SETUP).await;
    assert_matches(
        &offer,
        json!({ "fileName": null, "folder": { "path": s(game_dir(&env)), "kept": false } }),
    );
    assert_eq!(offer.key, folder_key(&env));
    assert!(h.answer(&offer.key, keep).await.ok);
    assert_eq!(h.image_offers().await, vec![]);
}

#[tokio::test]
async fn starts_nothing_that_uses_the_folder_from_the_check_of_a_delete_answer_until_the_folder_has_moved(
) {
    let env = Env::new();
    let start = StartDuring::default();
    let opts = FolderOpts {
        start_during_trash: Some(start.clone()),
        ..FolderOpts::default()
    };
    let h = folder_harness(&env, opts).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    let spawned = h.spawned().len();
    let done = h
        .answer(&offer.key, RecompImageOfferAnswer::DeleteFolder)
        .await;
    assert!(done.ok);
    let during = start.lock().clone();
    let Some(RecompLaunchResult::Failed { message, .. }) = during else {
        panic!("expected a refused start, got {during:?}");
    };
    // /is moving .* to the Recycle Bin/
    let (_, rest) = message.split_once("is moving ").expect("why");
    assert_contains(rest, " to the Recycle Bin");
    assert_eq!(h.spawned().len(), spawned);
    assert_eq!(h.trashed(), [s(game_dir(&env))]);
    // Once it moved, starts go through again.
    assert_eq!(h.launch_id(SETUP).await, started_ok());
}

#[tokio::test]
async fn delete_the_unpacked_game_folder_does_not_keep_an_image_the_question_no_longer_showed() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    // The image leaves the library while the question waits: it shows the folder alone.
    h.set_rom_path(None);
    assert_matches(
        &h.image_offers().await[0],
        json!({
            "key": offer.key,
            "fileName": null,
            "folder": { "path": s(game_dir(&env)) }
        }),
    );
    let done = h
        .answer(&offer.key, RecompImageOfferAnswer::DeleteFolder)
        .await;
    assert!(done.ok);
    assert_eq!(h.trashed(), [s(game_dir(&env))]);
    // The image comes back: it is not remembered as kept, so it is offered (not "You chose to keep it before").
    h.set_rom_path(Some(s(&h.image)));
    assert_eq!(
        h.page().await,
        Some(original(Some(IMAGE_NAME), false, None))
    );
}

#[tokio::test]
async fn keep_it_on_a_question_showing_the_folder_alone_keeps_the_folder_only() {
    let env = Env::new();
    let h = folder_harness(&env, FolderOpts::default()).await;
    let offer = h.install_game(&elsewhere(&env)).await;
    h.set_rom_path(None);
    let keep = RecompImageOfferAnswer::Keep;
    assert!(h.answer(&offer.key, keep).await.ok);
    h.set_rom_path(Some(s(&h.image)));
    assert_eq!(
        h.page().await,
        Some(original(Some(IMAGE_NAME), false, Some(folder(&env, true))))
    );
}
