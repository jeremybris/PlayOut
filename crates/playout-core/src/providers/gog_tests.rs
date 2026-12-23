// Port of src/main/providers/gog.test.ts.
//
// The TS test replaced the logger with one that kept its warnings; here the lines logged on the test's thread are
// collected by a `tracing` subscriber. Registry keys are built from their JSON form, as the registry module reads
// them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    ClientInfo, LaunchSpec, MediaKind, ScannedGame, SourceId, TrackingSpec,
};
use serde_json::{json, Map, Value};

use super::gog::{
    create_gog_provider, detect_galaxy, gog_games_from_registry, gog_provider, reg_string,
    tokenize_args, GalaxyClient, GogProviderOptions, GogScanContext, RegistryReader,
};
use super::types::{GameProvider, ScanContext};
use crate::host::testing::TempDir;
use crate::logger::{create_logger, Logger};
use crate::system::registry::{ReadRegistryKeyOptions, RegistryHive, RegistryKey, RegistryView};
use crate::util::fs::{is_directory, is_file};

const GALAXY_PATH: &str = "SOFTWARE\\GOG.com\\GalaxyClient";
const GAMES_PATH: &str = "SOFTWARE\\GOG.com\\Games";
const HKLM32: &str = "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node";

struct TextVisitor(String);

impl tracing::field::Visit for TextVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

