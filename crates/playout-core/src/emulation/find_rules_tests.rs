// Port of src/main/emulation/find-rules.test.ts
//
// PORT-NOTE: the rules these tests use are Windows rules (backslashes, `;` in PATH, drive letters), as the TS
// tests' were: those tests are compiled on Windows only. The two tests of the rules file itself run everywhere.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{EmulatorStatusFoundBy, Settings};
use regex::Regex;
use serde_json::{json, Value};

use super::find_rules::{
    create_emulator_resolver, expand_rule_entry, load_find_rules, match_static_path,
    parse_find_rules, parse_registry_value_entry, path_dirs, search_path, CoreFindRule,
    CoreResolution, CoreRule, CoreRuleType, EmulatorResolver, EmulatorResolverDeps, EmulatorRule,
    EmulatorRuleType, Env, ExpansionContext, FindRule, FindRulesData, FindRulesPaths,
    RegistryHiveName, RegistryReader, RegistryValueEntry,
};
use crate::host::testing::TempDir;
use crate::logger::create_logger;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn find_rules_file() -> PathBuf {
    root()
        .join("resources")
        .join("systems")
        .join("find-rules.json")
}

// --- the recording logger: the warnings of this test's thread ----------------------------------------------------

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.push_str(&format!("{value:?}"));
        }
    }
}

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
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        self.0.lock().push(message.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

// --- the fixture (beforeEach / afterEach) ------------------------------------------------------------------------

struct Fixture {
    tmp: TempDir,
    exe_dir: PathBuf,
    user_data_dir: PathBuf,
    path_dir: PathBuf,
    settings: Arc<Mutex<Settings>>,
    warnings: Arc<Mutex<Vec<String>>>,
    // The test's runtime runs on this thread alone, so the resolver's lines come here.
    _capture: tracing::subscriber::DefaultGuard,
}

#[derive(Default)]
struct ResolverOptions {
    read_registry: Option<RegistryReader>,
    now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    env: Option<Env>,
    managed: Option<Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>>,
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn join(base: &Path, parts: &[&str]) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in parts {
        out.push(part);
    }
    out
}

fn touch(file: &Path) -> PathBuf {
    std::fs::create_dir_all(file.parent().expect("a parent folder")).expect("folder made");
    std::fs::write(file, "MZ").expect("file written");
    file.to_path_buf()
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new("find-rules");
        let dir = tmp.path().to_path_buf();
        let exe_dir = dir.join("PlayOut App");
        let user_data_dir = dir.join("User Data").join("PlayOut");
        let path_dir = dir.join("On Path");
        for folder in [&exe_dir, &user_data_dir, &path_dir] {
            std::fs::create_dir_all(folder).expect("folder made");
        }
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let capture = tracing::subscriber::set_default(Warnings(warnings.clone()));
        Fixture {
            tmp,
            exe_dir,
            user_data_dir,
            path_dir,
            settings: Arc::new(Mutex::new(default_settings())),
            warnings,
            _capture: capture,
        }
    }

    fn dir(&self) -> &Path {
        self.tmp.path()
    }

    fn env(&self, extra: &[(&str, &str)]) -> Env {
        let mut env = Env::new();
        env.insert(
            "PATH".to_string(),
            format!("{};C:\\Windows\\System32", s(&self.path_dir)),
        );
        if let Ok(profile) = std::env::var("USERPROFILE") {
            env.insert("USERPROFILE".to_string(), profile);
        }
        for (name, value) in extra {
            env.insert(name.to_string(), value.to_string());
        }
        env
    }

    fn resolver(&self, options: ResolverOptions) -> EmulatorResolver {
        let settings = self.settings.clone();
        create_emulator_resolver(EmulatorResolverDeps {
            rules: rules(),
            paths: FindRulesPaths {
                exe_dir: self.exe_dir.clone(),
                user_data_dir: self.user_data_dir.clone(),
            },
            get_settings: Arc::new(move || settings.lock().clone()),
            log: create_logger("find-rules-test"),
            env: Some(options.env.unwrap_or_else(|| self.env(&[]))),
            read_registry: Some(options.read_registry.unwrap_or_else(no_registry)),
            managed: options.managed,
            cache_ms: None,
            now: options.now,
        })
    }

    fn ctx(&self) -> ExpansionContext {
        ExpansionContext {
            exe_dir: self.exe_dir.clone(),
            user_data_dir: self.user_data_dir.clone(),
            roms_root: None,
            emu_path: None,
            env: self.env(&[("MYVAR", "D:\\Custom\\")]),
        }
    }

    fn warned(&self, text: &str) -> bool {
        self.warnings.lock().iter().any(|w| w.contains(text))
    }
}

