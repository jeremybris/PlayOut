// Port of src/main/emulation/launch-command.test.ts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    EmulatorCommand, EmulatorStatus, EmulatorStatusFoundBy, Game, LaunchError, LaunchErrorKind,
    LaunchSpec, Settings, SystemDefinition,
};
use serde_json::json;

use super::find_rules::CoreResolution;
use super::launch_command::{
    escape_cmd_specials, launches_with, resolve_launch_command, select_command, tokenize,
    LaunchCommandDeps, LaunchEmulatorResolver, ReadShortcut, ShortcutLink,
};
use super::systems::load_system_catalog;
use super::types::{LaunchResolution, ResolvedLaunch};
use crate::logger::create_logger;
use crate::util::paths::known_folders;

/// What the logger wrote while a test ran (the TS `warnings` and `infos` arrays): the lines of this thread.
#[derive(Clone, Default)]
struct Logs {
    warnings: Arc<Mutex<Vec<String>>>,
    infos: Arc<Mutex<Vec<String>>>,
}

impl Logs {
    fn warnings(&self) -> Vec<String> {
        self.warnings.lock().clone()
    }

    fn infos(&self) -> Vec<String> {
        self.infos.lock().clone()
    }
}

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

struct Capture(Logs);

impl tracing::Subscriber for Capture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        let level = *event.metadata().level();
        if level == tracing::Level::WARN {
            self.0.warnings.lock().push(message.0);
        } else if level == tracing::Level::INFO {
            self.0.infos.lock().push(message.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// The test's runtime runs on this thread alone, so the lines logged while the guard lives come here.
fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let guard = tracing::subscriber::set_default(Capture(logs.clone()));
    (logs, guard)
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `join(base, ...parts)`.
fn j(base: &str, parts: &[&str]) -> String {
    let mut path = PathBuf::from(base);
    for part in parts {
        path.push(part);
    }
    text(path)
}

/// Node's `dirname(path)`.
fn dirname(path: &str) -> String {
    text(Path::new(path).parent().expect("a path with a parent"))
}

fn touch(file: &str, content: &str) -> String {
    std::fs::create_dir_all(Path::new(file).parent().expect("a parent")).expect("mkdir");
    std::fs::write(file, content).expect("write");
    file.to_string()
}

/// The TS `beforeEach`: a temp folder with emulators, a ROM root and PlayOut's own folder, all with spaces.
struct Fixture {
    _tmp: tempfile::TempDir,
    dir: String,
    exe_dir: String,
    roms_root: String,
    retroarch: String,
    cores_dir: String,
    dolphin: String,
    settings: Arc<Mutex<Settings>>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-launch-")
            .tempdir()
            .expect("temp dir");
        let dir = text(tmp.path());
        let exe_dir = j(&dir, &["Play Out"]);
        let roms_root = j(&dir, &["My ROMs"]);
        let retroarch = touch(
            &j(&dir, &["My Emulators", "Retro Arch", "retroarch.exe"]),
            "x",
        );
        let cores_dir = j(&dir, &["My Emulators", "Retro Arch", "cores"]);
        touch(&j(&cores_dir, &["snes9x_libretro.dll"]), "x");
        let dolphin = touch(
            &j(&dir, &["My Emulators", "Dolphin x64", "Dolphin.exe"]),
            "x",
        );
        std::fs::create_dir_all(&exe_dir).expect("mkdir");
        let mut settings = default_settings();
        settings.library.roms_root = Some(roms_root.clone());
        Fixture {
            _tmp: tmp,
            dir,
            exe_dir,
            roms_root,
            retroarch,
            cores_dir,
            dolphin,
            settings: Arc::new(Mutex::new(settings)),
        }
    }

    fn settings(&self) -> Settings {
        self.settings.lock().clone()
    }

    fn prefer(&self, system: &str, emulator: &str) {
        self.settings
            .lock()
            .emulators
            .preferred
            .insert(system.to_string(), emulator.to_string());
    }

    fn rom(&self, parts: &[&str]) -> String {
        j(&self.roms_root, parts)
    }

    /// The TS `game(system, romPath)`.
    fn game(&self, system: &SystemDefinition, rom_path: &str) -> Game {
        let system_root = j(&self.roms_root, &[&system.id]);
        let relative = rom_path
            .get(system_root.len() + 1..)
            .unwrap_or_default()
            .replace('\\', "/");
        serde_json::from_value(json!({
            "id": format!("rom:{}:1", system.id),
            "source": "rom",
            "externalId": format!("{}/{relative}", system.id),
            "platformId": system.id,
            "title": "Game",
            "sortTitle": "game",
            "installed": true,
            "romPath": rom_path,
            "launch": { "kind": "emulator", "systemId": system.id, "romPath": rom_path },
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
        .expect("a game record")
    }

    /// The TS `deps()`: RetroArch with its snes9x core, and Dolphin.
    fn deps(&self) -> LaunchCommandDeps {
        self.deps_with(fake_resolver(
            &[("RETROARCH", &self.retroarch), ("DOLPHIN", &self.dolphin)],
            &[(
                "snes9x_libretro.dll",
                &j(&self.cores_dir, &["snes9x_libretro.dll"]),
            )],
            &self.cores_dir,
        ))
    }

    fn deps_with(&self, resolver: Arc<dyn LaunchEmulatorResolver>) -> LaunchCommandDeps {
        let settings = self.settings.clone();
        LaunchCommandDeps {
            resolver,
            get_settings: Arc::new(move || settings.lock().clone()),
            exe_dir: PathBuf::from(&self.exe_dir),
            log: create_logger("launch"),
            env: Some(HashMap::from([("PATH".to_string(), self.exe_dir.clone())])),
            read_shortcut: None,
        }
    }

    /// Deps whose resolver knows these emulators only (no cores).
    fn deps_of(&self, paths: &[(&str, &str)]) -> LaunchCommandDeps {
        self.deps_with(fake_resolver(paths, &[], &self.cores_dir))
    }
}

struct FakeResolver {
    paths: HashMap<String, String>,
    cores: HashMap<String, String>,
    cores_dir: String,
}

#[async_trait]
impl LaunchEmulatorResolver for FakeResolver {
    async fn resolve_emulator(&self, id: &str) -> EmulatorStatus {
        let path = self.paths.get(id).cloned();
        EmulatorStatus {
            id: id.to_string(),
            name: id.to_string(),
            found_by: path.as_ref().map(|_| EmulatorStatusFoundBy::Rule),
            path,
            searched_paths: vec![
                format!("C:\\Looked\\Here\\{id}.exe"),
                format!("D:\\And\\There\\{id}.exe"),
            ],
            ..Default::default()
        }
    }

    async fn resolve_core(&self, _core_id: &str, file: &str) -> CoreResolution {
        let core_file = file.trim_start_matches(['\\', '/']).to_string();
        CoreResolution {
            path: self.cores.get(&core_file).cloned(),
            searched_paths: vec![j(&self.cores_dir, &[&core_file])],
            core_file,
        }
    }
}

fn fake_resolver(
    paths: &[(&str, &str)],
    cores: &[(&str, &str)],
    cores_dir: &str,
) -> Arc<dyn LaunchEmulatorResolver> {
    let owned = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    Arc::new(FakeResolver {
        paths: owned(paths),
        cores: owned(cores),
        cores_dir: cores_dir.to_string(),
    })
}

fn command(id: &str, label: &str, command: &str) -> EmulatorCommand {
    EmulatorCommand {
        id: id.to_string(),
        label: label.to_string(),
        command: command.to_string(),
        ..Default::default()
    }
}

fn system(
    id: &str,
    name: &str,
    extensions: &[&str],
    dir_extensions: &[&str],
    emulators: Vec<EmulatorCommand>,
) -> SystemDefinition {
    SystemDefinition {
        id: id.to_string(),
        name: name.to_string(),
        extensions: extensions.iter().map(|e| e.to_string()).collect(),
        platform_key: id.to_string(),
        emulators,
        dir_extensions: (!dir_extensions.is_empty())
            .then(|| dir_extensions.iter().map(|e| e.to_string()).collect()),
        ..Default::default()
    }
}

fn snes() -> SystemDefinition {
    system(
        "snes",
        "Nintendo SNES",
        &[".sfc", ".smc", ".zip"],
        &[],
        vec![
            command(
                "snes9x-current",
                "Snes9x - Current",
                "%EMULATOR_RETROARCH% -L %CORE_RETROARCH%\\snes9x_libretro.dll %ROM%",
            ),
            command(
                "mesen-s",
                "Mesen-S",
                "%EMULATOR_RETROARCH% -L %CORE_RETROARCH%\\mesen-s_libretro.dll %ROM%",
            ),
            command(
                "snes9x-standalone",
                "Snes9x (Standalone)",
                "%EMULATOR_SNES9X% %ROM%",
            ),
        ],
    )
}

fn ps4() -> SystemDefinition {
    system(
        "ps4",
        "Sony PlayStation 4",
        &[".bin", ".lnk", ".ps4"],
        &[".ps4"],
        vec![
            command(
                "shadps4-shortcut-standalone",
                "shadPS4 Shortcut (Standalone)",
                "%HIDEWINDOW% %ESCAPESPECIALS% %EMULATOR_OS-SHELL% /C %ROM%",
            ),
            command(
                "shadps4-game-serial-standalone",
                "shadPS4 Game Serial (Standalone)",
                "%STARTDIR%=%EMUDIR% %EMULATOR_SHADPS4% -g %INJECT%=%BASENAME%.ps4",
            ),
            command(
                "shadps4-eboot-bin-standalone",
                "shadPS4 eboot.bin (Standalone)",
                "%STARTDIR%=%EMUDIR% %EMULATOR_SHADPS4% %ROM%",
            ),
            command(
                "shadps4-gui-eboot-bin-standalone",
                "shadPS4 [GUI] eboot.bin (Standalone)",
                "%STARTDIR%=%EMUDIR% %EMULATOR_SHADPS4-GUI% -d -g %ROM%",
            ),
        ],
    )
}

fn gc() -> SystemDefinition {
    system(
        "gc",
        "Nintendo GameCube",
        &[".iso", ".rvz", ".m3u"],
        &[".m3u"],
        vec![command(
            "dolphin-standalone",
            "Dolphin (Standalone)",
            "%HIDEWINDOW% %STARTDIR%=%EMUDIR% %EMULATOR_DOLPHIN% -b -e %ROM%",
        )],
    )
}

/// PS3 as scripts/build-systems.mjs writes it: ES-DE's three RPCS3 commands merged into one.
fn ps3_merged() -> SystemDefinition {
    let mut rpcs3 = command(
        "rpcs3-standalone",
        "RPCS3 (Standalone)",
        "%EMULATOR_RPCS3% --no-gui %RPCS3_AUTO%",
    );
    rpcs3.aliases = Some(
        [
            "rpcs3-directory-standalone",
            "rpcs3-game-serial-standalone",
            "rpcs3-iso-standalone",
            "RPCS3 Directory (Standalone)",
            "RPCS3 Game Serial (Standalone)",
            "RPCS3 ISO (Standalone)",
        ]
        .iter()
        .map(|alias| alias.to_string())
        .collect(),
    );
    system(
        "ps3",
        "Sony PlayStation 3",
        &[".iso", ".lnk", ".ps3", ".ps3dir"],
        &[".ps3", ".ps3dir"],
        vec![rpcs3],
    )
}

fn os_shell(id: &str, name: &str, extensions: &[&str], command_line: &str) -> SystemDefinition {
    system(
        id,
        name,
        extensions,
        &[],
        vec![command("os-shell", "OS Shell", command_line)],
    )
}

fn systems_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("systems")
        .join("systems.json")
}

/// The launch, which must not have thrown.
async fn resolve(
    game: &Game,
    system: &SystemDefinition,
    requested: Option<&str>,
    deps: &LaunchCommandDeps,
) -> LaunchResolution {
    resolve_launch_command(game, system, requested, deps)
        .await
        .expect("the launch resolves")
}

fn resolved(result: LaunchResolution) -> ResolvedLaunch {
    result.expect("a resolved launch")
}

fn error(result: LaunchResolution) -> LaunchError {
    result.expect_err("a launch error")
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

// --- tokenize ---

#[test]
fn splits_on_whitespace_and_honours_double_quotes() {
    assert_eq!(
        tokenize(r#"%EMULATOR_ARES% --fullscreen --system "Atari 2600" %ROM%"#),
        strings(&[
            "%EMULATOR_ARES%",
            "--fullscreen",
            "--system",
            "Atari 2600",
            "%ROM%"
        ])
    );
    assert_eq!(tokenize("  a   b\tc "), strings(&["a", "b", "c"]));
    assert_eq!(
        tokenize(r#"%ROMPATH%"\Arcade Games""#),
        strings(&[r"%ROMPATH%\Arcade Games"])
    );
    assert_eq!(tokenize(""), Vec::<String>::new());
}

#[test]
fn applies_win32_backslash_rules_literal_unless_before_a_quote() {
    assert_eq!(tokenize(r"-mmc=.\ %ROM%"), strings(&[r"-mmc=.\", "%ROM%"]));
    assert_eq!(
        tokenize(r"-rompath %GAMEDIR%\;%ROMPATH%\adam adam"),
        strings(&["-rompath", r"%GAMEDIR%\;%ROMPATH%\adam", "adam"])
    );
    assert_eq!(
        tokenize(
            r#""apple2e -rompath \"%GAMEDIRRAW%;%ROMPATH%\apple2\" -flop1 \"%GAMEDIRRAW%\%FILENAME%\"""#
        ),
        strings(&[
            r#"apple2e -rompath "%GAMEDIRRAW%;%ROMPATH%\apple2" -flop1 "%GAMEDIRRAW%\%FILENAME%""#
        ])
    );
    assert_eq!(
        tokenize(r#"-autoboot_command "cloadm\"\"\n" -cass %ROM%"#),
        strings(&["-autoboot_command", r#"cloadm""\n"#, "-cass", "%ROM%"])
    );
    assert_eq!(
        tokenize(r#""C:\Dir With Space\""#),
        strings(&[r#"C:\Dir With Space""#])
    );
    assert_eq!(
        tokenize(r#""C:\Dir With Space\\""#),
        strings(&[r"C:\Dir With Space\"])
    );
}

// --- escapeCmdSpecials ---

#[test]
fn applies_the_es_de_escapespecials_rule_carets_for_the_specials_and_then_spaces() {
    assert_eq!(
        escape_cmd_specials(r"C:\ROMs\ags\Tom&Jerry.lnk"),
        r"C:\ROMs\ags\Tom^&Jerry.lnk"
    );
    assert_eq!(
        escape_cmd_specials(r"C:\ROMs\windows\Game^2.bat"),
        r"C:\ROMs\windows\Game^^2.bat"
    );
    assert_eq!(
        escape_cmd_specials(r"C:\ROMs\sub dir\A&B.bat"),
        r"C:\ROMs\sub^ dir\A^&B.bat"
    );
    assert_eq!(
        escape_cmd_specials(r"C:\ROMs\plain\a,b.bat"),
        r"C:\ROMs\plain\a^,b.bat"
    );
    assert_eq!(
        escape_cmd_specials(r"C:\ROMs\odd\a;b=c.bat"),
        r"C:\ROMs\odd\a^;b^=c.bat"
    );
    assert_eq!(
        escape_cmd_specials(r"C:\ROMs\steam\Tom & Jerry (v1,2).url"),
        r"C:\ROMs\steam\Tom^ ^&^ Jerry^ ^(v1^,2^).url"
    );
    // Spaces alone are not escaped (the argv quoting covers them, exactly like ES-DE's getEscapedPath).
    assert_eq!(
        escape_cmd_specials(r"C:\My ROMs\steam\Half-Life 2.url"),
        r"C:\My ROMs\steam\Half-Life 2.url"
    );
    assert_eq!(
        escape_cmd_specials(r"C:\ROMs\steam\Portal.url"),
        r"C:\ROMs\steam\Portal.url"
    );
}

// --- selectCommand ---

/// The TS `g(emulatorId?)`: an SNES game, maybe with its own emulator choice.
fn snes_game(f: &Fixture, emulator_id: Option<&str>) -> Game {
    let mut game = f.game(&snes(), &f.rom(&["snes", "x.sfc"]));
    game.user.emulator_id = emulator_id.map(str::to_string);
    game
}

#[test]
fn prefers_the_request_then_the_game_then_the_preferred_setting_then_the_default() {
    let f = Fixture::new();
    let snes = snes();
    let pick = |game: &Game, requested: Option<&str>| -> String {
        select_command(&snes, game, requested, &f.settings(), None)
            .expect("a command")
            .id
    };
    assert_eq!(pick(&snes_game(&f, None), None), "snes9x-current");
    f.prefer("snes", "snes9x-standalone");
    assert_eq!(pick(&snes_game(&f, None), None), "snes9x-standalone");
    assert_eq!(pick(&snes_game(&f, Some("mesen-s")), None), "mesen-s");
    assert_eq!(
        pick(&snes_game(&f, Some("mesen-s")), Some("snes9x-current")),
        "snes9x-current"
    );
}

#[test]
fn uses_the_scans_emulator_for_the_rom_unless_the_request_or_the_game_names_another() {
    let f = Fixture::new();
    let ps4 = ps4();
    let eboot = f.rom(&["ps4", "Game", "eboot.bin"]);
    let scanned = |user_emulator: Option<&str>| -> Game {
        let mut game = f.game(&ps4, &eboot);
        game.user.emulator_id = user_emulator.map(str::to_string);
        game.launch = LaunchSpec::Emulator {
            system_id: "ps4".to_string(),
            rom_path: eboot.clone(),
            emulator_id: Some("shadps4-eboot-bin-standalone".to_string()),
        };
        game
    };
    f.prefer("ps4", "shadps4-game-serial-standalone");
    let pick = |game: &Game| -> String {
        select_command(&ps4, game, None, &f.settings(), None)
            .expect("a command")
            .id
    };
    assert_eq!(pick(&scanned(None)), "shadps4-eboot-bin-standalone");
    assert_eq!(
        pick(&scanned(Some("shadps4-gui-eboot-bin-standalone"))),
        "shadps4-gui-eboot-bin-standalone"
    );
    assert_eq!(
        pick(&f.game(&ps4, &eboot)),
        "shadps4-game-serial-standalone"
    );
}

#[test]
fn runs_the_merged_rpcs3_command_for_the_ids_and_labels_it_replaced_without_warnings() {
    let (logs, _guard) = capture();
    let log = create_logger("launch");
    let f = Fixture::new();
    let ps3 = ps3_merged();
    let at = |emulator_id: Option<&str>, scan: Option<&str>| -> Game {
        let mut game = f.game(&ps3, &f.rom(&["ps3", "x.iso"]));
        game.user.emulator_id = emulator_id.map(str::to_string);
        if let Some(scan) = scan {
            game.launch = LaunchSpec::Emulator {
                system_id: "ps3".to_string(),
                rom_path: "x".to_string(),
                emulator_id: Some(scan.to_string()),
            };
        }
        game
    };
    let pick = |game: &Game, requested: Option<&str>| -> String {
        select_command(&ps3, game, requested, &f.settings(), Some(&log))
            .expect("a command")
            .id
    };
    for old in [
        "rpcs3-directory-standalone",
        "rpcs3-game-serial-standalone",
        "rpcs3-iso-standalone",
        "RPCS3 Game Serial (Standalone)",
    ] {
        assert_eq!(pick(&at(None, None), Some(old)), "rpcs3-standalone");
        assert_eq!(pick(&at(Some(old), None), None), "rpcs3-standalone");
        assert_eq!(pick(&at(None, Some(old)), None), "rpcs3-standalone");
        f.prefer("ps3", old);
        assert_eq!(pick(&at(None, None), None), "rpcs3-standalone");
    }
    assert_eq!(logs.warnings(), Vec::<String>::new());
}

#[test]
fn accepts_es_de_labels_and_falls_back_past_unknown_ids_with_a_warning() {
    let (logs, _guard) = capture();
    let log = create_logger("launch");
    let f = Fixture::new();
    let snes = snes();
    assert_eq!(
        select_command(
            &snes,
            &snes_game(&f, Some("Mesen-S")),
            None,
            &f.settings(),
            None
        )
        .expect("a command")
        .id,
        "mesen-s"
    );
    f.prefer("snes", "bogus");
    assert_eq!(
        select_command(
            &snes,
            &snes_game(&f, Some("also-bogus")),
            None,
            &f.settings(),
            Some(&log)
        )
        .expect("a command")
        .id,
        "snes9x-current"
    );
    assert_eq!(logs.warnings().len(), 2);
}

// --- launchesWith ---

#[test]
fn follows_the_command_a_launch_picks_the_game_then_the_preferred_emulator_then_the_default() {
    let f = Fixture::new();
    let ps2 = system(
        "ps2",
        "Sony PlayStation 2",
        &[".chd"],
        &[],
        vec![
            command("pcee2", "PCEE2", "%EMULATOR_RETROARCH% -L x.dll %ROM%"),
            command(
                "pcsx2-standalone",
                "PCSX2 (Standalone)",
                "%EMULATOR_PCSX2% -batch %ROM%",
            ),
            command(
                "pcsx2-legacy-standalone",
                "PCSX2 Legacy (Standalone)",
                "%EMULATOR_PCSX2-LEGACY% --nogui %ROM%",
            ),
        ],
    );
    let rom = f.rom(&["ps2", "x.chd"]);
    // The default command (RetroArch) does not start PCSX2.
    assert!(!launches_with(
        &ps2,
        &f.game(&ps2, &rom),
        &f.settings(),
        "PCSX2"
    ));
    f.prefer("ps2", "pcsx2-standalone");
    assert!(launches_with(
        &ps2,
        &f.game(&ps2, &rom),
        &f.settings(),
        "PCSX2"
    ));
    // A game set to another emulator, PCSX2 Legacy included, is not PCSX2's.
    let mut legacy = f.game(&ps2, &rom);
    legacy.user.emulator_id = Some("pcsx2-legacy-standalone".to_string());
    assert!(!launches_with(&ps2, &legacy, &f.settings(), "PCSX2"));
    let mut retro = f.game(&ps2, &rom);
    retro.user.emulator_id = Some("pcee2".to_string());
    assert!(!launches_with(&ps2, &retro, &f.settings(), "PCSX2"));
}

// --- resolveLaunchCommand ---

#[tokio::test]
async fn expands_a_retroarch_command_with_spaces_in_every_path_into_file_and_args() {
    let f = Fixture::new();
    let snes = snes();
    let rom = touch(&f.rom(&["snes", "Super Mario World (USA).sfc"]), "x");
    let result = resolve(&f.game(&snes, &rom), &snes, None, &f.deps()).await;
    assert_eq!(
        result,
        Ok(ResolvedLaunch {
            file: f.retroarch.clone(),
            args: vec![
                "-L".to_string(),
                j(&f.cores_dir, &["snes9x_libretro.dll"]),
                rom
            ],
            cwd: None,
            run_in_background: false,
            hide_window: false,
            emulator_id: Some("RETROARCH".to_string()),
        })
    );
}

#[tokio::test]
async fn expands_a_standalone_command_with_startdir_hidewindow_and_a_directory_as_file_rom() {
    let f = Fixture::new();
    let gc = gc();
    let rom_dir = f.rom(&["gc", "Metal Gear Solid - The Twin Snakes (USA).m3u"]);
    let inner = touch(
        &j(&rom_dir, &["Metal Gear Solid - The Twin Snakes (USA).m3u"]),
        "Disc 1.rvz\nDisc 2.rvz\n",
    );
    let result = resolve(&f.game(&gc, &rom_dir), &gc, None, &f.deps()).await;
    assert_eq!(
        result,
        Ok(ResolvedLaunch {
            file: f.dolphin.clone(),
            args: vec!["-b".to_string(), "-e".to_string(), inner],
            cwd: Some(dirname(&f.dolphin)),
            run_in_background: false,
            hide_window: true,
            emulator_id: Some("DOLPHIN".to_string()),
        })
    );
}

#[tokio::test]
async fn caret_escapes_rom_for_escapespecials_commands_cmd_exe_c_and_leaves_other_roms_alone() {
    let f = Fixture::new();
    let steam = os_shell(
        "steam",
        "Valve Steam",
        &[".url", ".lnk", ".bat"],
        "%HIDEWINDOW% %ESCAPESPECIALS% %EMULATOR_OS-SHELL% /C %ROM%",
    );
    let cmd = touch(&j(&f.dir, &["Windows", "System32", "cmd.exe"]), "x");
    let deps = f.deps_of(&[("OS-SHELL", &cmd)]);

    // Spaces + '&': without the carets cmd.exe runs "Ratchet" and "Clank.url" as two commands.
    let ratchet = touch(&f.rom(&["steam", "Ratchet & Clank.url"]), "x");
    assert_eq!(
        resolve(&f.game(&steam, &ratchet), &steam, None, &deps).await,
        Ok(ResolvedLaunch {
            file: cmd.clone(),
            args: vec!["/C".to_string(), escape_cmd_specials(&ratchet)],
            cwd: None,
            run_in_background: false,
            hide_window: true,
            emulator_id: Some("OS-SHELL".to_string()),
        })
    );
    assert!(escape_cmd_specials(&ratchet).contains("Ratchet^ ^&^ Clank.url"));
    // No spaces, so the argument is passed bare: ',' and '&' must still be escaped.
    let comma = touch(&f.rom(&["steam", "a,b.bat"]), "x");
    assert_eq!(
        resolved(resolve(&f.game(&steam, &comma), &steam, None, &deps).await).args,
        vec!["/C".to_string(), escape_cmd_specials(&comma)]
    );
    assert!(escape_cmd_specials(&comma).ends_with("\\a^,b.bat"));
    let amp = touch(&f.rom(&["steam", "Dungeons&Dragons.lnk"]), "x");
    assert_eq!(
        resolved(resolve(&f.game(&steam, &amp), &steam, None, &deps).await).args,
        vec!["/C".to_string(), escape_cmd_specials(&amp)]
    );
    assert!(escape_cmd_specials(&amp).ends_with("\\Dungeons^&Dragons.lnk"));

    // Without %ESCAPESPECIALS% the ROM path is substituted raw even for the same characters.
    let snes = snes();
    let rom = touch(&f.rom(&["snes", "Ratchet & Clank (v1,2).sfc"]), "x");
    assert_eq!(
        resolved(resolve(&f.game(&snes, &rom), &snes, None, &f.deps()).await).args,
        vec![
            "-L".to_string(),
            j(&f.cores_dir, &["snes9x_libretro.dll"]),
            rom
        ]
    );
}

#[tokio::test]
async fn substitutes_the_remaining_es_de_placeholders_raw_the_launcher_passes_an_argv_array() {
    let f = Fixture::new();
    let rom = touch(&f.rom(&["adam", "Sub Dir", "Buck Rogers (USA).ddp"]), "x");
    let adam = system(
        "adam",
        "Coleco Adam",
        &[".ddp"],
        &[],
        vec![command(
            "mame",
            "MAME",
            "%HIDEWINDOW% %RUNINBACKGROUND% %STARTDIR%=%GAMEDIR% %EMULATOR_MAME% -rompath %GAMEDIR%\\;%ROMPATH%\\adam adam -cass1 %ROM% %ROMRAW% %BASENAME% %FILENAME% %GAMEDIRRAW% %EMUDIR% %EMUPATH% %ESPATH% ~\\x \"two words\" %ESCAPESPECIALS%",
        )],
    );
    let mame = touch(&j(&f.dir, &["MAME Dir", "mame.exe"]), "x");
    let result = resolved(
        resolve(
            &f.game(&adam, &rom),
            &adam,
            None,
            &f.deps_of(&[("MAME", &mame)]),
        )
        .await,
    );
    let game_dir = dirname(&rom);
    assert_eq!(result.file, mame);
    assert_eq!(result.cwd, Some(game_dir.clone()));
    assert!(result.run_in_background);
    assert!(result.hide_window);
    // %ESCAPESPECIALS% is present, so %ROM% (and only %ROM%) is caret-escaped as ES-DE does; %ROMRAW% stays raw.
    assert_eq!(
        result.args,
        vec![
            "-rompath".to_string(),
            format!("{game_dir}\\;{}\\adam", f.roms_root),
            "adam".to_string(),
            "-cass1".to_string(),
            escape_cmd_specials(&rom),
            rom.clone(),
            "Buck Rogers (USA)".to_string(),
            "Buck Rogers (USA).ddp".to_string(),
            game_dir.clone(),
            dirname(&mame),
            dirname(&mame),
            f.exe_dir.clone(),
            format!("{}\\x", text(known_folders().user_profile)),
            "two words".to_string(),
        ]
    );
}

#[tokio::test]
async fn splices_inject_files_in_place_also_mid_word_and_drops_precommand_postcommand_with_a_warning(
) {
    let (logs, _guard) = capture();
    let f = Fixture::new();
    // ES-DE's "RPCS3 Game Serial" layout: Game.ps3 is a text file holding the serial, injected into the command.
    let sotc = touch(
        &f.rom(&["ps3", "Shadow of the Colossus.ps3"]),
        "NPUA80659\r\n",
    );
    touch(
        &f.rom(&["ps3", "Shadow of the Colossus.commands"]),
        "--fullscreen\r\n --no-gui\r\n",
    );
    let ps3 = system(
        "ps3",
        "Sony PlayStation 3",
        &[".ps3"],
        &[".ps3"],
        vec![command(
            "rpcs3",
            "RPCS3",
            "%PRECOMMAND_WRAPPER% %EMULATOR_RPCS3% %INJECT%=%BASENAME%.commands --serial=%INJECT%=%BASENAME%.ps3 %INJECT%=missing.commands %ROM% %POSTCOMMAND%",
        )],
    );
    let rpcs3 = touch(&j(&f.dir, &["RPCS3 Dir", "rpcs3.exe"]), "x");
    let result = resolved(
        resolve(
            &f.game(&ps3, &sotc),
            &ps3,
            None,
            &f.deps_of(&[("RPCS3", &rpcs3)]),
        )
        .await,
    );
    assert_eq!(result.file, rpcs3);
    assert_eq!(
        result.args,
        vec![
            "--fullscreen".to_string(),
            "--no-gui".to_string(),
            "--serial=NPUA80659".to_string(),
            sotc
        ]
    );
    assert!(logs
        .warnings()
        .iter()
        .any(|w| w.contains("%PRECOMMAND_WRAPPER%") && w.contains("%POSTCOMMAND%")));
}

#[tokio::test]
async fn reads_inject_rom_from_the_real_rom_path_under_escapespecials_not_the_caret_escaped_one() {
    let f = Fixture::new();
    let scripts = os_shell(
        "windows",
        "Microsoft Windows",
        &[".args"],
        "%ESCAPESPECIALS% %EMULATOR_OS-SHELL% /C %INJECT%=%ROM% --from=%ROM%",
    );
    let cmd = touch(&j(&f.dir, &["Windows", "System32", "cmd.exe"]), "x");
    let rom = touch(
        &f.rom(&["windows", "Tom & Jerry.args"]),
        "start steam://run/1\r\n",
    );
    let result = resolved(
        resolve(
            &f.game(&scripts, &rom),
            &scripts,
            None,
            &f.deps_of(&[("OS-SHELL", &cmd)]),
        )
        .await,
    );
    // The file is read from where it is; the %ROM% handed to cmd.exe is still escaped.
    assert_ne!(escape_cmd_specials(&rom), rom);
    assert_eq!(result.file, cmd);
    assert_eq!(
        result.args,
        vec![
            "/C".to_string(),
            "start".to_string(),
            "steam://run/1".to_string(),
            format!("--from={}", escape_cmd_specials(&rom)),
        ]
    );
}

#[tokio::test]
async fn reports_a_missing_emulator_with_its_id_and_the_searched_paths() {
    let f = Fixture::new();
    let snes = snes();
    let rom = touch(&f.rom(&["snes", "Game.sfc"]), "x");
    let err = error(
        resolve(
            &f.game(&snes, &rom),
            &snes,
            Some("snes9x-standalone"),
            &f.deps(),
        )
        .await,
    );
    assert_eq!(err.kind, LaunchErrorKind::EmulatorMissing);
    assert_eq!(err.emulator_id.as_deref(), Some("SNES9X"));
    assert!(err.message.contains("C:\\Looked\\Here\\SNES9X.exe"));
    assert!(err.message.contains("D:\\And\\There\\SNES9X.exe"));
}

#[tokio::test]
async fn reports_a_missing_core_with_the_core_file_and_the_searched_paths() {
    let f = Fixture::new();
    let snes = snes();
    let rom = touch(&f.rom(&["snes", "Game.sfc"]), "x");
    let err = error(resolve(&f.game(&snes, &rom), &snes, Some("mesen-s"), &f.deps()).await);
    assert_eq!(err.kind, LaunchErrorKind::CoreMissing);
    assert_eq!(err.emulator_id.as_deref(), Some("RETROARCH"));
    assert_eq!(err.core_file.as_deref(), Some("mesen-s_libretro.dll"));
    assert!(err
        .message
        .contains(&j(&f.cores_dir, &["mesen-s_libretro.dll"])));
}

#[tokio::test]
async fn reports_a_missing_rom_and_a_placeholder_only_system() {
    let f = Fixture::new();
    let snes = snes();
    let missing = error(
        resolve(
            &f.game(&snes, &f.rom(&["snes", "gone.sfc"])),
            &snes,
            None,
            &f.deps(),
        )
        .await,
    );
    assert_eq!(missing.kind, LaunchErrorKind::FileMissing);
    let rom = touch(&f.rom(&["kodi", "Kodi.lnk"]), "x");
    let kodi = system(
        "kodi",
        "Kodi",
        &[".lnk"],
        &[],
        vec![command("default", "Default", "PLACEHOLDER %ROM%")],
    );
    let result = error(resolve(&f.game(&kodi, &rom), &kodi, None, &f.deps()).await);
    assert_eq!(result.kind, LaunchErrorKind::Failed);
}

#[tokio::test]
async fn starts_switch_2_shortcuts_only_a_game_file_says_there_is_no_emulator_yet() {
    let f = Fixture::new();
    let catalog = load_system_catalog(systems_file()).expect("the system catalog");
    let switch2 = catalog.find_system("switch2").expect("switch2").clone();
    let cmd = touch(&j(&f.dir, &["Windows", "System32", "cmd.exe"]), "x");
    let d = f.deps_of(&[("OS-SHELL", &cmd)]);
    let nup = touch(&f.rom(&["switch2", "Mario Kart World.nup"]), "x");
    let err = error(resolve(&f.game(&switch2, &nup), &switch2, None, &d).await);
    assert_eq!(err.kind, LaunchErrorKind::Failed);
    assert_eq!(
        err.message,
        "PlayOut has no Nintendo Switch 2 emulator yet, so Mario Kart World.nup cannot be started. A Windows \
         shortcut (.lnk) to an emulator that runs it can go in the same folder and be played instead."
    );
    let lnk = touch(&f.rom(&["switch2", "Mario Kart World.lnk"]), "x");
    let result = resolved(resolve(&f.game(&switch2, &lnk), &switch2, None, &d).await);
    assert_eq!(result.file, cmd);
    assert_eq!(
        result.args,
        vec!["/C".to_string(), escape_cmd_specials(&lnk)]
    );
    assert_eq!(result.emulator_id.as_deref(), Some("OS-SHELL"));
}

#[tokio::test]
async fn starts_ps5_shortcuts_only_a_game_folder_or_file_says_there_is_no_emulator_yet() {
    let f = Fixture::new();
    let catalog = load_system_catalog(systems_file()).expect("the system catalog");
    let ps5 = catalog.find_system("ps5").expect("ps5").clone();
    let cmd = touch(&j(&f.dir, &["Windows", "System32", "cmd.exe"]), "x");
    let d = f.deps_of(&[("OS-SHELL", &cmd)]);
    let eboot = touch(&f.rom(&["ps5", "Astro Bot - [US]", "eboot.bin"]), "x");
    let mut folder_game = f.game(&ps5, &eboot);
    folder_game.extra = Some(IndexMap::from([(
        "gameFolder".to_string(),
        json!(dirname(&eboot)),
    )]));
    let err = error(resolve(&folder_game, &ps5, None, &d).await);
    assert_eq!(err.kind, LaunchErrorKind::Failed);
    assert_eq!(
        err.message,
        "PlayOut has no Sony PlayStation 5 emulator yet, so Astro Bot - [US] cannot be started. A Windows \
         shortcut (.lnk) to an emulator that runs it can go next to that folder and be played instead."
    );
    let image = touch(&f.rom(&["ps5", "Returnal.ffpkg"]), "x");
    let image_err = error(resolve(&f.game(&ps5, &image), &ps5, None, &d).await);
    assert!(image_err
        .message
        .contains("so Returnal.ffpkg cannot be started"));
    let lnk = touch(&f.rom(&["ps5", "Astro Bot.lnk"]), "x");
    let result = resolved(resolve(&f.game(&ps5, &lnk), &ps5, None, &d).await);
    assert_eq!(result.file, cmd);
    assert_eq!(
        result.args,
        vec!["/C".to_string(), escape_cmd_specials(&lnk)]
    );
    assert_eq!(result.emulator_id.as_deref(), Some("OS-SHELL"));
}

#[tokio::test]
async fn treats_the_first_word_as_the_executable_when_no_emulator_x_is_present() {
    let f = Fixture::new();
    let rom = touch(&f.rom(&["pc", "Game Dir", "Game.bat"]), "x");
    let exe = touch(&j(&f.exe_dir, &["launch helper.exe"]), "x");
    let pc = system(
        "pc",
        "PC",
        &[".bat"],
        &[],
        vec![
            command("helper", "Helper", "\"launch helper\" --run %ROM%"),
            command("absent", "Absent", "definitely-not-here.exe %ROM%"),
        ],
    );
    let result = resolved(resolve(&f.game(&pc, &rom), &pc, None, &f.deps()).await);
    assert_eq!(result.file, exe);
    assert_eq!(result.args, vec!["--run".to_string(), rom.clone()]);
    // No %EMULATOR_X%: no find-rules id for the launcher's before-launch hook.
    assert_eq!(result.emulator_id, None);
    let absent = error(resolve(&f.game(&pc, &rom), &pc, Some("absent"), &f.deps()).await);
    assert_eq!(absent.kind, LaunchErrorKind::EmulatorMissing);
    assert_eq!(
        absent.emulator_id.as_deref(),
        Some("definitely-not-here.exe")
    );
    assert!(absent
        .message
        .contains(&j(&f.exe_dir, &["definitely-not-here.exe"])));
}

// --- %RPCS3_AUTO% ---

/// The TS `run(romPath, readShortcut)`: the merged PS3 command with RPCS3 installed; the rpcs3.exe it made.
async fn run_ps3(
    f: &Fixture,
    rom_path: &str,
    read_shortcut: Option<ReadShortcut>,
) -> (LaunchResolution, String) {
    let rpcs3 = touch(&j(&f.dir, &["RPCS3", "rpcs3.exe"]), "x");
    let mut d = f.deps_of(&[("RPCS3", &rpcs3)]);
    d.read_shortcut = read_shortcut;
    let ps3 = ps3_merged();
    let result = resolve(&f.game(&ps3, rom_path), &ps3, None, &d).await;
    (result, rpcs3)
}

/// A shortcut reader that answers `link` for every file.
fn reads(link: ShortcutLink) -> ReadShortcut {
    Arc::new(move |_file: &Path| {
        let link = link.clone();
        async move { Ok(link) }.boxed()
    })
}

fn no_gui(target: &str) -> Vec<String> {
    vec!["--no-gui".to_string(), target.to_string()]
}

#[tokio::test]
async fn passes_a_disc_game_folder_a_psn_game_folder_and_any_other_folder_as_the_folder() {
    let (logs, _guard) = capture();
    let f = Fixture::new();
    let disc = f.rom(&["ps3", "Demon's Souls.ps3"]);
    touch(&j(&disc, &["PS3_GAME", "USRDIR", "EBOOT.BIN"]), "x");
    let psn = f.rom(&["ps3", "flOw.ps3dir"]);
    touch(&j(&psn, &["USRDIR", "EBOOT.BIN"]), "x");
    let other = f.rom(&["ps3", "Odd.ps3"]);
    std::fs::create_dir_all(&other).expect("mkdir");
    for (folder, reason) in [
        (&disc, "disc game folder"),
        (&psn, "PSN game folder"),
        (&other, "game folder"),
    ] {
        let (result, rpcs3) = run_ps3(&f, folder, None).await;
        let result = resolved(result);
        assert_eq!(result.file, rpcs3);
        assert_eq!(result.args, no_gui(folder));
        assert!(logs
            .infos()
            .iter()
            .any(|i| i.contains(reason) && i.contains(folder.as_str())));
    }
    assert_eq!(logs.warnings(), Vec::<String>::new());
}

#[tokio::test]
async fn passes_an_iso_an_eboot_bin_and_a_large_ps3_file_as_the_file() {
    let (logs, _guard) = capture();
    let f = Fixture::new();
    let iso = touch(&f.rom(&["ps3", "Game (USA).iso"]), "x");
    let eboot = touch(&f.rom(&["ps3", "Game", "USRDIR", "EBOOT.BIN"]), "x");
    let big = touch(&f.rom(&["ps3", "Big.ps3"]), &"x".repeat(5000));
    let chd = touch(&f.rom(&["ps3", "Game (USA).chd"]), "x");
    for file in [&iso, &chd, &eboot, &big] {
        let (result, _) = run_ps3(&f, file, None).await;
        assert_eq!(resolved(result).args, no_gui(file));
    }
    assert!(logs.infos().iter().any(|i| i.contains("disc image")));
}

#[tokio::test]
async fn boots_a_serial_file_also_game_ps3_inside_game_ps3_by_its_serial_without_a_warning() {
    let (logs, _guard) = capture();
    let f = Fixture::new();
    let serial = touch(&f.rom(&["ps3", "Journey.ps3"]), "\u{FEFF}npua80069\r\n");
    let (result, _) = run_ps3(&f, &serial, None).await;
    assert_eq!(resolved(result).args, no_gui("%RPCS3_GAMEID%:NPUA80069"));
    let folder = f.rom(&["ps3", "Flower.ps3"]);
    touch(&j(&folder, &["Flower.ps3"]), "NPUA80083");
    let (result, _) = run_ps3(&f, &folder, None).await;
    assert_eq!(resolved(result).args, no_gui("%RPCS3_GAMEID%:NPUA80083"));
    assert!(logs.infos().iter().any(|i| i.contains("serial file")));
    assert_eq!(logs.warnings(), Vec::<String>::new());
}

#[tokio::test]
async fn fails_clearly_when_a_small_ps3_file_holds_no_serial() {
    let f = Fixture::new();
    for content in ["", "hello world", "BLUS3044"] {
        let bad = touch(&f.rom(&["ps3", "Bad.ps3"]), content);
        let (result, _) = run_ps3(&f, &bad, None).await;
        let err = error(result);
        assert_eq!(err.kind, LaunchErrorKind::Failed);
        assert!(err.message.contains("Bad.ps3 does not hold a PS3 serial"));
    }
}

#[tokio::test]
async fn boots_an_rpcs3_create_shortcut_lnk_by_the_serial_in_its_arguments() {
    let (logs, _guard) = capture();
    let f = Fixture::new();
    let lnk = touch(&f.rom(&["ps3", "Journey.lnk"]), "x");
    let rpcs3 = j(&f.dir, &["RPCS3", "rpcs3.exe"]);
    let calls: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let read: ReadShortcut = {
        let calls = calls.clone();
        let link = ShortcutLink {
            target: rpcs3.clone(),
            args: Some("--no-gui \"%rpcs3_gameid%:npua80069\"".to_string()),
            cwd: Some(dirname(&rpcs3)),
        };
        Arc::new(move |file: &Path| {
            calls.lock().push(file.to_path_buf());
            let link = link.clone();
            async move { Ok(link) }.boxed()
        })
    };
    let (result, made) = run_ps3(&f, &lnk, Some(read)).await;
    let result = resolved(result);
    assert_eq!(result.file, made);
    assert_eq!(result.args, no_gui("%RPCS3_GAMEID%:NPUA80069"));
    assert_eq!(*calls.lock(), vec![PathBuf::from(&lnk)]);
    assert!(logs
        .infos()
        .iter()
        .any(|i| i.contains("shortcut with a serial")));
    assert_eq!(logs.warnings(), Vec::<String>::new());
}

#[tokio::test]
async fn boots_the_game_folder_or_file_a_lnk_points_at_also_as_a_path_in_rpcs3_exe_arguments() {
    let (logs, _guard) = capture();
    let f = Fixture::new();
    let rpcs3 = touch(&j(&f.dir, &["RPCS3", "rpcs3.exe"]), "x");
    let lnk = touch(&f.rom(&["ps3", "Game.lnk"]), "x");
    let disc = j(&f.dir, &["Games", "Demon's Souls"]);
    let eboot = touch(&j(&disc, &["PS3_GAME", "USRDIR", "EBOOT.BIN"]), "x");
    let iso = touch(&j(&f.dir, &["Games", "Game (USA).iso"]), "x");
    let link = |target: &str, args: Option<String>, cwd: Option<String>| ShortcutLink {
        target: target.to_string(),
        args,
        cwd,
    };
    let cases: Vec<(ShortcutLink, &str, &str)> = vec![
        (
            link(&disc, None, None),
            disc.as_str(),
            "shortcut to a disc game folder",
        ),
        (
            link(&iso, Some(String::new()), None),
            iso.as_str(),
            "shortcut to a disc image",
        ),
        (
            link(&rpcs3, Some(format!("--no-gui \"{eboot}\"")), None),
            eboot.as_str(),
            "shortcut to a game file",
        ),
        (
            link(
                &rpcs3,
                Some("--no-gui \"Game (USA).iso\"".to_string()),
                Some(dirname(&iso)),
            ),
            iso.as_str(),
            "disc image",
        ),
    ];
    for (shortcut, expected, reason) in cases {
        logs.infos.lock().clear();
        let (result, _) = run_ps3(&f, &lnk, Some(reads(shortcut))).await;
        assert_eq!(resolved(result).args, no_gui(expected));
        assert!(logs
            .infos()
            .iter()
            .any(|i| i.contains(reason) && i.contains(expected)));
    }
}

#[tokio::test]
async fn fails_clearly_for_a_lnk_that_is_unreadable_or_points_at_no_ps3_game() {
    let f = Fixture::new();
    let rpcs3 = touch(&j(&f.dir, &["RPCS3", "rpcs3.exe"]), "x");
    let lnk = touch(&f.rom(&["ps3", "Notepad.lnk"]), "x");
    let notepad = touch(&j(&f.dir, &["Windows", "notepad.exe"]), "x");
    let unreadable: ReadShortcut =
        Arc::new(|_file: &Path| async { Err(anyhow::anyhow!("not a shortcut")) }.boxed());
    let readers: Vec<ReadShortcut> = vec![
        unreadable,
        reads(ShortcutLink {
            target: notepad,
            args: Some("readme.txt".to_string()),
            cwd: None,
        }),
        reads(ShortcutLink {
            target: rpcs3,
            args: Some("--no-gui".to_string()),
            cwd: None,
        }),
        reads(ShortcutLink {
            target: j(&f.dir, &["Gone", "EBOOT.BIN"]),
            args: None,
            cwd: None,
        }),
    ];
    for read in readers {
        let (result, _) = run_ps3(&f, &lnk, Some(read)).await;
        let err = error(result);
        assert_eq!(err.kind, LaunchErrorKind::Failed);
        assert!(err
            .message
            .contains("Notepad.lnk is not an RPCS3 game shortcut"));
    }
}
