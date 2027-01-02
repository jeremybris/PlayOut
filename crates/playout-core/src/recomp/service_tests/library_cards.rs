//! service.test.ts: "a recompilation's own library card".

use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::RecompAnswerResult;
use playout_shared::recomp::RecompBrowseEntry;
use serde_json::json;

use super::*;
use crate::recomp::service::{
    ImagePlan, ImagePlanOptions, OriginalImageFiles, RecompGames, RecompGamesAddEntryInput,
    RecompGamesAddInput,
};
use crate::recomp::state::create_recomp_state;

/// The card RecompGames::add makes.
const OWN: &str = "rom:n64:own";

/// A library holding only games of other titles, with the cards RecompGames makes put in it.
struct OwnCards {
    library: Arc<FakeLibrary>,
    added: Mutex<Vec<RecompGamesAddInput>>,
    absorbed: Mutex<Vec<(String, String)>>,
}

impl RecompGames for OwnCards {
    fn add(&self, input: RecompGamesAddInput) -> Option<String> {
        self.added.lock().push(input.clone());
        let id = format!("rom:{}:own", input.platform_id);
        if self.library.has(&id) {
            return None;
        }
        self.library.set(make_game(json!({
            "id": id,
            "title": input.title,
            "platformId": input.platform_id,
            "installed": false,
            "metadata": { "recomp": input.recomp },
            "extra": { "recompOnly": input.title_key }
        })));
        Some(id)
    }
    fn remove(&self, game_id: &str) {
        self.library.games.lock().shift_remove(game_id);
    }
    fn absorb(&self, from_id: &str, into_id: &str) {
        let pair = (from_id.to_string(), into_id.to_string());
        self.absorbed.lock().push(pair);
        self.library.games.lock().shift_remove(from_id);
    }
    fn add_entry(&self, input: RecompGamesAddEntryInput) -> String {
        let id = format!("rom:{}:added-{}", input.platform_id, input.recomp_id);
        if !self.library.has(&id) {
            self.library.set(make_game(json!({
                "id": id,
                "title": input.title,
                "platformId": input.platform_id,
                "installed": false,
                "favorite": input.favorite,
                "metadata": { "recomp": input.recomp },
                "extra": { "recompAdded": input.recomp_id }
            })));
        }
        id
    }
    fn set_favorite(&self, game_id: &str, favorite: bool) {
        if let Some(game) = self.library.games.lock().get_mut(game_id) {
            game.favorite = favorite;
        }
    }
}

impl OwnCards {
    fn new() -> Arc<Self> {
        let unrelated = make_game(json!({
            "id": "rom:n64:other",
            "title": "Unrelated Game",
            "externalId": "other"
        }));
        Arc::new(OwnCards {
            library: FakeLibrary::new([unrelated]),
            added: Mutex::default(),
            absorbed: Mutex::default(),
        })
    }
    fn harness(self: &Arc<Self>, env: &Env) -> Harness {
        self.harness_with(env, |_| {})
    }
    fn harness_with(
        self: &Arc<Self>,
        env: &Env,
        more: impl FnOnce(&mut RecompServiceDeps) + 'static,
    ) -> Harness {
        let own = self.clone();
        harness(
            env,
            over(move |d, _| {
                d.library = own.library.clone();
                d.recomp_games = Some(own);
                more(d);
            }),
        )
    }
    /// The installed recompilations a card plays.
    fn installed(&self, id: &str) -> Vec<String> {
        self.library
            .recomp(id)
            .map(|r| r.installed)
            .unwrap_or_default()
    }
    fn absorbed(&self) -> Vec<(String, String)> {
        self.absorbed.lock().clone()
    }
    fn added(&self) -> usize {
        self.added.lock().len()
    }
    async fn wait_own(&self) {
        until("the recompilation's own card", || async {
            self.library.has(OWN)
        })
        .await;
    }
    /// The card was made under a title key the catalog no longer has.
    fn file_under(&self, key: &str) {
        self.library.edit(OWN, |card| {
            card.extra = Some(IndexMap::from([("recompOnly".to_string(), json!(key))]));
            card.metadata
                .recomp
                .as_mut()
                .expect("its recomps")
                .title_key = key.to_string();
        });
    }
    /// The original game's ROM is scanned in.
    fn add_original(&self, rom: &Path) {
        self.library
            .set(make_game(json!({ "id": GAME_ID, "romPath": s(rom) })));
    }
}

/// The own card folded into the original.
fn merged() -> Vec<(String, String)> {
    vec![(OWN.to_string(), GAME_ID.to_string())]
}