type RegistryRead = BoxFuture<'static, anyhow::Result<Option<String>>>;

/// `async () => null`.
fn no_registry() -> RegistryReader {
    Arc::new(
        |_hive: RegistryHiveName, _key: &str, _value_name: &str| -> RegistryRead {
            async { Ok(None) }.boxed()
        },
    )
}

fn rule(rule_type: EmulatorRuleType, entries: &[&str]) -> FindRule {
    FindRule {
        r#type: rule_type,
        entries: entries.iter().map(|e| e.to_string()).collect(),
    }
}

fn rules() -> FindRulesData {
    FindRulesData {
        emulators: vec![
            EmulatorRule {
                id: "RETROARCH".to_string(),
                name: "RetroArch".to_string(),
                description: None,
                download_url: Some("https://www.retroarch.com/?page=platforms".to_string()),
                rules: vec![
                    rule(EmulatorRuleType::WinRegistryPath, &["retroarch.exe"]),
                    rule(EmulatorRuleType::SystemPath, &["retroarch.exe"]),
                    rule(
                        EmulatorRuleType::StaticPath,
                        &[
                            "%ESPATH%\\Emulators\\RetroArch-Win64\\retroarch.exe",
                            "%USERPROFILE%\\nowhere\\retroarch.exe",
                            "%ROMPATH%\\..\\RetroArch\\retroarch.exe",
                        ],
                    ),
                ],
            },
            EmulatorRule {
                id: "DOLPHIN".to_string(),
                name: "Dolphin".to_string(),
                description: None,
                download_url: None,
                rules: vec![
                    rule(
                        EmulatorRuleType::WinRegistryValue,
                        &["SOFTWARE\\Dolphin Emulator\\InstallDir|Dolphin.exe"],
                    ),
                    rule(
                        EmulatorRuleType::StaticPath,
                        &["%ESPATH%\\Emulators\\Dolphin-x64\\Dolphin*.exe"],
                    ),
                ],
            },
            EmulatorRule {
                id: "PCSX2".to_string(),
                name: "PCSX2".to_string(),
                description: None,
                download_url: None,
                rules: vec![rule(
                    EmulatorRuleType::StaticPath,
                    &[
                        "%PROGRAMFILES%\\PCSX2\\pcsx2-qt.exe",
                        "%PROGRAMFILES(X86)%\\PCSX2\\pcsx2.exe",
                    ],
                )],
            },
        ],
        cores: vec![CoreRule {
            id: "RETROARCH".to_string(),
            rules: vec![CoreFindRule {
                r#type: CoreRuleType::CorePath,
                entries: vec!["%EMUPATH%\\cores".to_string()],
            }],
        }],
    }
}

// --- resources/systems/find-rules.json ---------------------------------------------------------------------------

