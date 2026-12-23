//! Points each emulator PlayOut installs at the data Emulation folder D (docs/emulator-setup.md, "Configure"). Only
//! folder settings are written; every other setting stays at the emulator's default. Where a partial config would
//! lose defaults, the emulator's own folders are made junctions into D instead.
//!
//! Every configurator is idempotent: running it again (also after D changed) re-points the junctions and rewrites
//! the path keys, and touches nothing else. Folder names follow the EmuDeck layout of emulation-folders.ts
//! (saves/melonds, storage/melonDS, ...).

use std::io;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use indexmap::IndexMap;
use playout_shared::translate_vars;

use super::ini::{
    set_ini_values, set_mame_ini, set_retro_arch_cfg, set_toml_values, set_yaml_top_level,
    IniStyle, SetIniValuesOptions, TextEncoding,
};
use super::junction::{link, merge_folder_into};
use super::types::{ConfigureContext, RunnerOptions};
use crate::emulation::ps3_hdd::{
    ensure_ps3_hdd, mark_ps3_hdd_in_use, move_ps3_hdd_to_updates, old_ps3_hdd_dir, ps3_dev0_dir,
    Ps3HddMove, Ps3HddMoveOutcome,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::paths::lexical_normalize;
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;

/// Per emulator, raised when its configurator changes what it writes: an emulator configured by an older PlayOut is
/// configured again at the next startup (SetupManifest.configured), and only that one, so the folder settings users
/// changed in the other emulators stay as they are. Missing: 1.
/// - RPCS3 2: dev_hdd0 moved to roms\PS3 HDD (0.1.109).
/// - RPCS3 3: the PS3 HDD moved to Updates and DLC\PS3 (0.1.120).
pub const CONFIGURE_VERSIONS: &[(&str, u32)] = &[("RPCS3", 3)];

/// The current configure version of the emulator `id` (CONFIGURE_VERSIONS).
pub fn configure_version_of(id: &str) -> u32 {
    CONFIGURE_VERSIONS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, version)| *version)
        .unwrap_or(1)
}

/// A path as text (what the TypeScript had all along).
fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Forward-slash form of a path (RPCS3, PPSSPP and melonDS want it).
fn fwd(p: &Path) -> String {
    s(p).replace('\\', "/")
}

/// `join(base, ...parts)`.
fn join(base: &Path, parts: &[&str]) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in parts {
        out.push(part);
    }
    out
}

async fn mkdirs(dirs: &[&Path]) -> io::Result<()> {
    for d in dirs {
        tokio::fs::create_dir_all(d).await?;
    }
    Ok(())
}

/// Creates an empty marker file (portable.txt, portable.ini) when it is missing.
async fn touch(file: &Path) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .await
    {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

async fn exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok()
}

/// Makes each `E\<link>` (or absolute link) a junction to its target.
async fn links(ctx: &ConfigureContext, pairs: &[(PathBuf, PathBuf)]) -> anyhow::Result<()> {
    for (link_path, target) in pairs {
        link(link_path, target, &ctx.log, None).await?;
    }
    Ok(())
}