#[tokio::test]
async fn is_added_when_its_game_is_not_in_the_library_and_leaves_with_its_last_recompilation() {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness(&env);
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    let first = own.added.lock()[0].clone();
    assert_eq!(first.title_key, key());
    assert_eq!(first.title, GAME_NAME);
    assert_eq!(first.platform_id, "n64");
    assert_eq!(first.recomp.title_key, key());
    assert_eq!(first.recomp.installed, [ZELDA]);
    // Installing a second version of the same game adds no second card.
    install_and_wait(&h, OTHER).await;
    let ids: Vec<String> = own.library.games.lock().keys().cloned().collect();
    assert_eq!(ids.iter().filter(|id| *id == OWN).count(), 1);
    let mut installed = own.installed(OWN);
    installed.sort();
    let mut both = [ZELDA, OTHER];
    both.sort();
    assert_eq!(installed, both);
    // Deleting one keeps the card (the other is still installed); deleting the last removes it.
    h.service.uninstall_recomp(ZELDA).await.unwrap();
    assert!(own.library.has(OWN));
    h.service.uninstall_recomp(OTHER).await.unwrap();
    assert!(!own.library.has(OWN));
}

#[tokio::test]
async fn keeps_a_card_filed_under_an_old_title_key_no_second_card_and_moves_it_to_the_new_key() {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness(&env);
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    // The card was made under a key the catalog no longer has (it files the game under another key now).
    own.file_under("n64:old key");
    install_and_wait(&h, OTHER).await;
    assert_eq!(own.added(), 1);
    assert!(own.library.has(OWN));
    assert_eq!(own.library.recomp(OWN).unwrap().title_key, key());
}

#[tokio::test]
async fn a_card_of_the_wrong_console_gives_way_to_one_of_the_console_the_catalog_names_now() {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness_with(&env, |d| {
        // Every list loaded (the fixture has one offline).
        d.load_catalog = Some(catalog_fn(|| {
            let mut c = catalog_fixture();
            c.offline.clear();
            c
        }));
    });
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    // The card was made while the catalog filed the recompilation under the GameCube.
    let mut card = own.library.game(OWN);
    own.library.games.lock().shift_remove(OWN);
    card.id = "rom:gc:own".to_string();
    card.platform_id = "gc".to_string();
    card.extra = Some(IndexMap::from([(
        "recompOnly".to_string(),
        json!("gc:old key"),
    )]));
    own.library.set(card);
    install_and_wait(&h, OTHER).await;
    let moved = vec![("rom:gc:own".to_string(), OWN.to_string())];
    until_eq(moved, || async { own.absorbed() }).await;
    assert!(own.library.has(OWN));
    assert!(!own.library.has("rom:gc:own"));
    assert!(own.installed(OWN).contains(&ZELDA.to_string()));
}

#[tokio::test]
async fn a_moved_cards_history_never_goes_to_the_old_consoles_disc_and_no_card_moves_while_a_list_is_offline(
) {
    // The catalog has the game on both consoles, as another project is a recompilation of the GameCube version.
    let with_gc = |offline: &[&str]| {
        let mut c = catalog_fixture();
        let gc_key = title_key_of("gc", GAME_NAME);
        let gc_id = "github:someone/gcport".to_string();
        let mut entry = c.entries[ZELDA].clone();
        entry.id = gc_id.clone();
        entry.system_id = "gc".to_string();
        let mut title = c.titles[&key()].clone();
        title.key = gc_key.clone();
        title.system_id = "gc".to_string();
        title.entries = vec![gc_id.clone()];
        c.entries.insert(gc_id, entry);
        c.titles.insert(gc_key, title);
        c.offline = offline.iter().map(|o| o.to_string()).collect();
        c
    };
    let env = Env::new();
    let own = OwnCards::new();
    let served = Arc::new(Mutex::new(with_gc(&[])));
    let serve = served.clone();
    let h = own.harness_with(&env, move |d| {
        d.load_catalog = Some(catalog_fn(move || serve.lock().clone()));
    });
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    let mut card = own.library.game(OWN);
    own.library.games.lock().shift_remove(OWN);
    card.id = "rom:gc:own".to_string();
    card.platform_id = "gc".to_string();
    card.extra = Some(IndexMap::from([(
        "recompOnly".to_string(),
        json!(title_key_of("gc", GAME_NAME)),
    )]));
    own.library.set(card);
    own.library.set(make_game(json!({
        "id": "rom:gc:disc", "title": GAME_NAME, "platformId": "gc", "externalId": "disc", "installed": true
    })));
    // A list is offline: everything stays where it is (the disc is matched, so the pass did run).
    *served.lock() = with_gc(&["decomp-buddy"]);
    h.service.refresh_recomp_catalog().await.unwrap();
    until("the disc's own match", || async {
        own.library.recomp("rom:gc:disc").is_some()
    })
    .await;
    sleep_ms(100).await;
    assert_eq!(own.absorbed(), []);
    assert!(own.library.has("rom:gc:own"));
    assert!(!own.library.has(OWN));
    // All lists there: the card of the right console takes its history, not the GameCube disc.
    *served.lock() = with_gc(&[]);
    h.service.refresh_recomp_catalog().await.unwrap();
    let moved = vec![("rom:gc:own".to_string(), OWN.to_string())];
    until_eq(moved, || async { own.absorbed() }).await;
    assert!(own.installed("rom:gc:disc").is_empty());
    assert_eq!(own.installed(OWN), [ZELDA]);
}

