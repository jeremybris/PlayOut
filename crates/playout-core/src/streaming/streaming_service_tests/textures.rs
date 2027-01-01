//! A game's texture packs: what a host offers of its texturepacks folder, and where a client puts them.

use futures::future::{join_all, BoxFuture};

use super::support::*;
use super::updates::{client, laptop, offered_game, rom_game, Client, ClientOptions};
use crate::emulation::disc_id::{ChdReader, ChdSlice};
use crate::emulation::disc_test_helpers::synthetic_iso;

const CNF: &str = "BOOT2 = cdrom0:\\SLUS_209.99;1\r\nVER = 1.00\r\n";
const GAME: &str = "rom:ps2:g";
const TEXTURES: RomFilesOptions = RomFilesOptions {
    ps3_hdd: false,
    textures: true,
    updates_dlc: false,
    ps3_installed: false,
};

// --- the host ----------------------------------------------------------------------------------------------------------

struct Ps2Host {
    _pc: Setup,
    handlers: Arc<dyn HostHandlers>,
    tex: PathBuf,
    size: usize,
    rom: PathBuf,
}

impl Ps2Host {
    async fn files(&self, options: RomFilesOptions) -> RomFileList {
        let files = self.handlers.rom_files(&laptop(), GAME, options).await;
        files.unwrap().expect("the game is offered")
    }

    async fn file(&self, path: &str) -> Option<PathBuf> {
        self.handlers.rom_file(&laptop(), GAME, path).await.unwrap()
    }
}

/// A host with one PS2 game and texture packs, its own and others'.
#[derive(Default)]
struct Ps2 {
    read_chd: Option<ChdReader>,
    game_id_timeout_ms: Option<u64>,
    clock: Option<Arc<AtomicI64>>,
}