fn ini_values(pairs: &[(&str, String)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

fn spaced() -> Option<SetIniValuesOptions> {
    Some(SetIniValuesOptions {
        style: Some(IniStyle::Spaced),
        encoding: None,
    })
}

fn tight() -> Option<SetIniValuesOptions> {
    Some(SetIniValuesOptions {
        style: Some(IniStyle::Tight),
        encoding: None,
    })
}

fn tight_latin1() -> Option<SetIniValuesOptions> {
    Some(SetIniValuesOptions {
        style: Some(IniStyle::Tight),
        encoding: Some(TextEncoding::Latin1),
    })
}

/// `/^[\x20-\x7e]*$/`: printable ASCII only.
fn is_pure_ascii(text: &str) -> bool {
    text.chars().all(|c| ('\x20'..='\x7e').contains(&c))
}

async fn configure_duckstation(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    links(
        ctx,
        &[
            (e.join("bios"), d.join("bios")),
            (
                e.join("memcards"),
                join(d, &["saves", "duckstation", "saves"]),
            ),
            (
                e.join("savestates"),
                join(d, &["saves", "duckstation", "states"]),
            ),
            (
                e.join("textures"),
                join(d, &["texturepacks", "duckstation"]),
            ),
        ],
    )
    .await?;
    touch(&e.join("portable.txt")).await?;
    Ok(())
}

async fn configure_pcsx2(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    links(
        ctx,
        &[
            (e.join("bios"), d.join("bios")),
            (e.join("memcards"), join(d, &["saves", "pcsx2", "saves"])),
            (e.join("sstates"), join(d, &["saves", "pcsx2", "states"])),
            (e.join("textures"), join(d, &["texturepacks", "pcsx2"])),
        ],
    )
    .await?;
    touch(&e.join("portable.txt")).await?;
    Ok(())
}

// What `move_ps3_hdd_to_updates` asks the file system about drives, replaced by a test (the seam the TypeScript
// test had by spying on `fs.realpath` and `fs.statfs`). Per thread: every test runs on its own thread.
#[cfg(test)]
thread_local! {
    pub(super) static PS3_HDD_MOVE_FS_FOR_TESTS: std::cell::RefCell<Option<crate::emulation::ps3_hdd::Ps3HddMoveFs>> =
        const { std::cell::RefCell::new(None) };
}

async fn move_ps3_hdd(d: &Path, log: &Logger) -> anyhow::Result<Ps3HddMove> {
    #[cfg(test)]
    {
        let fake = PS3_HDD_MOVE_FS_FOR_TESTS.with(|cell| cell.borrow().clone());
        if let Some(fake) = fake {
            return crate::emulation::ps3_hdd::move_ps3_hdd_to_updates_with(d, log, &fake).await;
        }
    }
    move_ps3_hdd_to_updates(d, log).await
}

async fn configure_rpcs3(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let games = join(d, &["roms", "ps3"]);
    // The PS3 HDD where PlayOut kept it before 0.1.120 (roms\PS3 HDD) moves to Updates and DLC\PS3 first. This is
    // the only place it moves: here RPCS3 is not running (configure waits for that) and vfs.yml is repointed right
    // after. What could not be moved yet stays in the old folder and this configure fails at the end (after
    // pointing RPCS3 at the new place), so it runs again at the next start and moves the rest. When the new place's
    // drive has no room for it, nothing moves and RPCS3 keeps the old folder until there is.
    let moved = match move_ps3_hdd(d, &ctx.log).await {
        Ok(moved) => moved,
        Err(err) => Ps3HddMove {
            outcome: Ps3HddMoveOutcome::Failed,
            message: Some(err.to_string()),
        },
    };
    // Nothing moved (no room, or the move failed before it began, with the old dev_hdd0 still there): RPCS3 keeps
    // it.
    let old_hdd0 = PathBuf::from(old_ps3_hdd_dir(d)).join("dev_hdd0");
    let in_old = moved.outcome == Ps3HddMoveOutcome::NoSpace
        || (moved.outcome == Ps3HddMoveOutcome::Failed && exists(&old_hdd0).await);
    let hdd0 = if in_old {
        old_hdd0
    } else {
        PathBuf::from(ps3_dev0_dir(d))
    };
    let user = join(&hdd0, &["home", "00000001"]);
    let attempt: anyhow::Result<()> = async {
        ensure_ps3_hdd(d).await?;
        mkdirs(&[&games, &user]).await?;
        // A dev_hdd0 at RPCS3's default place (a preconfigured folder from Google Drive may bring one), or at
        // PlayOut's earlier one (storage\rpcs3\dev_hdd0), moves into the PS3 HDD before vfs.yml stops pointing at
        // it, so none of its data is lost.
        merge_folder_into(
            &join(d, &["storage", "rpcs3", "dev_hdd0"]),
            &hdd0,
            &ctx.log,
            "RPCS3",
        )
        .await?;
        merge_folder_into(&e.join("dev_hdd0"), &hdd0, &ctx.log, "RPCS3").await?;
        Ok(())
    }
    .await;
    // `finally`: whatever failed above, RPCS3 is pointed at the PS3 HDD that now holds its files.
    let pointed: anyhow::Result<()> = async {
        set_yaml_top_level(
            &join(e, &["config", "vfs.yml"]),
            &ini_values(&[
                ("/dev_hdd0/", format!("{}/", fwd(&hdd0))),
                ("/games/", format!("{}/", fwd(&games))),
            ]),
        )
        .await?;
        if !in_old {
            mark_ps3_hdd_in_use(d).await?;
        }
        Ok(())
    }
    .await;
    // As in JS, a failure of the `finally` block replaces the one it was reached with.
    pointed?;
    attempt?;
    links(
        ctx,
        &[
            (user.join("savedata"), join(d, &["saves", "rpcs3", "saves"])),
            (user.join("trophy"), join(d, &["saves", "rpcs3", "trophy"])),
            (e.join("savestates"), join(d, &["saves", "rpcs3", "states"])),
        ],
    )
    .await?;
    // Not finished: configure is not recorded as done, so it runs again at the next start (when RPCS3 is closed).
    if matches!(
        moved.outcome,
        Ps3HddMoveOutcome::Partial | Ps3HddMoveOutcome::NoSpace | Ps3HddMoveOutcome::Failed
    ) {
        return Err(anyhow!(t_main(
            "mainEmulatorSetup.hdd.notMoved",
            Some(&translate_vars! { "error" => moved.message.clone().unwrap_or_default() }),
        )));
    }
    Ok(())
}

async fn configure_dolphin(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let gc = join(d, &["roms", "gc"]);
    let wii = join(d, &["roms", "wii"]);
    mkdirs(&[&gc, &wii]).await?;
    links(
        ctx,
        &[
            (
                join(e, &["User", "GC"]),
                join(d, &["saves", "dolphin", "GC"]),
            ),
            (
                join(e, &["User", "Wii"]),
                join(d, &["saves", "dolphin", "Wii"]),
            ),
            (
                join(e, &["User", "StateSaves"]),
                join(d, &["saves", "dolphin", "states"]),
            ),
            (
                join(e, &["User", "Load", "Textures"]),
                join(d, &["texturepacks", "dolphin"]),
            ),
        ],
    )
    .await?;
    touch(&e.join("portable.txt")).await?;
    set_ini_values(
        &join(e, &["User", "Config", "Dolphin.ini"]),
        "General",
        &ini_values(&[
            ("ISOPaths", "2".to_string()),
            ("ISOPath0", s(&gc)),
            ("ISOPath1", s(&wii)),
            ("RecursiveISOPaths", "True".to_string()),
        ]),
        spaced(),
    )
    .await?;
    Ok(())
}

async fn configure_ppsspp(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let psp = join(d, &["roms", "psp"]);
    let psp_dir = join(e, &["memstick", "PSP"]);
    mkdirs(&[&psp]).await?;
    set_ini_values(
        &join(&psp_dir, &["SYSTEM", "ppsspp.ini"]),
        "General",
        &ini_values(&[("CurrentDirectory", fwd(&psp))]),
        spaced(),
    )
    .await?;
    links(
        ctx,
        &[
            (
                psp_dir.join("SAVEDATA"),
                join(d, &["saves", "ppsspp", "saves"]),
            ),
            (
                psp_dir.join("PPSSPP_STATE"),
                join(d, &["saves", "ppsspp", "states"]),
            ),
            (
                psp_dir.join("TEXTURES"),
                join(d, &["texturepacks", "ppsspp"]),
            ),
        ],
    )
    .await?;
    Ok(())
}

async fn configure_flycast(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let bios = d.join("bios");
    let saves = join(d, &["saves", "flycast", "saves"]);
    let states = join(d, &["saves", "flycast", "states"]);
    let textures = join(d, &["texturepacks", "flycast"]);
    mkdirs(&[&bios, &bios.join("dc"), &saves, &states, &textures]).await?;
    set_ini_values(
        &e.join("emu.cfg"),
        "config",
        &ini_values(&[
            (
                "Dreamcast.BiosPath",
                format!("{};{}", s(&bios), s(&bios.join("dc"))),
            ),
            ("Dreamcast.VMUPath", s(&saves)),
            ("Dreamcast.SavePath", s(&saves)),
            ("Dreamcast.SavestatePath", s(&states)),
            ("Dreamcast.TexturePath", s(&textures)),
        ]),
        spaced(),
    )
    .await?;
    Ok(())
}

async fn configure_azahar(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let user = e.join("user");
    mkdirs(&[&user]).await?;
    links(
        ctx,
        &[
            (user.join("sysdata"), join(d, &["bios", "azahar", "keys"])),
            (user.join("sdmc"), join(d, &["saves", "azahar", "saves"])),
            (user.join("states"), join(d, &["saves", "azahar", "states"])),
            (user.join("load"), join(d, &["texturepacks", "azahar"])),
        ],
    )
    .await?;
    Ok(())
}

async fn configure_melonds(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let saves = join(d, &["saves", "melonds", "saves"]);
    let states = join(d, &["saves", "melonds", "states"]);
    let cheats = join(d, &["storage", "melonDS", "cheats"]);
    let bios = d.join("bios");
    mkdirs(&[&saves, &states, &cheats, &bios]).await?;
    let toml = e.join("melonDS.toml");
    let b = |name: &str| -> String { fwd(&bios.join(name)) };
    set_toml_values(
        &toml,
        Some("Instance0"),
        &ini_values(&[
            ("SaveFilePath", fwd(&saves)),
            ("SavestatePath", fwd(&states)),
            ("CheatFilePath", fwd(&cheats)),
        ]),
    )
    .await?;
    set_toml_values(
        &toml,
        Some("DS"),
        &ini_values(&[
            ("BIOS9Path", b("bios9.bin")),
            ("BIOS7Path", b("bios7.bin")),
            ("FirmwarePath", b("firmware.bin")),
        ]),
    )
    .await?;
    set_toml_values(
        &toml,
        Some("DSi"),
        &ini_values(&[
            ("BIOS9Path", b("dsi_bios9.bin")),
            ("BIOS7Path", b("dsi_bios7.bin")),
            ("FirmwarePath", b("dsi_firmware.bin")),
            ("NANDPath", b("dsi_nand.bin")),
        ]),
    )
    .await?;
    Ok(())
}

async fn configure_mgba(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let dirs = [
        ("savegamePath", join(d, &["saves", "mgba", "saves"])),
        ("savestatePath", join(d, &["saves", "mgba", "states"])),
        ("cheatsPath", join(d, &["storage", "mgba", "cheats"])),
        ("patchPath", join(d, &["storage", "mgba", "patches"])),
    ];
    for (_, dir) in &dirs {
        tokio::fs::create_dir_all(dir).await?;
    }
    touch(&e.join("portable.ini")).await?;
    let values: IndexMap<String, String> = dirs
        .iter()
        .map(|(key, dir)| (key.to_string(), s(dir)))
        .collect();
    set_ini_values(&e.join("config.ini"), "ports.qt", &values, tight()).await?;
    Ok(())
}

async fn configure_ryujinx(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let portable = e.join("portable");
    // A real folder: the BIOS sync copies prod.keys / title.keys into it.
    mkdirs(&[&portable.join("system")]).await?;
    links(
        ctx,
        &[
            (
                join(&portable, &["bis", "user", "save"]),
                join(d, &["saves", "ryujinx", "saves"]),
            ),
            (
                join(&portable, &["bis", "system", "save"]),
                join(d, &["saves", "ryujinx", "system_saves"]),
            ),
            (
                join(&portable, &["bis", "user", "saveMeta"]),
                join(d, &["saves", "ryujinx", "saveMeta"]),
            ),
            (portable.join("mods"), join(d, &["texturepacks", "ryujinx"])),
        ],
    )
    .await?;
    Ok(())
}

async fn configure_m2emulator(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let roms = join(d, &["roms", "model2"]);
    // The emulator always scans its relative roms folder, so the junction finds the games whatever the path's
    // characters; Dir1 is only a second route.
    links(
        ctx,
        &[
            (e.join("roms"), roms.clone()),
            (e.join("NVDATA"), join(d, &["saves", "model2", "saves"])),
            (e.join("STATES"), join(d, &["saves", "model2", "states"])),
        ],
    )
    .await?;
    // EMULATOR.EXE (2014, 32-bit ANSI) reads EMULATOR.INI in the ANSI code page: a UTF-8 non-ASCII path ('José')
    // would be garbled, so Dir1 is only written for a pure ASCII path. Every other line of the shipped file (a
    // commented ';Dir1=' example included) is kept, byte for byte ('latin1': the file is ANSI, not UTF-8).
    if is_pure_ascii(&s(&roms)) {
        set_ini_values(
            &e.join("EMULATOR.INI"),
            "RomDirs",
            &ini_values(&[("Dir1", s(&roms))]),
            tight_latin1(),
        )
        .await?;
    } else {
        ctx.log.info(format!(
            "Model 2: {} is not pure ASCII; leaving [RomDirs] Dir1 as it is (the roms junction finds the games)",
            s(&roms)
        ));
    }
    Ok(())
}

async fn configure_scummvm(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let saves = join(d, &["saves", "scummvm", "saves"]);
    let bios = d.join("bios");
    mkdirs(&[&saves, &bios]).await?;
    set_ini_values(
        &e.join("scummvm.ini"),
        "scummvm",
        &ini_values(&[("savepath", s(&saves)), ("extrapath", s(&bios))]),
        tight(),
    )
    .await?;
    Ok(())
}

async fn configure_mame(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let ini = e.join("mame.ini");
    if !exists(&ini).await {
        let created = (ctx.run)(
            &s(&e.join("mame.exe")),
            &["-createconfig".to_string()],
            Some(RunnerOptions {
                cwd: Some(e.to_path_buf()),
                timeout_ms: Some(60_000),
            }),
        )
        .await;
        match created {
            Ok(r) => {
                if r.code != Some(0) {
                    ctx.log.warn(format!(
                        "mame -createconfig exited with {}; writing a new mame.ini",
                        match r.code {
                            // Unsigned, as Node reads a Windows exit code.
                            Some(code) => (code as u32).to_string(),
                            None => "null".to_string(),
                        }
                    ));
                }
            }
            Err(err) => ctx
                .log
                .warn_with("mame -createconfig failed; writing a new mame.ini", err),
        }
    }
    let p = |parts: &[&str]| -> PathBuf { join(d, parts) };
    mkdirs(&[
        &p(&["roms", "arcade"]),
        &p(&["roms", "mame"]),
        &p(&["bios", "mame"]),
        &p(&["storage", "mame", "samples"]),
        &p(&["storage", "mame", "artwork"]),
        &p(&["storage", "mame", "ctrlr"]),
        &p(&["storage", "mame", "cheat"]),
        &p(&["storage", "mame", "ini"]),
        &p(&["saves", "mame", "saves"]),
        &p(&["saves", "mame", "states"]),
    ])
    .await?;
    set_mame_ini(
        &ini,
        &ini_values(&[
            (
                "rompath",
                [
                    s(&p(&["roms", "arcade"])),
                    s(&p(&["roms", "mame"])),
                    s(&p(&["bios"])),
                    s(&p(&["bios", "mame"])),
                    "roms".to_string(),
                ]
                .join(";"),
            ),
            (
                "samplepath",
                format!("{};samples", s(&p(&["storage", "mame", "samples"]))),
            ),
            (
                "artpath",
                format!("{};artwork", s(&p(&["storage", "mame", "artwork"]))),
            ),
            (
                "ctrlrpath",
                format!("{};ctrlr", s(&p(&["storage", "mame", "ctrlr"]))),
            ),
            (
                "cheatpath",
                format!("{};cheat", s(&p(&["storage", "mame", "cheat"]))),
            ),
            (
                "inipath",
                format!(".;{};ini;ini\\presets", s(&p(&["storage", "mame", "ini"]))),
            ),
            ("nvram_directory", s(&p(&["saves", "mame", "saves"]))),
            ("state_directory", s(&p(&["saves", "mame", "states"]))),
        ]),
    )
    .await?;
    // 125 MB of debug symbols nobody needs.
    rm(
        e.join("mame.sym"),
        RmOptions {
            force: true,
            ..RmOptions::default()
        },
    )
    .await?;
    Ok(())
}

async fn configure_retroarch(ctx: &ConfigureContext) -> anyhow::Result<()> {
    let (e, d) = (ctx.emu_dir.as_path(), ctx.data_dir.as_path());
    let dirs = [
        ("system_directory", d.join("bios")),
        (
            "savefile_directory",
            join(d, &["saves", "retroarch", "saves"]),
        ),
        (
            "savestate_directory",
            join(d, &["saves", "retroarch", "states"]),
        ),
        ("rgui_browser_directory", d.join("roms")),
    ];
    for (_, dir) in &dirs {
        tokio::fs::create_dir_all(dir).await?;
    }
    let values: IndexMap<String, String> = dirs
        .iter()
        .map(|(key, dir)| (key.to_string(), s(dir)))
        .collect();
    set_retro_arch_cfg(&e.join("retroarch.cfg"), &values).await?;
    Ok(())
}

/// RPCS3's vfs.yml folder keys that default to a folder next to rpcs3.exe (dev_hdd0 and games are set by
/// configure).
const RPCS3_LOCAL_VFS_KEYS: [&str; 5] = [
    "/dev_flash/",
    "/dev_flash2/",
    "/dev_flash3/",
    "/dev_bdvd/",
    "/dev_hdd1/",
];

/// `/^Q.*Q$/` for a quote character Q: at least two characters, quoted at both ends, on one line.
fn is_quoted(value: &str, quote: char) -> bool {
    value.len() >= 2
        && value.starts_with(quote)
        && value.ends_with(quote)
        && !value.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
}

/// `/^(?:[a-z]:[\\/]|[\\/]{2})/i`: a drive path or a UNC path.
fn is_absolute_windows_path(value: &str) -> bool {
    let b = value.as_bytes();
    let sep = |c: u8| c == b'\\' || c == b'/';
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && sep(b[2]))
        || (b.len() >= 2 && sep(b[0]) && sep(b[1]))
}

/// For an RPCS3 folder copied from another PC (the preconfigured Google Drive copy): a vfs.yml folder key holding an
/// absolute path that does not exist here (the other PC's) is set back to RPCS3's default, $(EmulatorDir)<name>/,
/// so the firmware in dev_flash is found. Paths that exist, relative values and every other line are kept. No
/// vfs.yml: nothing to do.
pub async fn localize_rpcs3_vfs(emu_dir: impl AsRef<Path>, log: &Logger) -> anyhow::Result<()> {
    let file = join(emu_dir.as_ref(), &["config", "vfs.yml"]);
    let Ok(bytes) = tokio::fs::read(&file).await else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let mut values: IndexMap<String, String> = IndexMap::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(key) = RPCS3_LOCAL_VFS_KEYS.iter().find(|k| {
            line.strip_prefix(**k)
                .is_some_and(|rest| rest.starts_with(':'))
        }) else {
            continue;
        };
        let mut value = js_trim(&line[key.len() + 1..]).to_string();
        if is_quoted(&value, '\'') {
            value = value[1..value.len() - 1].replace("''", "'");
        } else if is_quoted(&value, '"') {
            value = value[1..value.len() - 1].to_string();
        }
        if !is_absolute_windows_path(&value) || exists(Path::new(&value)).await {
            continue;
        }
        values.insert(key.to_string(), format!("$(EmulatorDir){}", &key[1..]));
        log.info(format!(
            "RPCS3: {key} pointed at {value}, which is not on this PC; using the default"
        ));
    }
    if !values.is_empty() {
        set_yaml_top_level(&file, &values).await?;
    }
    Ok(())
}

