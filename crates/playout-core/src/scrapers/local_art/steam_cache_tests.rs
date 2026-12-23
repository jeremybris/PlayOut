// Port of src/main/scrapers/local-art/steam-cache.test.ts.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::future::FutureExt;
use playout_shared::types::{ArtKind, SourceId};
use serde_json::{json, Value};

use super::steam_cache::{
    create_steam_cache_source, parse_asset_cache, parse_binary_vdf, BinaryVdfObject,
    BinaryVdfValue, SteamCacheOptions, SteamCacheSource,
};
use super::test_support::{assert_path, assert_size, game, settings, temp_dir, write_tree};
use crate::logger::Logger;
use crate::scrapers::test_helpers::{binary_vdf_bytes, jpeg_bytes, png_bytes};
use crate::scrapers::types::{ArtCandidates, ArtIds, ArtSourceId, LocalArtSource};

fn hash(c: &str) -> String {
    c.repeat(40)
}

fn icon() -> String {
    format!("{}.jpg", hash("c"))
}

/// A `BinaryVdfObject` written as JSON (strings, whole numbers and nested objects).
fn vdf(value: Value) -> BinaryVdfObject {
    let Value::Object(map) = value else {
        panic!("an object")
    };
    map.into_iter()
        .map(|(key, value)| {
            let value = match value {
                Value::String(text) => BinaryVdfValue::String(text),
                Value::Number(n) => BinaryVdfValue::Number(n.as_f64().expect("a number")),
                nested => BinaryVdfValue::Object(vdf(nested)),
            };
            (key, value)
        })
        .collect()
}

struct Steam {
    root: tempfile::TempDir,
    cache: PathBuf,
}

fn steam() -> Steam {
    let root = temp_dir("playout-steam-");
    let cache = root.path().join("appcache").join("librarycache");
    write_tree(root.path(), [("steam.exe", "x")]);
    Steam { root, cache }
}

impl Steam {
    /// Old flat layout (620), new hashed layout (1091500), header-only app (999), Steam's drawn stand-in cover (444:
    /// PNG data under the JPEG name, for a game with no portrait art on Steam's servers), unindexed (7777).
    fn fixture(&self, with_index: bool) {
        let (a, b, d, icon) = (hash("a"), hash("b"), hash("d"), icon());
        write_tree(
            &self.cache,
            [
                ("620/library_600x900.jpg".to_string(), jpeg_bytes(300, 450)),
                ("620/library_hero.jpg".to_string(), jpeg_bytes(1920, 620)),
                ("620/library_hero_blur.jpg".to_string(), jpeg_bytes(192, 62)),
                ("620/logo.png".to_string(), png_bytes(640, 360, Some(true))),
                ("620/header.jpg".to_string(), jpeg_bytes(460, 215)),
                (format!("620/{icon}"), jpeg_bytes(32, 32)),
                (
                    format!("1091500/{a}/library_600x900.jpg"),
                    jpeg_bytes(600, 900),
                ),
                (
                    format!("1091500/{a}/library_hero.jpg"),
                    jpeg_bytes(1920, 1080),
                ),
                (
                    format!("1091500/{b}/library_header.jpg"),
                    jpeg_bytes(460, 215),
                ),
                (format!("1091500/{d}.jpg"), jpeg_bytes(1000, 1000)),
                ("999/header.jpg".to_string(), jpeg_bytes(460, 215)),
                (
                    "444/library_600x900.jpg".to_string(),
                    png_bytes(600, 900, None),
                ),
                ("7777/library_capsule.jpg".to_string(), jpeg_bytes(300, 450)),
                (
                    "7777/logo.png".to_string(),
                    png_bytes(640, 360, Some(false)),
                ),
            ],
        );
        if !with_index {
            return;
        }
        self.write_index(json!({
            "": {
                "cache_version": 2,
                "0": {
                    "620": {
                        "0f": "library_600x900.jpg",
                        "1f": "library_hero.jpg",
                        "2f": "logo.png",
                        "3f": "header.jpg",
                        "4f": icon,
                        "5f": "library_hero_blur.jpg",
                        "ma": 8
                    },
                    "1091500": {
                        "0f": format!("{a}/library_600x900.jpg"),
                        "1f": format!("{a}/library_hero.jpg"),
                        "3f": format!("{b}/library_header.jpg"),
                        "7f": format!("{d}.jpg")
                    },
                    "999": { "3f": "header.jpg" },
                    "444": { "0f": "gone/library_600x900.jpg" },
                    "555": { "0f": "library_600x900.jpg" }
                }
            }
        }));
    }

