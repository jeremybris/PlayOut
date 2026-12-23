// Covers for ROM games without any account or key: the libretro thumbnail collection (libretro_art.rs). The
// scrapers of Settings › Metadata need sign-ins; a phone or handheld should show box art on its first start, so
// every ROM that has no cover is looked up here once, one game at a time, and the scrapers still replace or add to
// it when the user signs in.

use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{Game, LaunchSpec, MediaKind, SourceId};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use super::libretro_art::thumbnail_urls;
use super::native::{call_as, NativeBridge};
use super::shared::{ImageCache, LibraryAccess};
use crate::js::{basename, join, now_ms, truthy};

/// A ROM the collection had nothing for is asked about again after this long (the collection grows).
const RETRY_MS: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct TriedFile {
    /// Game id -> when the collection was last asked and had no cover.
    #[serde(default)]
    missing: IndexMap<String, i64>,
}

// PORT-NOTE: TypeScript kept this file in a JsonStore (main/store/json-store.ts), whose `fs` was the Android shim
// over the bridge. JsonStore's Rust port is in playout-core (see shared.rs), so the file is read and written here
// with the same bridge calls: the same file, the same indented JSON, written to a temporary file and renamed. It is
// written after each miss instead of JsonStore's short delay (one small file per looked-up game).
struct TriedStore {
    native: Arc<dyn NativeBridge>,
    file: String,
    data: Mutex<TriedFile>,
}

impl TriedStore {
    /// Read the file; one that is missing or broken starts empty.
    async fn load(&self) {
        let text = call_as::<String>(
            &*self.native,
            "fs.readFile",
            vec![json!(self.file), json!("utf8")],
        )
        .await;
        if let Ok(text) = text {
            if let Ok(data) = serde_json::from_str::<TriedFile>(text.trim_start_matches('\u{feff}'))
            {
                *self.data.lock() = data;
            }
        }
    }

    fn get(&self) -> TriedFile {
        self.data.lock().clone()
    }

    async fn set(&self, mutator: impl FnOnce(&mut TriedFile)) {
        let text = {
            let mut data = self.data.lock();
            mutator(&mut data);
            serde_json::to_string_pretty(&*data).unwrap_or_default()
        };
        let tmp = format!("{}.tmp", self.file);
        let written = async {
            self.native
                .call(
                    "fs.writeFile",
                    vec![json!(tmp), json!(text), json!("utf8"), json!(false)],
                )
                .await?;
            self.native
                .call("fs.rename", vec![json!(tmp), json!(self.file)])
                .await
        }
        .await;
        if let Err(err) = written {
            warn!("box-art: {} could not be written: {err}", self.file);
        }
    }
}

pub struct CreateBoxArtOptions {
    pub native: Arc<dyn NativeBridge>,
    pub library: Arc<dyn LibraryAccess>,
    pub image_cache: Arc<dyn ImageCache>,
    pub dir: String,
}

pub struct BoxArt {
    library: Arc<dyn LibraryAccess>,
    image_cache: Arc<dyn ImageCache>,
    tried: TriedStore,
    loaded: tokio::sync::OnceCell<()>,
    pending: Mutex<IndexSet<String>>,
    running: Mutex<bool>,
}

pub fn create_box_art(deps: CreateBoxArtOptions) -> Arc<BoxArt> {
    Arc::new(BoxArt {
        library: deps.library,
        image_cache: deps.image_cache,
        tried: TriedStore {
            native: deps.native,
            file: join(&deps.dir, "libretro-art.json"),
            data: Mutex::new(TriedFile::default()),
        },
        loaded: tokio::sync::OnceCell::new(),
        pending: Mutex::new(IndexSet::new()),
        running: Mutex::new(false),
    })
}

fn wants(game: Option<&Game>) -> bool {
    game.is_some_and(|game| {
        game.source == SourceId::Rom
            && !truthy(game.media.cover.as_deref())
            && !truthy(
                game.user
                    .custom_media
                    .as_ref()
                    .and_then(|media| media.get(&MediaKind::Cover))
                    .map(String::as_str),
            )
    })
}

