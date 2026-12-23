use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::FutureExt;

use super::catalog::EMULATOR_CATALOG;
use super::configure::{
    add_model2_rom_dir, configure_emulator, localize_rpcs3_vfs, CONFIGURABLE_IDS,
    PS3_HDD_MOVE_FS_FOR_TESTS,
};
use super::junction::{is_junction, test_hooks};
use super::types::{ConfigureContext, Runner, RunnerOptions, RunnerResult};
use crate::emulation::ps3_hdd::{
    active_ps3_hdd_dir, ensure_ps3_hdd, Ps3HddMoveFs, PS3_HDD_IN_USE_MARKER,
};
use crate::logger::{create_logger, Logger};
use crate::util::fs::io_error_from_code;
use crate::util::paths::resolve;

/// The lines logged on this thread, with their level (the TypeScript tests passed a spied logger).
type Lines = Arc<Mutex<Vec<(tracing::Level, String)>>>;

struct LogCapture(Lines);

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for LogCapture {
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
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), message.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger whose lines are kept while the guard lives (the test's runtime runs on this thread alone).
fn capture() -> (Logger, Lines, tracing::subscriber::DefaultGuard) {
    let log = create_logger("configure-test");
    let lines = Lines::default();
    let guard = tracing::subscriber::set_default(LogCapture(lines.clone()));
    (log, lines, guard)
}

fn logged(lines: &Lines, level: tracing::Level, text: &str) -> bool {
    lines
        .lock()
        .unwrap()
        .iter()
        .any(|(l, line)| *l == level && line.contains(text))
}

struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    d: PathBuf,
    d2: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-configure-")
            .tempdir()
            .unwrap();
        // The real path, so that paths read back from junctions compare equal.
        let dir = tmp.path().to_path_buf();
        let d = dir.join("Data").join("Emulation");
        let d2 = dir.join("Second Drive").join("Emu2");
        Fixture {
            _tmp: tmp,
            dir,
            d,
            d2,
        }
    }

    fn ctx_for(&self, id: &str) -> ConfigureContext {
        self.ctx_with(id, &self.d, failing_run())
    }

    fn ctx_with(&self, id: &str, data_dir: &Path, run: Runner) -> ConfigureContext {
        let folder = &EMULATOR_CATALOG.iter().find(|s| s.id == id).unwrap().folder;
        ConfigureContext {
            emu_dir: self.dir.join("Emulation").join(folder),
            data_dir: data_dir.to_path_buf(),
            run,
            log: Logger::silent(),
        }
    }
}