#[test]
fn loads_documents_the_variables_and_covers_the_emulators_the_systems_reference() {
    let data = load_find_rules(find_rules_file()).expect("the bundled find-rules.json loads");
    let raw: Value = serde_json::from_str(
        &std::fs::read_to_string(find_rules_file()).expect("find-rules.json is readable"),
    )
    .expect("find-rules.json is JSON");
    assert!(raw["_license"].as_str().unwrap_or("").contains("ES-DE"));
    let variables = raw["variables"].as_object().expect("variables");
    for name in [
        "%ESPATH%",
        "%USERPROFILE%",
        "%ROMPATH%",
        "%PROGRAMFILES%",
        "%PROGRAMFILES(X86)%",
        "%LOCALAPPDATA%",
        "%APPDATA%",
    ] {
        assert!(variables.contains_key(name), "{name}");
    }
    assert!(data.emulators.len() > 100);
    assert_eq!(
        data.cores.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        vec!["RETROARCH"]
    );
    let retroarch = data
        .emulators
        .iter()
        .find(|e| e.id == "RETROARCH")
        .expect("RETROARCH");
    assert!(retroarch
        .download_url
        .as_deref()
        .unwrap_or("")
        .contains("retroarch.com"));
    let mut types: Vec<&str> = retroarch.rules.iter().map(|r| r.r#type.as_str()).collect();
    types.sort();
    assert_eq!(types, vec!["staticpath", "systempath", "winregistrypath"]);
    let static_entries = &retroarch
        .rules
        .iter()
        .find(|r| r.r#type == EmulatorRuleType::StaticPath)
        .expect("a staticpath rule")
        .entries;
    assert!(
        static_entries.contains(&"%ESPATH%\\Emulators\\RetroArch-Win64\\retroarch.exe".to_string())
    );
    assert!(!static_entries.iter().any(|e| e.contains("%ESPATH%\\..\\")));
    let http = Regex::new(r"^https?://").unwrap();
    for id in [
        "DOLPHIN",
        "PCSX2",
        "RPCS3",
        "RYUJINX",
        "DUCKSTATION",
        "PPSSPP",
        "MELONDS",
        "CEMU",
        "XEMU",
        "FLYCAST",
        "MGBA",
        "SNES9X",
        "MESEN",
        "ARES",
        "MAME",
        "SCUMMVM",
        "DOSBOX-STAGING",
        "VITA3K",
        "XENIA",
        "AZAHAR",
        "BSNES",
        "MUPEN64PLUS",
        "SIMPLE64",
        "REDREAM",
        "SUPERMODEL",
    ] {
        let rule = data.emulators.iter().find(|e| e.id == id);
        assert!(rule.is_some(), "{id}");
        assert!(
            http.is_match(rule.and_then(|r| r.download_url.as_deref()).unwrap_or("")),
            "{id} downloadUrl"
        );
    }
    let systems: Value = serde_json::from_str(
        &std::fs::read_to_string(
            root()
                .join("resources")
                .join("systems")
                .join("systems.json"),
        )
        .expect("systems.json is readable"),
    )
    .expect("systems.json is JSON");
    let placeholder = Regex::new(r"%EMULATOR_([^%]+)%").unwrap();
    let mut referenced: Vec<String> = Vec::new();
    for system in systems["systems"].as_array().expect("systems") {
        for emulator in system["emulators"].as_array().expect("emulators") {
            let command = emulator["command"].as_str().expect("command");
            for m in placeholder.captures_iter(command) {
                if !referenced.contains(&m[1].to_string()) {
                    referenced.push(m[1].to_string());
                }
            }
        }
    }
    let known: HashSet<&str> = data.emulators.iter().map(|e| e.id.as_str()).collect();
    let unknown: Vec<&String> = referenced
        .iter()
        .filter(|id| !known.contains(id.as_str()))
        .collect();
    assert_eq!(unknown, Vec::<&String>::new());
}

#[test]
fn rejects_malformed_rule_files_with_a_clear_message() {
    let err = parse_find_rules("nope", Some("f.json")).unwrap_err();
    assert!(
        err.to_string().contains("f.json is not valid JSON"),
        "{err}"
    );
    let err = parse_find_rules(
        &json!({
            "emulators": [{ "id": "X", "name": "X", "rules": [{ "type": "magic", "entries": [] }] }],
            "cores": []
        })
        .to_string(),
        Some("f.json"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("f.json is malformed"), "{err}");
    let err = parse_find_rules(
        &json!({
            "emulators": [
                { "id": "X", "name": "X", "rules": [] },
                { "id": "X", "name": "Y", "rules": [] }
            ],
            "cores": []
        })
        .to_string(),
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("duplicate emulator 'X'"), "{err}");
}

/// Not in the TS tests: the issues read as zod 4 wrote them, in the schema's order, five at most.
#[test]
fn names_the_problems_of_a_rule_file_as_zod_does() {
    let message = |value: Value| {
        parse_find_rules(&value.to_string(), Some("f.json"))
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        message(json!([])),
        "f.json is malformed: <root>: Invalid input: expected object, received array"
    );
    assert_eq!(
        message(json!({
            "variables": 1,
            "emulators": [{ "id": "", "rules": [{ "type": "magic", "entries": null }] }],
            "cores": [{ "id": "X", "rules": [{ "entries": [] }] }]
        })),
        "f.json is malformed: variables: Invalid input: expected record, received number; \
         emulators.0.id: Too small: expected string to have >=1 characters; \
         emulators.0.name: Invalid input: expected string, received undefined; \
         emulators.0.rules.0.type: Invalid option: expected one of \
         \"winregistrypath\"|\"winregistryvalue\"|\"systempath\"|\"staticpath\"; \
         emulators.0.rules.0.entries: Invalid input: expected array, received null"
    );
    assert_eq!(
        message(json!({ "emulators": [], "cores": [{ "id": "X", "rules": [{ "entries": [] }] }] })),
        "f.json is malformed: cores.0.rules.0.type: Invalid input: expected \"corepath\""
    );
}

/// Not in the TS tests: Node's `join` keeps an absolute name below the folder and roots a bare drive.
#[cfg(windows)]
#[test]
fn joins_names_the_way_node_does() {
    let joined = |dir: &str, name: &str| s(&super::find_rules::join(Path::new(dir), name));
    assert_eq!(joined("D:", "roms"), "D:\\roms");
    assert_eq!(joined("D:\\", "roms"), "D:\\roms");
    assert_eq!(joined("D:\\a", "\\b.exe"), "D:\\a\\b.exe");
    assert_eq!(joined("", "b.exe"), "b.exe");
}

// --- expandRuleEntry -------------------------------------------------------------------------------------------

#[cfg(windows)]
#[test]
fn expands_espath_to_both_the_executable_and_the_data_directory() {
    let f = Fixture::new();
    assert_eq!(
        expand_rule_entry("%ESPATH%\\Emulators\\x.exe", &f.ctx()),
        vec![
            join(&f.exe_dir, &["Emulators", "x.exe"]),
            join(&f.user_data_dir, &["Emulators", "x.exe"])
        ]
    );
}

#[cfg(windows)]
#[test]
fn expands_the_known_windows_folders_and_a_leading_tilde() {
    let f = Fixture::new();
    let home = PathBuf::from(std::env::var("USERPROFILE").expect("USERPROFILE is set"));
    assert_eq!(
        expand_rule_entry("%USERPROFILE%\\a.exe", &f.ctx()),
        vec![home.join("a.exe")]
    );
    assert_eq!(
        expand_rule_entry("~\\a.exe", &f.ctx()),
        vec![home.join("a.exe")]
    );
    let first = |entry: &str| s(&expand_rule_entry(entry, &f.ctx())[0]);
    assert!(Regex::new(r"^[A-Z]:\\Program Files\\a\.exe$")
        .unwrap()
        .is_match(&first("%PROGRAMFILES%\\a.exe")));
    assert!(Regex::new(r"^[A-Z]:\\Program Files \(x86\)\\a\.exe$")
        .unwrap()
        .is_match(&first("%PROGRAMFILES(X86)%\\a.exe")));
    assert!(Regex::new(r"(?i)\\AppData\\Local\\a\.exe$")
        .unwrap()
        .is_match(&first("%LOCALAPPDATA%\\a.exe")));
    assert!(Regex::new(r"(?i)\\AppData\\Roaming\\a\.exe$")
        .unwrap()
        .is_match(&first("%APPDATA%\\a.exe")));
    assert_eq!(
        expand_rule_entry("%MyVar%\\a.exe", &f.ctx()),
        vec![PathBuf::from("D:\\Custom\\a.exe")]
    );
}

#[cfg(windows)]
#[test]
fn skips_rompath_entries_while_no_rom_folder_is_configured_and_expands_them_otherwise() {
    let f = Fixture::new();
    assert_eq!(
        expand_rule_entry("%ROMPATH%\\..\\RetroArch\\retroarch.exe", &f.ctx()),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        expand_rule_entry(
            "%ROMPATH%\\..\\RetroArch\\retroarch.exe",
            &ExpansionContext {
                roms_root: Some("D:\\Games\\ROMs\\".to_string()),
                ..f.ctx()
            }
        ),
        vec![PathBuf::from("D:\\Games\\RetroArch\\retroarch.exe")]
    );
    assert_eq!(
        expand_rule_entry("%UNKNOWN_VARIABLE%\\x.exe", &f.ctx()),
        Vec::<PathBuf>::new()
    );
}

// --- path helpers ----------------------------------------------------------------------------------------------

#[cfg(windows)]
#[tokio::test]
async fn parses_path_and_finds_executables_with_or_without_an_extension() {
    let f = Fixture::new();
    let exe = touch(&f.path_dir.join("retroarch.exe"));
    assert_eq!(
        path_dirs(&f.env(&[])),
        vec![f.path_dir.clone(), PathBuf::from("C:\\Windows\\System32")]
    );
    let mut searched: Vec<String> = Vec::new();
    assert_eq!(
        search_path("retroarch", &f.env(&[]), Some(&[]), Some(&mut searched)).await,
        Some(exe.clone())
    );
    assert_eq!(searched, vec![s(&exe)]);
    searched.clear();
    assert_eq!(
        search_path(
            "missing.exe",
            &f.env(&[]),
            Some(&[f.exe_dir.clone()]),
            Some(&mut searched)
        )
        .await,
        None
    );
    assert_eq!(
        searched,
        vec![
            s(&f.exe_dir.join("missing.exe")),
            s(&f.path_dir.join("missing.exe")),
            "C:\\Windows\\System32\\missing.exe".to_string()
        ]
    );
}

#[cfg(windows)]
#[tokio::test]
async fn matches_wildcard_file_names_in_static_paths() {
    let f = Fixture::new();
    let folder = join(&f.exe_dir, &["Emulators", "Dolphin-x64"]);
    touch(&folder.join("Dolphin.exe"));
    touch(&folder.join("DolphinQt2.exe"));
    let mut searched: Vec<String> = Vec::new();
    assert_eq!(
        match_static_path(folder.join("Dolphin*.exe"), &mut searched).await,
        Some(folder.join("Dolphin.exe"))
    );
    assert_eq!(
        match_static_path(folder.join("Nope*.exe"), &mut searched).await,
        None
    );
    assert_eq!(searched.len(), 2);
}

#[test]
fn parses_winregistryvalue_entries() {
    assert_eq!(
        parse_registry_value_entry("SOFTWARE\\Dolphin Emulator\\InstallDir|Dolphin.exe"),
        Some(RegistryValueEntry {
            key: "SOFTWARE\\Dolphin Emulator".to_string(),
            value_name: "InstallDir".to_string(),
            suffix: "Dolphin.exe".to_string()
        })
    );
    assert_eq!(
        parse_registry_value_entry("SOFTWARE\\Valve\\Steam\\SteamExe"),
        Some(RegistryValueEntry {
            key: "SOFTWARE\\Valve\\Steam".to_string(),
            value_name: "SteamExe".to_string(),
            suffix: String::new()
        })
    );
    assert_eq!(parse_registry_value_entry("nonsense"), None);
}

// --- createEmulatorResolver --------------------------------------------------------------------------------------

#[cfg(windows)]
#[tokio::test]
async fn prefers_a_settings_override_over_every_rule() {
    let f = Fixture::new();
    let wanted = touch(&join(f.dir(), &["My Emulators", "ra", "retroarch.exe"]));
    touch(&join(
        &f.exe_dir,
        &["Emulators", "RetroArch-Win64", "retroarch.exe"],
    ));
    f.settings
        .lock()
        .emulators
        .overrides
        .insert("RETROARCH".to_string(), s(&wanted));
    let status = f
        .resolver(ResolverOptions::default())
        .resolve_emulator("RETROARCH")
        .await;
    assert_eq!(status.path, Some(s(&wanted)));
    assert_eq!(status.found_by, Some(EmulatorStatusFoundBy::Override));
    assert_eq!(status.name, "RetroArch");
    assert!(status
        .download_url
        .as_deref()
        .unwrap_or("")
        .contains("retroarch"));
    assert_eq!(status.searched_paths, vec![s(&wanted)]);
}

#[cfg(windows)]
#[tokio::test]
async fn falls_back_to_the_rules_when_the_override_does_not_exist_and_records_every_checked_path() {
    let f = Fixture::new();
    let gone = join(f.dir(), &["gone", "retroarch.exe"]);
    f.settings
        .lock()
        .emulators
        .overrides
        .insert("RETROARCH".to_string(), s(&gone));
    let installed = touch(&join(
        &f.user_data_dir,
        &["Emulators", "RetroArch-Win64", "retroarch.exe"],
    ));
    let status = f
        .resolver(ResolverOptions::default())
        .resolve_emulator("RETROARCH")
        .await;
    assert_eq!(status.path, Some(s(&installed)));
    assert_eq!(status.found_by, Some(EmulatorStatusFoundBy::Rule));
    assert_eq!(status.searched_paths[0], s(&gone));
    assert!(status.searched_paths.contains(
        &"HKCU\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\retroarch.exe".to_string()
    ));
    assert!(status.searched_paths.contains(&s(&join(
        &f.exe_dir,
        &["Emulators", "RetroArch-Win64", "retroarch.exe"]
    ))));
    assert!(status.searched_paths.contains(&s(&installed)));
    // `coresDir: null` of TS: an emulator with cores whose folder was not found.
    assert_eq!(status.cores_dir, None);
    assert!(f.warned("override for RETROARCH does not exist"));
}

#[cfg(windows)]
#[tokio::test]
async fn uses_the_emulator_play_out_installed_after_an_override_and_before_the_rules() {
    let f = Fixture::new();
    let managed = touch(&join(
        &f.exe_dir,
        &["Emulation", "RetroArch", "retroarch.exe"],
    ));
    let core = touch(&join(
        &f.exe_dir,
        &["Emulation", "RetroArch", "cores", "mgba_libretro.dll"],
    ));
    touch(&join(
        &f.exe_dir,
        &["Emulators", "RetroArch-Win64", "retroarch.exe"],
    ));
    let lookups: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let r = f.resolver(ResolverOptions {
        managed: Some({
            let (lookups, managed) = (lookups.clone(), managed.clone());
            Arc::new(move |id: &str| {
                lookups.lock().push(id.to_string());
                (id == "RETROARCH").then(|| managed.clone())
            })
        }),
        ..ResolverOptions::default()
    });
    let status = r.resolve_emulator("RETROARCH").await;
    assert_eq!(status.path, Some(s(&managed)));
    assert_eq!(status.found_by, Some(EmulatorStatusFoundBy::Playout));
    assert_eq!(status.searched_paths, vec![s(&managed)]);
    assert_eq!(
        status.cores_dir,
        Some(s(&join(&f.exe_dir, &["Emulation", "RetroArch", "cores"])))
    );
    assert_eq!(
        r.resolve_core("RETROARCH", "mgba_libretro.dll").await.path,
        Some(s(&core))
    );

    // Cached like any other result.
    let before = lookups.lock().len();
    r.resolve_emulator("RETROARCH").await;
    assert_eq!(lookups.lock().len(), before);

    // A user override still wins.
    let wanted = touch(&join(f.dir(), &["Mine", "retroarch.exe"]));
    f.settings
        .lock()
        .emulators
        .overrides
        .insert("RETROARCH".to_string(), s(&wanted));
    r.invalidate();
    let status = r.resolve_emulator("RETROARCH").await;
    assert_eq!(status.path, Some(s(&wanted)));
    assert_eq!(status.found_by, Some(EmulatorStatusFoundBy::Override));
}

#[cfg(windows)]
#[tokio::test]
async fn falls_back_to_the_rules_when_the_installed_emulator_is_gone() {
    let f = Fixture::new();
    let installed = touch(&join(
        &f.exe_dir,
        &["Emulators", "RetroArch-Win64", "retroarch.exe"],
    ));
    let gone = join(&f.exe_dir, &["Emulation", "RetroArch", "retroarch.exe"]);
    let status = f
        .resolver(ResolverOptions {
            managed: Some({
                let gone = gone.clone();
                Arc::new(move |_id: &str| Some(gone.clone()))
            }),
            ..ResolverOptions::default()
        })
        .resolve_emulator("RETROARCH")
        .await;
    assert_eq!(status.path, Some(s(&installed)));
    assert_eq!(status.found_by, Some(EmulatorStatusFoundBy::Rule));
    assert_eq!(status.searched_paths[0], s(&gone));
}

#[cfg(windows)]
#[tokio::test]
async fn searches_path_only_after_the_static_paths() {
    let f = Fixture::new();
    let on_path = touch(&f.path_dir.join("retroarch.exe"));
    assert_eq!(
        f.resolver(ResolverOptions::default())
            .resolve_emulator("RETROARCH")
            .await
            .path,
        Some(s(&on_path))
    );
    let installed = touch(&join(
        &f.exe_dir,
        &["Emulators", "RetroArch-Win64", "retroarch.exe"],
    ));
    let fresh = f.resolver(ResolverOptions::default());
    assert_eq!(
        fresh.resolve_emulator("RETROARCH").await.path,
        Some(s(&installed))
    );
}

#[cfg(windows)]
#[tokio::test]
async fn reports_a_missing_emulator_with_everything_it_looked_at() {
    let f = Fixture::new();
    let status = f
        .resolver(ResolverOptions::default())
        .resolve_emulator("DOLPHIN")
        .await;
    assert_eq!(status.path, None);
    assert_eq!(status.found_by, None);
    for looked_at in [
        "HKCU\\SOFTWARE\\Dolphin Emulator\\InstallDir".to_string(),
        "HKLM\\SOFTWARE\\Dolphin Emulator\\InstallDir".to_string(),
        s(&join(
            &f.exe_dir,
            &["Emulators", "Dolphin-x64", "Dolphin*.exe"],
        )),
        s(&join(
            &f.user_data_dir,
            &["Emulators", "Dolphin-x64", "Dolphin*.exe"],
        )),
    ] {
        assert!(status.searched_paths.contains(&looked_at), "{looked_at}");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn uses_registry_rules_app_paths_and_arbitrary_values_through_the_injected_reader() {
    let f = Fixture::new();
    let dolphin = touch(&join(f.dir(), &["Dolphin Install", "Dolphin.exe"]));
    let ra = touch(&join(f.dir(), &["RA From Registry", "retroarch.exe"]));
    let reads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let read_registry: RegistryReader = {
        let reads = reads.clone();
        let install_dir = format!("{}\\", s(&join(f.dir(), &["Dolphin Install"])));
        let ra = s(&ra);
        Arc::new(
            move |hive: RegistryHiveName, key: &str, value_name: &str| -> RegistryRead {
                reads.lock().push(format!("{hive}\\{key}\\{value_name}"));
                let value = if hive.as_str() == "HKLM"
                    && key == "SOFTWARE\\Dolphin Emulator"
                    && value_name == "InstallDir"
                {
                    Some(install_dir.clone())
                } else if hive.as_str() == "HKCU"
                    && key.ends_with("App Paths\\retroarch.exe")
                    && value_name.is_empty()
                {
                    Some(format!("\"{ra}\""))
                } else {
                    None
                };
                async move { Ok(value) }.boxed()
            },
        )
    };
    let r = f.resolver(ResolverOptions {
        read_registry: Some(read_registry),
        ..ResolverOptions::default()
    });
    assert_eq!(r.resolve_emulator("DOLPHIN").await.path, Some(s(&dolphin)));
    assert_eq!(r.resolve_emulator("RETROARCH").await.path, Some(s(&ra)));
    assert!(!reads.lock().is_empty());
}

#[cfg(windows)]
#[tokio::test]
async fn caches_results_for_60_s_and_invalidates_on_demand() {
    let f = Fixture::new();
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let reads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let read_registry: RegistryReader = {
        let reads = reads.clone();
        Arc::new(
            move |hive: RegistryHiveName, key: &str, _value_name: &str| -> RegistryRead {
                reads.lock().push(format!("{hive}\\{key}"));
                async { Ok(None) }.boxed()
            },
        )
    };
    let r = f.resolver(ResolverOptions {
        read_registry: Some(read_registry),
        now: Some({
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        }),
        ..ResolverOptions::default()
    });
    r.resolve_emulator("DOLPHIN").await;
    let after_first = reads.lock().len();
    r.resolve_emulator("DOLPHIN").await;
    assert_eq!(reads.lock().len(), after_first);
    clock.fetch_add(59_000, Ordering::SeqCst);
    r.resolve_emulator("DOLPHIN").await;
    assert_eq!(reads.lock().len(), after_first);
    clock.fetch_add(2_000, Ordering::SeqCst);
    r.resolve_emulator("DOLPHIN").await;
    assert_eq!(reads.lock().len(), after_first * 2);
    r.invalidate();
    r.resolve_emulator("DOLPHIN").await;
    assert_eq!(reads.lock().len(), after_first * 3);
}

#[cfg(windows)]
#[tokio::test]
async fn resolves_retro_arch_cores_from_retroarch_dir_cores_unless_settings_point_elsewhere() {
    let f = Fixture::new();
    let retroarch = touch(&join(
        &f.exe_dir,
        &["Emulators", "RetroArch-Win64", "retroarch.exe"],
    ));
    let core = touch(&join(
        &f.exe_dir,
        &[
            "Emulators",
            "RetroArch-Win64",
            "cores",
            "snes9x_libretro.dll",
        ],
    ));
    let r = f.resolver(ResolverOptions::default());
    let status = r.resolve_emulator("RETROARCH").await;
    assert_eq!(status.path, Some(s(&retroarch)));
    assert_eq!(
        status.cores_dir,
        Some(s(&join(
            &f.exe_dir,
            &["Emulators", "RetroArch-Win64", "cores"]
        )))
    );
    assert_eq!(
        r.resolve_core("RETROARCH", "snes9x_libretro.dll").await,
        CoreResolution {
            path: Some(s(&core)),
            core_file: "snes9x_libretro.dll".to_string(),
            searched_paths: vec![s(&core)]
        }
    );
    let missing = r.resolve_core("RETROARCH", "\\mesen_libretro.dll").await;
    assert_eq!(missing.path, None);
    assert_eq!(missing.core_file, "mesen_libretro.dll");
    assert_eq!(
        missing.searched_paths,
        vec![s(&join(
            &f.exe_dir,
            &[
                "Emulators",
                "RetroArch-Win64",
                "cores",
                "mesen_libretro.dll"
            ]
        ))]
    );

    let custom = touch(&join(f.dir(), &["My Cores", "mesen_libretro.dll"]));
    f.settings.lock().emulators.cores_dir = Some(s(&join(f.dir(), &["My Cores"])));
    r.invalidate();
    let found = r.resolve_core("RETROARCH", "mesen_libretro.dll").await;
    assert_eq!(found.path, Some(s(&custom)));
    assert_eq!(found.searched_paths[0], s(&custom));
    assert_eq!(
        r.resolve_emulator("RETROARCH").await.cores_dir,
        Some(s(&join(f.dir(), &["My Cores"])))
    );
}

#[cfg(windows)]
#[tokio::test]
async fn resolves_everything_in_rule_order_plus_override_only_ids() {
    let f = Fixture::new();
    let custom = touch(&join(f.dir(), &["custom", "thing.exe"]));
    f.settings
        .lock()
        .emulators
        .overrides
        .insert("CUSTOM".to_string(), s(&custom));
    let all = f.resolver(ResolverOptions::default()).resolve_all().await;
    assert_eq!(
        all.iter().map(|st| st.id.as_str()).collect::<Vec<_>>(),
        vec!["RETROARCH", "DOLPHIN", "PCSX2", "CUSTOM"]
    );
    assert_eq!(all[3].id, "CUSTOM");
    assert_eq!(all[3].name, "CUSTOM");
    assert_eq!(all[3].path, Some(s(&custom)));
    assert_eq!(all[3].found_by, Some(EmulatorStatusFoundBy::Override));
    assert_eq!(all[2].searched_paths.len(), 2);
}

/// Not in the TS tests: a promise runs on when its caller is gone, so a resolution must too (else a later caller
/// would finish it with the settings of back then).
#[tokio::test]
async fn finishes_a_resolution_whose_caller_went_away() {
    let f = Fixture::new();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let reads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let read_registry: RegistryReader = {
        let (gate, reads) = (gate.clone(), reads.clone());
        Arc::new(
            move |hive: RegistryHiveName, key: &str, _value_name: &str| -> RegistryRead {
                reads.lock().push(format!("{hive}\\{key}"));
                let gate = gate.clone();
                async move {
                    gate.acquire_owned().await?.forget();
                    Ok(None)
                }
                .boxed()
            },
        )
    };
    let r = f.resolver(ResolverOptions {
        read_registry: Some(read_registry),
        ..ResolverOptions::default()
    });
    let wait = std::time::Duration::from_millis(50);
    assert!(tokio::time::timeout(wait, r.resolve_emulator("DOLPHIN"))
        .await
        .is_err());
    assert_eq!(reads.lock().len(), 1);
    gate.add_permits(2);
    // The second hive is read after the first one answered, with nobody waiting.
    for _ in 0..100 {
        if reads.lock().len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(reads.lock().len(), 2);
}