#[tokio::test]
async fn merges_a_card_made_under_a_key_the_catalog_has_since_joined_into_another_title_into_the_matching_game(
) {
    // Real case: RAC-RS 2's card was made under "ps2:ratchetandclank2goingcommando" while the user's disc matched the
    // decomp-buddy spelling's title; the catalog now joins both, so the disc's card takes the card's play history.
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness(&env);
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    own.file_under("n64:other spelling");
    own.add_original(&h.rom);
    h.service.install_recomp(OTHER, None).await.unwrap();
    until_eq(merged(), || async { own.absorbed() }).await;
    // PORT-NOTE: added wait. Node had written the game's own recomp info by the time the wait above looked.
    until_eq(Some(key()), || async {
        own.library.recomp(GAME_ID).map(|r| r.title_key)
    })
    .await;
    assert!(own.installed(GAME_ID).contains(&ZELDA.to_string()));
    assert_eq!(own.added(), 1);
}

#[tokio::test]
async fn merges_not_deletes_its_card_when_the_original_arrives_as_its_last_recompilation_is_deleted(
) {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness(&env);
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    own.add_original(&h.rom);
    h.service.uninstall_recomp(ZELDA).await.unwrap();
    assert_eq!(own.absorbed(), merged());
}

#[tokio::test]
async fn does_not_count_a_store_game_that_is_only_owned_not_installed_as_the_game() {
    let env = Env::new();
    let own = OwnCards::new();
    own.library.set(make_game(json!({
        "id": "gog:setup",
        "source": "gog",
        "title": "Setup Game",
        "platformId": "pc",
        "installed": false,
        "owned": true
    })));
    let h = own.harness(&env);
    install_and_wait(&h, SETUP).await;
    until_eq(vec!["Setup Game".to_string()], || async {
        own.added.lock().iter().map(|a| a.title.clone()).collect()
    })
    .await;
}

#[tokio::test]
async fn is_not_added_when_the_game_is_in_the_library_and_merges_into_it_when_the_game_is_added() {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness(&env);
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    // The original's ROM is scanned in: the next match folds the recompilation's card into it.
    own.add_original(&h.rom);
    let _ = h.service.set_preferred_recomp(GAME_ID, ZELDA).await;
    h.service.install_recomp(OTHER, None).await.unwrap();
    until_eq(merged(), || async { own.absorbed() }).await;
    assert!(!own.library.has(OWN));
    // PORT-NOTE: added wait, as above.
    until("the original to play it", || async {
        own.installed(GAME_ID).contains(&ZELDA.to_string())
    })
    .await;
    assert_eq!(own.added(), 1);
}

/// Zelda in the recompilations browser.
async fn browsed(h: &Harness) -> RecompBrowseEntry {
    let view = h.service.browse_recomps().await.unwrap();
    let mut entries = view.titles.into_iter().flat_map(|t| t.entries);
    entries.find(|e| e.id == ZELDA).expect("Zelda")
}

#[tokio::test]
async fn adds_one_recompilation_to_the_library_from_the_browser_keeps_its_favourite_and_makes_no_second_card(
) {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness(&env);
    // A favourite in the browser alone: nothing is added to the library.
    h.service.set_recomp_favorite(ZELDA, true).await.unwrap();
    let is_added = |g: &Game| {
        let extra = g.extra.as_ref();
        extra.is_some_and(|extra| extra.contains_key("recompAdded"))
    };
    assert!(!own.library.games().iter().any(is_added));
    assert_matches(
        &browsed(&h).await,
        json!({ "favorite": true, "libraryGameId": null }),
    );
    // Add to library: its own card, a favourite, not installed.
    let game_id = h.service.add_recomp_to_library(ZELDA).await.unwrap();
    assert_matches(
        &own.library.game(&game_id),
        json!({
            "favorite": true,
            "installed": false,
            "extra": { "recompAdded": ZELDA },
            "metadata": { "recomp": { "installed": [], "preferred": ZELDA } }
        }),
    );
    let again = h.service.add_recomp_to_library(ZELDA).await.unwrap();
    assert_eq!(again, game_id);
    assert_eq!(
        browsed(&h).await.library_game_id.as_deref(),
        Some(game_id.as_str())
    );
    // Installed: its card plays it; no recompilation-only card is made beside it.
    install_and_wait(&h, ZELDA).await;
    until_eq(vec![ZELDA.to_string()], || async {
        own.installed(&game_id)
    })
    .await;
    assert_eq!(own.added(), 0);
    // Unfavourited in the browser: the card follows.
    h.service.set_recomp_favorite(ZELDA, false).await.unwrap();
    assert!(!own.library.game(&game_id).favorite);
    // Favourited on the card in the library: the browser follows.
    own.library.edit(&game_id, |g| g.favorite = true);
    h.service.note_library_favorite(&game_id);
    until("the browser's favourite", || async {
        browsed(&h).await.favorite
    })
    .await;
}