    fn write_index(&self, index: Value) {
        std::fs::write(
            self.cache.join("assetcache.vdf"),
            binary_vdf_bytes(&vdf(index)),
        )
        .unwrap();
    }

    fn source(&self) -> SteamCacheSource {
        source_at(Some(self.root.path().to_string_lossy().into_owned()))
    }
}

fn source_at(root: Option<String>) -> SteamCacheSource {
    create_steam_cache_source(Some(SteamCacheOptions {
        steam_root: Some(Arc::new(move || {
            let root = root.clone();
            async move { root }.boxed()
        })),
        log: Some(Logger::silent()),
    }))
}

async fn lookup(s: &SteamCacheSource, app_id: i64, kinds: &[ArtKind]) -> ArtCandidates {
    let ids = ArtIds {
        steam_app_id: Some(app_id),
        ..Default::default()
    };
    s.lookup(&game(SourceId::Steam, &app_id.to_string()), &ids, kinds)
        .await
        .unwrap()
}

/// `fs.utimes` of a folder.
fn set_mtime(dir: &Path, time: SystemTime) {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // A folder's handle needs FILE_FLAG_BACKUP_SEMANTICS; FILE_WRITE_ATTRIBUTES is all the dates take.
        options.access_mode(0x0100).custom_flags(0x0200_0000);
    }
    #[cfg(not(windows))]
    options.read(true);
    options.open(dir).unwrap().set_modified(time).unwrap();
}

#[test]
fn round_trips_nested_objects_strings_and_int32_values() {
    let object = vdf(json!({ "": { "a": "x", "n": 7, "o": { "k": "v" } } }));
    assert_eq!(
        parse_binary_vdf(&binary_vdf_bytes(&object)).unwrap(),
        object
    );
}

#[test]
fn maps_the_asset_cache_indices_to_kinds_and_skips_svg_unknown_indices() {
    let bytes = binary_vdf_bytes(&vdf(json!({
        "": {
            "0": {
                "10": { "0f": "library_600x900.jpg", "6f": "x/markers.svg", "7f": "sq.jpg" },
                "20": { "3f": "header.jpg" },
                "meta": "ignored"
            }
        }
    })));
    let index = parse_asset_cache(&bytes).unwrap();
    assert_eq!(index[&10].len(), 1);
    assert_eq!(index[&10][&ArtKind::Cover], "library_600x900.jpg");
    assert!(!index.contains_key(&20));
}

// Not in the TS file: there the endless nesting ended in a RangeError, which the source caught.
#[tokio::test]
async fn walks_folders_when_assetcache_vdf_is_full_of_zeros() {
    let zeros = vec![0u8; 1 << 20];
    assert!(parse_asset_cache(&zeros).is_err());
    let t = steam();
    t.fixture(false);
    std::fs::write(t.cache.join("assetcache.vdf"), &zeros).unwrap();
    let found = lookup(&t.source(), 620, &[ArtKind::Cover]).await;
    assert_size!(found, ArtKind::Cover, 300, 450);
}

#[tokio::test]
async fn is_unavailable_without_a_steam_install() {
    let s = source_at(None);
    assert!(!s.is_available(&settings()).await.unwrap());
    assert!(lookup(&s, 620, &[ArtKind::Cover]).await.is_empty());
}