/// The ids configure_emulator knows (every catalog emulator).
pub const CONFIGURABLE_IDS: &[&str] = &[
    "DUCKSTATION",
    "PCSX2",
    "RPCS3",
    "DOLPHIN",
    "PPSSPP",
    "FLYCAST",
    "AZAHAR",
    "MELONDS",
    "MGBA",
    "RYUJINX",
    "M2EMULATOR",
    "SCUMMVM",
    "MAME",
    "RETROARCH",
];

/// Points the emulator `id` (a catalog id) installed in `ctx.emu_dir` at the data Emulation folder `ctx.data_dir`:
/// portable marker, folder keys and junctions as listed in docs/emulator-setup.md. Idempotent; fails for an unknown
/// id or when a junction cannot be made (e.g. a file is in the way).
pub async fn configure_emulator(id: &str, ctx: &ConfigureContext) -> anyhow::Result<()> {
    if !CONFIGURABLE_IDS.contains(&id) {
        return Err(anyhow!("No configuration for emulator {id}"));
    }
    tokio::fs::create_dir_all(&ctx.data_dir).await?;
    let data_dir = s(&ctx.data_dir);
    // Node's `join` normalized every path built from these two (separators, dots); the configs hold them as text.
    let ctx = &ConfigureContext {
        emu_dir: lexical_normalize(&ctx.emu_dir),
        data_dir: lexical_normalize(&ctx.data_dir),
        ..ctx.clone()
    };
    match id {
        "DUCKSTATION" => configure_duckstation(ctx).await?,
        "PCSX2" => configure_pcsx2(ctx).await?,
        "RPCS3" => configure_rpcs3(ctx).await?,
        "DOLPHIN" => configure_dolphin(ctx).await?,
        "PPSSPP" => configure_ppsspp(ctx).await?,
        "FLYCAST" => configure_flycast(ctx).await?,
        "AZAHAR" => configure_azahar(ctx).await?,
        "MELONDS" => configure_melonds(ctx).await?,
        "MGBA" => configure_mgba(ctx).await?,
        "RYUJINX" => configure_ryujinx(ctx).await?,
        "M2EMULATOR" => configure_m2emulator(ctx).await?,
        "SCUMMVM" => configure_scummvm(ctx).await?,
        "MAME" => configure_mame(ctx).await?,
        "RETROARCH" => configure_retroarch(ctx).await?,
        _ => return Err(anyhow!("No configuration for emulator {id}")),
    }
    ctx.log.info(format!("Configured {id} for {data_dir}"));
    Ok(())
}

