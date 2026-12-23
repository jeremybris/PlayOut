//! Port of `src/main/providers/epic.test.ts`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;

use playout_shared::defaults::default_settings;
use playout_shared::types::{ClientInfo, LaunchSpec, ScannedGame, SourceId, TrackingSpec};

use crate::logger::{create_logger, Logger};
use crate::util::fs::{is_directory, is_file};

use super::epic::{
    create_epic_provider, epic_launch_uri, epic_provider, epic_skip_reason, parse_epic_manifest,
    scan_legacy_manifests, scan_v2_installations, EpicManifest, EpicPaths, EpicProviderOptions,
};
use super::types::{GameProvider, ScanContext};

// --- testLog(): a logger whose warnings and errors are kept ------------------------------------------------------

/// The text of one log event.
#[derive(Default)]
struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

/// Keeps the warnings and errors logged on this thread (the test's runtime runs on it alone).
struct Warnings(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() > tracing::Level::WARN {
            return;
        }
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        self.0.lock().push(visitor.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

struct TestLog {
    log: Logger,
    warnings: Arc<Mutex<Vec<String>>>,
    _capture: tracing::subscriber::DefaultGuard,
}

impl TestLog {
    fn warned(&self, test: impl Fn(&str) -> bool) -> bool {
        self.warnings.lock().iter().any(|w| test(w))
    }
}

fn test_log() -> TestLog {
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let log = create_logger("epic-test");
    let capture = tracing::subscriber::set_default(Warnings(warnings.clone()));
    TestLog {
        log,
        warnings,
        _capture: capture,
    }
}

fn scan_context(log: Logger) -> (ScanContext, Arc<Mutex<Vec<usize>>>) {
    let found: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = found.clone();
    let ctx = ScanContext {
        settings: default_settings(),
        log,
        resources_dir: PathBuf::new(),
        progress: Arc::new(move |count: usize, _message: Option<&str>| seen.lock().push(count)),
    };
    (ctx, found)
}

// --- the fixture (beforeEach / afterEach) ------------------------------------------------------------------------

struct Fixture {
    tmp: TempDir,
    paths: EpicPaths,
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-epic-")
            .tempdir()
            .expect("a temp folder");
        let root = tmp.path().to_path_buf();
        let paths = EpicPaths {
            manifests_dir: root.join("Manifests"),
            launcher_installed_path: root.join("LauncherInstalled.dat"),
            v2_exe: root.join("v2").join("EpicGamesLauncher.exe"),
            v2_installations_path: root.join("v2").join("installations.jsonl"),
            v2_catalog_cache_path: root.join("v2").join("catalog-cache.json"),
        };
        std::fs::create_dir_all(&paths.manifests_dir).expect("folder made");
        std::fs::create_dir_all(root.join("v2")).expect("folder made");
        Fixture { tmp, paths }
    }

    fn root(&self) -> &Path {
        self.tmp.path()
    }

    fn make_install_dir(&self, name: &str, exe: Option<&Path>) -> String {
        let dir = self.root().join("Games").join(name);
        std::fs::create_dir_all(&dir).expect("folder made");
        if let Some(exe) = exe {
            let file = dir.join(exe);
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("folder made");
            std::fs::write(file, "MZ").expect("file written");
        }
        s(&dir)
    }

    fn write_item(&self, name: &str, data: Value) {
        let body = serde_json::to_string_pretty(&data).expect("json");
        self.write_item_text(name, &body);
    }

    fn write_item_text(&self, name: &str, body: &str) {
        std::fs::write(self.paths.manifests_dir.join(name), body).expect("file written");
    }

    fn write_install_list(&self, entries: &[(&str, &str)]) {
        let list: Vec<Value> = entries
            .iter()
            .map(|(app_name, location)| json!({ "AppName": app_name, "InstallLocation": location }))
            .collect();
        std::fs::write(
            &self.paths.launcher_installed_path,
            json!({ "InstallationList": list }).to_string(),
        )
        .expect("file written");
    }

    fn v2_install(&self, name: &str, installation_id: &str, with_manifest: bool) -> String {
        let dir = self.make_install_dir(name, None);
        if with_manifest {
            let store = Path::new(&dir).join(".egstore");
            std::fs::create_dir_all(&store).expect("folder made");
            std::fs::write(
                store.join(format!("{installation_id}.manifest")),
                "manifest",
            )
            .expect("file written");
        }
        dir
    }
}

fn manifest(fields: Value) -> Value {
    let mut full = json!({
        "FormatVersion": 0,
        "bIsIncompleteInstall": false,
        "AppCategories": ["public", "games", "applications"]
    });
    if let (Some(full), Some(fields)) = (full.as_object_mut(), fields.as_object()) {
        for (key, value) in fields {
            full.insert(key.clone(), value.clone());
        }
    }
    full
}

/// `jsonl(lines)`: the version line, then one line per entry (a string as it is, anything else as JSON).
fn jsonl(lines: &[Value]) -> String {
    let mut body = vec![json!({ "version": 1 }).to_string()];
    for line in lines {
        body.push(match line {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        });
    }
    body.join("\n") + "\n"
}

fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn extra(pairs: Value) -> Option<IndexMap<String, Value>> {
    serde_json::from_value(pairs).ok()
}

fn sorted_ids(games: &[ScannedGame]) -> Vec<&str> {
    let mut ids: Vec<&str> = games.iter().map(|g| g.external_id.as_str()).collect();
    ids.sort();
    ids
}

fn uri(uri: &str) -> LaunchSpec {
    LaunchSpec::Uri {
        uri: uri.to_string(),
    }
}

fn install_dir_tracking(dir: &str) -> TrackingSpec {
    TrackingSpec::InstallDir {
        install_dir: dir.to_string(),
    }
}

// --- epicSkipReason -----------------------------------------------------------------------------------------------

fn base() -> EpicManifest {
    EpicManifest {
        app_name: "Min".into(),
        app_categories: list(&["public", "games", "applications"]),
        compatible_apps: vec![],
        b_is_incomplete_install: false,
        ..Default::default()
    }
}

#[test]
fn keeps_games_and_launchable_add_ons() {
    assert_eq!(epic_skip_reason(&base()), None);
    assert_eq!(
        epic_skip_reason(&EpicManifest {
            app_categories: list(&["addons", "addons/launchable", "games"]),
            ..base()
        }),
        None
    );
    assert_eq!(
        epic_skip_reason(&EpicManifest {
            app_categories: vec![],
            ..base()
        }),
        None
    );
    assert_eq!(
        epic_skip_reason(&EpicManifest {
            main_game_app_name: Some("Min".into()),
            ..base()
        }),
        None
    );
}

#[test]
fn skips_dlc_unreal_engine_plugins_and_builds_and_incomplete_installs() {
    let categories = |items: &[&str]| EpicManifest {
        app_categories: list(items),
        ..base()
    };
    assert_eq!(
        epic_skip_reason(&categories(&["addons", "public"])),
        Some("add-on / DLC")
    );
    assert_eq!(
        epic_skip_reason(&categories(&["Addons"])),
        Some("add-on / DLC")
    );
    assert_eq!(
        epic_skip_reason(&categories(&["plugins", "plugins/engine"])),
        Some("Unreal Engine plugin")
    );
    assert_eq!(
        epic_skip_reason(&categories(&["plugins/engine"])),
        Some("Unreal Engine plugin")
    );
    assert_eq!(
        epic_skip_reason(&EpicManifest {
            compatible_apps: list(&["UE_5.3"]),
            ..base()
        }),
        Some("Unreal Engine plugin")
    );
    assert_eq!(
        epic_skip_reason(&EpicManifest {
            technical_type: Some("plugins/engine".into()),
            ..base()
        }),
        Some("Unreal Engine plugin")
    );
    assert_eq!(
        epic_skip_reason(&categories(&["engines", "public"])),
        Some("Unreal Engine build")
    );
    assert_eq!(
        epic_skip_reason(&EpicManifest {
            b_is_incomplete_install: true,
            ..base()
        }),
        Some("incomplete install")
    );
}

// --- epicLaunchUri ------------------------------------------------------------------------------------------------

#[test]
fn joins_namespace_catalog_item_and_app_name_with_literal_3a() {
    assert_eq!(
        epic_launch_uri("Min", Some("min"), Some("abc123")),
        "com.epicgames.launcher://apps/min%3Aabc123%3AMin?action=launch&silent=true"
    );
}

#[test]
fn falls_back_to_the_app_name_alone_and_encodes_unsafe_characters() {
    assert_eq!(
        epic_launch_uri("My App", None, None),
        "com.epicgames.launcher://apps/My%20App?action=launch&silent=true"
    );
    assert_eq!(
        epic_launch_uri("App", Some("ns"), None),
        "com.epicgames.launcher://apps/App?action=launch&silent=true"
    );
    assert_eq!(
        epic_launch_uri("A&B", Some("n s"), Some("i/d")),
        "com.epicgames.launcher://apps/n%20s%3Ai%2Fd%3AA%26B?action=launch&silent=true"
    );
}

// --- parseEpicManifest --------------------------------------------------------------------------------------------

#[test]
fn requires_an_object_with_an_app_name_and_normalises_the_fields() {
    assert_eq!(parse_epic_manifest(&Value::Null), None);
    assert_eq!(parse_epic_manifest(&json!([])), None);
    assert_eq!(parse_epic_manifest(&json!("text")), None);
    assert_eq!(parse_epic_manifest(&json!({ "DisplayName": "x" })), None);
    assert_eq!(parse_epic_manifest(&json!({ "AppName": "  " })), None);
    assert_eq!(
        parse_epic_manifest(&json!({
            "AppName": " Min ",
            "DisplayName": "",
            "AppCategories": ["games", 5],
            "CompatibleApps": "nope",
            "bIsIncompleteInstall": "true"
        })),
        Some(EpicManifest {
            app_name: "Min".into(),
            app_categories: list(&["games"]),
            compatible_apps: vec![],
            b_is_incomplete_install: false,
            ..Default::default()
        })
    );
}

// --- scanLegacyManifests ------------------------------------------------------------------------------------------

#[tokio::test]
async fn maps_installed_games_and_skips_dlc_plugins_incomplete_and_missing_installs() {
    let fx = Fixture::new();
    let hades_dir = fx.make_install_dir("Hades", Some(&Path::new("x64").join("Hades.exe")));
    let addon_dir = fx.make_install_dir("StandaloneExpansion", None);
    let listed_dir = fx.make_install_dir("ListedOnly", None);
    let games_root = fx.root().join("Games");
    fx.write_item(
        "hades.item",
        manifest(json!({
            "AppName": "Min",
            "DisplayName": "Hades",
            "InstallLocation": format!("{hades_dir}\\"),
            "LaunchExecutable": "x64/Hades.exe",
            "CatalogNamespace": "min",
            "CatalogItemId": "abc123",
            "MainGameAppName": "Min",
            "bIsApplication": true,
            "InstallSize": 12345
        })),
    );
    fx.write_item(
        "dlc.item",
        manifest(json!({
            "AppName": "MinDlc",
            "DisplayName": "Hades DLC",
            "InstallLocation": hades_dir,
            "AppCategories": ["addons", "public"],
            "MainGameAppName": "Min"
        })),
    );
    fx.write_item(
        "addon.item",
        manifest(json!({
            "AppName": "Expansion",
            "DisplayName": "Standalone Expansion",
            "InstallLocation": addon_dir,
            "AppCategories": ["addons", "addons/launchable", "public"],
            "CatalogNamespace": "exp",
            "CatalogItemId": "exp1"
        })),
    );
    fx.write_item(
        "plugin.item",
        manifest(json!({
            "AppName": "FancyPlugin",
            "DisplayName": "Fancy Plugin",
            "InstallLocation": hades_dir,
            "AppCategories": ["plugins", "plugins/engine"]
        })),
    );
    fx.write_item(
        "plugin2.item",
        manifest(json!({
            "AppName": "CompatPlugin",
            "InstallLocation": hades_dir,
            "CompatibleApps": ["UE_5.3"]
        })),
    );
    fx.write_item(
        "incomplete.item",
        manifest(json!({
            "AppName": "HalfDone",
            "DisplayName": "Half Done",
            "InstallLocation": hades_dir,
            "bIsIncompleteInstall": true
        })),
    );
    fx.write_item(
        "gone.item",
        manifest(json!({
            "AppName": "Gone",
            "DisplayName": "Uninstalled Game",
            "InstallLocation": s(&games_root.join("Nope")),
            "CatalogNamespace": "g",
            "CatalogItemId": "g1"
        })),
    );
    fx.write_item(
        "listed.item",
        manifest(json!({
            "AppName": "Listed",
            "DisplayName": "Listed Only",
            "CatalogNamespace": "l",
            "CatalogItemId": "l1"
        })),
    );
    fx.write_item_text("broken.item", "{ not json");
    fx.write_item_text("empty.item", "");
    fx.write_item(
        "noapp.item",
        manifest(json!({ "DisplayName": "No AppName" })),
    );
    std::fs::write(fx.paths.manifests_dir.join("notes.txt"), "ignored").expect("file written");
    fx.write_install_list(&[
        ("listed", &listed_dir),
        ("Gone", &s(&games_root.join("AlsoNope"))),
    ]);

    let log = test_log();
    let games = scan_legacy_manifests(&fx.paths, &log.log).await;
    assert_eq!(sorted_ids(&games), vec!["Expansion", "Listed", "Min"]);
    assert_eq!(
        games.iter().find(|g| g.external_id == "Min"),
        Some(&ScannedGame {
            source: SourceId::Epic,
            external_id: "Min".into(),
            platform_id: "epic".into(),
            title: "Hades".into(),
            install_dir: Some(hades_dir.clone()),
            exe_path: Some(s(&Path::new(&hades_dir).join("x64").join("Hades.exe"))),
            rom_path: None,
            launch: uri(
                "com.epicgames.launcher://apps/min%3Aabc123%3AMin?action=launch&silent=true"
            ),
            tracking: install_dir_tracking(&hades_dir),
            launch_options: None,
            launch_name: None,
            store_playtime_minutes: None,
            last_played: None,
            local_media: None,
            metadata: None,
            extra: extra(json!({
                "epicAppName": "Min",
                "epicNamespace": "min",
                "epicCatalogItemId": "abc123",
                "epicInstallSize": 12345
            })),
        })
    );
    let listed = games
        .iter()
        .find(|g| g.external_id == "Listed")
        .expect("the listed game");
    assert_eq!(listed.install_dir.as_deref(), Some(listed_dir.as_str()));
    assert_eq!(listed.exe_path, None);
    assert_eq!(listed.tracking, install_dir_tracking(&listed_dir));
    for file in ["broken.item", "empty.item", "noapp.item"] {
        assert!(log.warned(|w| w.contains(file)), "a warning names {file}");
    }
    assert!(log.warned(|w| w.contains("Gone") && w.contains("missing")));
}

#[tokio::test]
async fn prefers_the_manifest_at_the_location_launcher_installed_dat_records_for_duplicate_app_names(
) {
    let fx = Fixture::new();
    let old_dir = fx.make_install_dir("Old", None);
    let new_dir = fx.make_install_dir("New", None);
    fx.write_item(
        "a.item",
        manifest(json!({
            "AppName": "Dup",
            "DisplayName": "Old copy",
            "InstallLocation": old_dir,
            "CatalogNamespace": "d",
            "CatalogItemId": "d1"
        })),
    );
    fx.write_item(
        "b.item",
        manifest(json!({
            "AppName": "dup",
            "DisplayName": "New copy",
            "InstallLocation": new_dir,
            "CatalogNamespace": "d",
            "CatalogItemId": "d1"
        })),
    );
    fx.write_install_list(&[("Dup", &new_dir)]);
    let games = scan_legacy_manifests(&fx.paths, &test_log().log).await;
    assert_eq!(games.len(), 1);
    assert_eq!(games[0].title, "New copy");
    assert_eq!(games[0].install_dir.as_deref(), Some(new_dir.as_str()));
    assert_eq!(games[0].external_id, "dup");
}

#[tokio::test]
async fn keeps_the_first_manifest_when_no_duplicate_matches_the_install_list() {
    let fx = Fixture::new();
    let old_dir = fx.make_install_dir("Old", None);
    let new_dir = fx.make_install_dir("New", None);
    fx.write_item(
        "a.item",
        manifest(json!({ "AppName": "Dup", "DisplayName": "First", "InstallLocation": old_dir })),
    );
    fx.write_item(
        "b.item",
        manifest(json!({ "AppName": "Dup", "DisplayName": "Second", "InstallLocation": new_dir })),
    );
    let games = scan_legacy_manifests(&fx.paths, &test_log().log).await;
    assert_eq!(
        games.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(),
        vec!["First"]
    );
}

#[tokio::test]
async fn falls_back_to_the_folder_name_and_app_name_uri_without_display_name_and_catalog_ids() {
    let fx = Fixture::new();
    let dir = fx.make_install_dir("Mystery Game", None);
    fx.write_item(
        "m.item",
        manifest(json!({ "AppName": "Mystery", "InstallLocation": dir })),
    );
    let log = test_log();
    let games = scan_legacy_manifests(&fx.paths, &log.log).await;
    assert_eq!(games.len(), 1);
    assert_eq!(games[0].title, "Mystery Game");
    assert_eq!(
        games[0].launch,
        uri("com.epicgames.launcher://apps/Mystery?action=launch&silent=true")
    );
    // No InstallSize in the manifest: 0 (unknown) is written so a stale size from an older scan is replaced.
    assert_eq!(
        games[0].extra,
        extra(json!({ "epicAppName": "Mystery", "epicInstallSize": 0 }))
    );
    assert!(log.warned(|w| w.contains("CatalogNamespace")));
}

#[tokio::test]
async fn returns_nothing_when_the_manifests_folder_is_missing() {
    let fx = Fixture::new();
    let paths = EpicPaths {
        manifests_dir: fx.root().join("missing"),
        ..fx.paths.clone()
    };
    let games = scan_legacy_manifests(&paths, &test_log().log).await;
    assert_eq!(games, Vec::new());
}

// --- scanV2Installations ------------------------------------------------------------------------------------------

#[tokio::test]
async fn takes_the_first_complete_installation_per_artifact_that_still_exists_named_from_the_catalog(
) {
    let fx = Fixture::new();
    let fn_dir = fx.v2_install("Fortnite", "inst-2", true);
    let gone_dir = s(&fx.root().join("Games").join("Gone"));
    let no_manifest_dir = fx.v2_install("NoManifest", "inst-4", false);
    let unknown_dir = fx.v2_install("Unknown Title", "inst-5", true);
    std::fs::write(
        &fx.paths.v2_installations_path,
        jsonl(&[
            json!({
                "installationId": "inst-1",
                "complete": true,
                "dir": gone_dir,
                "itemId": "item-fn",
                "artifactId": "Fortnite"
            }),
            json!({
                "installationId": "inst-2",
                "complete": true,
                "dir": format!("{fn_dir}\\"),
                "itemId": "item-fn",
                "artifactId": "Fortnite"
            }),
            json!({
                "installationId": "inst-3",
                "complete": true,
                "dir": fn_dir,
                "itemId": "item-fn",
                "artifactId": "Fortnite"
            }),
            json!({
                "installationId": "inst-4",
                "complete": true,
                "dir": no_manifest_dir,
                "itemId": "item-x",
                "artifactId": "NoManifest"
            }),
            json!({
                "installationId": "inst-5",
                "complete": true,
                "dir": unknown_dir,
                "itemId": "item-unknown",
                "artifactId": "Mystery"
            }),
            json!({
                "installationId": "inst-6",
                "complete": false,
                "dir": fn_dir,
                "itemId": "item-y",
                "artifactId": "Incomplete"
            }),
            json!({ "complete": true, "dir": fn_dir }),
            json!("not json"),
        ]),
    )
    .expect("file written");
    std::fs::write(
        &fx.paths.v2_catalog_cache_path,
        json!({
            "items": {
                "k1": {
                    "item": {
                        "id": "item-fn",
                        "title": "Fortnite",
                        "namespace": "fn",
                        "releaseInfo": [{ "appId": "Fortnite" }]
                    }
                },
                "k2": { "item": { "id": "item-y", "title": "Other" } },
                "k3": { "nothing": true }
            }
        })
        .to_string(),
    )
    .expect("file written");
    let log = test_log();
    let games = scan_v2_installations(&fx.paths, &log.log).await;
    assert_eq!(sorted_ids(&games), vec!["Fortnite", "Mystery"]);
    assert_eq!(
        games.iter().find(|g| g.external_id == "Fortnite"),
        Some(&ScannedGame {
            source: SourceId::Epic,
            external_id: "Fortnite".into(),
            platform_id: "epic".into(),
            title: "Fortnite".into(),
            install_dir: Some(fn_dir.clone()),
            exe_path: None,
            rom_path: None,
            launch: uri(
                "com.epicgames.launcher://apps/fn%3Aitem-fn%3AFortnite?action=launch&silent=true"
            ),
            tracking: install_dir_tracking(&fn_dir),
            launch_options: None,
            launch_name: None,
            store_playtime_minutes: None,
            last_played: None,
            local_media: None,
            metadata: None,
            // The V2 install list records no size: always 0 (install-size.ts walks the folder instead).
            extra: extra(json!({
                "epicAppName": "Fortnite",
                "epicNamespace": "fn",
                "epicCatalogItemId": "item-fn",
                "epicInstallSize": 0
            })),
        })
    );
    let mystery = games
        .iter()
        .find(|g| g.external_id == "Mystery")
        .expect("the uncatalogued game");
    assert_eq!(mystery.title, "Unknown Title");
    assert_eq!(
        mystery.launch,
        uri("com.epicgames.launcher://apps/Mystery?action=launch&silent=true")
    );
    assert_eq!(
        mystery.extra,
        extra(json!({ "epicAppName": "Mystery", "epicInstallSize": 0 }))
    );
    assert!(log.warned(|w| w.contains("line 9")));
}

#[tokio::test]
async fn matches_a_catalog_item_through_release_info_when_the_item_id_is_missing() {
    let fx = Fixture::new();
    let dir = fx.v2_install("Rocket", "i1", true);
    std::fs::write(
        &fx.paths.v2_installations_path,
        jsonl(&[json!({
            "installationId": "i1",
            "complete": true,
            "dir": dir,
            "artifactId": "Sugar"
        })]),
    )
    .expect("file written");
    std::fs::write(
        &fx.paths.v2_catalog_cache_path,
        json!({
            "items": {
                "a": {
                    "item": {
                        "id": "rl-item",
                        "title": "Rocket League",
                        "namespace": "rl",
                        "releaseInfo": [{ "appId": "sugar" }]
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("file written");
    let games = scan_v2_installations(&fx.paths, &test_log().log).await;
    assert_eq!(games.len(), 1);
    assert_eq!(games[0].title, "Rocket League");
    assert_eq!(
        games[0].extra,
        extra(json!({
            "epicAppName": "Sugar",
            "epicNamespace": "rl",
            "epicCatalogItemId": "rl-item",
            "epicInstallSize": 0
        }))
    );
}

#[tokio::test]
async fn returns_nothing_without_an_installation_list_and_survives_a_broken_catalog_cache() {
    let fx = Fixture::new();
    assert_eq!(
        scan_v2_installations(&fx.paths, &test_log().log).await,
        Vec::new()
    );
    let dir = fx.v2_install("Solo", "i1", true);
    std::fs::write(
        &fx.paths.v2_installations_path,
        jsonl(&[json!({
            "installationId": "i1",
            "complete": true,
            "dir": dir,
            "artifactId": "Solo"
        })]),
    )
    .expect("file written");
    std::fs::write(&fx.paths.v2_catalog_cache_path, "{ broken").expect("file written");
    let log = test_log();
    let games = scan_v2_installations(&fx.paths, &log.log).await;
    assert_eq!(
        games.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(),
        vec!["Solo"]
    );
    assert!(log.warned(|w| w.contains("catalog-cache.json")));
}

// --- createEpicProvider -------------------------------------------------------------------------------------------

#[tokio::test]
async fn merges_legacy_and_v2_games_legacy_wins_and_reports_progress() {
    let fx = Fixture::new();
    let dir = fx.make_install_dir("Both", Some(Path::new("Both.exe")));
    fx.write_item(
        "both.item",
        manifest(json!({
            "AppName": "Both",
            "DisplayName": "Both (legacy)",
            "InstallLocation": dir,
            "LaunchExecutable": "Both.exe",
            "CatalogNamespace": "b",
            "CatalogItemId": "b1"
        })),
    );
    let v2_dir = fx.make_install_dir("OnlyV2", None);
    std::fs::create_dir(Path::new(&v2_dir).join(".egstore")).expect("folder made");
    std::fs::write(Path::new(&v2_dir).join(".egstore").join("i1.manifest"), "m")
        .expect("file written");
    std::fs::write(&fx.paths.v2_exe, "MZ").expect("file written");
    std::fs::write(
        &fx.paths.v2_installations_path,
        [
            json!({ "version": 1 }).to_string(),
            json!({
                "installationId": "i0",
                "complete": true,
                "dir": dir,
                "itemId": "x",
                "artifactId": "both"
            })
            .to_string(),
            json!({
                "installationId": "i1",
                "complete": true,
                "dir": v2_dir,
                "itemId": "y",
                "artifactId": "OnlyV2"
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .expect("file written");
    let provider = create_epic_provider(EpicProviderOptions {
        paths: Some(fx.paths.clone()),
        use_registry: Some(false),
        launcher_roots: Some(vec![]),
    });
    assert_eq!(provider.id(), SourceId::Epic);
    assert_eq!(
        provider
            .platforms()
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        vec!["epic"]
    );
    assert_eq!(
        provider.detect_client().await.expect("a client answer"),
        ClientInfo {
            installed: true,
            path: Some(s(&fx.paths.v2_exe)),
            version: None,
        }
    );
    let log = test_log();
    let (ctx, found) = scan_context(log.log.clone());
    let games = provider.scan_installed(&ctx).await.expect("a scan");
    assert_eq!(
        games
            .iter()
            .map(|g| (g.external_id.as_str(), g.title.as_str()))
            .collect::<Vec<_>>(),
        vec![("Both", "Both (legacy)"), ("OnlyV2", "OnlyV2")]
    );
    assert_eq!(
        games[0].exe_path,
        Some(s(&Path::new(&dir).join("Both.exe")))
    );
    assert_eq!(*found.lock(), vec![1, 2]);
}

#[tokio::test]
async fn finds_the_legacy_launcher_under_a_root_win32_preferred_and_reports_not_installed_otherwise(
) {
    let fx = Fixture::new();
    let epic_root = fx.root().join("Epic Games");
    let binaries = epic_root.join("Launcher").join("Portal").join("Binaries");
    let win32 = binaries.join("Win32").join("EpicGamesLauncher.exe");
    let win64 = binaries.join("Win64").join("EpicGamesLauncher.exe");
    std::fs::create_dir_all(win64.parent().expect("a parent")).expect("folder made");
    std::fs::write(&win64, "MZ").expect("file written");
    let provider = create_epic_provider(EpicProviderOptions {
        paths: Some(fx.paths.clone()),
        use_registry: Some(false),
        launcher_roots: Some(vec![
            s(&fx.root().join("nothing")),
            format!("{}\\", s(&epic_root)),
        ]),
    });
    let at = |path: &Path| ClientInfo {
        installed: true,
        path: Some(s(path)),
        version: None,
    };
    assert_eq!(
        provider.detect_client().await.expect("a client answer"),
        at(&win64)
    );
    std::fs::create_dir_all(win32.parent().expect("a parent")).expect("folder made");
    std::fs::write(&win32, "MZ").expect("file written");
    assert_eq!(
        provider.detect_client().await.expect("a client answer"),
        at(&win32)
    );

    let none = create_epic_provider(EpicProviderOptions {
        paths: Some(fx.paths.clone()),
        use_registry: Some(false),
        launcher_roots: Some(vec![s(&fx.root().join("nothing"))]),
    });
    assert_eq!(
        none.detect_client().await.expect("a client answer"),
        ClientInfo::default()
    );
    let (ctx, _found) = scan_context(test_log().log);
    assert_eq!(none.scan_installed(&ctx).await.expect("a scan"), Vec::new());
}

// --- Epic Games Launcher on this machine (integration) ------------------------------------------------------------

#[tokio::test]
async fn detects_the_launcher_through_the_registry_and_scans_its_installed_games() {
    let provider = epic_provider();
    let client = provider.detect_client().await.expect("a client answer");
    println!(
        "[epic integration] client: {}",
        serde_json::to_string(&client).unwrap_or_default()
    );
    if !client.installed {
        println!("[epic integration] Epic Games Launcher is not installed here; scan skipped");
        return;
    }
    let path = client.path.clone().unwrap_or_default();
    assert!(path.to_lowercase().ends_with("epicgameslauncher.exe"));
    assert!(is_file(&path).await);
    let log = test_log();
    let (ctx, found) = scan_context(log.log.clone());
    let games = provider.scan_installed(&ctx).await.expect("a scan");
    let names = games
        .iter()
        .map(|g| format!("{} [{}]", g.title, g.external_id))
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "[epic integration] {} installed game(s): {}",
        games.len(),
        if names.is_empty() { "(none)" } else { &names }
    );
    for game in &games {
        match &game.launch {
            LaunchSpec::Uri { uri } => {
                assert!(uri.starts_with("com.epicgames.launcher://apps/"))
            }
            other => panic!("a uri launch, not {other:?}"),
        }
        let install_dir = game.install_dir.clone().unwrap_or_default();
        assert_eq!(game.tracking, install_dir_tracking(&install_dir));
        assert!(is_directory(&install_dir).await);
        assert_eq!(
            game.extra
                .as_ref()
                .and_then(|extra| extra.get("epicAppName")),
            Some(&json!(game.external_id))
        );
    }
    assert_eq!(found.lock().len(), games.len());
}