impl BoxArt {
    async fn look_up(&self, game: &Game) -> anyhow::Result<bool> {
        let rom_path = match &game.launch {
            LaunchSpec::Emulator { rom_path, .. } => Some(rom_path.as_str()),
            _ => game.rom_path.as_deref(),
        };
        let Some(rom_path) = rom_path.filter(|p| !p.is_empty()) else {
            return Ok(false);
        };
        for url in thumbnail_urls(&game.platform_id, &basename(rom_path), None, None) {
            let media = self
                .image_cache
                .import_remote(&game.id, MediaKind::Cover, &url)
                .await
                .unwrap_or(None);
            let Some(media) = media.filter(|m| !m.is_empty()) else {
                continue;
            };
            // A scraper may have set one while this download ran: the scraper's stays.
            if wants(self.library.get_game(&game.id).as_ref()) {
                self.library
                    .set_media(&game.id, MediaKind::Cover, Some(&media));
            }
            return Ok(true);
        }
        Ok(false)
    }

    async fn drain(&self) {
        loop {
            {
                let mut running = self.running.lock();
                if *running {
                    return;
                }
                *running = true;
            }
            self.loaded.get_or_init(|| self.tried.load()).await;
            let mut found = 0;
            let result: anyhow::Result<()> = async {
                loop {
                    let Some(id) = self.pending.lock().shift_remove_index(0) else {
                        break;
                    };
                    let game = self.library.get_game(&id);
                    if !wants(game.as_ref()) {
                        continue;
                    }
                    let Some(game) = game else { continue };
                    let last = self.tried.get().missing.get(&id).copied().unwrap_or(0);
                    if last != 0 && now_ms() - last < RETRY_MS {
                        continue;
                    }
                    if self.look_up(&game).await? {
                        found += 1;
                    } else {
                        self.tried
                            .set(|d| {
                                d.missing.insert(id.clone(), now_ms());
                            })
                            .await;
                    }
                }
                Ok(())
            }
            .await;
            if let Err(err) = result {
                warn!("box-art: libretro box art failed: {err:#}");
            }
            *self.running.lock() = false;
            if found > 0 {
                info!("box-art: libretro box art: {found} cover(s) added");
            }
            // PORT-NOTE: on one JavaScript thread nothing could be queued between the last look at `pending` and
            // `running = false`; with threads something can, and its own drain found this one still running.
            if self.pending.lock().is_empty() {
                return;
            }
        }
    }

    /// Look up the ROM games that have no cover yet (all of them, or only `ids`).
    pub fn queue(self: &Arc<Self>, ids: Option<&[String]>) {
        let games: Vec<Option<Game>> = match ids {
            Some(ids) => ids.iter().map(|id| self.library.get_game(id)).collect(),
            None => self
                .library
                .games()
                .into_iter()
                .filter(|g| g.source == SourceId::Rom)
                .map(Some)
                .collect(),
        };
        let any = {
            let mut pending = self.pending.lock();
            for game in games.iter().flatten() {
                if wants(Some(game)) {
                    pending.insert(game.id.clone());
                }
            }
            !pending.is_empty()
        };
        if any {
            let this = Arc::clone(self);
            tokio::spawn(async move { this.drain().await });
        }
    }