#[tokio::test]
async fn finds_flat_layout_art_through_the_index_and_sniffs_the_real_size() {
    let t = steam();
    t.fixture(true);
    let found = lookup(
        &t.source(),
        620,
        &[ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon],
    )
    .await;
    let app = t.cache.join("620");
    assert!(found[&ArtKind::Cover][0].source == ArtSourceId::SteamCache);
    assert_path!(found, ArtKind::Cover, app.join("library_600x900.jpg"));
    assert_size!(found, ArtKind::Cover, 300, 450);
    assert_size!(found, ArtKind::Hero, 1920, 620);
    assert_path!(found, ArtKind::Logo, app.join("logo.png"));
    assert_path!(found, ArtKind::Icon, app.join(icon()));
    assert_size!(found, ArtKind::Icon, 32);
}

#[tokio::test]
async fn finds_hashed_layout_art_accepts_a_16_9_hero_as_fallback_and_never_the_7f_square() {
    let t = steam();
    t.fixture(true);
    let found = lookup(
        &t.source(),
        1091500,
        &[ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon],
    )
    .await;
    assert_path!(
        found,
        ArtKind::Cover,
        t.cache
            .join("1091500")
            .join(hash("a"))
            .join("library_600x900.jpg")
    );
    assert_size!(found, ArtKind::Cover, 600, 900);
    assert_size!(found, ArtKind::Hero, 1920, 1080);
    assert!(!found.contains_key(&ArtKind::Logo));
    assert!(!found.contains_key(&ArtKind::Icon));
}

#[tokio::test]
async fn never_takes_steams_drawn_stand_in_png_under_the_jpeg_name_as_a_cover() {
    let t = steam();
    write_tree(
        &t.cache,
        [
            (
                "21090/library_600x900.jpg",
                png_bytes(600, 900, Some(false)),
            ),
            ("21090/library_hero.jpg", jpeg_bytes(1920, 620)),
            ("21090/header.jpg", jpeg_bytes(460, 215)),
        ],
    );
    let found = lookup(&t.source(), 21090, &[ArtKind::Cover, ArtKind::Hero]).await;
    assert!(!found.contains_key(&ArtKind::Cover));
    // The rest of its art is Steam's own and still used.
    assert_size!(found, ArtKind::Hero, 1920, 620);
}

#[tokio::test]
async fn answers_nothing_for_a_header_only_app_no_walk_no_header_as_cover() {
    let t = steam();
    t.fixture(true);
    assert!(lookup(&t.source(), 999, &[ArtKind::Cover]).await.is_empty());
}

#[tokio::test]
async fn walks_the_folder_when_the_indexed_file_is_gone_and_when_the_app_is_not_indexed() {
    let t = steam();
    t.fixture(true);
    let s = t.source();
    // 444's indexed file is gone and the walk finds only Steam's drawn stand-in: no cover (the lane goes on).
    assert!(lookup(&s, 444, &[ArtKind::Cover]).await.is_empty());
    let capsule = lookup(&s, 7777, &[ArtKind::Cover, ArtKind::Logo]).await;
    let app = t.cache.join("7777");
    assert_path!(capsule, ArtKind::Cover, app.join("library_capsule.jpg"));
    assert_path!(capsule, ArtKind::Logo, app.join("logo.png"));
    assert!(lookup(&s, 555, &[ArtKind::Cover]).await.is_empty());
}

#[tokio::test]
async fn works_without_assetcache_vdf_by_walking_folders_newest_hash_folder_first() {
    let t = steam();
    t.fixture(false);
    let s = t.source();
    assert!(s.is_available(&settings()).await.unwrap());
    let old = lookup(&s, 620, &[ArtKind::Cover, ArtKind::Icon]).await;
    assert_size!(old, ArtKind::Cover, 300, 450);
    assert_size!(old, ArtKind::Icon, 32);
    let hashed = lookup(&s, 1091500, &[ArtKind::Cover]).await;
    assert_path!(
        hashed,
        ArtKind::Cover,
        t.cache
            .join("1091500")
            .join(hash("a"))
            .join("library_600x900.jpg")
    );
}

