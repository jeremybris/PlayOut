// Port of src/main/providers/manual.test.ts.
//
// PORT-NOTE: the TS file mocked `../logger` with a silent one; here the provider is handed `Logger::silent()`.
// The tests that walk the fixture or run PowerShell are Windows-only, as the TS ones were in practice (the fixture
// is made of `*.exe` files under backslash paths, and addGame reads C:\Windows\System32\notepad.exe).

use super::manual::*;

fn candidate(relative_path: &str, size: u64) -> ExeCandidate {
    let parts: Vec<&str> = relative_path.split('\\').collect();
    ExeCandidate {
        path: format!("C:\\Games\\X\\{relative_path}"),
        relative_path: relative_path.to_string(),
        name: parts[parts.len() - 1].to_string(),
        size,
        depth: parts.len() - 1,
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

// --- tokenizeArgs ----------------------------------------------------------------------------------------------------

#[test]
fn tokenize_args_splits_on_whitespace_and_honours_quotes() {
    assert_eq!(tokenize_args(Some("")), Vec::<String>::new());
    assert_eq!(tokenize_args(None), Vec::<String>::new());
    assert_eq!(
        tokenize_args(Some("  -windowed   -w 1920 ")),
        strings(&["-windowed", "-w", "1920"])
    );
    assert_eq!(
        tokenize_args(Some("-config \"C:\\My Games\\cfg.ini\" --name='Jane Doe'")),
        strings(&["-config", "C:\\My Games\\cfg.ini", "--name=Jane Doe"])
    );
    assert_eq!(
        tokenize_args(Some("say \\\"hi\\\" \"a \\\"quoted\\\" word\"")),
        strings(&["say", "\"hi\"", "a \"quoted\" word"])
    );
    assert_eq!(tokenize_args(Some("\"\" x")), strings(&["", "x"]));
}

// --- titles ----------------------------------------------------------------------------------------------------------

#[test]
fn titles_cleans_version_info_strings_and_rejects_junk() {
    let clean = |value: &str| clean_version_info_title(Some(value));
    assert_eq!(
        clean("Command & Conquer(TM) Remastered Collection Client").as_deref(),
        Some("Command & Conquer Remastered Collection")
    );
    assert_eq!(
        clean("NINJA GAIDEN 2 Black Application").as_deref(),
        Some("NINJA GAIDEN 2 Black")
    );
    assert_eq!(
        clean("Call of Duty®: Modern Warfare® III").as_deref(),
        Some("Call of Duty: Modern Warfare III")
    );
    assert_eq!(clean("skate.™").as_deref(), Some("skate"));
    assert_eq!(
        clean("  Kingdom Come:   Deliverance II ").as_deref(),
        Some("Kingdom Come: Deliverance II")
    );
    assert_eq!(clean(""), None);
    assert_eq!(clean_version_info_title(None), None);
    assert_eq!(clean("TODO: <File description>"), None);
    assert_eq!(clean("X-Ray Monolith Engine"), None);
    assert_eq!(clean("NTE Launcher"), None);
    assert_eq!(clean("Unity Player"), None);
    assert_eq!(clean("Microsoft® Windows® Operating System"), None);
    assert_eq!(clean("sputm90r"), None);
    assert_eq!(clean("game.exe"), None);
}

#[test]
fn titles_resolves_titles_from_version_info_folder_name_and_file_name_in_that_order() {
    let info = |description: Option<&str>, product: Option<&str>| ExeVersionInfo {
        description: description.map(str::to_string),
        product: product.map(str::to_string),
    };
    assert_eq!(
        resolve_title(&info(Some("Factorio"), Some("Factorio")), "factorio", None),
        "Factorio"
    );
    assert_eq!(
        resolve_title(
            &info(Some(""), Some("The Witcher 3: Wild Hunt")),
            "witcher3",
            Some("The Witcher 3 Wild Hunt")
        ),
        "The Witcher 3: Wild Hunt"
    );
    assert_eq!(
        resolve_title(&info(None, None), "Spel2", Some("Spelunky 2")),
        "Spelunky 2"
    );
    assert_eq!(resolve_title(&info(None, None), "Spel2", None), "Spel2");
    // a description that only repeats the file name loses to the folder name
    assert_eq!(
        resolve_title(
            &info(Some("FalloutNV"), None),
            "FalloutNV",
            Some("Fallout New Vegas")
        ),
        "Fallout New Vegas"
    );
    assert_eq!(
        resolve_title(&info(Some("skate.™"), None), "Skate", Some("Skate")),
        "Skate"
    );
    assert_eq!(
        resolve_title(
            &info(Some("X-Ray Monolith Engine"), Some("X-Ray Monolith Engine")),
            "AnomalyDX11",
            Some("S.T.A.L.K.E.R. GAMMA")
        ),
        "S.T.A.L.K.E.R. GAMMA"
    );
    assert_eq!(clean_folder_title("Super_Game [GOG] v1.2.3"), "Super Game");
    assert_eq!(
        clean_folder_title("Sid Meier's Civilization IV Beyond the Sword"),
        "Sid Meier's Civilization IV Beyond the Sword"
    );
}

// --- executable heuristics -------------------------------------------------------------------------------------------

#[test]
fn executable_heuristics_excludes_installers_redistributables_crash_handlers_and_helpers() {
    for name in [
        "unins000.exe",
        "setup.exe",
        "UbisoftConnectInstaller.exe",
        "vc_redist.x64.exe",
        "vcredist_x86.exe",
        "DXSETUP.exe",
        "UnityCrashHandler64.exe",
        "CrashReportClient.exe",
        "crash_reporter.exe",
        "BsSndRpt64.exe",
        "BugSplatHD64.exe",
        "crashpad_handler.exe",
        "createdump.exe",
        "EpicWebHelper.exe",
        "NTEGlobalUpdate.exe",
        "notification_helper.exe",
        "python.exe",
        "QtWebEngineProcess.exe",
        "EAAntiCheat.GameServiceLauncher.exe",
        "codinstallcleaner.exe",
        "cleanup.exe",
        "NTEGlobalErrRep.exe",
        "GameConfigurator.exe",
        "notification_helper.exe",
        "zsyncmake.exe",
    ] {
        assert!(is_excluded_executable(name), "{name}");
    }
    let station = "Installation01.exe".replace("Installation", "Station");
    for name in [
        "Hades.exe",
        "factorio.exe",
        "Crash Bandicoot.exe",
        "Driver.exe",
        station.as_str(),
    ] {
        assert!(!is_excluded_executable(name), "{name}");
    }
}

#[test]
fn executable_heuristics_deprioritizes_launchers_servers_editors_and_tools() {
    let mod_tool = "twmm.exe".replace("twmm", "ModTool");
    for name in [
        "launcher.exe",
        "FalloutNVLauncher.exe",
        "bootstrapper.exe",
        "f4se_loader.exe",
        "WorldEditor.exe",
        "ReSkateServer.exe",
        "Civ4BeyondSword_PitBoss.exe",
        "TestApp2620m.exe",
        mod_tool.as_str(),
    ] {
        assert!(is_deprioritized_executable(name), "{name}");
    }
    assert!(!is_deprioritized_executable("Warhammer3.exe"));
    assert!(!is_deprioritized_executable("StarTrek.exe"));
}

#[test]
fn executable_heuristics_matches_executable_names_against_the_folder_name() {
    assert_eq!(normalize_exe_stem("Palworld-Win64-Shipping"), "palworld");
    assert_eq!(normalize_exe_stem("DOOMEternalx64vk"), "doometernal");
    assert_eq!(name_match_score("Hogwarts Legacy", "HogwartsLegacy.exe"), 3);
    assert_eq!(
        name_match_score("Mafia Definitive Edition", "mafiadefinitiveedition.exe"),
        3
    );
    assert_eq!(
        name_match_score("RESIDENT EVIL 4  BIOHAZARD RE4", "re4.exe"),
        2
    );
    assert_eq!(
        name_match_score("KingdomComeDeliverance2", "KingdomCome.exe"),
        2
    );
    assert_eq!(name_match_score("EARTH DEFENSE FORCE 6", "EDF6.exe"), 2);
    assert_eq!(name_match_score("Call of Duty", "CoDSP.exe"), 2);
    assert_eq!(name_match_score("Call of Duty", "CoDUOMP.exe"), 1);
    assert_eq!(name_match_score("Destroy All Humans!", "DH.exe"), 1);
    assert_eq!(
        name_match_score("Goat Simulator Remastered", "Goatsim_UE4.exe"),
        1
    );
}

#[test]
fn executable_heuristics_ranks_the_main_executable_first() {
    let picked = |folder: &str, candidates: &[ExeCandidate]| -> Option<String> {
        pick_executable(folder, candidates).map(|c| c.relative_path)
    };
    // Unreal layout: the small bootstrapper at the root beats the big shipping exe
    assert_eq!(
        picked(
            "Destroy All Humans!",
            &[
                candidate("DH.exe", 300),
                candidate("DH\\Binaries\\Win64\\DH-Win64-Shipping.exe", 900),
            ]
        )
        .as_deref(),
        Some("DH.exe")
    );
    // the folder-name match beats a bigger launcher
    assert_eq!(
        picked(
            "Mafia Definitive Edition",
            &[
                candidate("launcher.exe", 800),
                candidate("mafiadefinitiveedition.exe", 600),
            ]
        )
        .as_deref(),
        Some("mafiadefinitiveedition.exe")
    );
    // same name everywhere: root, then x64 over x86
    assert_eq!(
        rank_candidates(
            "Hades",
            &[
                candidate("x86\\Hades.exe", 200),
                candidate("x64\\Hades.exe", 200),
                candidate("Hades.exe", 200),
            ]
        )
        .into_iter()
        .map(|c| c.relative_path)
        .collect::<Vec<_>>(),
        strings(&["Hades.exe", "x64\\Hades.exe", "x86\\Hades.exe"])
    );
    // nothing matches: bin folders first, then the largest file, tools last
    assert_eq!(
        picked(
            "Some Indie Thing",
            &[
                candidate("a.exe", 10),
                candidate("b.exe", 300),
                candidate("tool.exe", 900),
            ]
        )
        .as_deref(),
        Some("b.exe")
    );
    assert_eq!(
        picked(
            "Total War WARHAMMER III",
            &[
                candidate("Warhammer3.exe", 227082),
                candidate("launcher\\launcher.exe", 48462),
                candidate("twmm\\twmm.exe", 1921),
            ]
        )
        .as_deref(),
        Some("Warhammer3.exe")
    );
    // a launcher is still picked when it is all there is
    assert_eq!(
        picked(
            "Minecraft Launcher",
            &[candidate("MinecraftLauncher.exe", 100)]
        )
        .as_deref(),
        Some("MinecraftLauncher.exe")
    );
    // excluded and empty files never win
    assert_eq!(
        pick_executable(
            "Steamworks Shared",
            &[candidate(
                "_CommonRedist\\vcredist\\2019\\VC_redist.x64.exe",
                500
            )]
        ),
        None
    );
    assert_eq!(pick_executable("Zero", &[candidate("Zero.exe", 0)]), None);
}

// --- the tests on real files -----------------------------------------------------------------------------------------

#[cfg(windows)]
mod on_disk {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use indexmap::IndexMap;
    use parking_lot::Mutex;
    use playout_shared::defaults::default_settings;
    use playout_shared::types::{Game, LaunchSpec, ScannedGame, SourceId, TrackingSpec};
    use serde_json::json;

    use super::super::manual::*;
    use super::super::types::{ManualGameInput, ScanContext};
    use crate::host::testing::TempDir;
    use crate::logger::Logger;

    const NOTEPAD: &str = "C:\\Windows\\System32\\notepad.exe";

    /// Fake executables: empty-content files of the given sizes (KB) under the temp library root.
    const FIXTURE: &[(&str, usize)] = &[
        ("Hades\\Hades.exe", 200),
        ("Hades\\x64\\Hades.exe", 200),
        ("Hades\\x86\\Hades.exe", 200),
        ("Hades\\UnityCrashHandler64.exe", 100),
        ("Hades\\unins000.exe", 50),
        ("Destroy All Humans!\\DH.exe", 300),
        (
            "Destroy All Humans!\\DH\\Binaries\\Win64\\DH-Win64-Shipping.exe",
            900,
        ),
        (
            "Destroy All Humans!\\Engine\\Binaries\\Win64\\CrashReportClient.exe",
            500,
        ),
        ("Mafia Definitive Edition\\launcher.exe", 800),
        ("Mafia Definitive Edition\\mafiadefinitiveedition.exe", 600),
        (
            "Mafia Definitive Edition\\_CustomRedists\\vc_redist.x64.exe",
            400,
        ),
        ("Some Indie Thing\\a.exe", 10),
        ("Some Indie Thing\\b.exe", 300),
        ("Some Indie Thing\\tool.exe", 900),
        ("Minecraft Launcher\\MinecraftLauncher.exe", 100),
        ("Call of Duty\\CoDSP.exe", 596),
        ("Call of Duty\\CoDUOMP.exe", 678),
        ("Call of Duty\\TestApp2620m.exe", 652),
        ("Factorio\\bin\\x64\\factorio.exe", 500),
        (
            "Steamworks Shared\\_CommonRedist\\vcredist\\2019\\VC_redist.x64.exe",
            500,
        ),
        ("Deep\\l1\\l2\\l3\\l4\\game.exe", 100),
        (".hidden\\secret.exe", 100),
        ("Empty Game\\readme.txt", 1),
    ];

    /// The temp library root with the fixture in it (TS `beforeAll` / `afterAll`: made per test here, removed when
    /// dropped).
    struct Fixture {
        dir: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = TempDir::new("playout-manual-");
            for (relative, kb) in FIXTURE {
                let file = dir.path().join(relative);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, vec![0u8; kb * 1024]).unwrap();
            }
            Fixture { dir }
        }

        fn root(&self) -> &Path {
            self.dir.path()
        }

        fn icon_dir(&self) -> PathBuf {
            self.root().join("icons")
        }

        /// `join(root, ...parts)` as text.
        fn join(&self, parts: &[&str]) -> String {
            let mut path = self.root().to_path_buf();
            for part in parts {
                path.push(part);
            }
            text(&path)
        }

        fn provider(&self, games: Vec<Game>) -> ManualGameProvider {
            create_manual_provider(ManualProviderDeps {
                library: Arc::new(move || games.clone()),
                log: Logger::silent(),
                icon_dir: Some(self.icon_dir()),
            })
        }
    }

    fn text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn png_size(buffer: &[u8]) -> (u32, u32) {
        let be = |at: usize| {
            u32::from_be_bytes([buffer[at], buffer[at + 1], buffer[at + 2], buffer[at + 3]])
        };
        (be(16), be(20))
    }

    const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

    #[tokio::test]
    async fn executable_heuristics_collects_executables_three_levels_deep_and_skips_hidden_and_support_folders(
    ) {
        let fixture = Fixture::new();
        let root = fixture.root();
        let mut found: Vec<String> = collect_executables(root.join("Destroy All Humans!"), None)
            .await
            .into_iter()
            .map(|c| c.relative_path)
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![
                "DH.exe".to_string(),
                "DH\\Binaries\\Win64\\DH-Win64-Shipping.exe".to_string()
            ]
        );
        assert_eq!(collect_executables(root.join("Deep"), None).await, vec![]);
        assert_eq!(
            collect_executables(root.join("Mafia Definitive Edition"), None)
                .await
                .len(),
            2
        );
        assert_eq!(
            collect_executables(root.join("missing"), None).await,
            vec![]
        );
        let all = collect_executables(root, Some(4)).await;
        assert!(!all.iter().any(|c| c.relative_path.starts_with(".hidden")));
        let factorio = all
            .iter()
            .find(|c| c.name == "factorio.exe")
            .expect("factorio.exe is found");
        assert_eq!(factorio.relative_path, "Factorio\\bin\\x64\\factorio.exe");
        assert_eq!(factorio.depth, 3);
        assert_eq!(factorio.size, 500 * 1024);
    }

    /// Not in the TS file: Node's `join` normalizes what it returns, so a folder written with slashes (as some stores
    /// record it) still gives paths with the platform's separator.
    #[tokio::test]
    async fn collects_normalized_paths_from_a_folder_written_with_slashes() {
        let fixture = Fixture::new();
        let dir = fixture.join(&["Factorio"]).replace('\\', "/") + "/";
        let found = collect_executables(&dir, None).await;
        assert_eq!(
            found.iter().map(|c| c.path.clone()).collect::<Vec<_>>(),
            vec![fixture.join(&["Factorio", "bin", "x64", "factorio.exe"])]
        );
        assert_eq!(found[0].relative_path, "bin\\x64\\factorio.exe");
    }

    #[tokio::test]
    async fn scan_folder_returns_one_game_per_game_folder_of_a_library_root() {
        let fixture = Fixture::new();
        let provider = fixture.provider(Vec::new());
        let games = provider.scan_folder(&text(fixture.root())).await;
        let by_title: IndexMap<String, ScannedGame> =
            games.into_iter().map(|g| (g.title.clone(), g)).collect();
        let mut titles: Vec<&str> = by_title.keys().map(String::as_str).collect();
        titles.sort();
        assert_eq!(
            titles,
            vec![
                "Call of Duty",
                "Destroy All Humans!",
                "Factorio",
                "Hades",
                "Mafia Definitive Edition",
                "Minecraft Launcher",
                "Some Indie Thing"
            ]
        );
        let exe_of = |title: &str| by_title[title].exe_path.clone();
        assert_eq!(exe_of("Hades"), Some(fixture.join(&["Hades", "Hades.exe"])));
        assert_eq!(
            exe_of("Destroy All Humans!"),
            Some(fixture.join(&["Destroy All Humans!", "DH.exe"]))
        );
        assert_eq!(
            exe_of("Mafia Definitive Edition"),
            Some(fixture.join(&["Mafia Definitive Edition", "mafiadefinitiveedition.exe"]))
        );
        assert_eq!(
            exe_of("Some Indie Thing"),
            Some(fixture.join(&["Some Indie Thing", "b.exe"]))
        );
        assert_eq!(
            exe_of("Call of Duty"),
            Some(fixture.join(&["Call of Duty", "CoDSP.exe"]))
        );
        assert_eq!(
            exe_of("Factorio"),
            Some(fixture.join(&["Factorio", "bin", "x64", "factorio.exe"]))
        );

        let hades = &by_title["Hades"];
        assert_eq!(hades.source, SourceId::Manual);
        assert_eq!(hades.platform_id, "pc");
        assert_eq!(
            hades.external_id,
            fixture.join(&["Hades", "Hades.exe"]).to_lowercase()
        );
        assert_eq!(hades.install_dir, Some(fixture.join(&["Hades"])));
        assert_eq!(
            hades.launch,
            LaunchSpec::Exec {
                file: fixture.join(&["Hades", "Hades.exe"]),
                args: vec![],
                cwd: Some(fixture.join(&["Hades"])),
            }
        );
        assert_eq!(hades.tracking, TrackingSpec::Spawned);
    }

    #[tokio::test]
    async fn scan_folder_treats_a_folder_with_the_executable_at_its_root_or_under_bin_as_a_single_game(
    ) {
        let fixture = Fixture::new();
        let provider = fixture.provider(Vec::new());
        let hades = provider.scan_folder(&fixture.join(&["Hades"])).await;
        assert_eq!(
            hades.iter().map(|g| g.exe_path.clone()).collect::<Vec<_>>(),
            vec![Some(fixture.join(&["Hades", "Hades.exe"]))]
        );
        let factorio = provider.scan_folder(&fixture.join(&["Factorio"])).await;
        assert_eq!(
            factorio
                .iter()
                .map(|g| (g.title.clone(), g.exe_path.clone()))
                .collect::<Vec<_>>(),
            vec![(
                "Factorio".to_string(),
                Some(fixture.join(&["Factorio", "bin", "x64", "factorio.exe"]))
            )]
        );
        assert_eq!(
            provider
                .scan_folder(&fixture.join(&["Steamworks Shared"]))
                .await,
            vec![]
        );
        assert_eq!(
            provider.scan_folder(&fixture.join(&["Empty Game"])).await,
            vec![]
        );
        assert_eq!(
            provider
                .scan_folder(&fixture.join(&["does-not-exist"]))
                .await,
            vec![]
        );
    }

    #[tokio::test]
    async fn add_game_reads_the_title_from_the_version_info_and_extracts_the_largest_icon_as_png() {
        let fixture = Fixture::new();
        let provider = fixture.provider(Vec::new());
        let game = provider
            .add_game(ManualGameInput {
                exe_path: NOTEPAD.to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(game.title, "Notepad");
        assert_eq!(game.external_id, NOTEPAD.to_lowercase());
        assert_eq!(game.install_dir.as_deref(), Some("C:\\Windows\\System32"));
        assert_eq!(game.exe_path.as_deref(), Some(NOTEPAD));
        assert_eq!(
            game.launch,
            LaunchSpec::Exec {
                file: NOTEPAD.to_string(),
                args: vec![],
                cwd: Some("C:\\Windows\\System32".to_string()),
            }
        );
        assert_eq!(game.tracking, TrackingSpec::Spawned);
        let icon = game
            .local_media
            .as_ref()
            .and_then(|media| media.get(&playout_shared::types::MediaKind::Icon))
            .cloned()
            .expect("an icon was extracted");
        assert_eq!(
            icon,
            text(&icon_path_for(NOTEPAD, Some(&fixture.icon_dir())))
        );
        // /[\\/][0-9a-f]{40}\.png$/
        let file_name = icon.rsplit(['\\', '/']).next().unwrap();
        assert_ne!(file_name, icon);
        let hash = file_name.strip_suffix(".png").expect("a .png file");
        assert_eq!(hash.len(), 40);
        assert!(hash
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        let png = std::fs::read(&icon).unwrap();
        assert_eq!(&png[..8], &PNG_SIGNATURE);
        let (width, height) = png_size(&png);
        assert!(width >= 48);
        assert_eq!(height, width);
    }

    #[tokio::test]
    async fn add_game_keeps_an_explicit_title_tokenizes_arguments_and_honours_the_working_directory(
    ) {
        let fixture = Fixture::new();
        let provider = fixture.provider(Vec::new());
        let game = provider
            .add_game(ManualGameInput {
                exe_path: NOTEPAD.to_lowercase(),
                title: Some("  My Notepad ".to_string()),
                args: Some("-a \"b c\"".to_string()),
                cwd: Some("C:\\Windows".to_string()),
            })
            .await
            .unwrap();
        assert_eq!(game.title, "My Notepad");
        assert_eq!(game.external_id, NOTEPAD.to_lowercase());
        assert_eq!(
            game.launch,
            LaunchSpec::Exec {
                file: NOTEPAD.to_lowercase(),
                args: vec!["-a".to_string(), "b c".to_string()],
                cwd: Some("C:\\Windows".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn add_game_rejects_a_missing_executable() {
        let fixture = Fixture::new();
        let provider = fixture.provider(Vec::new());
        let err = provider
            .add_game(ManualGameInput {
                exe_path: fixture.join(&["nope.exe"]),
                ..Default::default()
            })
            .await
            .expect_err("a missing executable is refused");
        assert!(err.to_string().contains("Executable not found"), "{err}");
    }

    #[tokio::test]
    async fn scan_installed_reports_only_the_manual_games_whose_executable_still_exists() {
        let fixture = Fixture::new();
        let manual = |exe_path: &str, title: &str| -> Game {
            let dir = text(Path::new(exe_path).parent().unwrap());
            serde_json::from_value(json!({
                "id": format!("manual:{}", exe_path.to_lowercase()),
                "source": "manual",
                "externalId": exe_path.to_lowercase(),
                "platformId": "pc",
                "title": title,
                "sortTitle": title.to_lowercase(),
                "installed": true,
                "installDir": dir,
                "exePath": exe_path,
                "launch": { "kind": "exec", "file": exe_path, "args": [], "cwd": dir },
                "tracking": { "mode": "spawned" },
                "hidden": false,
                "favorite": false,
                "playtimeMinutes": 0,
                "playCount": 0,
                "addedAt": "2026-01-01T00:00:00.000Z",
                "metadata": {},
                "media": {},
                "metadataStatus": "none",
                "user": {}
            }))
            .expect("a Game record")
        };
        let games = vec![
            manual(NOTEPAD, "Notepad"),
            manual(&fixture.join(&["gone.exe"]), "Gone"),
            Game {
                source: SourceId::Steam,
                ..manual(NOTEPAD, "Steam thing")
            },
        ];
        let provider = fixture.provider(games);
        let progress: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = progress.clone();
        let result = provider
            .scan_installed(&ScanContext {
                settings: default_settings(),
                log: Logger::silent(),
                resources_dir: fixture.root().to_path_buf(),
                progress: Arc::new(move |n: usize, _message: Option<&str>| seen.lock().push(n)),
            })
            .await;
        assert_eq!(
            result.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(),
            vec!["Notepad"]
        );
        assert_eq!(result[0].source, SourceId::Manual);
        assert_eq!(result[0].external_id, NOTEPAD.to_lowercase());
        assert_eq!(result[0].exe_path.as_deref(), Some(NOTEPAD));
        assert_eq!(result[0].tracking, TrackingSpec::Spawned);
        assert_eq!(*progress.lock(), vec![1]);
        assert!(provider.detect_client().await.installed);
        assert_eq!(provider.detect_client().await.path, None);
        assert_eq!(provider.detect_client().await.version, None);
        assert_eq!(
            provider
                .platforms()
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["pc"]
        );
    }
}