/// Model 2 Emulator is given a romset name only (`EMULATOR.EXE daytona`) and looks for `<name>.zip` in its roms
/// folder and the [RomDirs] folders, never below them. A game in a sub-folder
/// (`roms\model2\Favorites 1\daytona.zip`) is found through Dir2, which PlayOut points at the game's folder before
/// each launch (Dir1 stays the model2 root). Same ANSI rule as the configure step: a non-ASCII folder cannot be
/// written, so the game must sit at the top level.
pub async fn add_model2_rom_dir(
    emu_dir: impl AsRef<Path>,
    game_dir: impl AsRef<Path>,
    log: &Logger,
) -> anyhow::Result<()> {
    let game_dir = s(game_dir.as_ref());
    if !is_pure_ascii(&game_dir) {
        log.warn(format!(
            "Model 2: {game_dir} is not pure ASCII; the emulator only finds games directly in roms\\model2"
        ));
        return Ok(());
    }
    // Merged into the shipped file only, never created: a stub would replace the emulator's whole configuration.
    let ini = emu_dir.as_ref().join("EMULATOR.INI");
    if !exists(&ini).await {
        log.info(format!(
            "Model 2: {} is missing; not adding the game's folder",
            s(&ini)
        ));
        return Ok(());
    }
    set_ini_values(
        &ini,
        "RomDirs",
        &ini_values(&[("Dir2", game_dir)]),
        tight_latin1(),
    )
    .await?;
    Ok(())
}