#[tokio::test]
async fn takes_the_newest_hash_folder_first_when_several_hold_a_cover() {
    let t = steam();
    let old = t.cache.join("2000").join(hash("a"));
    let fresh = t.cache.join("2000").join(hash("b"));
    write_tree(&old, [("library_600x900.jpg", jpeg_bytes(300, 450))]);
    write_tree(&fresh, [("library_600x900.jpg", jpeg_bytes(600, 900))]);
    let now = SystemTime::now();
    let yesterday = now - Duration::from_secs(86_400);
    set_mtime(&old, yesterday);
    set_mtime(&fresh, now);
    let s = t.source();
    let found = lookup(&s, 2000, &[ArtKind::Cover]).await;
    assert_path!(found, ArtKind::Cover, fresh.join("library_600x900.jpg"));
    assert_size!(found, ArtKind::Cover, 600);
    // Swap the dates: the other folder wins.
    set_mtime(&old, now);
    set_mtime(&fresh, yesterday);
    s.reset();
    let swapped = lookup(&s, 2000, &[ArtKind::Cover]).await;
    assert_path!(swapped, ArtKind::Cover, old.join("library_600x900.jpg"));
    assert_size!(swapped, ArtKind::Cover, 300);
}

#[tokio::test]
async fn uses_an_indexed_top_level_capsule_and_never_a_newer_hashed_header_as_the_cover() {
    // The dominant real layout: assetcache.vdf names a top-level 300x450 file, the hash folders hold newer
    // header / hero assets that are not covers.
    let t = steam();
    let a = hash("a");
    write_tree(
        &t.cache,
        [
            ("3000/library_capsule.jpg".to_string(), jpeg_bytes(300, 450)),
            (format!("3000/{a}/library_header.jpg"), jpeg_bytes(460, 215)),
            (format!("3000/{a}/library_hero.jpg"), jpeg_bytes(1920, 620)),
        ],
    );
    t.write_index(json!({
        "": {
            "0": { "3000": { "0f": "library_capsule.jpg", "3f": format!("{a}/library_header.jpg") } }
        }
    }));
    let found = lookup(&t.source(), 3000, &[ArtKind::Cover, ArtKind::Hero]).await;
    assert_path!(
        found,
        ArtKind::Cover,
        t.cache.join("3000").join("library_capsule.jpg")
    );
    assert_size!(found, ArtKind::Cover, 300, 450);
    // No `1f` entry: the index is Steam's own view, so the hero in the hash folder is not walked for.
    assert!(!found.contains_key(&ArtKind::Hero));
}

#[tokio::test]
async fn lists_cached_appids_and_forgets_its_index_on_reset() {
    let t = steam();
    t.fixture(true);
    let s = t.source();
    assert_eq!(
        s.cached_app_ids(&settings()).await,
        [444, 555, 620, 999, 7777, 1091500]
    );
    write_tree(
        &t.cache,
        [("8888/library_600x900.jpg", jpeg_bytes(300, 450))],
    );
    assert!(lookup(&s, 8888, &[ArtKind::Cover]).await.is_empty());
    s.reset();
    assert_eq!(
        lookup(&s, 8888, &[ArtKind::Cover]).await[&ArtKind::Cover].len(),
        1
    );
}

#[tokio::test]
async fn ignores_games_without_a_steam_appid() {
    let t = steam();
    t.fixture(true);
    let ids = ArtIds {
        gog_product_id: Some("1".into()),
        ..Default::default()
    };
    assert!(t
        .source()
        .lookup(&game(SourceId::Gog, "1"), &ids, &[ArtKind::Cover])
        .await
        .unwrap()
        .is_empty());
}
