//! A game's updates and DLC: PS3 (what RPCS3 installed in the PS3 HDD), Switch and Xbox 360 (the Updates and DLC folder).

use super::super::emulation_sync::SyncRefused;
use super::super::host_client::HostRequestError;
use super::super::streaming_service::{FILES_GONE, GAME_NOT_READY, ROMS_NOT_READY};
use super::support::*;
use crate::emulation::ps3_hdd::mark_ps3_hdd_in_use;

pub(super) fn laptop() -> RequestContext {
    ctx_named("client-1", "Laptop", "192.168.1.30")
}

/// The paths and contents of a game's files.
pub(super) type Files = Vec<(&'static str, &'static str)>;

fn sizes(files: &Files, mtime_ms: Option<f64>) -> RomFileList {
    let files: Vec<(&str, u64)> = files.iter().map(|(p, c)| (*p, c.len() as u64)).collect();
    let mut list = file_list(&files);
    for file in &mut list.files {
        file.mtime_ms = mtime_ms;
    }
    list
}

/// A ROM game of this system; `roms`: the ROM folder it is started from.
pub(super) fn rom_game(id: &str, system_id: &str, file: &str, title: &str, roms: &Path) -> Game {
    game(json!({
        "id": id,
        "source": "rom",
        "title": title,
        "externalId": format!("{system_id}/{file}"),
        "platformId": system_id,
        "launch": {
            "kind": "emulator",
            "systemId": system_id,
            "romPath": text(&roms.join(system_id).join(file))
        }
    }))
}

/// The same, as a host offers it.
pub(super) fn offered_game(
    id: &str,
    title: &str,
    external_id: &str,
    system_id: &str,
    size: u64,
) -> Value {
    offered(json!({
        "id": id,
        "source": "rom",
        "title": title,
        "externalId": external_id,
        "platformId": system_id,
        "sizeBytes": size
    }))
}

/// What a host tells its clients of a game's files.
struct Host {
    _pc: Setup,
    handlers: Arc<dyn HostHandlers>,
}

impl Host {
    async fn files(&self, id: &str, options: RomFilesOptions) -> RomFileList {
        let files = self.handlers.rom_files(&laptop(), id, options).await;
        files.unwrap().expect("the game is offered")
    }

    async fn file(&self, id: &str, path: &str) -> Option<PathBuf> {
        self.handlers.rom_file(&laptop(), id, path).await.unwrap()
    }
}

