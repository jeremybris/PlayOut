use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use playout_shared::types::{LaunchSpec, ScannedGame};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::rom_scanner::{
    extension_of, is_hidden_name, load_mame_assets, parse_cue_files, parse_m3u, parse_mame_assets,
    rom_game_folder, scan_rom_root, system_folder_of, RomScanOptions, RomScanResult,
};
use super::systems::{load_system_catalog, SystemCatalog};
use crate::logger::{create_logger, Logger};

/// The workspace's root (the TS repository's root: `resources/` is the original folder).
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

static CATALOG: LazyLock<SystemCatalog> = LazyLock::new(|| {
    load_system_catalog(
        root()
            .join("resources")
            .join("systems")
            .join("systems.json"),
    )
    .expect("the bundled systems.json")
});

static ARCADE_ASSETS: LazyLock<Arc<HashSet<String>>> = LazyLock::new(|| {
    Arc::new(
        load_mame_assets(
            root()
                .join("resources")
                .join("systems")
                .join("mame-assets.json"),
        )
        .expect("the bundled mame-assets.json"),
    )
});

/// A ROM root in a temp folder (`<temp>/My ROMs`), removed when dropped.
struct Roms {
    _tmp: TempDir,
    root: PathBuf,
}

impl Roms {
    fn new() -> Roms {
        let tmp = tempfile::Builder::new()
            .prefix("playout-roms-")
            .tempdir()
            .expect("a temp dir");
        let root = tmp.path().join("My ROMs");
        std::fs::create_dir(&root).expect("mkdir");
        Roms { _tmp: tmp, root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        rel.split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }

    /// Writes a file ('data' unless `content` is given) and answers its path as the scan spells it.
    fn file_with(&self, rel: &str, content: &str) -> String {
        let full = self.path(rel);
        std::fs::create_dir_all(full.parent().expect("a parent")).expect("mkdir");
        std::fs::write(&full, content).expect("write");
        full.to_string_lossy().into_owned()
    }

    fn file(&self, rel: &str) -> String {
        self.file_with(rel, "data")
    }

    fn folder(&self, rel: &str) -> String {
        let full = self.path(rel);
        std::fs::create_dir_all(&full).expect("mkdir");
        full.to_string_lossy().into_owned()
    }

    fn join(&self, parts: &[&str]) -> String {
        parts
            .iter()
            .fold(self.root.clone(), |path, part| path.join(part))
            .to_string_lossy()
            .into_owned()
    }

    fn options(&self) -> RomScanOptions {
        RomScanOptions {
            roms_root: self.root.clone(),
            find_system_for_folder: Arc::new(|name| CATALOG.find_system_for_folder(name).cloned()),
            log: Logger::silent(),
            progress: None,
            max_depth: None,
            arcade_assets: None,
        }
    }

    async fn scan(&self) -> RomScanResult {
        scan_rom_root(self.options()).await
    }
}

fn rom_path(game: &ScannedGame) -> &str {
    game.rom_path.as_deref().unwrap_or("")
}

fn by_path(result: &RomScanResult) -> HashMap<String, &ScannedGame> {
    result
        .games
        .iter()
        .map(|g| (rom_path(g).to_string(), g))
        .collect()
}

fn sorted_paths(by_path: &HashMap<String, &ScannedGame>) -> Vec<String> {
    let mut paths: Vec<String> = by_path.keys().cloned().collect();
    paths.sort();
    paths
}

fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
}

fn extra<'a>(game: &'a ScannedGame, key: &str) -> Option<&'a Value> {
    game.extra.as_ref().and_then(|extra| extra.get(key))
}

/// The emulator command the scan chose for the game (`launch.emulatorId`).
fn emulator_id(game: &ScannedGame) -> Option<&str> {
    match &game.launch {
        LaunchSpec::Emulator { emulator_id, .. } => emulator_id.as_deref(),
        _ => panic!("not an emulator launch"),
    }
}

fn error_of<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err.to_string(),
    }
}

/// The warnings logged on this thread while the guard lives (the TS tests passed a logger of their own; the Rust
/// `Logger` writes through `tracing`, so the test listens there).
struct WarnCapture {
    warned: Arc<Mutex<Vec<String>>>,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0 = value.to_string();
        }
    }
}