/// A runner that never starts anything (MAME's -createconfig "fails").
fn failing_run() -> Runner {
    Arc::new(
        |_file: &str, _args: &[String], _options: Option<RunnerOptions>| {
            async {
                Ok(RunnerResult {
                    code: Some(1),
                    stdout: String::new(),
                    stderr: "no".to_string(),
                })
            }
            .boxed()
        },
    )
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

fn norm(p: &Path) -> String {
    let text = s(p);
    let text = text
        .strip_prefix("\\\\?\\")
        .or_else(|| text.strip_prefix("\\??\\"))
        .unwrap_or(&text);
    s(&resolve(text)).to_lowercase()
}

async fn expect_link(link_path: &Path, target: &Path) {
    assert!(is_junction(link_path).await.unwrap(), "{}", s(link_path));
    assert_eq!(norm(&std::fs::read_link(link_path).unwrap()), norm(target));
    assert!(std::fs::metadata(target).unwrap().is_dir());
}

fn text(p: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned()
}

fn fwd(p: &Path) -> String {
    s(p).replace('\\', "/")
}

fn mkdir(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
}

fn write(p: &Path, content: &str) {
    std::fs::write(p, content).unwrap();
}

fn readdir(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `symlink(target, link, 'junction')`.
fn make_junction(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(status.status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).unwrap();
    }
}

/// Every file (not junction contents) under E, with contents, to compare two runs.
fn snapshot(root: &Path) -> BTreeMap<String, String> {
    fn walk(d: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(d).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let kind = e.file_type().unwrap();
            if kind.is_symlink() {
                out.insert(
                    s(&p),
                    format!("-> {}", norm(&std::fs::read_link(&p).unwrap())),
                );
            } else if kind.is_dir() {
                walk(&p, out);
            } else {
                out.insert(s(&p), text(&p));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out);
    out
}

#[tokio::test]
async fn configure_emulator_knows_every_catalog_emulator_and_rejects_unknown_ids() {
    let f = Fixture::new();
    let mut known: Vec<&str> = CONFIGURABLE_IDS.to_vec();
    known.sort();
    let mut catalog: Vec<&str> = EMULATOR_CATALOG.iter().map(|s| s.id.as_str()).collect();
    catalog.sort();
    assert_eq!(known, catalog);
    let err = configure_emulator("NOPE", &f.ctx_for("MAME"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("NOPE"), "{err}");
}

#[tokio::test]
async fn configure_emulator_each_emulator_is_idempotent_and_follows_a_new_data_folder() {
    for spec in EMULATOR_CATALOG.iter() {
        let id = spec.id.as_str();
        let f = Fixture::new();
        let ctx = f.ctx_for(id);
        configure_emulator(id, &ctx).await.unwrap();
        let first = snapshot(&ctx.emu_dir);
        configure_emulator(id, &ctx).await.unwrap();
        assert_eq!(snapshot(&ctx.emu_dir), first, "{id}");

        configure_emulator(id, &f.ctx_with(id, &f.d2, failing_run()))
            .await
            .unwrap();
        let moved = snapshot(&ctx.emu_dir);
        let serialized = serde_json::to_string(&moved).unwrap().to_lowercase();
        let old = |p: &Path| -> bool {
            let quoted = serde_json::to_string(&s(p)).unwrap();
            serialized.contains(&quoted[1..quoted.len() - 1].to_lowercase())
                || serialized.contains(&fwd(p).to_lowercase())
        };
        assert!(!old(&f.d), "{id}");
        if !first.is_empty() {
            assert!(old(&f.d2), "{id}");
        }
    }
}

#[tokio::test]
async fn configure_emulator_duckstation_and_pcsx2_portable_txt_and_junctions_only() {
    let f = Fixture::new();
    for (id, states) in [("DUCKSTATION", "savestates"), ("PCSX2", "sstates")] {
        let ctx = f.ctx_for(id);
        configure_emulator(id, &ctx).await.unwrap();
        let e = &ctx.emu_dir;
        let emu = id.to_lowercase();
        assert_eq!(text(&e.join("portable.txt")), "");
        expect_link(&e.join("bios"), &f.d.join("bios")).await;
        expect_link(&e.join("memcards"), &join(&f.d, &["saves", &emu, "saves"])).await;
        expect_link(&e.join(states), &join(&f.d, &["saves", &emu, "states"])).await;
        expect_link(&e.join("textures"), &join(&f.d, &["texturepacks", &emu])).await;
        let inis: Vec<String> = readdir(e)
            .into_iter()
            .filter(|x| x.ends_with(".ini"))
            .collect();
        assert_eq!(inis, Vec::<String>::new());
    }
}

#[tokio::test]
async fn configure_emulator_rpcs3_vfs_yml_paths_and_save_junctions_inside_d() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("RPCS3");
    let vfs = join(&ctx.emu_dir, &["config", "vfs.yml"]);
    mkdir(&ctx.emu_dir.join("config"));
    write(
        &vfs,
        "$(EmulatorDir): \"\"\n/dev_hdd0/: $(EmulatorDir)dev_hdd0/\n/dev_flash/: x\n",
    );
    // PlayOut's earlier dev_hdd0 (EmuDeck's place, storage\rpcs3) holds a real savedata folder and an update.
    let old = join(d, &["storage", "rpcs3", "dev_hdd0"]);
    mkdir(&join(&old, &["home", "00000001", "savedata"]));
    write(
        &join(&old, &["home", "00000001", "savedata", "BLUS1.sav"]),
        "s",
    );
    mkdir(&join(&old, &["game", "BLUS30443"]));
    write(&join(&old, &["game", "BLUS30443", "PARAM.SFO"]), "u");
    let hdd0 = join(d, &["Updates and DLC", "PS3", "dev_hdd0"]);
    let user = join(&hdd0, &["home", "00000001"]);
    configure_emulator("RPCS3", &ctx).await.unwrap();
    assert_eq!(
        text(&vfs),
        format!(
            "$(EmulatorDir): \"\"\n/dev_hdd0/: {}/\n/dev_flash/: x\n/games/: {}/\n",
            fwd(&hdd0),
            fwd(&join(d, &["roms", "ps3"]))
        )
    );
    expect_link(
        &user.join("savedata"),
        &join(d, &["saves", "rpcs3", "saves"]),
    )
    .await;
    expect_link(
        &user.join("trophy"),
        &join(d, &["saves", "rpcs3", "trophy"]),
    )
    .await;
    expect_link(
        &ctx.emu_dir.join("savestates"),
        &join(d, &["saves", "rpcs3", "states"]),
    )
    .await;
    assert_eq!(
        text(&join(d, &["saves", "rpcs3", "saves", "BLUS1.sav"])),
        "s"
    );
    assert_eq!(text(&join(&hdd0, &["game", "BLUS30443", "PARAM.SFO"])), "u");
    assert!(!readdir(&join(d, &["storage", "rpcs3"])).contains(&"dev_hdd0".to_string()));
    assert!(!readdir(&ctx.emu_dir).contains(&"portable".to_string()));
}

#[tokio::test]
async fn configure_emulator_rpcs3_a_dev_hdd0_next_to_rpcs3_exe_moves_into_d_before_vfs_yml_leaves_it_losing_nothing(
) {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("RPCS3");
    let local = ctx.emu_dir.join("dev_hdd0");
    mkdir(&join(&local, &["game", "BLUS1", "USRDIR"]));
    write(
        &join(&local, &["game", "BLUS1", "USRDIR", "EBOOT.BIN"]),
        "eboot",
    );
    mkdir(&join(
        &local,
        &["home", "00000001", "savedata", "BLUS1-SAVE"],
    ));
    write(
        &join(
            &local,
            &["home", "00000001", "savedata", "BLUS1-SAVE", "DATA"],
        ),
        "new",
    );
    write(&join(&local, &["home", "00000001", "localusername"]), "Me");
    // D already holds one of those files: D's copy wins, the other is kept aside.
    let hdd0 = join(d, &["Updates and DLC", "PS3", "dev_hdd0"]);
    mkdir(&join(&hdd0, &["home", "00000001"]));
    write(
        &join(&hdd0, &["home", "00000001", "localusername"]),
        "Already",
    );
    configure_emulator("RPCS3", &ctx).await.unwrap();
    assert_eq!(
        text(&join(&hdd0, &["game", "BLUS1", "USRDIR", "EBOOT.BIN"])),
        "eboot"
    );
    assert_eq!(
        text(&join(&hdd0, &["home", "00000001", "localusername"])),
        "Already"
    );
    // Saves end up in the save folder the savedata junction points at.
    assert_eq!(
        text(&join(d, &["saves", "rpcs3", "saves", "BLUS1-SAVE", "DATA"])),
        "new"
    );
    expect_link(
        &join(&hdd0, &["home", "00000001", "savedata"]),
        &join(d, &["saves", "rpcs3", "saves"]),
    )
    .await;
    let entries = readdir(&ctx.emu_dir);
    assert!(!entries.contains(&"dev_hdd0".to_string()));
    assert_eq!(
        text(&join(
            &ctx.emu_dir,
            &["dev_hdd0.playout-old", "home", "00000001", "localusername"]
        )),
        "Me"
    );
    // Without leftovers the folder is simply gone.
    mkdir(&join(&local, &["game", "BLUS2"]));
    write(&join(&local, &["game", "BLUS2", "PARAM.SFO"]), "p");
    configure_emulator("RPCS3", &ctx).await.unwrap();
    assert_eq!(text(&join(&hdd0, &["game", "BLUS2", "PARAM.SFO"])), "p");
    assert!(!readdir(&ctx.emu_dir).contains(&"dev_hdd0".to_string()));
}

#[tokio::test]
async fn configure_emulator_rpcs3_the_ps3_hdd_in_roms_before_0_1_120_moves_to_updates_and_dlc_ps3_and_vfs_yml_points_there(
) {
    // (new place missing, new place made at start-up)
    for made_at_start_up in [false, true] {
        let f = Fixture::new();
        let d = &f.d;
        let ctx = f.ctx_for("RPCS3");
        if made_at_start_up {
            ensure_ps3_hdd(d).await.unwrap();
        }
        let vfs = join(&ctx.emu_dir, &["config", "vfs.yml"]);
        mkdir(&ctx.emu_dir.join("config"));
        let old_hdd0 = join(d, &["roms", "PS3 HDD", "dev_hdd0"]);
        write(
            &vfs,
            &format!("$(EmulatorDir): \"\"\n/dev_hdd0/: {}/\n", fwd(&old_hdd0)),
        );
        mkdir(&join(&old_hdd0, &["game", "BLUS30443", "USRDIR"]));
        write(
            &join(&old_hdd0, &["game", "BLUS30443", "USRDIR", "EBOOT.BIN"]),
            "update",
        );
        mkdir(&join(&old_hdd0, &["home", "00000001", "exdata"]));
        write(
            &join(
                &old_hdd0,
                &["home", "00000001", "exdata", "UP0001-BLUS30443_00-X.rap"],
            ),
            "k",
        );
        // The savedata junction the earlier configure made: moved along (whole rename) or dropped and made again
        // by link() (merge); either way the new place's savedata points at the saves.
        let saves = join(d, &["saves", "rpcs3", "saves"]);
        mkdir(&saves);
        write(&saves.join("BLUS1.sav"), "s");
        make_junction(&saves, &join(&old_hdd0, &["home", "00000001", "savedata"]));
        configure_emulator("RPCS3", &ctx).await.unwrap();
        let hdd0 = join(d, &["Updates and DLC", "PS3", "dev_hdd0"]);
        assert_eq!(
            text(&join(&hdd0, &["game", "BLUS30443", "USRDIR", "EBOOT.BIN"])),
            "update"
        );
        assert_eq!(
            text(&join(
                &hdd0,
                &["home", "00000001", "exdata", "UP0001-BLUS30443_00-X.rap"]
            )),
            "k"
        );
        expect_link(&join(&hdd0, &["home", "00000001", "savedata"]), &saves).await;
        assert_eq!(
            text(&join(&hdd0, &["home", "00000001", "savedata", "BLUS1.sav"])),
            "s"
        );
        assert!(!readdir(&d.join("roms")).contains(&"PS3 HDD".to_string()));
        assert!(!readdir(&d.join("roms")).contains(&"PS3 HDD.playout-old".to_string()));
        let consoles = readdir(&d.join("Updates and DLC"));
        for console in ["PS3", "Switch", "Xbox360"] {
            assert!(consoles.contains(&console.to_string()), "{console}");
        }
        assert!(text(&vfs).contains(&format!("/dev_hdd0/: {}/\n", fwd(&hdd0))));
        assert!(!text(&vfs).contains("PS3 HDD"));
        expect_link(
            &join(&hdd0, &["home", "00000001", "trophy"]),
            &join(d, &["saves", "rpcs3", "trophy"]),
        )
        .await;
        // RPCS3 now uses the new place: PlayOut's streaming follows it (active_ps3_hdd_dir).
        assert!(readdir(&join(d, &["Updates and DLC", "PS3"]))
            .contains(&PS3_HDD_IN_USE_MARKER.to_string()));
        assert_eq!(
            active_ps3_hdd_dir(d).await,
            join(d, &["Updates and DLC", "PS3"])
        );
    }
}

/// RPCS3 with vfs.yml on the old PS3 HDD (roms\PS3 HDD\dev_hdd0), which holds two games' updates.
async fn with_old_ps3_hdd(f: &Fixture) -> (ConfigureContext, PathBuf, PathBuf) {
    let d = &f.d;
    let ctx = f.ctx_for("RPCS3");
    let vfs = join(&ctx.emu_dir, &["config", "vfs.yml"]);
    mkdir(&ctx.emu_dir.join("config"));
    let old_hdd0 = join(d, &["roms", "PS3 HDD", "dev_hdd0"]);
    write(
        &vfs,
        &format!("$(EmulatorDir): \"\"\n/dev_hdd0/: {}/\n", fwd(&old_hdd0)),
    );
    for serial in ["BLUS30443", "BLUS30444"] {
        mkdir(&join(&old_hdd0, &["game", serial]));
        write(&join(&old_hdd0, &["game", serial, "EBOOT.BIN"]), serial);
    }
    ensure_ps3_hdd(d).await.unwrap();
    (ctx, vfs, old_hdd0)
}

#[tokio::test]
async fn configure_emulator_rpcs3_a_partial_ps3_hdd_move_throws_to_run_again_still_pointing_vfs_yml_at_the_new_place_with_the_marker(
) {
    let f = Fixture::new();
    let d = &f.d;
    let (ctx, vfs, old_hdd0) = with_old_ps3_hdd(&f).await;
    let held = [
        join(&old_hdd0, &["game", "BLUS30443"]),
        join(&old_hdd0, &["game", "BLUS30443", "EBOOT.BIN"]),
    ];
    let result = {
        let _hooks = test_hooks::install(test_hooks::Hooks {
            rename: Some(Arc::new(move |a: PathBuf, b: PathBuf| {
                let is_held = held.contains(&a);
                async move {
                    if is_held {
                        return Err(io_error_from_code("EIO"));
                    }
                    tokio::fs::rename(&a, &b).await
                }
                .boxed()
            })),
            ..test_hooks::Hooks::default()
        });
        configure_emulator("RPCS3", &ctx).await
    };
    let err = result.unwrap_err();
    assert!(err.to_string().contains("not fully moved"), "{err}");
    let hdd0 = join(d, &["Updates and DLC", "PS3", "dev_hdd0"]);
    assert_eq!(
        text(&join(&hdd0, &["game", "BLUS30444", "EBOOT.BIN"])),
        "BLUS30444"
    );
    assert_eq!(
        text(&join(&old_hdd0, &["game", "BLUS30443", "EBOOT.BIN"])),
        "BLUS30443"
    );
    assert!(text(&vfs).contains(&format!("/dev_hdd0/: {}/\n", fwd(&hdd0))));
    assert!(
        readdir(&join(d, &["Updates and DLC", "PS3"])).contains(&PS3_HDD_IN_USE_MARKER.to_string())
    );
    expect_link(
        &join(&hdd0, &["home", "00000001", "savedata"]),
        &join(d, &["saves", "rpcs3", "saves"]),
    )
    .await;
    // The next start moves the rest.
    configure_emulator("RPCS3", &ctx).await.unwrap();
    assert_eq!(
        text(&join(&hdd0, &["game", "BLUS30443", "EBOOT.BIN"])),
        "BLUS30443"
    );
    assert!(!readdir(&d.join("roms")).contains(&"PS3 HDD".to_string()));
}

#[tokio::test]
async fn configure_emulator_rpcs3_without_room_on_the_new_drive_the_ps3_hdd_stays_in_roms_vfs_yml_and_the_junctions_with_it_and_it_throws(
) {
    let f = Fixture::new();
    let d = &f.d;
    let (ctx, vfs, old_hdd0) = with_old_ps3_hdd(&f).await;
    let old_hdd = join(d, &["roms", "PS3 HDD"]);
    let on_other_drive = old_hdd.clone();
    PS3_HDD_MOVE_FS_FOR_TESTS.with(|cell| {
        *cell.borrow_mut() = Some(Ps3HddMoveFs {
            realpath: Arc::new(move |p: &Path| {
                let p = p.to_path_buf();
                let other = p == on_other_drive;
                async move {
                    if other {
                        Some(PathBuf::from("Z:\\Emulation\\roms\\PS3 HDD"))
                    } else {
                        tokio::fs::canonicalize(&p).await.ok()
                    }
                }
                .boxed()
            }),
            // bavail 1 * bsize 4096
            free_bytes: Arc::new(|_p: &Path| async { Some(4096u64) }.boxed()),
        });
    });
    let result = configure_emulator("RPCS3", &ctx).await;
    PS3_HDD_MOVE_FS_FOR_TESTS.with(|cell| *cell.borrow_mut() = None);
    let err = result.unwrap_err().to_string();
    let fully = err.find("not fully moved");
    let fit = err.find("does not fit");
    assert!(matches!((fully, fit), (Some(a), Some(b)) if a < b), "{err}");
    assert_eq!(
        text(&join(&old_hdd0, &["game", "BLUS30443", "EBOOT.BIN"])),
        "BLUS30443"
    );
    let hdd0 = join(d, &["Updates and DLC", "PS3", "dev_hdd0"]);
    assert_eq!(readdir(&hdd0.join("game")), Vec::<String>::new());
    assert!(text(&vfs).contains(&format!("/dev_hdd0/: {}/\n", fwd(&old_hdd0))));
    assert!(!readdir(&join(d, &["Updates and DLC", "PS3"]))
        .contains(&PS3_HDD_IN_USE_MARKER.to_string()));
    assert_eq!(active_ps3_hdd_dir(d).await, old_hdd);
    expect_link(
        &join(&old_hdd0, &["home", "00000001", "savedata"]),
        &join(d, &["saves", "rpcs3", "saves"]),
    )
    .await;
    expect_link(
        &join(&old_hdd0, &["home", "00000001", "trophy"]),
        &join(d, &["saves", "rpcs3", "trophy"]),
    )
    .await;
}

#[tokio::test]
async fn configure_emulator_rpcs3_a_move_that_fails_before_it_begins_keeps_rpcs3_on_the_old_dev_hdd0_no_marker_and_throws(
) {
    let f = Fixture::new();
    let d = &f.d;
    let (ctx, vfs, old_hdd0) = with_old_ps3_hdd(&f).await;
    // Updates and DLC cannot be made: a file stands where the folder goes.
    std::fs::remove_dir_all(d.join("Updates and DLC")).unwrap();
    write(&d.join("Updates and DLC"), "not a folder");
    assert!(configure_emulator("RPCS3", &ctx).await.is_err());
    assert_eq!(
        text(&join(&old_hdd0, &["game", "BLUS30443", "EBOOT.BIN"])),
        "BLUS30443"
    );
    assert!(text(&vfs).contains(&format!("/dev_hdd0/: {}/\n", fwd(&old_hdd0))));
    assert_eq!(active_ps3_hdd_dir(d).await, join(d, &["roms", "PS3 HDD"]));
}

#[tokio::test]
async fn configure_emulator_rpcs3_localize_rpcs3_vfs_resets_the_other_pcs_absolute_folder_paths_keeping_the_rest(
) {
    let f = Fixture::new();
    let d = &f.d;
    let log = Logger::silent();
    let ctx = f.ctx_for("RPCS3");
    let vfs = join(&ctx.emu_dir, &["config", "vfs.yml"]);
    mkdir(&ctx.emu_dir.join("config"));
    let here = fwd(&f.dir.join("exists"));
    mkdir(&f.dir.join("exists"));
    write(
        &vfs,
        &format!(
            "$(EmulatorDir): \"\"\n\
             /dev_hdd0/: Z:/Other PC/RPCS3/dev_hdd0/\n\
             /dev_flash/: 'Q:/Other PC/RPCS3/dev_flash/'\n\
             /dev_flash2/: {here}/\n\
             /dev_flash3: x\n\
             /dev_bdvd/: \"\"\n\
             /dev_hdd1/: $(EmulatorDir)dev_hdd1/\n\
             /dev_usb***/:\n  /dev_usb000/: Q:/x/\n"
        ),
    );
    localize_rpcs3_vfs(&ctx.emu_dir, &log).await.unwrap();
    assert_eq!(
        text(&vfs),
        format!(
            "$(EmulatorDir): \"\"\n\
             /dev_hdd0/: Z:/Other PC/RPCS3/dev_hdd0/\n\
             /dev_flash/: $(EmulatorDir)dev_flash/\n\
             /dev_flash2/: {here}/\n\
             /dev_flash3: x\n\
             /dev_bdvd/: \"\"\n\
             /dev_hdd1/: $(EmulatorDir)dev_hdd1/\n\
             /dev_usb***/:\n  /dev_usb000/: Q:/x/\n"
        )
    );
    // configure then points dev_hdd0 and the games at D.
    configure_emulator("RPCS3", &ctx).await.unwrap();
    assert!(text(&vfs).contains(&format!(
        "/dev_hdd0/: {}/\n",
        fwd(&join(d, &["Updates and DLC", "PS3", "dev_hdd0"]))
    )));
    assert!(text(&vfs).contains("/dev_flash/: $(EmulatorDir)dev_flash/\n"));
    // No vfs.yml: nothing happens.
    localize_rpcs3_vfs(f.dir.join("nowhere"), &log)
        .await
        .unwrap();
}

#[tokio::test]
async fn configure_emulator_dolphin_portable_txt_general_paths_kept_with_other_settings_junctions()
{
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("DOLPHIN");
    let e = &ctx.emu_dir;
    let ini = join(e, &["User", "Config", "Dolphin.ini"]);
    mkdir(&join(e, &["User", "Config"]));
    write(
        &ini,
        "[General]\r\nISOPaths = 0\r\n[Interface]\r\nTheme = Clean\r\n",
    );
    // A real GC folder from an earlier run moves into D.
    mkdir(&join(e, &["User", "GC", "USA"]));
    write(&join(e, &["User", "GC", "USA", "IPL.bin"]), "ipl");
    configure_emulator("DOLPHIN", &ctx).await.unwrap();
    assert_eq!(text(&e.join("portable.txt")), "");
    assert_eq!(
        text(&ini),
        format!(
            "[General]\r\nISOPaths = 2\r\nISOPath0 = {}\r\nISOPath1 = {}\r\n\
             RecursiveISOPaths = True\r\n[Interface]\r\nTheme = Clean\r\n",
            s(&join(d, &["roms", "gc"])),
            s(&join(d, &["roms", "wii"]))
        )
    );
    expect_link(
        &join(e, &["User", "GC"]),
        &join(d, &["saves", "dolphin", "GC"]),
    )
    .await;
    expect_link(
        &join(e, &["User", "Wii"]),
        &join(d, &["saves", "dolphin", "Wii"]),
    )
    .await;
    expect_link(
        &join(e, &["User", "StateSaves"]),
        &join(d, &["saves", "dolphin", "states"]),
    )
    .await;
    expect_link(
        &join(e, &["User", "Load", "Textures"]),
        &join(d, &["texturepacks", "dolphin"]),
    )
    .await;
    assert_eq!(
        text(&join(d, &["saves", "dolphin", "GC", "USA", "IPL.bin"])),
        "ipl"
    );
}

#[tokio::test]
async fn configure_emulator_ppsspp_current_directory_with_forward_slashes_memstick_junctions_no_installed_txt(
) {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("PPSSPP");
    configure_emulator("PPSSPP", &ctx).await.unwrap();
    let psp = join(&ctx.emu_dir, &["memstick", "PSP"]);
    assert_eq!(
        text(&join(&psp, &["SYSTEM", "ppsspp.ini"])),
        format!(
            "[General]\r\nCurrentDirectory = {}\r\n",
            fwd(&join(d, &["roms", "psp"]))
        )
    );
    expect_link(
        &psp.join("SAVEDATA"),
        &join(d, &["saves", "ppsspp", "saves"]),
    )
    .await;
    expect_link(
        &psp.join("PPSSPP_STATE"),
        &join(d, &["saves", "ppsspp", "states"]),
    )
    .await;
    expect_link(&psp.join("TEXTURES"), &join(d, &["texturepacks", "ppsspp"])).await;
    assert!(!readdir(&ctx.emu_dir).contains(&"installed.txt".to_string()));
}

#[tokio::test]
async fn configure_emulator_flycast_emu_cfg_config_paths() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("FLYCAST");
    configure_emulator("FLYCAST", &ctx).await.unwrap();
    let b = d.join("bios");
    assert_eq!(
        text(&ctx.emu_dir.join("emu.cfg")),
        format!(
            "[config]\r\nDreamcast.BiosPath = {};{}\r\n\
             Dreamcast.VMUPath = {}\r\n\
             Dreamcast.SavePath = {}\r\n\
             Dreamcast.SavestatePath = {}\r\n\
             Dreamcast.TexturePath = {}\r\n",
            s(&b),
            s(&b.join("dc")),
            s(&join(d, &["saves", "flycast", "saves"])),
            s(&join(d, &["saves", "flycast", "saves"])),
            s(&join(d, &["saves", "flycast", "states"])),
            s(&join(d, &["texturepacks", "flycast"]))
        )
    );
}

#[tokio::test]
async fn configure_emulator_azahar_user_junctions() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("AZAHAR");
    configure_emulator("AZAHAR", &ctx).await.unwrap();
    let u = ctx.emu_dir.join("user");
    expect_link(&u.join("sysdata"), &join(d, &["bios", "azahar", "keys"])).await;
    expect_link(&u.join("sdmc"), &join(d, &["saves", "azahar", "saves"])).await;
    expect_link(&u.join("states"), &join(d, &["saves", "azahar", "states"])).await;
    expect_link(&u.join("load"), &join(d, &["texturepacks", "azahar"])).await;
}