/// Collects the warnings and errors logged on this thread.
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
        let level = *event.metadata().level();
        if level == tracing::Level::WARN || level == tracing::Level::ERROR {
            let mut visitor = TextVisitor(String::new());
            event.record(&mut visitor);
            self.0.lock().push(visitor.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// TS `testLog()`: a logger, and the warnings it was given.
struct TestLog {
    log: Logger,
    warnings: Arc<Mutex<Vec<String>>>,
    _capture: tracing::subscriber::DefaultGuard,
}

impl TestLog {
    fn has(&self, test: impl Fn(&str) -> bool) -> bool {
        self.warnings.lock().iter().any(|w| test(w))
    }
}

fn test_log() -> TestLog {
    let log = create_logger("gog-test");
    let warnings: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = tracing::subscriber::set_default(Warnings(warnings.clone()));
    TestLog {
        log,
        warnings,
        _capture: capture,
    }
}

fn scan_context(log: &Logger) -> (ScanContext, Arc<Mutex<Vec<usize>>>) {
    let found: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let ctx = ScanContext {
        settings: default_settings(),
        log: log.clone(),
        resources_dir: PathBuf::new(),
        progress: {
            let found = found.clone();
            Arc::new(move |count: usize, _message: Option<&str>| found.lock().push(count))
        },
    };
    (ctx, found)
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// A registry key in its JSON form.
fn key(name: &str, values: Value, subkeys: Vec<Value>) -> Value {
    json!({
        "name": name,
        "leaf": name.rsplit('\\').next().unwrap_or(name),
        "values": values,
        "subkeys": subkeys
    })
}

fn to_key(value: Value) -> RegistryKey {
    serde_json::from_value(value).expect("a registry key")
}

fn game_key(id: &str, values: Value) -> Value {
    let mut all = Map::new();
    all.insert("gameID".to_string(), json!(id));
    all.insert("productID".to_string(), json!(id));
    if let Some(values) = values.as_object() {
        for (name, value) in values {
            all.insert(name.clone(), value.clone());
        }
    }
    key(
        &format!("{HKLM32}\\GOG.com\\Games\\{id}"),
        Value::Object(all),
        Vec::new(),
    )
}

fn galaxy_key(dir: &str, version: &str) -> Value {
    key(
        &format!("{HKLM32}\\GOG.com\\GalaxyClient"),
        json!({ "clientExecutable": "GalaxyClient.exe", "version": version }),
        vec![key(
            &format!("{HKLM32}\\GOG.com\\GalaxyClient\\paths"),
            json!({ "client": dir }),
            Vec::new(),
        )],
    )
}

/// A registry reader serving fixed keys per `HKLM\<path>@<view>`; `calls` records every read.
fn fake_registry(tree: Vec<(String, Value)>) -> (RegistryReader, Arc<Mutex<Vec<String>>>) {
    let tree: Arc<HashMap<String, Value>> = Arc::new(tree.into_iter().collect());
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let reader: RegistryReader = {
        let calls = calls.clone();
        Arc::new(
            move |hive: RegistryHive, path: String, options: ReadRegistryKeyOptions| {
                let depth = options.depth.unwrap_or(1);
                let hive = match hive {
                    RegistryHive::Hklm => "HKLM",
                    _ => "other",
                };
                let view = match options.view {
                    Some(RegistryView::X86) => "x86",
                    Some(RegistryView::X64) => "x64",
                    _ => "default",
                };
                let id = format!("{hive}\\{path}@{view}");
                calls.lock().push(format!("{id}#{depth}"));
                let found: Option<RegistryKey> = tree.get(&id).cloned().map(|mut found| {
                    if depth == 0 {
                        if let Some(subkeys) =
                            found.get_mut("subkeys").and_then(Value::as_array_mut)
                        {
                            for sub in subkeys {
                                sub["values"] = json!({});
                                sub["subkeys"] = json!([]);
                            }
                        }
                    }
                    to_key(found)
                });
                async move { found }.boxed()
            },
        )
    };
    (reader, calls)
}

/// `beforeEach`: a root folder with GOG Galaxy in it.
struct Fixture {
    root: TempDir,
    galaxy_dir: String,
    galaxy_exe: String,
}

fn fixture() -> Fixture {
    let root = TempDir::new("gog");
    let galaxy_dir = root.path().join("GOG Galaxy");
    let galaxy_exe = galaxy_dir.join("GalaxyClient.exe");
    std::fs::create_dir_all(&galaxy_dir).expect("a folder");
    std::fs::write(&galaxy_exe, "MZ").expect("a file");
    Fixture {
        galaxy_dir: text(&galaxy_dir),
        galaxy_exe: text(&galaxy_exe),
        root,
    }
}

impl Fixture {
    fn path(&self, parts: &[&str]) -> String {
        let mut path = self.root.path().to_path_buf();
        for part in parts {
            path.push(part);
        }
        text(path)
    }

    fn game_dir(&self, name: &str, files: &[&str]) -> String {
        let dir = self.root.path().join("Games").join(name);
        std::fs::create_dir_all(&dir).expect("a folder");
        for file in files {
            let path = dir.join(file);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("a folder");
            }
            std::fs::write(&path, "x").expect("a file");
        }
        text(dir)
    }
}

fn join(base: &str, parts: &[&str]) -> String {
    let mut path = PathBuf::from(base);
    for part in parts {
        path.push(part);
    }
    text(path)
}

struct FixtureGames {
    games: Value,
    gamma_dir: String,
    london_dir: String,
}

/// Mirrors the GOG.com\Games tree found on the development PC, plus malformed entries.
fn fixture_games(fx: &Fixture) -> FixtureGames {
    let gamma_dir = fx.game_dir(
        "S.T.A.L.K.E.R. GAMMA",
        &[
            "GAMMA/ModOrganizer.exe",
            "goggame-1595922314.ico",
            "goggame-1595922314.info",
        ],
    );
    let london_dir = fx.game_dir("Fallout London", &["f4se_loader.exe"]);
    let stale_dir = fx.path(&["Games", "Fallout New Vegas"]);
    let gamma_exe = join(&gamma_dir, &["GAMMA", "ModOrganizer.exe"]);
    let games = key(
        &format!("{HKLM32}\\GOG.com\\Games"),
        json!({}),
        vec![
            game_key(
                "1454587428",
                json!({
                    "gameName": "Fallout: New Vegas",
                    "path": stale_dir,
                    "exe": join(&stale_dir, &["FalloutNVLauncher.exe"]),
                    "dependsOn": "",
                    "DLC": ""
                }),
            ),
            game_key(
                "1595922314",
                json!({
                    "gameName": "S.T.A.L.K.E.R. GAMMA",
                    "path": format!("{gamma_dir}\\"),
                    "workingDir": join(&gamma_dir, &["GAMMA"]),
                    "exe": gamma_exe,
                    "exeFile": "ModOrganizer.exe",
                    "launchParam": "\"moshortcut://:Anomaly (DX11)\"",
                    "launchCommand": format!("{gamma_exe} \"moshortcut://:Anomaly (DX11)\""),
                    "dependsOn": "",
                    "BUILDID": "59740636414290839"
                }),
            ),
            game_key(
                "1897848199",
                json!({
                    "gameName": "Fallout: London",
                    "path": london_dir,
                    "exe": join(&london_dir, &["f4se_loader.exe"]),
                    "launchParam": "",
                    "dependsOn": ""
                }),
            ),
            game_key(
                "1234567890",
                json!({
                    "gameName": "Fallout: London - Bonus",
                    "path": london_dir,
                    "dependsOn": "1897848199"
                }),
            ),
            game_key("5555555555", json!({ "gameName": "No Path" })),
            key(
                &format!("{HKLM32}\\GOG.com\\Games\\Junk"),
                json!({ "gameName": "junk" }),
                Vec::new(),
            ),
        ],
    );
    FixtureGames {
        games,
        gamma_dir,
        london_dir,
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn external_ids(games: &[ScannedGame]) -> Vec<&str> {
    games.iter().map(|g| g.external_id.as_str()).collect()
}

fn provider_options(read_key: &RegistryReader, default_dir: String) -> GogProviderOptions {
    GogProviderOptions {
        read_key: Some(read_key.clone()),
        galaxy_default_dir: Some(default_dir),
    }
}

// describe('tokenizeArgs')

#[test]
fn splits_on_whitespace_and_honours_double_quotes() {
    assert_eq!(tokenize_args(""), Vec::<String>::new());
    assert_eq!(tokenize_args("   "), Vec::<String>::new());
    assert_eq!(
        tokenize_args("-windowed -w 1920"),
        strings(&["-windowed", "-w", "1920"])
    );
    assert_eq!(
        tokenize_args("\"moshortcut://:Anomaly (DX11)\""),
        strings(&["moshortcut://:Anomaly (DX11)"])
    );
    assert_eq!(
        tokenize_args("--config=\"C:\\My Games\\x.ini\" -y"),
        strings(&["--config=C:\\My Games\\x.ini", "-y"])
    );
    assert_eq!(tokenize_args("\"\" a"), strings(&["", "a"]));
}

#[test]
fn treats_backslashes_before_quotes_the_command_line_to_argv_w_way() {
    assert_eq!(
        tokenize_args("C:\\Games\\x\\ foo"),
        strings(&["C:\\Games\\x\\", "foo"])
    );
    assert_eq!(tokenize_args("a\\\"b"), strings(&["a\"b"]));
    assert_eq!(tokenize_args("\"a\\\\\" b"), strings(&["a\\", "b"]));
}

// describe('regString')

#[test]
fn looks_values_up_case_insensitively_and_normalises_types() {
    let holder = to_key(key(
        "K",
        json!({
            "gameName": " X ",
            "BUILDID": 123,
            "multi": ["a", "b"],
            "empty": "",
            "nul": null
        }),
        Vec::new(),
    ));
    let values = Some(&holder.values);
    assert_eq!(reg_string(values, "GAMENAME").as_deref(), Some("X"));
    assert_eq!(reg_string(values, "buildid").as_deref(), Some("123"));
    assert_eq!(reg_string(values, "multi").as_deref(), Some("a\nb"));
    assert_eq!(reg_string(values, "empty"), None);
    assert_eq!(reg_string(values, "nul"), None);
    assert_eq!(reg_string(values, "missing"), None);
    // `regString(undefined, 'x')`: no values at all.
    let none = values.filter(|_| false);
    assert_eq!(reg_string(none, "x"), None);
}

// describe('detectGalaxy')

#[tokio::test]
async fn reads_the_32_bit_view_then_the_64_bit_view_then_the_default_folder() {
    let fx = fixture();
    let log = test_log();
    let (x64, calls) = fake_registry(vec![(
        format!("HKLM\\{GALAXY_PATH}@x64"),
        galaxy_key(&fx.galaxy_dir, "2.0.0"),
    )]);
    assert_eq!(
        detect_galaxy(&x64, &fx.path(&["nope"]), &log.log).await,
        Some(GalaxyClient {
            dir: fx.galaxy_dir.clone(),
            exe: fx.galaxy_exe.clone(),
            version: Some("2.0.0".to_string()),
        })
    );
    assert_eq!(
        *calls.lock(),
        vec![
            format!("HKLM\\{GALAXY_PATH}@x86#1"),
            format!("HKLM\\{GALAXY_PATH}@x64#1")
        ]
    );
    let (empty, _) = fake_registry(Vec::new());
    assert_eq!(
        detect_galaxy(&empty, &fx.galaxy_dir, &log.log).await,
        Some(GalaxyClient {
            dir: fx.galaxy_dir.clone(),
            exe: fx.galaxy_exe.clone(),
            version: None,
        })
    );
    assert_eq!(
        detect_galaxy(&empty, &fx.path(&["nope"]), &log.log).await,
        None
    );
}

#[tokio::test]
async fn ignores_a_registry_path_whose_executable_is_gone() {
    let fx = fixture();
    let log = test_log();
    let (stale, _) = fake_registry(vec![(
        format!("HKLM\\{GALAXY_PATH}@x86"),
        galaxy_key(&fx.path(&["moved"]), "2.1.10.56"),
    )]);
    assert_eq!(
        detect_galaxy(&stale, &fx.galaxy_dir, &log.log).await,
        Some(GalaxyClient {
            dir: fx.galaxy_dir.clone(),
            exe: fx.galaxy_exe.clone(),
            version: None,
        })
    );
    assert!(log.has(|w| w.contains("moved")));
}

// describe('createGogProvider')

#[tokio::test]
async fn maps_the_registry_tree_to_galaxy_launched_games_skipping_dlc_stale_and_malformed_entries()
{
    let fx = fixture();
    let FixtureGames {
        games, gamma_dir, ..
    } = fixture_games(&fx);
    let (registry, calls) = fake_registry(vec![
        (
            format!("HKLM\\{GALAXY_PATH}@x86"),
            galaxy_key(&format!("{}\\", fx.galaxy_dir), "2.1.10.56"),
        ),
        (format!("HKLM\\{GAMES_PATH}@x86"), games),
    ]);
    let provider = create_gog_provider(provider_options(&registry, fx.path(&["nope"])));
    assert_eq!(provider.id(), SourceId::Gog);
    assert_eq!(
        provider
            .platforms()
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        vec!["gog"]
    );
    assert_eq!(
        provider.detect_client().await.expect("a client answer"),
        ClientInfo {
            installed: true,
            path: Some(fx.galaxy_exe.clone()),
            version: Some("2.1.10.56".to_string()),
        }
    );

    let log = test_log();
    let (ctx, found) = scan_context(&log.log);
    let result = provider.scan_installed(&ctx).await.expect("a scan");
    assert_eq!(external_ids(&result), vec!["1595922314", "1897848199"]);
    assert_eq!(
        result[0],
        ScannedGame {
            source: SourceId::Gog,
            external_id: "1595922314".to_string(),
            platform_id: "gog".to_string(),
            title: "S.T.A.L.K.E.R. GAMMA".to_string(),
            install_dir: Some(gamma_dir.clone()),
            exe_path: Some(join(&gamma_dir, &["GAMMA", "ModOrganizer.exe"])),
            rom_path: None,
            launch: LaunchSpec::Exec {
                file: fx.galaxy_exe.clone(),
                args: vec![
                    "/launchViaAutostart".to_string(),
                    "/gameId=1595922314".to_string(),
                    "/command=runGame".to_string(),
                    format!("/path={gamma_dir}"),
                ],
                cwd: Some(fx.galaxy_dir.clone()),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: gamma_dir.clone(),
            },
            launch_options: None,
            launch_name: None,
            store_playtime_minutes: None,
            last_played: None,
            local_media: Some(IndexMap::from([(
                MediaKind::Icon,
                join(&gamma_dir, &["goggame-1595922314.ico"])
            )])),
            metadata: None,
            extra: Some(IndexMap::from([(
                "gogProductId".to_string(),
                json!("1595922314")
            )])),
        }
    );
    assert_eq!(result[1].local_media, None);
    assert!(matches!(&result[1].launch, LaunchSpec::Exec { file, .. } if *file == fx.galaxy_exe));
    assert_eq!(*found.lock(), vec![1, 2]);
    assert_eq!(
        calls
            .lock()
            .iter()
            .filter(|c| c.contains(GAMES_PATH))
            .cloned()
            .collect::<Vec<_>>(),
        vec![format!("HKLM\\{GAMES_PATH}@x86#1")]
    );
    assert!(log.has(|w| w.contains("1454587428") && w.contains("missing")));
    assert!(log.has(|w| w.contains("5555555555") && w.contains("no install path")));
}

#[tokio::test]
async fn runs_the_executable_with_tokenized_launch_parameters_when_galaxy_is_not_installed() {
    let fx = fixture();
    let FixtureGames {
        games,
        gamma_dir,
        london_dir,
    } = fixture_games(&fx);
    let (registry, _) = fake_registry(vec![(format!("HKLM\\{GAMES_PATH}@x86"), games)]);
    let provider = create_gog_provider(provider_options(&registry, fx.path(&["nope"])));
    assert_eq!(
        provider.detect_client().await.expect("a client answer"),
        ClientInfo {
            installed: false,
            path: None,
            version: None,
        }
    );
    assert!(provider.scans_without_client());
    let log = test_log();
    let (ctx, _) = scan_context(&log.log);
    let result = provider.scan_installed(&ctx).await.expect("a scan");
    assert_eq!(external_ids(&result), vec!["1595922314", "1897848199"]);
    assert_eq!(
        result[0].launch,
        LaunchSpec::Exec {
            file: join(&gamma_dir, &["GAMMA", "ModOrganizer.exe"]),
            args: vec!["moshortcut://:Anomaly (DX11)".to_string()],
            cwd: Some(join(&gamma_dir, &["GAMMA"])),
        }
    );
    assert_eq!(
        result[1].launch,
        LaunchSpec::Exec {
            file: join(&london_dir, &["f4se_loader.exe"]),
            args: Vec::new(),
            cwd: Some(london_dir.clone()),
        }
    );
    assert_eq!(
        result[1].tracking,
        TrackingSpec::InstallDir {
            install_dir: london_dir.clone()
        }
    );
}

#[tokio::test]
async fn falls_back_to_the_64_bit_games_key_and_reports_not_installed_when_nothing_is_registered() {
    let fx = fixture();
    let dir = fx.game_dir("Solo", &["solo.exe"]);
    let x64_games = key(
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\GOG.com\\Games",
        json!({}),
        vec![game_key(
            "42",
            json!({ "gameName": "Solo", "path": dir, "exeFile": "solo.exe" }),
        )],
    );
    let (registry, _) = fake_registry(vec![(format!("HKLM\\{GAMES_PATH}@x64"), x64_games)]);
    let provider = create_gog_provider(provider_options(&registry, fx.path(&["nope"])));
    let log = test_log();
    let (ctx, _) = scan_context(&log.log);
    let result = provider.scan_installed(&ctx).await.expect("a scan");
    assert_eq!(
        result
            .iter()
            .map(|g| (g.external_id.clone(), g.exe_path.clone()))
            .collect::<Vec<_>>(),
        vec![("42".to_string(), Some(join(&dir, &["solo.exe"])))]
    );

    let (nothing, _) = fake_registry(Vec::new());
    let empty = create_gog_provider(provider_options(&nothing, fx.path(&["nope"])));
    assert_eq!(
        empty.detect_client().await.expect("a client answer"),
        ClientInfo {
            installed: false,
            path: None,
            version: None,
        }
    );
    let (ctx, _) = scan_context(&log.log);
    assert_eq!(
        empty.scan_installed(&ctx).await.expect("a scan"),
        Vec::<ScannedGame>::new()
    );
}

// PORT-NOTE: the TS test also had an entry whose `values` getter threw (expecting `gog: 8: boom, skipped`) and one
// whose `values` was null. A typed registry key can be neither: the first is left out, and the second has no values.
#[tokio::test]
async fn never_throws_out_of_the_mapping_for_broken_entries() {
    let fx = fixture();
    let dir = fx.game_dir("Odd", &["odd.exe"]);
    let games = to_key(key(
        &format!("{HKLM32}\\GOG.com\\Games"),
        json!({}),
        vec![
            game_key(
                "7",
                json!({ "gameName": "Odd", "path": dir, "exe": "odd.exe" }),
            ),
            json!({
                "name": format!("{HKLM32}\\GOG.com\\Games\\9"),
                "leaf": "9",
                "values": {},
                "subkeys": []
            }),
        ],
    ));
    let log = test_log();
    let result = gog_games_from_registry(
        &games,
        None,
        &GogScanContext {
            log: log.log.clone(),
            progress: None,
        },
    )
    .await;
    assert_eq!(external_ids(&result), vec!["7"]);
    assert_eq!(result[0].exe_path, Some(join(&dir, &["odd.exe"])));
    assert!(log.has(|w| w.contains("9 \"\"") && w.contains("no install path")));
}

// describe('GOG on this machine (integration)')

#[tokio::test]
async fn detects_gog_galaxy_and_scans_the_registered_games() {
    let provider = gog_provider();
    let client = provider.detect_client().await.expect("a client answer");
    println!("[gog integration] client: {client:?}");
    if !client.installed {
        println!(
            "[gog integration] neither GOG Galaxy nor registered GOG games here; scan skipped"
        );
        return;
    }
    let log = test_log();
    let (ctx, found) = scan_context(&log.log);
    let games = provider.scan_installed(&ctx).await.expect("a scan");
    let names = games
        .iter()
        .map(|g| {
            let icon = g
                .local_media
                .as_ref()
                .is_some_and(|media| media.contains_key(&MediaKind::Icon));
            format!(
                "{} [{}]{}",
                g.title,
                g.external_id,
                if icon { " +icon" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "[gog integration] {} installed game(s): {}",
        games.len(),
        if names.is_empty() { "(none)" } else { &names }
    );
    for game in &games {
        assert!(
            !game.external_id.is_empty() && game.external_id.bytes().all(|b| b.is_ascii_digit())
        );
        assert_eq!(
            game.extra,
            Some(IndexMap::from([(
                "gogProductId".to_string(),
                json!(game.external_id)
            )]))
        );
        let install_dir = game.install_dir.clone().unwrap_or_default();
        assert!(is_directory(&install_dir).await);
        assert_eq!(
            game.tracking,
            TrackingSpec::InstallDir {
                install_dir: install_dir.clone()
            }
        );
        let LaunchSpec::Exec { file, args, .. } = &game.launch else {
            panic!("an exec launch, got {:?}", game.launch);
        };
        if let Some(path) = client.path.as_deref().filter(|path| !path.is_empty()) {
            assert_eq!(file, path);
            assert_eq!(
                *args,
                vec![
                    "/launchViaAutostart".to_string(),
                    format!("/gameId={}", game.external_id),
                    "/command=runGame".to_string(),
                    format!("/path={install_dir}"),
                ]
            );
        }
        assert!(is_file(file).await);
        if let Some(icon) = game
            .local_media
            .as_ref()
            .and_then(|media| media.get(&MediaKind::Icon))
        {
            assert!(is_file(icon).await);
        }
    }
    assert_eq!(found.lock().len(), games.len());
}