async fn host(emu: &Path, roms: &Path, games: Vec<Game>, clock: Option<&Arc<AtomicI64>>) -> Host {
    let (pc, handlers) = host_pc(Options {
        games: games.into(),
        emulation_dir: Some(emu.to_path_buf()),
        settings: roms_in(roms),
        io: PartialStreamingIo {
            now: clock.and_then(set_clock),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    Host { _pc: pc, handlers }
}

// --- a PS3 game's updates and DLC --------------------------------------------------------------------------------------

const PS3_HDD: RomFilesOptions = RomFilesOptions {
    ps3_hdd: true,
    textures: false,
    updates_dlc: false,
    ps3_installed: false,
};

const PS3_INSTALLED: RomFilesOptions = RomFilesOptions {
    ps3_installed: true,
    ..PS3_HDD
};

#[test]
fn the_host_offers_what_rpcs3_installed_for_the_game_in_the_ps3_hdd_with_it() {
    run(async {
        let emu = temp_dir();
        let roms = emu.join("roms");
        write(under(&roms, "ps3/Game.ps3/Game.ps3"), "BLUS30443");
        let dev0 = under(&emu, "Updates and DLC/PS3/dev_hdd0");
        let eboot = under(&dev0, "game/BLUS30443/USRDIR/EBOOT.BIN");
        write(&eboot, "update");
        write(under(&dev0, "game/BLUS99999/PARAM.SFO"), "other");
        let ps3 = rom_game("rom:ps3:g", "ps3", "Game.ps3", "Game", &roms);
        let host = host(&emu, &roms, vec![ps3], None).await;

        let set = host.files("rom:ps3:g", PS3_HDD).await;
        assert_eq!(
            paths(&set.files),
            [
                "ps3/Game.ps3/Game.ps3",
                "PS3 HDD/dev_hdd0/game/BLUS30443/USRDIR/EBOOT.BIN"
            ]
        );
        assert_eq!(set.total_bytes, 9 + 6);
        assert!(set.files[1].mtime_ms.is_some());
        // An older client (no ?with=ps3-hdd) gets the game alone: it would put these where its RPCS3 never looks.
        assert_same(
            host.files("rom:ps3:g", RomFilesOptions::default()).await,
            json!({ "files": [{ "path": "ps3/Game.ps3/Game.ps3", "size": 9 }], "totalBytes": 9 }),
        );
        // Only the game's own folders and licenses: never the savedata junction.
        let file = |path| host.file("rom:ps3:g", path);
        assert_eq!(
            file("PS3 HDD/dev_hdd0/home/00000001/savedata/x").await,
            None
        );
        assert_eq!(
            file("PS3 HDD/dev_hdd0/game/BLUS30443/USRDIR/EBOOT.BIN").await,
            Some(eboot)
        );
        assert_eq!(
            file("PS3 HDD/dev_hdd0/game/BLUS99999/PARAM.SFO").await,
            None
        );
        // Once RPCS3 uses the new place (its marker), a leftover old roms\PS3 HDD is not offered.
        mark_ps3_hdd_in_use(&emu).await.unwrap();
        write(
            under(&roms, "PS3 HDD/dev_hdd0/game/BLUS30443/OLD.BIN"),
            "old",
        );
        assert_eq!(file("PS3 HDD/dev_hdd0/game/BLUS30443/OLD.BIN").await, None);
    });
}

#[test]
fn the_host_offers_the_old_roms_ps3_hdd_before_the_move_and_the_new_place_after_it() {
    run(async {
        let clock = Arc::new(AtomicI64::new(ms("2026-11-15T12:00:00Z")));
        let emu = temp_dir();
        let roms = emu.join("roms");
        write(under(&roms, "ps3/Game.ps3/Game.ps3"), "BLUS30443");
        // Before RPCS3's configure moved it: the old folder holds the update, the new place (made at start-up) is empty.
        let old = under(&roms, "PS3 HDD/dev_hdd0/game/BLUS30443/OLD.BIN");
        write(&old, "old!");
        let new_games = under(&emu, "Updates and DLC/PS3/dev_hdd0/game");
        std::fs::create_dir_all(&new_games).unwrap();
        let ps3 = rom_game("rom:ps3:g", "ps3", "Game.ps3", "Game", &roms);
        let host = host(&emu, &roms, vec![ps3], Some(&clock)).await;

        const OLD_PATH: &str = "PS3 HDD/dev_hdd0/game/BLUS30443/OLD.BIN";
        const NEW_PATH: &str = "PS3 HDD/dev_hdd0/game/BLUS30443/NEW.BIN";
        assert_eq!(
            paths(&host.files("rom:ps3:g", PS3_HDD).await.files),
            ["ps3/Game.ps3/Game.ps3", OLD_PATH]
        );
        assert_eq!(host.file("rom:ps3:g", OLD_PATH).await, Some(old));
        // Right after the move (well within the host's 5-minute file list cache): the new place holds the game's folder,
        // RPCS3's configure marked it as in use, and it is offered at once (the list read from the old place is not
        // reused).
        clock.fetch_add(1000, Ordering::SeqCst);
        mark_ps3_hdd_in_use(&emu).await.unwrap();
        let new = under(&new_games, "BLUS30443/NEW.BIN");
        write(&new, "new");
        assert_eq!(
            paths(&host.files("rom:ps3:g", PS3_HDD).await.files),
            ["ps3/Game.ps3/Game.ps3", NEW_PATH]
        );
        assert_eq!(host.file("rom:ps3:g", NEW_PATH).await, Some(new));
        assert_eq!(host.file("rom:ps3:g", OLD_PATH).await, None);
    });
}

enum OldHdd {
    None,
    InUse,
    LeftAfterTheMove,
}

/// The client puts the game's PS3 HDD files in its active PS3 HDD.
fn puts_ps3_hdd_files_in_the_active_one(situation: OldHdd) {
    run(async move {
        let dir = temp_dir();
        let emu = dir.join("Emulation");
        let roms_root = dir.join("roms");
        let old_hdd = under(&emu, "roms/PS3 HDD");
        let new_hdd = under(&emu, "Updates and DLC/PS3");
        std::fs::create_dir_all(under(&new_hdd, "dev_hdd0/game")).unwrap();
        if !matches!(situation, OldHdd::None) {
            std::fs::create_dir_all(under(&old_hdd, "dev_hdd0/game/BLUS11111")).unwrap();
        }
        // After the move RPCS3's configure marked the new place as the one in use.
        if matches!(situation, OldHdd::LeftAfterTheMove) {
            mark_ps3_hdd_in_use(&emu).await.unwrap();
        }
        let c = client(ClientOptions {
            offer: vec![offered_game("rom:ps3:g", "Game", "ps3/Game.ps3", "ps3", 15)],
            files: vec![
                ("ps3/Game.ps3/Game.ps3", "BLUS30443"),
                ("PS3 HDD/dev_hdd0/game/BLUS30443/USRDIR/EBOOT.BIN", "update"),
            ],
            folders: Some((dir, emu, roms_root.clone())),
            ..Default::default()
        })
        .await;
        c.s.scan.finds(
            &c.s.games,
            game(json!({
                "id": "rom:ps3:local",
                "source": "rom",
                "title": "Game",
                "externalId": "ps3/Game.ps3",
                "platformId": "ps3"
            })),
        );
        let progress = c.s.downloads();
        c.s.refreshed().await;
        c.s.download("remote:host-1:rom:ps3:g").await;
        progress.settled().await;
        assert_has(
            progress.last().unwrap(),
            json!({ "state": "done", "installedGameId": "rom:ps3:local" }),
        );
        assert_eq!(
            read(under(&roms_root, "ps3/Game.ps3/Game.ps3")),
            "BLUS30443"
        );
        let (into, not_into) = match situation {
            OldHdd::InUse => (old_hdd, new_hdd),
            _ => (new_hdd, old_hdd),
        };
        const EBOOT: &str = "dev_hdd0/game/BLUS30443/USRDIR/EBOOT.BIN";
        assert_eq!(read(under(&into, EBOOT)), "update");
        assert!(!under(&not_into, EBOOT).exists());
        assert!(!roms_root.join("PS3 HDD").exists());
    });
}

#[test]
fn the_client_puts_the_game_s_ps3_hdd_files_in_its_active_ps3_hdd_no_old_roms_ps3_hdd() {
    puts_ps3_hdd_files_in_the_active_one(OldHdd::None);
}

#[test]
fn the_client_puts_the_game_s_ps3_hdd_files_in_its_active_ps3_hdd_an_old_roms_ps3_hdd_still_in_use()
{
    puts_ps3_hdd_files_in_the_active_one(OldHdd::InUse);
}

#[test]
fn the_client_puts_the_game_s_ps3_hdd_files_in_its_active_ps3_hdd_an_old_roms_ps3_hdd_left_after_the_move(
) {
    puts_ps3_hdd_files_in_the_active_one(OldHdd::LeftAfterTheMove);
}

// --- a Switch / Xbox 360 game's updates and DLC ------------------------------------------------------------------------

#[test]
fn the_host_offers_the_game_its_updates_and_dlc_by_title_id_or_a_similar_name_to_a_client_that_takes_them(
) {
    run(async {
        const TOTK: &str = "The Legend of Zelda Tears of the Kingdom [0100F2C0115B6000][v0].xci";
        const BOTW: &str = "Zelda Breath of the Wild.xci";
        let emu = temp_dir();
        let roms = emu.join("roms");
        write(roms.join("switch").join(TOTK), "game");
        write(roms.join("switch").join(BOTW), "botw");
        let sw = under(&emu, "Updates and DLC/Switch");
        write(sw.join("[0100F2C0115B6800][v1.2.1].nsp"), "upd");
        write(sw.join("Tears of the Kingdom Update v1.2.1.nsp"), "upd2");
        write(
            under(&sw, "TotK DLC folder [0100F2C0115B7001]/dlc.nca"),
            "dlc",
        );
        write(
            sw.join("Zelda Breath of the Wild [Update v1.6.0].nsp"),
            "botw-upd",
        );
        // A half-downloaded copy is not sent.
        write(sw.join("Tears of the Kingdom Update v1.2.1.nsp.part"), "u");
        let games = vec![
            rom_game(
                "rom:switch:totk",
                "switch",
                TOTK,
                "The Legend of Zelda: Tears of the Kingdom",
                &roms,
            ),
            rom_game("rom:switch:botw", "switch", BOTW, "BOTW", &roms),
        ];
        let host = host(&emu, &roms, games, None).await;
        let game_file = format!("switch/{TOTK}");
        let set = host
            .files(
                "rom:switch:totk",
                RomFilesOptions {
                    ps3_hdd: true,
                    textures: true,
                    updates_dlc: true,
                    ps3_installed: true,
                },
            )
            .await;
        assert_eq!(
            sorted(paths(&set.files)),
            sorted([
                game_file.as_str(),
                "Updates and DLC/Switch/[0100F2C0115B6800][v1.2.1].nsp",
                "Updates and DLC/Switch/Tears of the Kingdom Update v1.2.1.nsp",
                "Updates and DLC/Switch/TotK DLC folder [0100F2C0115B7001]/dlc.nca",
            ])
        );
        assert_eq!(set.files[0].path, game_file);
        assert_eq!(set.total_bytes, 4 + 3 + 4 + 3);
        let dlc = set.files.iter().find(|f| f.path.ends_with(".nca")).unwrap();
        assert!(dlc.mtime_ms.is_some());
        // An older client (no ?with=updates-dlc) gets the game alone.
        let alone = host
            .files(
                "rom:switch:totk",
                RomFilesOptions {
                    ps3_hdd: true,
                    textures: true,
                    updates_dlc: false,
                    ps3_installed: true,
                },
            )
            .await;
        assert_same(&alone.files, json!([{ "path": game_file, "size": 4 }]));
        assert_eq!(
            host.file(
                "rom:switch:totk",
                "Updates and DLC/Switch/[0100F2C0115B6800][v1.2.1].nsp"
            )
            .await,
            Some(sw.join("[0100F2C0115B6800][v1.2.1].nsp"))
        );
        // Another game's update, a PS3 path in this area or a file outside the list are never served.
        for path in [
            "Updates and DLC/Switch/Zelda Breath of the Wild [Update v1.6.0].nsp",
            "Updates and DLC/PS3/dev_hdd0/game/X/EBOOT.BIN",
            "Updates and DLC/Switch/Tears of the Kingdom Update v1.2.1.nsp.part",
        ] {
            assert_eq!(host.file("rom:switch:totk", path).await, None, "{path}");
        }
        let botw = RomFilesOptions {
            updates_dlc: true,
            ..Default::default()
        };
        assert_eq!(
            paths(&host.files("rom:switch:botw", botw).await.files),
            [
                "switch/Zelda Breath of the Wild.xci",
                "Updates and DLC/Switch/Zelda Breath of the Wild [Update v1.6.0].nsp"
            ]
        );
    });
}

#[derive(Default)]
pub(super) struct ClientOptions {
    pub(super) offer: Vec<Value>,
    pub(super) files: Files,
    pub(super) local: Vec<Game>,
    /// The host's time of every file (default: none sent).
    pub(super) mtime_ms: Option<f64>,
    /// Before each file is sent (may fail, or wait).
    pub(super) before_file: DownloadHook,
    /// The files of each host game (default: files, for all).
    pub(super) files_for: Option<fn(&str) -> Files>,
    /// Before each file list is answered (may fail).
    pub(super) before_list: Hook<(), anyhow::Result<()>>,
    pub(super) clock: Option<Arc<AtomicI64>>,
    /// The PC's own folder, its Emulation folder and its ROM folder (default: a new one with the usual places).
    pub(super) folders: Option<(PathBuf, PathBuf, PathBuf)>,
    /// The files go through download sessions, whose opening and closing are noted here.
    pub(super) sessions: Option<Calls<String>>,
}

pub(super) struct Client {
    pub(super) s: Setup,
    pub(super) emu: PathBuf,
    pub(super) roms_root: PathBuf,
    pub(super) fetched: Calls<String>,
    /// How many file lists the host was asked for.
    pub(super) lists: Arc<AtomicUsize>,
}

impl Client {
    fn lists(&self) -> usize {
        self.lists.load(Ordering::SeqCst)
    }
}

pub(super) async fn client(options: ClientOptions) -> Client {
    let (dir, emu, roms_root) = options.folders.unwrap_or_else(|| {
        let dir = temp_dir();
        let emu = dir.join("Emulation");
        let roms = emu.join("roms");
        (dir, emu, roms)
    });
    let fetched = Calls::<String>::default();
    let lists = Arc::new(AtomicUsize::new(0));
    let ClientOptions {
        files,
        mtime_ms,
        before_file,
        files_for,
        before_list,
        sessions,
        ..
    } = options;
    let download: DownloadHook = hook(with!([fetched, files] move |file: FileRequest| {
        let before = before_file.clone();
        let fetched = fetched.clone();
        let content = files.iter().find(|(path, _)| *path == file.path);
        let content = content.expect("a listed file").1;
        async move {
            if let Some(before) = before {
                before(file.clone()).await?;
            }
            fetched.push(file.path.clone());
            file.send(content.as_bytes()).await
        }
    }));
    let conn = Conn {
        library: library_of(options.offer),
        rom_files: hook(with!([files, lists] move |game_id: String| {
            lists.fetch_add(1, Ordering::SeqCst);
            let before = before_list.clone();
            let own = files_for.map_or_else(|| files.clone(), |files_for| files_for(&game_id));
            async move {
                if let Some(before) = before {
                    before(()).await?;
                }
                Ok(sizes(&own, mtime_ms))
            }
        })),
        download_file: match sessions {
            Some(_) => answers(|_| Err(anyhow::anyhow!("the session is used"))),
            None => download.clone(),
        },
        download_session: sessions.map(|calls| {
            let open: OpenSession = Arc::new(move || {
                calls.push("open");
                Arc::new(FakeSession {
                    calls: calls.clone(),
                    download: download.clone(),
                })
            });
            open
        }),
        ..Default::default()
    };
    let s = setup(Options {
        games: options.local.into(),
        secrets: Some(paired(&dir).await),
        emulation_dir: Some(emu.clone()),
        settings: roms_in(&roms_root),
        io: PartialStreamingIo {
            now: options.clock.as_ref().and_then(set_clock),
            ..to_host(conn)
        },
        ..Default::default()
    })
    .await;
    Client {
        s,
        emu,
        roms_root,
        fetched,
        lists,
    }
}

const TOTK_UPDATE: &str = "Updates and DLC/Switch/TotK Update [0100F2C0115B6800].nsp";
const TOTK_DLC: &str = "Updates and DLC/Switch/TotK DLC [0100F2C0115B7001].nsp";

fn offered_totk() -> Value {
    offered_game("rom:switch:g", "TotK", "switch/TotK.xci", "switch", 1)
}

fn totk_files() -> Files {
    vec![("switch/TotK.xci", "game"), (TOTK_UPDATE, "update")]
}

fn local_totk() -> Game {
    rom("rom:switch:local", "TotK", "switch/TotK.xci")
}

#[test]
fn the_client_puts_them_in_its_own_updates_and_dlc_with_the_game_and_skips_a_copy_it_already_has() {
    run(async {
        let c = client(ClientOptions {
            offer: vec![offered_totk()],
            files: [
                totk_files(),
                vec![
                    (TOTK_DLC, "dlc"),
                    ("Updates and DLC/Xbox360/4D5307E6/000B0000/TU.bin", "tu"),
                ],
            ]
            .concat(),
            // The host's copies are newer than the one copied here by hand: only its same size keeps it.
            mtime_ms: Some((now_ms() + 24 * 60 * 60_000) as f64),
            ..Default::default()
        })
        .await;
        // Already here (copied by hand): the same size, kept whatever its time.
        write(under(&c.emu, TOTK_DLC), "DLC");
        c.s.scan.finds(&c.s.games, local_totk());
        let progress = c.s.downloads();
        c.s.refreshed().await;
        c.s.download("remote:host-1:rom:switch:g").await;
        progress.settled().await;
        assert_has(progress.last().unwrap(), json!({ "state": "done" }));
        // The progress counts the updates too.
        let shown = progress.list();
        let total = shown
            .iter()
            .filter(|p| p["state"] == "downloading")
            .find_map(|p| p["bytesTotal"].as_f64().filter(|n| *n > 0.0));
        assert_eq!(total, Some(f64::from(4 + 6 + 3 + 2)));
        assert_eq!(read(under(&c.roms_root, "switch/TotK.xci")), "game");
        assert_eq!(read(under(&c.emu, TOTK_UPDATE)), "update");
        assert_eq!(read(under(&c.emu, TOTK_DLC)), "DLC");
        assert_eq!(
            read(under(
                &c.emu,
                "Updates and DLC/Xbox360/4D5307E6/000B0000/TU.bin"
            )),
            "tu"
        );
        c.fetched.assert_lacks(TOTK_DLC);
        assert!(!c.roms_root.join("Updates and DLC").exists());
    });
}

/// A game of this PC the host also has (and another it has alone), with one update this PC lacks: the client, and where
/// the update belongs.
async fn catch_up(over: ClientOptions) -> (Client, PathBuf) {
    const OTHER: (&str, &str) = ("switch/Other.xci", "other");
    let local = game(json!({
        "id": "rom:switch:local",
        "source": "rom",
        "title": "TotK",
        "externalId": "switch/TotK.xci",
        "platformId": "switch",
        "launch": { "kind": "emulator", "systemId": "switch", "romPath": "" }
    }));
    let other = offered_game("rom:switch:other", "Other", "switch/Other.xci", "switch", 1);
    let c = client(ClientOptions {
        offer: vec![offered_totk(), other],
        files: [totk_files(), vec![OTHER]].concat(),
        files_for: Some(|game_id| {
            if game_id == "rom:switch:other" {
                vec![OTHER]
            } else {
                totk_files()
            }
        }),
        local: vec![local],
        ..over
    })
    .await;
    let target = under(&c.emu, TOTK_UPDATE);
    (c, target)
}

/// The update has come.
async fn fetched(target: &Path) {
    until(|| std::fs::read_to_string(target).is_ok_and(|text| text == "update")).await;
}

/// Holds every update back while `hold`, until it is stopped; `started` says that one was asked for.
fn holding(started: &Arc<AtomicBool>, hold: &Arc<AtomicBool>) -> DownloadHook {
    hook(with!([started, hold] move |file: FileRequest| {
        let update = file.path.starts_with("Updates and DLC/");
        if update {
            started.store(true, Ordering::SeqCst);
        }
        let hold = update && hold.load(Ordering::SeqCst);
        async move {
            if hold {
                file.signal().cancelled().await;
                anyhow::bail!("aborted");
            }
            Ok(())
        }
    }))
}

#[test]
fn a_game_downloaded_before_gets_the_updates_and_dlc_it_lacks_after_a_refresh_without_the_game_again(
) {
    run(async {
        let clock = Arc::new(AtomicI64::new(now_ms()));
        let (c, target) = catch_up(ClientOptions {
            clock: Some(clock.clone()),
            ..Default::default()
        })
        .await;
        let notices = c.s.seen(PlayOutEventName::StreamingUpdates);
        c.s.refreshed().await;
        fetched(&target).await;
        assert_eq!(c.fetched.list(), [TOTK_UPDATE]);
        until(|| !notices.is_empty()).await;
        assert_has(notices.list(), json!([{ "title": "TotK", "files": 1 }]));
        // Checked once in a while, not on every refresh: the host is not even asked.
        assert_eq!(c.lists(), 1);
        c.s.service.refresh_remote_library().await;
        later(50).await;
        assert_eq!(c.lists(), 1);
        assert_eq!(c.fetched.len(), 1);
        // Deleted here on purpose: a later check does not bring it back.
        std::fs::remove_file(&target).unwrap();
        clock.fetch_add(7 * 60 * 60_000, Ordering::SeqCst);
        c.s.service.refresh_remote_library().await;
        until(|| c.lists() == 2).await;
        later(50).await;
        assert_eq!(c.fetched.len(), 1);
        assert!(!target.exists());
    });
}

#[test]
fn a_catch_up_the_host_dropped_is_tried_again_at_a_later_refresh_not_hours_later() {
    run(async {
        let clock = Arc::new(AtomicI64::new(now_ms()));
        let down = Arc::new(AtomicBool::new(true));
        let (c, target) = catch_up(ClientOptions {
            clock: Some(clock.clone()),
            before_list: answers(with!([down] move |()| {
                if down.load(Ordering::SeqCst) {
                    let kind = std::io::ErrorKind::ConnectionRefused;
                    return Err(std::io::Error::new(kind, "connect ECONNREFUSED").into());
                }
                Ok(())
            })),
            ..Default::default()
        })
        .await;
        let notices = c.s.seen(PlayOutEventName::StreamingUpdates);
        c.s.refreshed().await;
        until(|| c.lists() == 1).await;
        later(50).await;
        assert!(!target.exists());
        // Back a minute later: within the retry wait nothing is asked; after it the update comes.
        down.store(false, Ordering::SeqCst);
        clock.fetch_add(60_000, Ordering::SeqCst);
        c.s.service.refresh_remote_library().await;
        later(50).await;
        assert_eq!(c.lists(), 1);
        clock.fetch_add(10 * 60_000, Ordering::SeqCst);
        c.s.service.refresh_remote_library().await;
        fetched(&target).await;
        // A host gone offline is no notice; the update that came is.
        until(|| !notices.is_empty()).await;
        assert_eq!(notices.len(), 1);
        assert_lacks(notices.at(0), "error");
    });
}

/// A host just started, whose ROM folder is not there yet: no error is shown, and the update comes at a later refresh.
fn a_catch_up_waits_quietly(status: u16, code: &'static str, retry_ms: i64) {
    run(async move {
        let clock = Arc::new(AtomicI64::new(now_ms()));
        let starting = Arc::new(AtomicBool::new(true));
        let (c, target) = catch_up(ClientOptions {
            clock: Some(clock.clone()),
            before_list: answers(with!([starting] move |()| {
                if starting.load(Ordering::SeqCst) {
                    return Err(HostRequestError::new(status, code, None).into());
                }
                Ok(())
            })),
            ..Default::default()
        })
        .await;
        let notices = c.s.seen(PlayOutEventName::StreamingUpdates);
        c.s.refreshed().await;
        until(|| c.lists() == 1).await;
        later(50).await;
        assert!(notices.is_empty());
        starting.store(false, Ordering::SeqCst);
        clock.fetch_add(retry_ms, Ordering::SeqCst);
        c.s.service.refresh_remote_library().await;
        fetched(&target).await;
        until(|| !notices.is_empty()).await;
        assert_eq!(notices.len(), 1);
        assert_lacks(notices.at(0), "error");
    });
}

#[test]
fn a_catch_up_from_a_host_that_says_its_rom_folder_is_not_there_waits_for_the_next_refresh() {
    a_catch_up_waits_quietly(503, ROMS_NOT_READY, 0);
}

#[test]
fn a_catch_up_from_a_host_that_lost_the_game_shows_no_error() {
    a_catch_up_waits_quietly(404, FILES_GONE, 10 * 60_000);
}

#[test]
fn a_catch_up_from_an_older_host_that_answers_404_while_it_starts_shows_no_error() {
    a_catch_up_waits_quietly(404, "not-found", 10 * 60_000);
}

#[test]
fn the_host_says_when_its_rom_folder_is_not_there_and_sends_the_files_once_it_is() {
    run(async {
        let emu = temp_dir();
        let roms = emu.join("roms");
        let away = emu.join("away");
        write(under(&roms, "snes/Game.sfc"), "game");
        let snes = rom_game("rom:snes:g", "snes", "Game.sfc", "Game", &roms);
        let gone = rom_game("rom:snes:gone", "snes", "Gone.sfc", "Gone", &roms);
        let host = host(&emu, &roms, vec![snes, gone], None).await;
        let by = laptop();
        let list = |id| host.handlers.rom_files(&by, id, RomFilesOptions::default());
        let not_ready = |err: anyhow::Error| {
            let refused = err.downcast_ref::<SyncRefused>().expect("a refusal");
            assert_eq!(
                (refused.status, refused.code.as_str()),
                (503, ROMS_NOT_READY)
            );
        };
        // The drive is not connected yet.
        std::fs::rename(&roms, &away).unwrap();
        not_ready(list("rom:snes:g").await.unwrap_err());
        // It is there: the files are sent, and a game that is really gone is a plain "no".
        std::fs::rename(&away, &roms).unwrap();
        assert_eq!(
            host.files("rom:snes:g", RomFilesOptions::default())
                .await
                .files
                .len(),
            1
        );
        let gone = list("rom:snes:gone").await.unwrap_err();
        let gone = gone.downcast_ref::<SyncRefused>().expect("a refusal");
        assert_eq!((gone.status, gone.code.as_str()), (404, FILES_GONE));
        assert!(list("rom:snes:unknown").await.unwrap().is_none());
        // It goes away in the middle of a download, whose list the host still has.
        std::fs::rename(&roms, &away).unwrap();
        not_ready(list("rom:snes:g").await.unwrap_err());
        let file = host
            .handlers
            .rom_file(&laptop(), "rom:snes:g", "snes/Game.sfc")
            .await;
        not_ready(file.unwrap_err());
    });
}

#[cfg(windows)]
#[test]
fn the_host_says_so_too_when_a_system_s_folder_is_linked_to_a_drive_that_is_not_there() {
    run(async {
        let emu = temp_dir();
        let (roms, drive) = (emu.join("roms"), emu.join("drive"));
        std::fs::create_dir_all(&roms).unwrap();
        write(under(&drive, "Game.sfc"), "game");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([roms.join("snes"), drive.clone()])
            .output()
            .unwrap();
        assert!(made.status.success());
        let snes = rom_game("rom:snes:g", "snes", "Game.sfc", "Game", &roms);
        let host = host(&emu, &roms, vec![snes], None).await;
        std::fs::rename(&drive, emu.join("unplugged")).unwrap();
        let by = laptop();
        let asked = host
            .handlers
            .rom_files(&by, "rom:snes:g", RomFilesOptions::default());
        let err = asked.await.unwrap_err();
        assert_eq!(
            err.downcast_ref::<SyncRefused>().unwrap().code,
            GAME_NOT_READY
        );
    });
}

#[test]
fn a_catch_up_gives_way_to_a_download_that_starts_and_resumes_at_a_later_refresh() {
    run(async {
        let hold = Arc::new(AtomicBool::new(true));
        let started = Arc::new(AtomicBool::new(false));
        let (c, target) = catch_up(ClientOptions {
            before_file: holding(&started, &hold),
            ..Default::default()
        })
        .await;
        let games = c.s.games.clone();
        c.s.scan.on_run(move || {
            if games.get("rom:switch:other-local").is_none() {
                games.push(rom("rom:switch:other-local", "Other", "switch/Other.xci"));
            }
        });
        c.s.refreshed().await;
        until(|| started.load(Ordering::SeqCst)).await;
        let progress = c.s.downloads();
        c.s.download("remote:host-1:rom:switch:other").await;
        progress.settled().await;
        assert_has(progress.last().unwrap(), json!({ "state": "done" }));
        assert!(!target.exists());
        assert_eq!(c.fetched.list(), ["switch/Other.xci"]);
        // Not marked as checked: the next refresh fetches it.
        hold.store(false, Ordering::SeqCst);
        c.s.service.refresh_remote_library().await;
        fetched(&target).await;
    });
}

#[test]
fn a_catch_up_stops_when_its_game_is_deleted_from_this_pc_and_its_half_fetched_file_goes() {
    run(async {
        let started = Arc::new(AtomicBool::new(false));
        let (c, target) = catch_up(ClientOptions {
            before_file: holding(&started, &Arc::new(AtomicBool::new(true))),
            ..Default::default()
        })
        .await;
        c.s.refreshed().await;
        until(|| started.load(Ordering::SeqCst)).await;
        c.s.service.stop_updates_fetch("rom:switch:local").await;
        let left = std::fs::read_dir(target.parent().unwrap()).unwrap();
        let left: Vec<String> = left
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("TotK"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        // Not fetched again meanwhile.
        started.store(false, Ordering::SeqCst);
        c.s.service.refresh_remote_library().await;
        later(50).await;
        assert!(!started.load(Ordering::SeqCst));
    });
}

#[test]
fn playout_quitting_stops_a_catch_up_in_progress() {
    run(async {
        let started = Arc::new(AtomicBool::new(false));
        let (c, target) = catch_up(ClientOptions {
            before_file: holding(&started, &Arc::new(AtomicBool::new(true))),
            ..Default::default()
        })
        .await;
        c.s.refreshed().await;
        until(|| started.load(Ordering::SeqCst)).await;
        c.s.service.dispose().await;
        assert!(!target.exists());
    });
}

#[test]
fn an_update_that_cannot_be_fetched_never_fails_the_game_s_download() {
    run(async {
        let c = client(ClientOptions {
            offer: vec![offered_totk()],
            files: totk_files(),
            before_file: answers(|file: FileRequest| {
                if file.path.starts_with("Updates and DLC/") {
                    anyhow::bail!("the host refused the file");
                }
                Ok(())
            }),
            ..Default::default()
        })
        .await;
        c.s.scan.finds(&c.s.games, local_totk());
        let progress = c.s.downloads();
        c.s.refreshed().await;
        c.s.download("remote:host-1:rom:switch:g").await;
        progress.settled().await;
        assert_has(progress.last().unwrap(), json!({ "state": "done" }));
        assert_eq!(read(under(&c.roms_root, "switch/TotK.xci")), "game");
    });
}

const CARS: &str = "PS3 HDD/dev_hdd0/game/NPUA80088";

/// A PS3 game installed in the hard drive of `emu`, as the ROM scan lists it.
fn installed_game(emu: &Path) -> Game {
    let folder = under(emu, "Updates and DLC/PS3/dev_hdd0/game/NPUA80088");
    game(json!({
        "id": "rom:ps3:cars",
        "source": "rom",
        "title": "Cars",
        "externalId": CARS,
        "platformId": "ps3",
        "romPath": text(&folder),
        "extra": { "directory": true, "ps3Kind": "psn", "ps3Hdd": true },
        "launch": { "kind": "emulator", "systemId": "ps3", "romPath": text(&folder) }
    }))
}

#[test]
fn the_host_offers_an_installed_ps3_game_with_its_dlc_and_never_half_of_it() {
    run(async {
        let emu = temp_dir();
        let roms = emu.join("roms");
        std::fs::create_dir_all(&roms).unwrap();
        let dir = under(&emu, "Updates and DLC/PS3/dev_hdd0/game");
        write(under(&dir, "NPUA80088/USRDIR/EBOOT.BIN"), "program");
        write(under(&dir, "NPUA80088DLC/a.edat"), "dlc");
        let first = host(&emu, &roms, vec![installed_game(&emu)], None).await;
        let set = first.files("rom:ps3:cars", PS3_INSTALLED).await;
        let mut listed = paths(&set.files);
        listed.sort();
        assert_eq!(
            listed,
            [
                "PS3 HDD/dev_hdd0/game/NPUA80088/USRDIR/EBOOT.BIN",
                "PS3 HDD/dev_hdd0/game/NPUA80088DLC/a.edat"
            ]
        );
        assert!(first
            .file("rom:ps3:cars", &format!("{CARS}/USRDIR/EBOOT.BIN"))
            .await
            .is_some());
        // A client too old to list it once it has it is told so, before it downloads all of it.
        let by = laptop();
        let older = first.handlers.rom_files(&by, "rom:ps3:cars", PS3_HDD);
        let refused = older.await.unwrap_err().to_string();
        assert!(refused.contains("Update PlayOut"), "{refused}");
        // Its program gone: what is left is not the game.
        std::fs::remove_file(under(&dir, "NPUA80088/USRDIR/EBOOT.BIN")).unwrap();
        let second = host(&emu, &roms, vec![installed_game(&emu)], None).await;
        let answer = second
            .handlers
            .rom_files(&laptop(), "rom:ps3:cars", PS3_INSTALLED)
            .await;
        assert!(answer.is_err());
    });
}

#[test]
fn a_catch_up_brings_an_installed_ps3_game_s_dlc_and_not_the_game_again() {
    const DLC: &str = "PS3 HDD/dev_hdd0/game/NPUA80088DLC/a.edat";
    run(async {
        let dir = temp_dir();
        let emu = dir.join("Emulation");
        let roms = emu.join("roms");
        let c = client(ClientOptions {
            offer: vec![offered_game("rom:ps3:cars", "Cars", CARS, "ps3", 1)],
            files: vec![
                ("PS3 HDD/dev_hdd0/game/NPUA80088/USRDIR/NEW.BIN", "newer"),
                (DLC, "dlc"),
            ],
            local: vec![installed_game(&emu)],
            folders: Some((dir, emu, roms)),
            ..Default::default()
        })
        .await;
        c.s.refreshed().await;
        until(|| !c.fetched.list().is_empty()).await;
        later(50).await;
        assert_eq!(c.fetched.list(), [DLC]);
    });
}

#[test]
fn the_host_offers_an_installed_game_whose_name_is_no_serial() {
    run(async {
        let emu = temp_dir();
        let roms = emu.join("roms");
        std::fs::create_dir_all(&roms).unwrap();
        let folder = under(&emu, "Updates and DLC/PS3/dev_hdd0/game/HOMEBREW1X");
        write(under(&folder, "USRDIR/EBOOT.BIN"), "program");
        let mut homebrew = installed_game(&emu);
        homebrew.external_id = "PS3 HDD/dev_hdd0/game/HOMEBREW1X".to_string();
        homebrew.rom_path = Some(text(&folder));
        let host = host(&emu, &roms, vec![homebrew], None).await;
        let set = host.files("rom:ps3:cars", PS3_INSTALLED).await;
        assert_eq!(
            paths(&set.files),
            ["PS3 HDD/dev_hdd0/game/HOMEBREW1X/USRDIR/EBOOT.BIN"]
        );
    });
}

#[test]
fn a_catch_up_of_a_rom_folder_game_does_not_bring_the_host_s_installed_one() {
    const DLC: &str = "PS3 HDD/dev_hdd0/game/NPUA80088DLC/a.edat";
    run(async {
        let dir = temp_dir();
        let emu = dir.join("Emulation");
        let roms = emu.join("roms");
        let local = rom_game("rom:ps3:mine", "ps3", "NPUA80088.ps3", "Cars", &roms);
        let c = client(ClientOptions {
            offer: vec![offered_game("rom:ps3:cars", "Cars", CARS, "ps3", 1)],
            files: vec![
                ("PS3 HDD/dev_hdd0/game/NPUA80088/USRDIR/EBOOT.BIN", "game"),
                (DLC, "dlc"),
            ],
            local: vec![local],
            folders: Some((dir, emu, roms)),
            ..Default::default()
        })
        .await;
        c.s.refreshed().await;
        until(|| !c.fetched.list().is_empty()).await;
        later(50).await;
        assert_eq!(c.fetched.list(), [DLC]);
    });
}