#[tokio::test]
async fn configure_emulator_melonds_toml_tables_with_forward_slashes_no_portable_folder() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("MELONDS");
    configure_emulator("MELONDS", &ctx).await.unwrap();
    let p = fwd(d);
    assert_eq!(
        text(&ctx.emu_dir.join("melonDS.toml")),
        format!(
            "[Instance0]\nSaveFilePath = \"{p}/saves/melonds/saves\"\nSavestatePath = \"{p}/saves/melonds/states\"\n\
             CheatFilePath = \"{p}/storage/melonDS/cheats\"\n\n\
             [DS]\nBIOS9Path = \"{p}/bios/bios9.bin\"\nBIOS7Path = \"{p}/bios/bios7.bin\"\n\
             FirmwarePath = \"{p}/bios/firmware.bin\"\n\n\
             [DSi]\nBIOS9Path = \"{p}/bios/dsi_bios9.bin\"\nBIOS7Path = \"{p}/bios/dsi_bios7.bin\"\n\
             FirmwarePath = \"{p}/bios/dsi_firmware.bin\"\nNANDPath = \"{p}/bios/dsi_nand.bin\"\n"
        )
    );
    assert_eq!(readdir(&ctx.emu_dir), ["melonDS.toml"]);
    assert!(std::fs::metadata(join(d, &["saves", "melonds", "saves"]))
        .unwrap()
        .is_dir());
}