#[tokio::test]
async fn keeps_a_card_for_another_installed_recompilation_of_a_game_whose_added_one_is_not_installed(
) {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness(&env);
    let added = h.service.add_recomp_to_library(OTHER).await.unwrap();
    install_and_wait(&h, ZELDA).await;
    // ZELDA (installed) still gets a card of its own that plays it; OTHER's card still offers Install.
    own.wait_own().await;
    assert!(own.installed(OWN).contains(&ZELDA.to_string()));
    let other = own.library.recomp(&added).expect("OTHER's card");
    assert_eq!(other.installed, Vec::<String>::new());
    assert_eq!(own.absorbed(), vec![]);
}

/// A disc image the question can offer (without one there is never a question).
struct AnImage;

#[async_trait]
impl OriginalImageFiles for AnImage {
    async fn plan(&self, _: &str, _: ImagePlanOptions) -> anyhow::Result<ImagePlan> {
        Ok(ImagePlan::Plan {
            paths: vec!["C:\\Games\\mm.iso".to_string()],
            total_bytes: Some(9),
        })
    }
    async fn trash(
        &self,
        _: &str,
        _: &str,
        _: ImagePlanOptions,
    ) -> anyhow::Result<RecompAnswerResult> {
        Ok(RecompAnswerResult {
            ok: true,
            message: String::new(),
        })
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

#[tokio::test]
async fn waits_for_three_starts_with_the_arrived_original_before_the_disc_image_question() {
    let env = Env::new();
    let own = OwnCards::new();
    let h = own.harness_with(&env, |d| d.original_image = Some(Arc::new(AnImage)));
    install_and_wait(&h, ZELDA).await;
    own.wait_own().await;
    let zelda = || async {
        let m = create_recomp_state(&h.root).read().await.unwrap();
        m.installed.get(ZELDA).cloned().expect("Zelda's record")
    };
    let launch = |game_id: &'static str| {
        let service = h.service.clone();
        async move { service.launch_recomp(game_id, Some(ZELDA)).await }
    };
    // Zelda starts with a game file of its own (not the disc image), so the image is one it no longer needs.
    let z64 = h.root.join("own.z64");
    write(&z64, "rom");
    let z64 = s(z64);
    let picked = h
        .service
        .set_recomp_game_file(OWN, ZELDA, "game", Some(&z64))
        .await;
    picked.unwrap();
    // Played from its own card before the original arrives: the program has already started three times.
    for _ in 0..STARTS_BEFORE_IMAGE_ASK {
        assert_eq!(launch(OWN).await, started_ok());
        let changes = h.changes();
        let child = started(&h, h.spawned().len()).await;
        child.emit_exit(Some(0), None);
        changed_since(&h, changes).await;
    }
    let identified = zelda().await.exe_identified.expect("a counted program");
    assert_eq!(identified.starts, STARTS_BEFORE_IMAGE_ASK);
    // The original arrives (downloaded from a paired PC, a disc image): the question waits for three starts with it.
    let iso = h.root.join("mm.iso");
    write(&iso, "disc data");
    own.add_original(&iso);
    h.service.install_recomp(OTHER, None).await.unwrap();
    until_eq(1, || async { own.absorbed().len() }).await;
    until_eq(Some(STARTS_BEFORE_IMAGE_ASK), || async {
        zelda().await.image_ask_after
    })
    .await;
    assert_eq!(STARTS_BEFORE_IMAGE_ASK, 3);
    // Each start with it counts one down; the third clears it, and the question is held back until then.
    for left in [Some(2), Some(1), None] {
        assert_eq!(launch(GAME_ID).await, started_ok());
        let changes = h.changes();
        until_eq(left, || async { zelda().await.image_ask_after }).await;
        let child = started(&h, h.spawned().len()).await;
        child.emit_exit(Some(0), None);
        changed_since(&h, changes).await;
        if left.is_some() {
            assert_eq!(h.image_offers().await, vec![]);
        }
    }
    // The third start with the original asks.
    until_eq(1, || async { h.image_offers().await.len() }).await;
}
