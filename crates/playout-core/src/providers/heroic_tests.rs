// Port of src/main/providers/heroic.test.ts.

use std::path::{Path, PathBuf};

use playout_shared::types::{LaunchSpec, SourceId, TrackingSpec};
use serde_json::{json, Value};

use super::heroic::{
    find_heroic_dirs, heroic_launch_uri, parse_heroic_size, scan_heroic_epic, scan_heroic_gog,
    HeroicRunner,
};
use crate::host::testing::TempDir;

/// `beforeEach`: a home folder with Heroic's config folders in it.
struct Fixture {
    root: TempDir,
    heroic: PathBuf,
}

fn fixture() -> Fixture {
    let root = TempDir::new("heroic");
    let heroic = root.path().join(".config").join("heroic");
    std::fs::create_dir_all(
        heroic
            .join("legendaryConfig")
            .join("legendary")
            .join("metadata"),
    )
    .expect("a folder");
    std::fs::create_dir_all(heroic.join("gog_store")).expect("a folder");
    std::fs::create_dir_all(heroic.join("store_cache")).expect("a folder");
    Fixture { root, heroic }
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn write_json(path: impl AsRef<Path>, value: &Value) {
    std::fs::write(path, serde_json::to_string(value).expect("json")).expect("a file");
}

// describe('parseHeroicSize')

#[test]
fn reads_bytes_and_the_text_sizes_of_gogdl() {
    assert_eq!(parse_heroic_size(&json!(1234)), 1234);
    assert_eq!(
        parse_heroic_size(&json!("1.5 GiB")),
        (1.5_f64 * 1024.0 * 1024.0 * 1024.0).round() as i64
    );
    assert_eq!(parse_heroic_size(&json!("512 MiB")), 512 * 1024 * 1024);
    assert_eq!(parse_heroic_size(&json!("?")), 0);
    assert_eq!(parse_heroic_size(&Value::Null), 0);
}

/// Not in TS: the letters of a size match in either case, and only the letters JS matches (`/i` without `u`).
#[test]
fn reads_size_letters_in_either_case_and_no_lookalikes() {
    assert_eq!(parse_heroic_size(&json!(" 2,5 kib ")), 2560);
    assert_eq!(parse_heroic_size(&json!("3TB")), 3 * 1024_i64.pow(4));
    assert_eq!(parse_heroic_size(&json!("7")), 7);
    assert_eq!(parse_heroic_size(&json!("5 \u{212A}iB")), 0);
}

// describe('heroicLaunchUri')

#[test]
fn names_the_runner_and_encodes_the_app_name() {
    assert_eq!(
        heroic_launch_uri(HeroicRunner::Legendary, "Fortnite"),
        "heroic://launch?appName=Fortnite&runner=legendary"
    );
    assert_eq!(
        heroic_launch_uri(HeroicRunner::Gog, "a b"),
        "heroic://launch?appName=a%20b&runner=gog"
    );
}

// describe('findHeroicDirs')

#[tokio::test]
async fn finds_the_native_config_folder() {
    let fx = fixture();
    let saved = std::env::var_os("XDG_CONFIG_HOME");
    std::env::remove_var("XDG_CONFIG_HOME");
    let found = find_heroic_dirs(Some(fx.root.path())).await;
    let nobody = find_heroic_dirs(Some(&fx.root.path().join("nobody"))).await;
    if let Some(saved) = saved {
        std::env::set_var("XDG_CONFIG_HOME", saved);
    }
    assert_eq!(found, vec![fx.heroic.clone()]);
    assert_eq!(nobody, Vec::<PathBuf>::new());
}

// describe('scanHeroicEpic')

#[tokio::test]
async fn lists_installed_games_with_the_ids_the_artwork_sources_need_without_dlc_or_missing_folders(
) {
    let fx = fixture();
    let game = fx.root.path().join("Games").join("Fortnite");
    std::fs::create_dir_all(&game).expect("a folder");
    std::fs::write(game.join("Launcher.exe"), "").expect("a file");
    let legendary = fx.heroic.join("legendaryConfig").join("legendary");
    write_json(
        legendary.join("installed.json"),
        &json!({
            "Fortnite": {
                "app_name": "Fortnite",
                "title": "Fortnite",
                "install_path": text(&game),
                "executable": "Launcher.exe",
                "install_size": 5000,
                "is_dlc": false
            },
            "Dlc": { "app_name": "Dlc", "title": "A DLC", "install_path": text(&game), "is_dlc": true },
            "Gone": {
                "app_name": "Gone",
                "title": "Gone",
                "install_path": text(fx.root.path().join("nowhere"))
            }
        }),
    );
    write_json(
        legendary.join("metadata").join("Fortnite.json"),
        &json!({ "metadata": { "namespace": "fn", "id": "abc123" } }),
    );
    let games = scan_heroic_epic(&fx.heroic).await;
    assert_eq!(games.len(), 1);
    let found = &games[0];
    assert_eq!(found.source, SourceId::Epic);
    assert_eq!(found.external_id, "Fortnite");
    assert_eq!(found.platform_id, "epic");
    assert_eq!(found.title, "Fortnite");
    assert_eq!(found.install_dir, Some(text(&game)));
    assert_eq!(found.exe_path, Some(text(game.join("Launcher.exe"))));
    assert_eq!(
        found.launch,
        LaunchSpec::Uri {
            uri: "heroic://launch?appName=Fortnite&runner=legendary".to_string()
        }
    );
    assert_eq!(
        found.tracking,
        TrackingSpec::InstallDir {
            install_dir: text(&game)
        }
    );
    let extra = found.extra.as_ref().expect("extra");
    assert_eq!(extra.get("epicAppName"), Some(&json!("Fortnite")));
    assert_eq!(extra.get("epicNamespace"), Some(&json!("fn")));
    assert_eq!(extra.get("epicCatalogItemId"), Some(&json!("abc123")));
}

#[tokio::test]
async fn is_empty_without_an_installed_json() {
    let fx = fixture();
    assert_eq!(scan_heroic_epic(&fx.heroic).await, Vec::new());
}

/// Not in TS: `Object.entries` lists whole-number keys first, ascending, and an entry without an `app_name` is named
/// by its key.
#[tokio::test]
async fn lists_epic_games_in_the_order_js_lists_the_keys() {
    let fx = fixture();
    let game = text(fx.root.path());
    write_json(
        fx.heroic
            .join("legendaryConfig")
            .join("legendary")
            .join("installed.json"),
        &json!({
            "Zeta": { "install_path": game },
            "10": { "install_path": game },
            "Alpha": { "install_path": game },
            "9": { "install_path": game },
            "007": { "install_path": game }
        }),
    );
    let games = scan_heroic_epic(&fx.heroic).await;
    assert_eq!(
        games
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<Vec<_>>(),
        vec!["9", "10", "Zeta", "Alpha", "007"]
    );
}

// describe('scanHeroicGog')

#[tokio::test]
async fn takes_titles_from_the_library_cache_and_falls_back_to_the_folder_name() {
    let fx = fixture();
    let witcher = fx.root.path().join("Games").join("The Witcher 3");
    let other = fx.root.path().join("Games").join("Some Game");
    std::fs::create_dir_all(&witcher).expect("a folder");
    std::fs::create_dir_all(&other).expect("a folder");
    write_json(
        fx.heroic.join("gog_store").join("installed.json"),
        &json!({
            "installed": [
                { "appName": "1495134320", "install_path": text(&witcher), "install_size": "35.2 GiB" },
                { "appName": "42", "install_path": text(&other) },
                { "appName": "43", "install_path": text(&other), "is_dlc": true }
            ]
        }),
    );
    write_json(
        fx.heroic.join("store_cache").join("gog_library.json"),
        &json!({ "games": [{ "app_name": "1495134320", "title": "The Witcher 3: Wild Hunt" }] }),
    );
    let games = scan_heroic_gog(&fx.heroic).await;
    assert_eq!(
        games
            .iter()
            .map(|g| (g.external_id.as_str(), g.title.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("1495134320", "The Witcher 3: Wild Hunt"),
            ("42", "Some Game")
        ]
    );
    assert_eq!(
        games[0].launch,
        LaunchSpec::Uri {
            uri: "heroic://launch?appName=1495134320&runner=gog".to_string()
        }
    );
    assert_eq!(
        games[0]
            .extra
            .as_ref()
            .and_then(|extra| extra.get("gogProductId")),
        Some(&json!("1495134320"))
    );
}