#[tokio::test]
async fn configure_emulator_mgba_keeps_a_shipped_portable_ini_and_writes_tight_ports_qt_keys() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("MGBA");
    mkdir(&ctx.emu_dir);
    write(&ctx.emu_dir.join("portable.ini"), "; shipped");
    configure_emulator("MGBA", &ctx).await.unwrap();
    assert_eq!(text(&ctx.emu_dir.join("portable.ini")), "; shipped");
    assert_eq!(
        text(&ctx.emu_dir.join("config.ini")),
        format!(
            "[ports.qt]\r\nsavegamePath={}\r\n\
             savestatePath={}\r\ncheatsPath={}\r\n\
             patchPath={}\r\n",
            s(&join(d, &["saves", "mgba", "saves"])),
            s(&join(d, &["saves", "mgba", "states"])),
            s(&join(d, &["storage", "mgba", "cheats"])),
            s(&join(d, &["storage", "mgba", "patches"]))
        )
    );
}

#[tokio::test]
async fn configure_emulator_ryujinx_portable_junctions_real_system_folder_no_config_json() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("RYUJINX");
    configure_emulator("RYUJINX", &ctx).await.unwrap();
    let p = ctx.emu_dir.join("portable");
    expect_link(
        &join(&p, &["bis", "user", "save"]),
        &join(d, &["saves", "ryujinx", "saves"]),
    )
    .await;
    expect_link(
        &join(&p, &["bis", "system", "save"]),
        &join(d, &["saves", "ryujinx", "system_saves"]),
    )
    .await;
    expect_link(
        &join(&p, &["bis", "user", "saveMeta"]),
        &join(d, &["saves", "ryujinx", "saveMeta"]),
    )
    .await;
    expect_link(&p.join("mods"), &join(d, &["texturepacks", "ryujinx"])).await;
    assert!(!is_junction(p.join("system")).await.unwrap());
    assert!(std::fs::metadata(p.join("system")).unwrap().is_dir());
    assert!(!readdir(&p).contains(&"Config.json".to_string()));
}