impl tracing::Subscriber for WarnCapture {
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
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.warned.lock().push(visitor.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// Scans with a logger whose warnings are kept.
async fn scan_warned(roms: &Roms) -> (RomScanResult, Vec<String>) {
    let warned: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = create_logger("rom-scanner-test");
    let guard = tracing::subscriber::set_default(WarnCapture {
        warned: warned.clone(),
    });
    let result = scan_rom_root(RomScanOptions {
        log,
        ..roms.options()
    })
    .await;
    drop(guard);
    let warned = warned.lock().clone();
    (result, warned)
}

// ---- helpers ----

#[test]
fn extracts_extensions_from_the_last_dot_and_flags_hidden_names() {
    assert_eq!(extension_of("Game (USA).sfc"), ".sfc");
    assert_eq!(extension_of("Game.v1.2.ZIP"), ".zip");
    assert_eq!(extension_of("README"), ".");
    assert_eq!(extension_of(".hidden"), ".");
    assert!(is_hidden_name(".DS_Store"));
    // ES-DE only hides '.'-prefixed names; '_Unsorted' and '_wip.sfc' are ordinary entries.
    assert!(!is_hidden_name("_backup"));
    assert!(is_hidden_name("Thumbs.db"));
    assert!(is_hidden_name("gamelist.xml"));
    assert!(!is_hidden_name("Game.sfc"));
    // A PS5 package being unpacked (PS5PKGTool's staging folder) is not a game yet.
    assert!(is_hidden_name(&format!(
        "PPSA01234-app.extracting.{}",
        "a1".repeat(16)
    )));
    assert!(!is_hidden_name("Game.extracting.notaguid"));
    assert!(is_hidden_name(".playout-held"));
}

#[test]
fn loads_the_mame_bios_device_lists_and_rejects_malformed_ones() {
    // ES-DE's MAME 0.289 lists: 95 BIOS sets + 1414 device sets, lower-cased.
    assert!(ARCADE_ASSETS.len() > 1400);
    for name in [
        "neogeo", "sys573", "coh1002m", "qsound", "ym2608", "m68705p3",
    ] {
        assert!(ARCADE_ASSETS.contains(name), "{name}");
    }
    assert!(!ARCADE_ASSETS.contains("mslug"));
    assert_eq!(
        parse_mame_assets(r#"{"bioses":["NeoGeo"],"devices":["QSound"]}"#, None)
            .expect("the names"),
        HashSet::from(["neogeo".to_string(), "qsound".to_string()])
    );
    let error = error_of(parse_mame_assets(r#"{"bioses":[]}"#, None));
    assert!(error.contains("malformed"), "{error}");
    let error = error_of(parse_mame_assets(r#"{"bioses":[],"devices":[]}"#, None));
    assert!(error.contains("lists no MAME"), "{error}");
    let error = error_of(parse_mame_assets("not json", None));
    assert!(error.contains("not valid JSON"), "{error}");
    let error = error_of(load_mame_assets(root().join("nope.json")));
    assert!(error.contains("Cannot read the MAME"), "{error}");
}

/// An absolute folder of this platform, and its separator (the TS test wrote Windows paths).
fn psx_dir() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("C:\\r\\psx", "\\")
    } else {
        ("/r/psx", "/")
    }
}

#[test]
fn parses_m3u_playlists_and_cue_sheets_relative_to_their_folder() {
    let (dir, sep) = psx_dir();
    assert_eq!(
        parse_m3u(
            "# comment\r\nGame (Disc 1).chd\r\n\r\n  Game (Disc 2).chd \r\n",
            dir
        ),
        vec![
            format!("{dir}{sep}Game (Disc 1).chd"),
            format!("{dir}{sep}Game (Disc 2).chd")
        ]
    );
    assert_eq!(
        parse_cue_files(
            "FILE \"Track 01.bin\" BINARY\n  TRACK 01 MODE2/2352\nFILE track02.bin BINARY\n",
            dir
        ),
        vec![
            format!("{dir}{sep}Track 01.bin"),
            format!("{dir}{sep}track02.bin")
        ]
    );
}

/// Not in the original: JavaScript's \s takes a byte order mark, which Rust's does not.
#[test]
fn reads_a_cue_sheet_that_starts_with_a_byte_order_mark() {
    let (dir, sep) = psx_dir();
    assert_eq!(
        parse_cue_files("\u{FEFF}FILE \"Track 01.bin\" BINARY\r\n", dir),
        vec![format!("{dir}{sep}Track 01.bin")]
    );
}

#[test]
fn names_the_system_folder_of_a_rom() {
    if cfg!(windows) {
        assert_eq!(
            system_folder_of("C:\\ROMs", "C:\\ROMs\\snes\\Sub\\Game.sfc"),
            "snes"
        );
    } else {
        assert_eq!(system_folder_of("/ROMs", "/ROMs/snes/Sub/Game.sfc"), "snes");
    }
}

// ---- scanRomRoot ----

#[tokio::test]
async fn returns_nothing_for_a_missing_root() {
    let roms = Roms::new();
    let result = scan_rom_root(RomScanOptions {
        roms_root: roms.root.join("nope"),
        ..roms.options()
    })
    .await;
    assert_eq!(result, RomScanResult::default());
}

#[tokio::test]
async fn scans_a_mixed_rom_tree_the_way_es_de_would() {
    let roms = Roms::new();
    // snes: plain files, a zip, an unrelated text file, a hidden name, underscore names (not hidden, as in ES-DE),
    // a media folder and a nested sub-folder.
    let mario = roms.file("snes/Super Mario World (USA) [!].sfc");
    let zelda = roms.file_with(
        "snes/Legend of Zelda, The - A Link to the Past (Europe).zip",
        "PK",
    );
    roms.file("snes/readme.txt");
    roms.file("snes/.hidden.sfc");
    roms.file("snes/.git/objects/x.sfc");
    let wip = roms.file("snes/_wip.sfc");
    let unsorted = roms.file("snes/_Unsorted/Hidden.sfc");
    roms.file("snes/media/covers/Super Mario World (USA).png");
    roms.file("snes/images/Super Mario World (USA).sfc");
    roms.file("snes/downloaded_media/x.sfc");
    roms.file("snes/manuals/x.sfc");
    roms.file("snes/videos/x.sfc");
    let hack = roms.file("snes/Hacks/Kaizo Mario (Hack).SFC");
    roms.file("snes/Broken/noload.txt");
    roms.file("snes/Broken/Should Not Appear.sfc");

    // psx: an m3u listing two discs plus a single-disc chd and a cue/bin pair.
    let ff7 = roms.file_with(
        "psx/Final Fantasy VII (USA).m3u",
        "Final Fantasy VII (USA) (Disc 1).chd\nFinal Fantasy VII (USA) (Disc 2).chd\n",
    );
    roms.file("psx/Final Fantasy VII (USA) (Disc 1).chd");
    roms.file("psx/Final Fantasy VII (USA) (Disc 2).chd");
    let crash = roms.file("psx/Crash Bandicoot (USA).chd");
    let cue = roms.file_with(
        "psx/Tekken (USA).cue",
        "FILE \"Tekken (USA).bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n",
    );
    roms.file("psx/Tekken (USA).bin");
    // A multi-disc game modelled as a Game.m3u directory holding the discs: the directory is the game.
    let m3u_dir = roms.folder("psx/Chrono Cross (USA).m3u");
    roms.file_with(
        "psx/Chrono Cross (USA).m3u/Chrono Cross (USA).m3u",
        "Chrono Cross (USA) (Disc 1).chd\n",
    );
    roms.file("psx/Chrono Cross (USA).m3u/Chrono Cross (USA) (Disc 1).chd");

    // ps3: a directory game that must not be descended into.
    let sotc = roms.folder("ps3/Shadow of the Colossus.ps3");
    roms.file("ps3/Shadow of the Colossus.ps3/PS3_GAME/USRDIR/EBOOT.BIN");
    roms.file("ps3/Shadow of the Colossus.ps3/PS3_GAME/ICON0.PNG");

    // Folders that match no system, a noload.txt system, a disabled folder and plain files at the root.
    roms.file("unknownsystem/game.bin");
    roms.file("Not A System/thing.sfc");
    roms.file("gba/noload.txt");
    roms.file("gba/Pokemon.gba");
    roms.file("stray.sfc");
    roms.folder(".git");
    roms.folder("media");
    roms.file("media/snes.png");
    // RPCS3's hard drive (updates, DLC): neither a system nor an unknown folder.
    roms.file("PS3 HDD/dev_hdd0/game/BLUS30443/USRDIR/EBOOT.BIN");
    // What the move to Updates and DLC set aside, and PlayOut's in-progress copies: never systems or unknown
    // folders.
    roms.file("PS3 HDD.playout-old/dev_hdd0/game/BLUS30443/PARAM.SFO");
    roms.file("snes/Copy.playout-new/game.sfc");
    // A disc image moved aside while its recompilation is tested (services/held_files): never a game.
    roms.file_with(
        "psx/.playout-held/m3x9k2-4f7a1c/Held Game (USA).cue",
        "FILE \"Held Game (USA).bin\" BINARY",
    );
    roms.file("psx/.playout-held/m3x9k2-4f7a1c/Held Game (USA).bin");
    roms.file("snes/Hacks/.playout-held/m3x9k2-4f7a1c/Held.sfc");

    let progress: Arc<Mutex<Vec<(usize, Option<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = progress.clone();
    let result = scan_rom_root(RomScanOptions {
        progress: Some(Arc::new(move |n, m| {
            sink.lock().push((n, m.map(str::to_string)));
        })),
        ..roms.options()
    })
    .await;

    assert_eq!(
        result.unknown_folders,
        vec!["Not A System", "unknownsystem"]
    );
    assert_eq!(result.systems_scanned, vec!["ps3", "psx", "snes"]);

    let by_path = by_path(&result);
    assert_eq!(
        sorted_paths(&by_path),
        sorted(vec![
            mario.clone(),
            zelda.clone(),
            wip,
            unsorted.clone(),
            hack.clone(),
            ff7.clone(),
            crash.clone(),
            cue.clone(),
            m3u_dir.clone(),
            sotc.clone()
        ])
    );
    assert_eq!(by_path[&unsorted].external_id, "snes/_Unsorted/Hidden.sfc");

    let game = by_path[&mario];
    assert_eq!(
        serde_json::to_value(game).expect("JSON"),
        json!({
            "source": "rom",
            "externalId": "snes/Super Mario World (USA) [!].sfc",
            "platformId": "snes",
            "title": "Super Mario World",
            "romPath": mario,
            "launch": { "kind": "emulator", "systemId": "snes", "romPath": mario },
            "tracking": { "mode": "spawned" },
            "extra": { "tags": "USA, !", "extension": ".sfc", "fileSize": 4 }
        })
    );
    assert_eq!(
        by_path[&zelda].title,
        "Legend of Zelda, The - A Link to the Past"
    );
    assert_eq!(extra(by_path[&zelda], "extension"), Some(&json!(".zip")));
    assert_eq!(extra(by_path[&zelda], "fileSize"), Some(&json!(2)));
    assert_eq!(extra(by_path[&zelda], "tags"), Some(&json!("Europe")));
    assert_eq!(
        by_path[&hack].external_id,
        "snes/Hacks/Kaizo Mario (Hack).SFC"
    );
    assert_eq!(extra(by_path[&hack], "extension"), Some(&json!(".sfc")));

    assert_eq!(by_path[&ff7].title, "Final Fantasy VII");
    assert_eq!(extra(by_path[&ff7], "extension"), Some(&json!(".m3u")));
    assert_eq!(extra(by_path[&ff7], "tags"), Some(&json!("USA")));
    assert_eq!(by_path[&crash].title, "Crash Bandicoot");
    assert_eq!(by_path[&cue].title, "Tekken");
    let chrono = by_path[&m3u_dir];
    assert_eq!(chrono.title, "Chrono Cross");
    assert_eq!(chrono.external_id, "psx/Chrono Cross (USA).m3u");
    assert_eq!(extra(chrono, "directory"), Some(&json!(true)));
    assert_eq!(extra(chrono, "extension"), Some(&json!(".m3u")));
    assert_eq!(extra(chrono, "fileSize"), Some(&json!(0)));

    let colossus = by_path[&sotc];
    assert_eq!(colossus.platform_id, "ps3");
    assert_eq!(colossus.title, "Shadow of the Colossus");
    assert_eq!(colossus.external_id, "ps3/Shadow of the Colossus.ps3");
    assert_eq!(
        colossus.launch,
        LaunchSpec::Emulator {
            system_id: "ps3".into(),
            rom_path: sotc.clone(),
            emulator_id: None
        }
    );
    // It holds PS3_GAME: a disc dump (Convert makes an ISO of it, not a package).
    assert_eq!(extra(colossus, "directory"), Some(&json!(true)));
    assert_eq!(extra(colossus, "extension"), Some(&json!(".ps3")));
    assert_eq!(extra(colossus, "ps3Kind"), Some(&json!("disc")));

    let titles: Vec<&str> = result.games.iter().map(|g| g.title.as_str()).collect();
    assert!(!titles.contains(&"Should Not Appear"));
    assert!(!titles.contains(&"Pokemon"));
    assert!(!titles.contains(&"stray"));
    assert!(!result
        .games
        .iter()
        .any(|g| rom_path(g).contains("Disc 1") || rom_path(g).contains("Disc 2")));
    assert!(!result.games.iter().any(|g| rom_path(g).ends_with(".bin")));
    assert!(!result.games.iter().any(|g| rom_path(g).contains("EBOOT")));

    // Progress was reported per system with a running total.
    let progress = progress.lock();
    assert!(progress.iter().any(|(_, m)| {
        m.as_deref() == Some("Scanning snes…")
            || m.as_deref()
                .is_some_and(|m| m.starts_with("Scanning Nintendo"))
    }));
    assert_eq!(progress.last().map(|(n, _)| *n), Some(result.games.len()));
    assert_eq!(
        progress
            .iter()
            .filter(|(_, m)| m.as_deref().is_some_and(|m| m.ends_with("games")))
            .count(),
        3
    );
}

/// Not in the original: the order localeCompare(..., 'en') gives the names of a folder.
#[tokio::test]
async fn lists_a_folder_in_english_order() {
    let roms = Roms::new();
    for name in [
        "Zelda",
        "\u{e9}clair",
        "Earth",
        "_wip",
        "apple",
        "10",
        "fox",
    ] {
        roms.file(&format!("snes/{name}.sfc"));
    }
    let result = roms.scan().await;
    assert_eq!(
        result
            .games
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "snes/_wip.sfc",
            "snes/10.sfc",
            "snes/apple.sfc",
            "snes/Earth.sfc",
            "snes/\u{e9}clair.sfc",
            "snes/fox.sfc",
            "snes/Zelda.sfc"
        ]
    );
}

#[tokio::test]
async fn matches_system_folders_by_alias_and_case() {
    let roms = Roms::new();
    let rom = roms.file("MegaDrive/Sonic (USA).md");
    roms.file("PS1/Spyro (USA).chd");
    let result = roms.scan().await;
    assert_eq!(
        sorted(result.games.iter().map(|g| g.platform_id.clone()).collect()),
        vec!["megadrive", "psx"]
    );
    let megadrive = result
        .games
        .iter()
        .find(|g| g.platform_id == "megadrive")
        .expect("the Mega Drive game");
    assert_eq!(rom_path(megadrive), rom);
    assert_eq!(megadrive.external_id, "MegaDrive/Sonic (USA).md");
}

#[tokio::test]
async fn lists_nintendo_switch_2_games_from_the_switch2_folder_and_its_aliases() {
    let roms = Roms::new();
    let nup = roms.file("switch2/Mario Kart World.nup");
    roms.file("switch2/Donkey Kong Bananza.nx");
    roms.file("switch2/Kirby Air Riders.xci");
    roms.file("switch2/Pokemon Legends Z-A.nsp");
    roms.file("switch2/readme.txt");
    roms.file("Switch 2/Drag x Drive.nup");
    let result = roms.scan().await;
    assert!(result.games.iter().all(|g| g.platform_id == "switch2"));
    assert_eq!(
        sorted(result.games.iter().map(|g| g.external_id.clone()).collect()),
        vec![
            "Switch 2/Drag x Drive.nup",
            "switch2/Donkey Kong Bananza.nx",
            "switch2/Kirby Air Riders.xci",
            "switch2/Mario Kart World.nup",
            "switch2/Pokemon Legends Z-A.nsp"
        ]
    );
    assert!(result
        .games
        .iter()
        .find(|g| g.external_id.ends_with(".nup"))
        .is_some_and(|g| g.rom_path.is_some()));
    assert!(result.games.iter().any(|g| rom_path(g) == nup));
}

#[tokio::test]
async fn drops_mame_bios_and_device_sets_from_arcade_folders_but_keeps_them_elsewhere() {
    let roms = Roms::new();
    roms.file("arcade/neogeo.zip");
    roms.file("arcade/NeoGeo.7z");
    roms.file("arcade/mslug.zip");
    // BIOS sets missing from the old hand-written list, and device sets of a full non-merged set.
    roms.file("arcade/sys573.zip");
    roms.file("arcade/coh1002m.zip");
    roms.file("arcade/qsound.zip");
    roms.file("arcade/qsound_hle.zip");
    roms.file("arcade/ym2608.zip");
    roms.file("arcade/m68705p3.zip");
    roms.file("mame/sys573.zip");
    roms.file("mame/sf2.zip");
    roms.file("neogeo/neogeo.zip");
    roms.file("neogeo/kof98.zip");
    roms.file("fbneo/neogeo.zip");
    roms.file("snes/neogeo.zip");
    roms.file("snes/qsound.zip");
    let result = scan_rom_root(RomScanOptions {
        arcade_assets: Some(ARCADE_ASSETS.clone()),
        ..roms.options()
    })
    .await;
    assert_eq!(
        sorted(result.games.iter().map(|g| g.external_id.clone()).collect()),
        vec![
            "arcade/mslug.zip",
            "mame/sf2.zip",
            "neogeo/kof98.zip",
            "snes/neogeo.zip",
            "snes/qsound.zip"
        ]
    );

    // Without the list nothing is filtered (the service always passes the bundled one).
    let unfiltered = roms.scan().await;
    assert!(unfiltered
        .games
        .iter()
        .any(|g| g.external_id == "arcade/qsound.zip"));
}

#[tokio::test]
async fn treats_a_directory_named_like_a_game_file_as_the_game_as_es_de_does() {
    let roms = Roms::new();
    // ROM hack folder: the folder holds the ROM and a patch; the folder is the game, not its content.
    let hack_dir = roms.folder("snes/Hacks/Game.zip");
    roms.file_with("snes/Hacks/Game.zip/Game.zip", "PK");
    roms.file("snes/Hacks/Game.zip/patch.ips");
    // A multi-file dump folder yields one game, not one per inner file.
    let chd_dir = roms.folder("psx/Game.chd");
    roms.file("psx/Game.chd/Disc1.chd");
    roms.file("psx/Game.chd/Disc2.chd");
    // xbox360 lists the extensionless '.' marker: a plain sub-folder is still descended into.
    let sports = roms.file("xbox360/Sports/game.iso");
    // Plain sub-folders are still descended into (the existing Kaizo case).
    let kaizo = roms.file("snes/Hacks/Kaizo Mario (Hack).sfc");

    let result = roms.scan().await;
    let by_path = by_path(&result);
    assert_eq!(
        sorted_paths(&by_path),
        sorted(vec![
            hack_dir.clone(),
            chd_dir.clone(),
            sports.clone(),
            kaizo
        ])
    );
    let hack = by_path[&hack_dir];
    assert_eq!(hack.external_id, "snes/Hacks/Game.zip");
    assert_eq!(extra(hack, "directory"), Some(&json!(true)));
    assert_eq!(extra(hack, "extension"), Some(&json!(".zip")));
    let chd = by_path[&chd_dir];
    assert_eq!(chd.external_id, "psx/Game.chd");
    assert_eq!(extra(chd, "directory"), Some(&json!(true)));
    assert_eq!(extra(chd, "extension"), Some(&json!(".chd")));
    assert_eq!(by_path[&sports].external_id, "xbox360/Sports/game.iso");
    assert!(!result
        .games
        .iter()
        .any(|g| g.external_id == "snes/Hacks/Game.zip/Game.zip"));
}

// ---- PS4 game folders ----

#[tokio::test]
async fn lists_a_dumped_ps4_folder_as_one_game_launched_through_its_eboot_bin() {
    let roms = Roms::new();
    let drive = "ps4/DRIVECLUB - [EU] [EN] [1.28]";
    let eboot = roms.file_with(&format!("{drive}/eboot.bin"), "ELF");
    roms.file(&format!("{drive}/game000.dat"));
    roms.file(&format!("{drive}/sce_module/libc.bin"));
    roms.file(&format!("{drive}/sce_module/libSceFios2.bin"));
    roms.file(&format!("{drive}/sce_sys/param.bin"));
    roms.file(&format!("{drive}/dlc00/data.bin"));
    // Upper-case EBOOT.BIN in a nested folder (sorting folders by genre), plus a patch folder of its own.
    let gt = roms.file("ps4/Racing/Gran Turismo 7/EBOOT.BIN");
    roms.file("ps4/Racing/Gran Turismo 7/sce_module/libfoo.bin");
    // ES-DE's own layouts stay: a .ps4 directory is the game, as is a shortcut.
    let serial_dir = roms.folder("ps4/Bloodborne.ps4");
    roms.file("ps4/Bloodborne.ps4/eboot.bin");
    let shortcut = roms.file("ps4/shortcuts/Astro Bot.lnk");
    // A loose .bin outside any game folder is still listed, as ES-DE would.
    let loose = roms.file("ps4/Loose Game.bin");

    let result = roms.scan().await;
    let by_path = by_path(&result);
    assert_eq!(
        sorted_paths(&by_path),
        sorted(vec![
            serial_dir.clone(),
            shortcut.clone(),
            loose.clone(),
            eboot.clone(),
            gt.clone()
        ])
    );

    let dc = by_path[&eboot];
    assert_eq!(dc.title, "DRIVECLUB");
    assert_eq!(dc.external_id, "ps4/DRIVECLUB - [EU] [EN] [1.28]/eboot.bin");
    assert_eq!(dc.platform_id, "ps4");
    assert_eq!(
        dc.launch,
        LaunchSpec::Emulator {
            system_id: "ps4".into(),
            rom_path: eboot.clone(),
            emulator_id: Some("shadps4-eboot-bin-standalone".into())
        }
    );
    assert_eq!(extra(dc, "tags"), Some(&json!("EU, EN, 1.28")));
    assert_eq!(
        extra(dc, "gameFolder"),
        Some(&json!(roms.join(&["ps4", "DRIVECLUB - [EU] [EN] [1.28]"])))
    );
    assert_eq!(by_path[&gt].title, "Gran Turismo 7");

    let bb = by_path[&serial_dir];
    assert_eq!(bb.title, "Bloodborne");
    assert_eq!(extra(bb, "directory"), Some(&json!(true)));
    assert_eq!(
        bb.launch,
        LaunchSpec::Emulator {
            system_id: "ps4".into(),
            rom_path: serial_dir.clone(),
            emulator_id: None
        }
    );
    assert_eq!(by_path[&shortcut].title, "Astro Bot");
    assert_eq!(emulator_id(by_path[&loose]), None);
}

#[tokio::test(flavor = "current_thread")]
async fn leaves_out_a_folder_holding_nothing_but_its_eboot_bin_an_earlier_download_of_the_eboot_alone(
) {
    let roms = Roms::new();
    roms.file_with("ps4/Gravity Rush 2/eboot.bin", "ELF");
    let whole = roms.file_with("ps4/Knack/eboot.bin", "ELF");
    roms.file("ps4/Knack/sce_sys/param.sfo");
    let (result, warned) = scan_warned(&roms).await;
    assert_eq!(
        result.games.iter().map(rom_path).collect::<Vec<_>>(),
        vec![whole.as_str()]
    );
    // Left out, but not silently: the log says which folder and why.
    assert_eq!(
        warned,
        vec![format!(
            "not listing {}: it holds only eboot.bin, not a whole game",
            roms.join(&["ps4", "Gravity Rush 2"])
        )]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn leaves_out_a_ps4_folder_a_download_is_still_filling_a_part_in_it() {
    let roms = Roms::new();
    roms.file_with("ps4/Gravity Rush 2/eboot.bin", "ELF");
    roms.file("ps4/Gravity Rush 2/sce_module/libc.prx.part");
    roms.file("ps4/Gravity Rush 2/patch.pkg.t1700000000000.part");
    let whole = roms.file_with("ps4/Knack/eboot.bin", "ELF");
    roms.file("ps4/Knack/sce_sys/param.sfo");
    let (result, warned) = scan_warned(&roms).await;
    assert_eq!(
        result.games.iter().map(rom_path).collect::<Vec<_>>(),
        vec![whole.as_str()]
    );
    assert_eq!(
        warned,
        vec![format!(
            "not listing {}: a download into it is not finished (patch.pkg.t1700000000000.part is still there)",
            roms.join(&["ps4", "Gravity Rush 2"])
        )]
    );
}

#[tokio::test]
async fn lists_a_dumped_ps5_folder_as_one_game_with_no_emulator_and_ps5_images_and_packages_as_games(
) {
    let roms = Roms::new();
    let astro = "ps5/Astro Bot - [US] [1.05]";
    let eboot = roms.file_with(&format!("{astro}/eboot.bin"), "ELF");
    roms.file_with(
        &format!("{astro}/sce_sys/param.json"),
        r#"{"titleId":"PPSA01325"}"#,
    );
    roms.file(&format!("{astro}/sce_module/libc.bin"));
    roms.file(&format!("{astro}/sce_sys/about/right.pkg"));
    roms.file(&format!("{astro}/data.exfat"));
    let ffpkg = roms.file("ps5/Demon Souls.ffpkg");
    let ffpfs = roms.file("ps5/Returnal.ffpfs");
    let ffpfsc = roms.file("ps5/Ratchet.ffpfsc");
    let exfat = roms.file("ps5/Spider-Man 2.exfat");
    let pkg = roms.file("ps5/Gran Turismo 7 (USA).pkg");
    let lnk = roms.file("ps5/Stellar Blade.lnk");
    roms.file("ps5/Loose.bin");
    roms.file("ps5/readme.txt");
    let result = roms.scan().await;
    assert!(result.games.iter().all(|g| g.platform_id == "ps5"));
    let by_path = by_path(&result);
    assert_eq!(
        sorted_paths(&by_path),
        sorted(vec![
            eboot.clone(),
            ffpkg,
            ffpfs,
            ffpfsc,
            exfat,
            pkg.clone(),
            lnk
        ])
    );
    let game = by_path[&eboot];
    assert_eq!(game.title, "Astro Bot");
    let folder = roms.join(&["ps5", "Astro Bot - [US] [1.05]"]);
    assert_eq!(extra(game, "gameFolder"), Some(&json!(folder)));
    assert_eq!(
        game.launch,
        LaunchSpec::Emulator {
            system_id: "ps5".into(),
            rom_path: eboot.clone(),
            emulator_id: None
        }
    );
    assert_eq!(rom_game_folder(&eboot, game), Some(folder));
    assert_eq!(by_path[&pkg].title, "Gran Turismo 7");
}

#[tokio::test]
async fn does_not_treat_eboot_bin_as_special_on_other_systems() {
    let roms = Roms::new();
    roms.file("psx/Game/eboot.bin");
    roms.file("psx/Game/track.bin");
    let result = roms.scan().await;
    assert_eq!(
        sorted(result.games.iter().map(|g| g.title.clone()).collect()),
        vec!["eboot", "track"]
    );
}

/// A PARAM.SFO holding one text key (what ps3_folder_kind reads: CATEGORY).
fn sfo(key: &str, value: &str) -> Vec<u8> {
    let key_bytes: Vec<u8> = key.bytes().chain(std::iter::once(0)).collect();
    let data: Vec<u8> = value.bytes().chain(std::iter::once(0)).collect();
    let key_table = 20 + 16;
    let data_table = key_table + key_bytes.len();
    let mut out = vec![0u8; data_table + data.len()];
    out[0..4].copy_from_slice(&0x0050_5346u32.to_be_bytes());
    out[4..8].copy_from_slice(&0x101u32.to_le_bytes());
    out[8..12].copy_from_slice(&(key_table as u32).to_le_bytes());
    out[12..16].copy_from_slice(&(data_table as u32).to_le_bytes());
    out[16..20].copy_from_slice(&1u32.to_le_bytes());
    out[20..22].copy_from_slice(&0u16.to_le_bytes());
    out[22..24].copy_from_slice(&0x0204u16.to_le_bytes());
    out[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
    out[28..32].copy_from_slice(&(data.len() as u32).to_le_bytes());
    out[32..36].copy_from_slice(&0u32.to_le_bytes());
    out[key_table..key_table + key_bytes.len()].copy_from_slice(&key_bytes);
    out[data_table..].copy_from_slice(&data);
    out
}

// ---- Xbox and PS3 game folders ----

#[tokio::test]
async fn lists_an_extracted_xbox_360_or_xbox_folder_as_one_game_through_its_default_xex_default_xbe(
) {
    let roms = Roms::new();
    let xex = roms.file_with("xbox360/Burnout Revenge/default.xex", "XEX2");
    roms.file("xbox360/Burnout Revenge/other.xex");
    roms.file("xbox360/Burnout Revenge/nxeart");
    roms.file("xbox360/Burnout Revenge/$SystemUpdate/su20076000_00000000");
    // Homebrew is often just its default.xex: still a game.
    let alone = roms.file("xbox360/Homebrew/default.xex");
    // In the system folder itself, default.xex is a file like any other, and its neighbours stay listed.
    let loose = roms.file("xbox360/default.xex");
    let loose_zar = roms.file("xbox360/Other.zar");
    let xbe = roms.file("xbox/Halo/default.xbe");
    roms.file("xbox/Halo/dashupdate.xbe");
    let result = roms.scan().await;
    let by_path = by_path(&result);
    assert_eq!(
        sorted_paths(&by_path),
        sorted(vec![
            xex.clone(),
            alone,
            loose.clone(),
            loose_zar,
            xbe.clone()
        ])
    );
    assert_eq!(
        by_path[&xex].external_id,
        "xbox360/Burnout Revenge/default.xex"
    );
    assert_eq!(by_path[&xex].title, "Burnout Revenge");
    assert_eq!(
        extra(by_path[&xex], "gameFolder"),
        Some(&json!(roms.join(&["xbox360", "Burnout Revenge"])))
    );
    assert_eq!(by_path[&xbe].title, "Halo");
    // xemu boots disc images only: an Xbox folder starts in Cxbx-Reloaded.
    assert_eq!(emulator_id(by_path[&xbe]), Some("cxbx-reloaded-standalone"));
    assert_eq!(emulator_id(by_path[&xex]), None);
    assert_eq!(extra(by_path[&loose], "gameFolder"), None);
}

#[tokio::test]
async fn lists_a_ps3_jb_or_psn_folder_named_without_ps3_as_a_game_as_rpcs3_boots_it() {
    let roms = Roms::new();
    // A dot in the folder name is no extension: the title keeps it.
    let disc = roms.folder("ps3/Sly Cooper Vol. 1 [BCUS98123] [v1.10]");
    roms.file("ps3/Sly Cooper Vol. 1 [BCUS98123] [v1.10]/PS3_DISC.SFB");
    roms.file("ps3/Sly Cooper Vol. 1 [BCUS98123] [v1.10]/PS3_GAME/USRDIR/EBOOT.BIN");
    let psn = roms.folder("ps3/Journey");
    std::fs::write(Path::new(&psn).join("PARAM.SFO"), sfo("CATEGORY", "HG")).expect("write");
    roms.file("ps3/Journey/USRDIR/EBOOT.BIN");
    // Not games: a USRDIR without PARAM.SFO, and an update / DLC folder copied from a dev_hdd0 (category GD, AC).
    roms.file("ps3/Odd/USRDIR/x.bin");
    roms.file("ps3/dev_hdd0/game/BLUS30001/USRDIR/EBOOT.BIN");
    std::fs::write(
        roms.path("ps3/dev_hdd0/game/BLUS30001/PARAM.SFO"),
        sfo("CATEGORY", "GD"),
    )
    .expect("write");
    roms.file("ps3/dev_hdd0/game/BLUS30002/USRDIR/dlc.edat");
    std::fs::write(
        roms.path("ps3/dev_hdd0/game/BLUS30002/PARAM.SFO"),
        sfo("CATEGORY", "AC"),
    )
    .expect("write");
    let iso = roms.file("ps3/Sorted/Game.iso");
    let result = roms.scan().await;
    let by_path = by_path(&result);
    assert_eq!(
        sorted_paths(&by_path),
        sorted(vec![disc.clone(), psn.clone(), iso])
    );
    assert_eq!(extra(by_path[&disc], "directory"), Some(&json!(true)));
    assert_eq!(extra(by_path[&disc], "ps3Kind"), Some(&json!("disc")));
    assert_eq!(
        by_path[&disc].external_id,
        "ps3/Sly Cooper Vol. 1 [BCUS98123] [v1.10]"
    );
    assert_eq!(by_path[&disc].title, "Sly Cooper Vol. 1");
    assert_eq!(extra(by_path[&disc], "extension"), Some(&json!("")));
    assert_eq!(extra(by_path[&psn], "directory"), Some(&json!(true)));
    assert_eq!(extra(by_path[&psn], "ps3Kind"), Some(&json!("psn")));
}