    /// Wait until nothing is queued and nothing is being looked up (for tests; no TypeScript counterpart).
    #[cfg(test)]
    pub(crate) async fn idle(&self) {
        loop {
            if self.pending.lock().is_empty() && !*self.running.lock() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_fake::{create_fake_native, FILES};
    use crate::backend::test_support::{rom_game, TestImageCache, TestLibrary};

    fn setup(
        games: Vec<Game>,
        has: &[&str],
    ) -> (
        Arc<BoxArt>,
        Arc<TestLibrary>,
        Arc<TestImageCache>,
        Arc<crate::backend::native_fake::FakeNative>,
    ) {
        let native = create_fake_native();
        let library = TestLibrary::new(games);
        let cache = TestImageCache::new(has);
        let art = create_box_art(CreateBoxArtOptions {
            native: native.clone(),
            library: library.clone(),
            image_cache: cache.clone(),
            dir: format!("{FILES}/userdata"),
        });
        (art, library, cache, native)
    }

    #[tokio::test]
    async fn a_rom_without_a_cover_gets_the_first_thumbnail_the_collection_has() {
        let game = rom_game(
            "rom:snes:1",
            "snes",
            "/storage/emulated/0/ROMs/snes/Chrono Trigger.sfc",
        );
        // The plain name is not in the collection, the USA one is.
        let (art, library, cache, _) = setup(vec![game], &["Chrono%20Trigger%20(USA).png"]);
        art.queue(None);
        art.idle().await;
        let urls = cache.asked();
        assert_eq!(urls.len(), 2);
        assert!(urls[0].ends_with("/Named_Boxarts/Chrono%20Trigger.png"));
        assert_eq!(
            library
                .get_game("rom:snes:1")
                .unwrap()
                .media
                .cover
                .as_deref(),
            Some("media://cache/rom:snes:1/cover.png")
        );
    }

    #[tokio::test]
    async fn a_miss_is_remembered_and_not_asked_again_for_a_month() {
        let game = rom_game(
            "rom:gba:1",
            "gba",
            "/storage/emulated/0/ROMs/gba/Unknown Game (USA).gba",
        );
        let (art, library, cache, native) = setup(vec![game], &[]);
        art.queue(None);
        art.idle().await;
        let asked = cache.asked().len();
        assert!(asked >= 2);
        assert_eq!(library.get_game("rom:gba:1").unwrap().media.cover, None);
        let text: String = call_as(
            &*native,
            "fs.readFile",
            vec![
                json!(format!("{FILES}/userdata/libretro-art.json")),
                json!("utf8"),
            ],
        )
        .await
        .unwrap();
        let saved: TriedFile = serde_json::from_str(&text).unwrap();
        assert!(saved.missing["rom:gba:1"] > 0);
        // Indented, like the other small store files.
        assert!(text.starts_with("{\n  \"missing\""));
        art.queue(Some(&["rom:gba:1".to_string()]));
        art.idle().await;
        assert_eq!(cache.asked().len(), asked);
    }

    #[tokio::test]
    async fn games_with_a_cover_other_sources_and_unknown_systems_are_left_alone() {
        let mut covered = rom_game("rom:snes:2", "snes", "/r/snes/A (USA).sfc");
        covered.media.cover = Some("media://cache/x".into());
        let mut custom = rom_game("rom:snes:3", "snes", "/r/snes/B (USA).sfc");
        custom.user.custom_media = Some(IndexMap::from([(
            MediaKind::Cover,
            "/pics/b.png".to_string(),
        )]));
        let mut app = rom_game("manual:x", "android", "");
        app.source = SourceId::Manual;
        // A system the collection does not have: looked at, nothing to ask, remembered as a miss.
        let odd = rom_game("rom:odd:1", "odd-system", "/r/odd/C.bin");
        let (art, library, cache, _) = setup(vec![covered, custom, app, odd], &["anything"]);
        art.queue(None);
        art.queue(Some(&["nope".to_string(), "manual:x".to_string()]));
        art.idle().await;
        assert!(cache.asked().is_empty());
        assert_eq!(library.get_game("rom:odd:1").unwrap().media.cover, None);
        assert!(art.tried.get().missing.contains_key("rom:odd:1"));
    }

    #[tokio::test]
    async fn a_cover_a_scraper_set_meanwhile_stays() {
        let game = rom_game("rom:snes:4", "snes", "/r/snes/D (USA).sfc");
        let (art, library, cache, _) = setup(vec![game], &["D%20(USA).png"]);
        cache.before_answer({
            let library = library.clone();
            move || {
                library.set_media(
                    "rom:snes:4",
                    MediaKind::Cover,
                    Some("media://cache/scraped.png"),
                );
            }
        });
        art.queue(None);
        art.idle().await;
        assert_eq!(
            library
                .get_game("rom:snes:4")
                .unwrap()
                .media
                .cover
                .as_deref(),
            Some("media://cache/scraped.png")
        );
    }
}