#[tokio::test]
async fn configure_emulator_no_portable_marker_when_a_junction_cannot_be_made() {
    for id in ["DUCKSTATION", "PCSX2", "DOLPHIN"] {
        let f = Fixture::new();
        let ctx = f.ctx_for(id);
        let first = if id == "DOLPHIN" {
            join(&ctx.emu_dir, &["User", "GC"])
        } else {
            ctx.emu_dir.join("bios")
        };
        mkdir(first.parent().unwrap());
        write(&first, "in the way");
        let err = configure_emulator(id, &ctx).await.unwrap_err();
        assert!(
            err.to_string().contains("file is in the way"),
            "{id}: {err}"
        );
        assert!(!readdir(&ctx.emu_dir).contains(&"portable.txt".to_string()));
    }
}

const SHIPPED_MODEL2_INI: &str =
    "[RomDirs]\r\n;Dir1=c:\\Model2\\roms\r\n\r\n[Renderer]\r\nFullScreenWidth=640\r\n";

#[tokio::test]
async fn configure_emulator_model_2_keeps_the_shipped_emulator_ini_and_adds_dir1_under_romdirs() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("M2EMULATOR");
    mkdir(&ctx.emu_dir);
    let ini = ctx.emu_dir.join("EMULATOR.INI");
    write(&ini, SHIPPED_MODEL2_INI);
    configure_emulator("M2EMULATOR", &ctx).await.unwrap();
    assert_eq!(
        text(&ini),
        format!(
            "[RomDirs]\r\n;Dir1=c:\\Model2\\roms\r\nDir1={}\r\n\r\n[Renderer]\r\nFullScreenWidth=640\r\n",
            s(&join(d, &["roms", "model2"]))
        )
    );
    expect_link(&ctx.emu_dir.join("roms"), &join(d, &["roms", "model2"])).await;
    expect_link(
        &ctx.emu_dir.join("NVDATA"),
        &join(d, &["saves", "model2", "saves"]),
    )
    .await;
    expect_link(
        &ctx.emu_dir.join("STATES"),
        &join(d, &["saves", "model2", "states"]),
    )
    .await;
}