impl Ps2 {
    async fn host(self, rom_name: &str, image: &[u8]) -> Ps2Host {
        let emu = temp_dir();
        let roms = emu.join("roms");
        let rom = roms.join("ps2").join(rom_name);
        write(&rom, image);
        let tex = emu.join("texturepacks");
        for (path, data) in [
            ("pcsx2/SLUS-20999/replacements/a.png", "aaaa"),
            ("pcsx2/SLUS_20999 HD/b.png", "bb"),
            ("pcsx2/SLUS-12345/other.png", "other"),
            ("duckstation/SLUS-20999/psx.png", "psx"),
        ] {
            write(under(&tex, path), data);
        }
        let (pc, handlers) = host_pc(Options {
            games: vec![rom_game(GAME, "ps2", rom_name, "Game", &roms)].into(),
            emulation_dir: Some(emu),
            read_chd: self.read_chd,
            game_id_timeout_ms: self.game_id_timeout_ms,
            settings: roms_in(&roms),
            io: PartialStreamingIo {
                now: self.clock.as_ref().and_then(set_clock),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        Ps2Host {
            _pc: pc,
            handlers,
            tex,
            size: image.len(),
            rom,
        }
    }
}

/// The helper that reads a CHD: this image, or nothing at all while `hang`; `reads` counts the calls.
#[derive(Clone, Default)]
struct Chd {
    reads: Arc<AtomicUsize>,
    hang: Arc<AtomicBool>,
}

impl Chd {
    fn hanging() -> Self {
        let chd = Chd::default();
        chd.hang.store(true, Ordering::SeqCst);
        chd
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn reader(&self) -> Option<ChdReader> {
        let chd = self.clone();
        let image = Arc::new(synthetic_iso(&[("SYSTEM.CNF", CNF)], Some(300)));
        Some(Arc::new(
            move |_, offset, length| -> BoxFuture<'static, anyhow::Result<Option<ChdSlice>>> {
                chd.reads.fetch_add(1, Ordering::SeqCst);
                if chd.hang.load(Ordering::SeqCst) {
                    return Box::pin(std::future::pending());
                }
                let from = (offset as usize).min(image.len());
                let to = (from + length as usize).min(image.len());
                let slice = ChdSlice {
                    classification: "dvd".to_string(),
                    image_bytes: image.len() as u64,
                    data: image[from..to].to_vec(),
                };
                Box::pin(async move { Ok(Some(slice)) })
            },
        ))
    }
}

#[test]
fn the_host_offers_the_folders_named_after_the_serial_in_its_disc_to_a_client_that_takes_them() {
    run(async {
        const ISO: &str = "ps2/Game (USA).iso";
        let image = synthetic_iso(&[("SYSTEM.CNF", CNF)], None);
        let host = Ps2::default().host("Game (USA).iso", &image).await;
        let set = host
            .files(RomFilesOptions {
                ps3_hdd: true,
                ..TEXTURES
            })
            .await;
        assert_eq!(
            sorted(paths(&set.files)),
            [
                "Texture Packs/pcsx2/SLUS-20999/replacements/a.png",
                "Texture Packs/pcsx2/SLUS_20999 HD/b.png",
                ISO
            ]
        );
        assert_eq!(set.files[0].path, ISO);
        assert_eq!(set.total_bytes, host.size as u64 + 4 + 2);
        // An older client (no ?with=textures) gets the game alone: it would put them inside its ROM folder.
        let game = json!({
            "files": [{ "path": ISO, "size": host.size }],
            "totalBytes": host.size
        });
        let with_ps3_hdd = RomFilesOptions {
            ps3_hdd: true,
            ..Default::default()
        };
        assert_same(host.files(with_ps3_hdd).await, game.clone());
        assert_same(host.files(RomFilesOptions::default()).await, game);
        // Only the listed files are served.
        assert_eq!(
            host.file("Texture Packs/pcsx2/SLUS-20999/replacements/a.png")
                .await,
            Some(under(&host.tex, "pcsx2/SLUS-20999/replacements/a.png"))
        );
        for path in [
            "Texture Packs/pcsx2/SLUS-12345/other.png",
            "Texture Packs/duckstation/SLUS-20999/psx.png",
        ] {
            assert_eq!(host.file(path).await, None, "{path}");
        }
    });
}

#[test]
fn a_chd_s_serial_is_read_through_the_helper_without_one_its_name_decides() {
    run(async {
        let chd = Chd::default();
        let host = Ps2 {
            read_chd: chd.reader(),
            ..Default::default()
        }
        .host("Game.chd", b"chd")
        .await;
        assert_eq!(host.files(TEXTURES).await.files.len(), 3);
        assert!(chd.reads() > 0);
        let no_helper = Ps2::default().host("Game.chd", b"chd").await;
        assert_eq!(no_helper.files(TEXTURES).await.files.len(), 1);
        let named = Ps2::default().host("Game [SLUS-20999].chd", b"chd").await;
        assert_eq!(named.files(TEXTURES).await.files.len(), 3);
    });
}

#[test]
fn a_serial_lookup_that_hangs_is_cut_off_the_game_is_offered_without_its_texture_packs() {
    run(async {
        let chd = Chd::hanging();
        let host = Ps2 {
            read_chd: chd.reader(),
            game_id_timeout_ms: Some(50),
            ..Default::default()
        }
        .host("Game.chd", b"chd")
        .await;
        assert_same(
            host.files(TEXTURES).await,
            json!({
                "files": [{ "path": "ps2/Game.chd", "size": host.size }],
                "totalBytes": host.size
            }),
        );
        assert!(chd.reads() > 0);
    });
}

#[test]
fn past_the_deadline_the_reads_left_stop_and_the_serial_in_the_name_still_brings_the_packs() {
    run(async {
        let chd = Chd::hanging();
        let host = Ps2 {
            read_chd: chd.reader(),
            game_id_timeout_ms: Some(50),
            ..Default::default()
        }
        .host("Game [SLUS-20999].chd", b"chd")
        .await;
        let started = std::time::Instant::now();
        let set = host.files(TEXTURES).await;
        // The deadline, not the outer backstop, ended it.
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(set.files.len(), 3);
        later(50).await;
        // The stuck first read was the last one made.
        assert_eq!(chd.reads(), 1);
    });
}

#[test]
fn callers_asking_for_a_set_at_once_share_one_build() {
    run(async {
        let host = |chd: &Chd| {
            let ps2 = Ps2 {
                read_chd: chd.reader(),
                ..Default::default()
            };
            ps2.host("Game.chd", b"chd")
        };
        let once = Chd::default();
        host(&once).await.files(TEXTURES).await;
        let chd = Chd::default();
        let shared = host(&chd).await;
        let sets = join_all([1, 2, 3].map(|_| shared.files(TEXTURES))).await;
        for set in sets {
            assert_eq!(set.files.len(), 3);
        }
        assert_eq!(chd.reads(), once.reads());
    });
}

#[test]
fn a_rebuild_whose_serial_read_is_cut_short_keeps_the_last_texture_packs_and_is_built_again_sooner()
{
    run(async {
        let chd = Chd::default();
        let clock = Arc::new(AtomicI64::new(now_ms()));
        let host = Ps2 {
            read_chd: chd.reader(),
            game_id_timeout_ms: Some(50),
            clock: Some(clock.clone()),
        }
        .host("Game.chd", b"chd")
        .await;
        assert_eq!(host.files(TEXTURES).await.files.len(), 3);
        // The game changed (its read is no longer cached) and the helper is stuck now.
        write(&host.rom, "chd, changed");
        chd.hang.store(true, Ordering::SeqCst);
        clock.fetch_add(5 * 60_000 + 1, Ordering::SeqCst);
        let kept = host.files(TEXTURES).await;
        assert_eq!(
            sorted(paths(&kept.files)),
            [
                "Texture Packs/pcsx2/SLUS-20999/replacements/a.png",
                "Texture Packs/pcsx2/SLUS_20999 HD/b.png",
                "ps2/Game.chd"
            ]
        );
        let rom = kept.files.iter().find(|f| f.path == "ps2/Game.chd");
        assert_eq!(rom.unwrap().size, 12);
        // Not kept for the full five minutes: a minute on, the serial is read again.
        let reads = chd.reads();
        clock.fetch_add(61_000, Ordering::SeqCst);
        host.files(TEXTURES).await;
        assert!(chd.reads() > reads);
    });
}

// --- the client --------------------------------------------------------------------------------------------------------

/// A client of a host with one PS2 game and these files; its ROM scan finds the game.
async fn ps2_client(over: ClientOptions) -> Client {
    let dir = temp_dir();
    let emu = dir.join("Emulation");
    let roms = dir.join("roms");
    let size: usize = over.files.iter().map(|(_, content)| content.len()).sum();
    let c = client(ClientOptions {
        offer: vec![offered_game(
            GAME,
            "Game",
            "ps2/Game.iso",
            "ps2",
            size as u64,
        )],
        folders: Some((dir, emu, roms)),
        ..over
    })
    .await;
    c.s.scan.finds(
        &c.s.games,
        game(json!({
            "id": "rom:ps2:local",
            "source": "rom",
            "title": "Game",
            "externalId": "ps2/Game.iso",
            "platformId": "ps2"
        })),
    );
    c
}

/// Downloads the game to its end.
async fn download_game(c: &Client) -> Seen {
    let progress = c.s.downloads();
    c.s.refreshed().await;
    c.s.download("remote:host-1:rom:ps2:g").await;
    progress.settled().await;
    progress
}

#[test]
fn the_client_puts_them_in_its_own_texturepacks_and_keeps_the_ones_it_has() {
    run(async {
        let sessions = Calls::<String>::default();
        let c = ps2_client(ClientOptions {
            files: vec![
                ("ps2/Game.iso", "game"),
                ("Texture Packs/pcsx2/SLUS-20999/replacements/a.png", "aaaa"),
                ("Texture Packs/pcsx2/SLUS-20999/b.png", "bb"),
            ],
            // The files go through one download session, closed at the end.
            sessions: Some(sessions.clone()),
            ..Default::default()
        })
        .await;
        // b.png is already there (this PC's own edit, another size than the host's): kept, not fetched.
        let pack = under(&c.emu, "texturepacks/pcsx2/SLUS-20999");
        write(pack.join("b.png"), "mine, edited");
        let progress = download_game(&c).await;
        assert_has(
            progress.last().unwrap(),
            json!({ "state": "done", "installedGameId": "rom:ps2:local" }),
        );
        // The texture packs count in the download's size and progress.
        assert!(progress.any(|p| p["state"] == "downloading" && p["bytesTotal"] == 10));
        assert_eq!(read(under(&c.roms_root, "ps2/Game.iso")), "game");
        assert_eq!(read(under(&pack, "replacements/a.png")), "aaaa");
        assert_eq!(read(pack.join("b.png")), "mine, edited");
        assert_eq!(sessions.list(), ["open", "close"]);
        assert_eq!(
            sorted(c.fetched.list()),
            [
                "Texture Packs/pcsx2/SLUS-20999/replacements/a.png",
                "ps2/Game.iso"
            ]
        );
        assert!(!c.roms_root.join("Texture Packs").exists());
    });
}

#[test]
fn a_file_the_host_refuses_as_busy_429_is_asked_for_again_and_the_download_finishes() {
    run(async {
        const PACK: &str = "Texture Packs/pcsx2/SLUS-20999/a.png";
        let asked = Calls::<String>::default();
        let c = ps2_client(ClientOptions {
            files: vec![("ps2/Game.iso", "game"), (PACK, "aaaa")],
            before_file: answers(with!([asked] move |file: FileRequest| {
                asked.push(file.path.clone());
                if file.path == PACK && asked.count(|path| path == PACK) == 1 {
                    return Err(HostRequestError::new(429, "too-many-downloads", None).into());
                }
                Ok(())
            })),
            ..Default::default()
        })
        .await;
        let progress = download_game(&c).await;
        assert_has(progress.last().unwrap(), json!({ "state": "done" }));
        assert_eq!(
            read(under(&c.emu, "texturepacks/pcsx2/SLUS-20999/a.png")),
            "aaaa"
        );
        assert_eq!(asked.count(|path| path.ends_with("a.png")), 2);
    });
}

#[test]
fn the_client_refuses_a_texture_pack_path_outside_a_known_emulator_folder() {
    run(async {
        let c = ps2_client(ClientOptions {
            files: vec![
                ("ps2/Game.iso", "game"),
                ("Texture Packs/bios/scph.bin", "x"),
            ],
            before_file: answers(|_| Err(anyhow::anyhow!("nothing is fetched"))),
            ..Default::default()
        })
        .await;
        let progress = download_game(&c).await;
        let last = progress.last().unwrap();
        assert_has(&last, json!({ "state": "failed" }));
        assert_match(last["message"].as_str().unwrap(), "Unsafe file path");
        assert!(!under(&c.emu, "texturepacks/bios").exists());
    });
}