#[tokio::test]
async fn configure_emulator_model_2_moves_the_shipped_roms_folder_into_d_and_leaves_dir1_alone_for_a_non_ascii_path(
) {
    let f = Fixture::new();
    let dj = join(&f.dir, &["José", "Emulation"]);
    let (log, lines, _guard) = capture();
    let ctx = ConfigureContext {
        log,
        ..f.ctx_with("M2EMULATOR", &dj, failing_run())
    };
    mkdir(&ctx.emu_dir.join("roms"));
    write(&join(&ctx.emu_dir, &["roms", "daytona.zip"]), "z");
    let ini = ctx.emu_dir.join("EMULATOR.INI");
    write(&ini, SHIPPED_MODEL2_INI);
    configure_emulator("M2EMULATOR", &ctx).await.unwrap();
    assert_eq!(text(&ini), SHIPPED_MODEL2_INI);
    expect_link(&ctx.emu_dir.join("roms"), &join(&dj, &["roms", "model2"])).await;
    assert_eq!(text(&join(&dj, &["roms", "model2", "daytona.zip"])), "z");
    assert!(logged(&lines, tracing::Level::INFO, "not pure ASCII"));
}

#[tokio::test]
async fn configure_emulator_model_2_points_dir2_at_the_folder_of_a_game_sorted_into_a_sub_folder_dir1_untouched(
) {
    let f = Fixture::new();
    let (log, lines, _guard) = capture();
    let ctx = f.ctx_for("M2EMULATOR");
    mkdir(&ctx.emu_dir);
    let ini = ctx.emu_dir.join("EMULATOR.INI");
    write(
        &ini,
        "[RomDirs]\r\nDir1=C:\\E\\roms\\model2\r\n\r\n[Renderer]\r\nFullScreenWidth=640\r\n",
    );
    add_model2_rom_dir(&ctx.emu_dir, "C:\\E\\roms\\model2\\Favorites 1", &log)
        .await
        .unwrap();
    add_model2_rom_dir(&ctx.emu_dir, "C:\\E\\roms\\model2\\Favorites 2", &log)
        .await
        .unwrap();
    assert_eq!(
        text(&ini),
        "[RomDirs]\r\nDir1=C:\\E\\roms\\model2\r\nDir2=C:\\E\\roms\\model2\\Favorites 2\r\n\r\n[Renderer]\r\nFullScreenWidth=640\r\n"
    );
    add_model2_rom_dir(&ctx.emu_dir, "C:\\José\\model2\\Sub", &log)
        .await
        .unwrap();
    assert!(logged(&lines, tracing::Level::WARN, "not pure ASCII"));
    assert!(text(&ini).contains("Dir2=C:\\E\\roms\\model2\\Favorites 2\r\n"));
    // A missing EMULATOR.INI is never created as a stub.
    let other = ctx.emu_dir.join("none");
    mkdir(&other);
    add_model2_rom_dir(&other, "C:\\E\\roms\\model2\\Sub", &log)
        .await
        .unwrap();
    assert!(!other.join("EMULATOR.INI").exists());
}

#[tokio::test]
async fn configure_emulator_scummvm_tight_scummvm_keys() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("SCUMMVM");
    configure_emulator("SCUMMVM", &ctx).await.unwrap();
    assert_eq!(
        text(&ctx.emu_dir.join("scummvm.ini")),
        format!(
            "[scummvm]\r\nsavepath={}\r\nextrapath={}\r\n",
            s(&join(d, &["saves", "scummvm", "saves"])),
            s(&d.join("bios"))
        )
    );
}

#[tokio::test]
async fn configure_emulator_mame_runs_createconfig_when_mame_ini_is_missing_sets_the_paths_and_deletes_mame_sym(
) {
    let f = Fixture::new();
    let d = f.d.clone();
    let base = f.ctx_for("MAME");
    let e = base.emu_dir.clone();
    mkdir(&e);
    write(&e.join("mame.sym"), "symbols");
    let calls: Arc<Mutex<Vec<(String, Vec<String>, Option<RunnerOptions>)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let run: Runner = Arc::new(
        move |file: &str, args: &[String], options: Option<RunnerOptions>| {
            let cwd = options.as_ref().unwrap().cwd.clone().unwrap();
            recorded
                .lock()
                .unwrap()
                .push((file.to_string(), args.to_vec(), options));
            async move {
            std::fs::write(
                cwd.join("mame.ini"),
                "#\r\n# CORE SEARCH PATH OPTIONS\r\n#\r\nhomepath                  .\r\nrompath                   roms\r\n\
                 inipath                   .;ini;ini/presets\r\n\r\n#\r\n# CORE OUTPUT DIRECTORY OPTIONS\r\n#\r\n\
                 nvram_directory           nvram\r\nstate_directory           sta\r\nwindow                    0\r\n",
            )?;
            Ok(RunnerResult {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        .boxed()
        },
    );
    let ctx = ConfigureContext { run, ..base };
    configure_emulator("MAME", &ctx).await.unwrap();
    {
        let calls = calls.lock().unwrap();
        let (file, args, options) = &calls[0];
        assert_eq!(file, &s(&e.join("mame.exe")));
        assert_eq!(args, &["-createconfig"]);
        let options = options.as_ref().unwrap();
        assert_eq!(options.cwd.as_deref(), Some(e.as_path()));
        assert_eq!(options.timeout_ms, Some(60_000));
    }
    let ini = text(&e.join("mame.ini"));
    let p = |parts: &[&str]| -> String { s(&join(&d, parts)) };
    assert!(ini.contains(&format!(
        "rompath                   {};{};{};{};roms\r\n",
        p(&["roms", "arcade"]),
        p(&["roms", "mame"]),
        p(&["bios"]),
        p(&["bios", "mame"])
    )));
    assert!(ini.contains(&format!(
        "inipath                   .;{};ini;ini\\presets\r\n",
        p(&["storage", "mame", "ini"])
    )));
    assert!(ini.contains(&format!(
        "nvram_directory           {}\r\n",
        p(&["saves", "mame", "saves"])
    )));
    assert!(ini.contains(&format!(
        "state_directory           {}\r\nwindow                    0\r\n",
        p(&["saves", "mame", "states"])
    )));
    assert!(ini.contains(&format!(
        "samplepath                {};samples\r\n",
        p(&["storage", "mame", "samples"])
    )));
    assert!(ini.starts_with("#\r\n# CORE SEARCH PATH OPTIONS"));
    assert!(!readdir(&e).contains(&"mame.sym".to_string()));

    // mame.ini exists now: no second -createconfig.
    configure_emulator("MAME", &ctx).await.unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn configure_emulator_mame_a_failing_createconfig_still_yields_a_mame_ini_and_a_throwing_runner_is_tolerated(
) {
    let f = Fixture::new();
    let run: Runner = Arc::new(
        |_file: &str, _args: &[String], _options: Option<RunnerOptions>| {
            async { Err(anyhow::anyhow!("ENOENT")) }.boxed()
        },
    );
    let (log, lines, _guard) = capture();
    let ctx = ConfigureContext {
        log,
        ..f.ctx_with("MAME", &f.d, run)
    };
    configure_emulator("MAME", &ctx).await.unwrap();
    assert!(text(&ctx.emu_dir.join("mame.ini")).contains("rompath "));
    assert!(logged(&lines, tracing::Level::WARN, "ENOENT"));
}

/// Not in the TypeScript tests: there Node's `join` did it. A data folder written with forward slashes and dots (a
/// hand-edited settings file) is put into the configs with the platform's own separators.
#[tokio::test]
async fn configure_emulator_writes_a_data_folder_given_with_slashes_and_dots_normalized() {
    let f = Fixture::new();
    let given = PathBuf::from(format!("{}/x/.././", fwd(&f.d)));
    let ctx = f.ctx_with("SCUMMVM", &given, failing_run());
    configure_emulator("SCUMMVM", &ctx).await.unwrap();
    assert_eq!(
        text(&ctx.emu_dir.join("scummvm.ini")),
        format!(
            "[scummvm]\r\nsavepath={}\r\nextrapath={}\r\n",
            s(&join(&f.d, &["saves", "scummvm", "saves"])),
            s(&f.d.join("bios"))
        )
    );
}

#[tokio::test]
async fn configure_emulator_mame_quotes_paths_containing_hash() {
    let f = Fixture::new();
    let hash_d = join(&f.dir, &["C#", "Emulation"]);
    let ctx = f.ctx_with("MAME", &hash_d, failing_run());
    configure_emulator("MAME", &ctx).await.unwrap();
    assert!(text(&ctx.emu_dir.join("mame.ini")).contains(&format!(
        "nvram_directory           \"{}\"",
        s(&join(&hash_d, &["saves", "mame", "saves"]))
    )));
}

#[tokio::test]
async fn configure_emulator_retroarch_double_quoted_directory_keys_other_lines_kept() {
    let f = Fixture::new();
    let d = &f.d;
    let ctx = f.ctx_for("RETROARCH");
    mkdir(&ctx.emu_dir);
    write(
        &ctx.emu_dir.join("retroarch.cfg"),
        "video_driver = \"glcore\"\nsystem_directory = \"default\"\n",
    );
    configure_emulator("RETROARCH", &ctx).await.unwrap();
    assert_eq!(
        text(&ctx.emu_dir.join("retroarch.cfg")),
        format!(
            "video_driver = \"glcore\"\nsystem_directory = \"{}\"\n\
             savefile_directory = \"{}\"\n\
             savestate_directory = \"{}\"\n\
             rgui_browser_directory = \"{}\"\n",
            s(&d.join("bios")),
            s(&join(d, &["saves", "retroarch", "saves"])),
            s(&join(d, &["saves", "retroarch", "states"])),
            s(&d.join("roms"))
        )
    );
}
