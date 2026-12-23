//! The mock's fixed data: the small catalog, its releases and readmes, and the pretend PC's folders.

use std::sync::LazyLock;

use playout_shared::recomp::{
    GameFileAccepts, GameFileHash, GameFileHashAlgo, GameFileHow, GameFileNeed, GameFileNeedKind,
    RecompCloudState, RecompCompleteness, RecompEntry, RecompEntryRl, RecompHost, RecompRelease,
    RecompReleaseAsset, RecompRepoConsole, RecompSource, RecompTag, RecompTagKind, RecompTitle,
};
use regex::{NoExpand, Regex};

use super::super::art::steam_art;
use super::super::data::days_ago;
use super::{DOOM64EX, DOOM64EX_PLUS, SONIC1_DECOMP, SONIC2_DECOMP, XERENGE};

const APPDATA: &str = "C:\\Users\\Player\\AppData\\Roaming";
const LOCALAPPDATA: &str = "C:\\Users\\Player\\AppData\\Local";
pub(super) const DOCUMENTS: &str = "C:\\Users\\Player\\Documents";

pub(super) const MB: u64 = 1024 * 1024;

/// The consoles the mock's Add offers (core: consoles.rs RECOMP_CONSOLE_IDS): id and name.
pub(super) const MOCK_ADD_CONSOLES: [(&str, &str); 8] = [
    ("n64", "Nintendo 64"),
    ("psx", "PlayStation"),
    ("ps2", "PlayStation 2"),
    ("gc", "GameCube"),
    ("xbox360", "Xbox 360"),
    ("genesis", "Genesis / Mega Drive"),
    ("pc", "PC"),
    ("other", "Other"),
];

pub(super) fn mock_add_consoles() -> Vec<RecompRepoConsole> {
    MOCK_ADD_CONSOLES
        .iter()
        .map(|(id, name)| RecompRepoConsole {
            id: id.to_string(),
            name: name.to_string(),
        })
        .collect()
}

pub(super) fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn doom64_rom() -> GameFileNeed {
    GameFileNeed {
        id: "game".into(),
        label: "Doom 64 ROM".into(),
        description: "Your Doom 64 cartridge dump (the North American release). The first start builds DOOM64.WAD \
                      from it."
            .into(),
        kind: GameFileNeedKind::Game,
        how: GameFileHow::Flag,
        accepts: GameFileAccepts::File,
        formats: strings(&[".z64", ".n64", ".v64"]),
        folder: None,
        file_name: None,
        into_folder: None,
        flag: Some("-rom".into()),
        env: None,
        optional: false,
        hashes: vec![GameFileHash {
            algo: GameFileHashAlgo::Sha1,
            value: "c4a8f7a4d3c0b6e1f5e33a0b0b0c4f6f2a1d9e83".into(),
        }],
        region: Some("USA".into()),
        serial: None,
    }
}

fn sonic2_data() -> GameFileNeed {
    GameFileNeed {
        id: "game".into(),
        label: "Data.rsdk".into(),
        description: "The Data.rsdk file from your copy of Sonic the Hedgehog 2 (2013 mobile remaster). The Genesis \
                      ROM will not work."
            .into(),
        kind: GameFileNeedKind::Game,
        how: GameFileHow::Folder,
        accepts: GameFileAccepts::File,
        formats: strings(&[".rsdk"]),
        folder: Some(".".into()),
        file_name: Some("Data.rsdk".into()),
        into_folder: None,
        flag: None,
        env: None,
        optional: false,
        hashes: vec![GameFileHash {
            algo: GameFileHashAlgo::Md5,
            value: "8e3c2b0d8a2f7c95a6a2f9d1b4e0c7a1".into(),
        }],
        region: None,
        serial: None,
    }
}

static HOST_PREFIX: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z]+:"));
static GAME_SUFFIX: LazyLock<Regex> = LazyLock::new(|| re(r"#.*$"));

/// A catalog entry with the mock's defaults; the caller lays its own fields over it (`..entry(id, name, game)`).
pub(super) fn entry(id: &str, name: &str, game: &str) -> RecompEntry {
    let without_host = HOST_PREFIX.replace(id, "");
    let repo = GAME_SUFFIX.replace(&without_host, "").into_owned();
    RecompEntry {
        id: id.into(),
        name: name.into(),
        game: game.into(),
        system_id: "n64".into(),
        console: "Nintendo 64".into(),
        other_names: None,
        host: RecompHost::Github,
        repo_url: format!("https://github.com/{repo}"),
        author: repo.split('/').next().unwrap_or_default().to_string(),
        repo,
        blurb: String::new(),
        description: String::new(),
        features: Vec::new(),
        tags: Vec::new(),
        latest_tag: None,
        released: None,
        added_at: None,
        updated_at: None,
        download_bytes: None,
        stars: None,
        downloads: None,
        license: None,
        completeness: Some(RecompCompleteness::Playable),
        recommended: false,
        asset_pattern: None,
        exe: None,
        installer: false,
        scanned_sha256: None,
        scanned_asset: None,
        needs: Vec::new(),
        setup_notes: Vec::new(),
        save_paths: Vec::new(),
        icon_url: None,
        cover_url: None,
        hero_url: None,
        archived: false,
        sources: vec![RecompSource::DecompBuddy],
        rl: None,
    }
}

fn tags(items: &[(&str, RecompTagKind)]) -> Vec<RecompTag> {
    items
        .iter()
        .map(|(label, kind)| RecompTag {
            label: label.to_string(),
            kind: *kind,
        })
        .collect()
}

pub(super) fn catalog_entries() -> Vec<RecompEntry> {
    use RecompTagKind::{Feature, Setup, Status, Warning};
    let doom_art = steam_art(1148590, None);
    let sonic_art = steam_art(1794960, None);
    vec![
        RecompEntry {
            system_id: "xbox360".into(),
            console: "Xbox 360".into(),
            author: "shipa-2".into(),
            blurb: "Burnout Revenge recompiled for PC from your own disc.".into(),
            description: "A static recompilation of the Xbox 360 release. Its installer builds the game from your \
                          own retail disc image and installs it where you choose."
                .into(),
            tags: tags(&[("Playable", Status), ("Needs your game files", Setup)]),
            latest_tag: Some("v0.9.0".into()),
            released: Some(days_ago(20.0)),
            download_bytes: Some(84 * MB),
            stars: Some(960),
            license: Some("MIT".into()),
            installer: true,
            asset_pattern: Some("xerenge-*-windows-setup.exe".into()),
            setup_notes: strings(&[
                "Run the setup: it installs the game from your Burnout Revenge disc image.",
            ]),
            // A ReXGlue recompilation: its achievements show on Burnout Revenge's page (mock get_achievements).
            rl: Some(RecompEntryRl {
                id: "xerenge".into(),
                title_id: Some("4541080F".into()),
                achievements_folder: None,
            }),
            ..entry(XERENGE, "Xerenge", "Burnout Revenge")
        },
        RecompEntry {
            author: "atsb".into(),
            blurb: "Doom 64 as a native PC game: widescreen, high frame rates, mouse look and modern controllers."
                .into(),
            description: "An enhanced continuation of **Doom64EX** that keeps the N64 look (the colored lighting \
                          and the 3-point texture filtering) while adding uncapped frame rates, widescreen, mod \
                          support and the Lost Levels."
                .into(),
            features: strings(&[
                "Widescreen",
                "High frame rate",
                "Mods",
                "Controller support",
                "Lost Levels",
            ]),
            tags: tags(&[
                ("Playable", Status),
                ("Needs your game files", Setup),
                ("Easy setup", Setup),
                ("Widescreen", Feature),
                ("Mods", Feature),
            ]),
            latest_tag: Some("v4.0.0.4".into()),
            released: Some(days_ago(12.0)),
            download_bytes: Some(28 * MB),
            stars: Some(412),
            downloads: Some(58_300),
            license: Some("GPL-2.0".into()),
            recommended: true,
            asset_pattern: Some("DOOM64EX-Plus-*-win64.zip".into()),
            exe: Some("DOOM64EX-Plus.exe".into()),
            scanned_sha256: Some(
                "5f0a3c9e1b7d4a2c8e6f0b1d3a5c7e9f1b3d5f7a9c1e3b5d7f9a1c3e5b7d9f1a".into(),
            ),
            needs: vec![doom64_rom()],
            setup_notes: strings(&[
                "Pick your Doom 64 ROM once: the first start builds DOOM64.WAD from it next to the game.",
                "The Lost Levels are included in the WAD the game builds.",
            ]),
            save_paths: strings(&["%APPDATA%\\doom64ex-plus"]),
            icon_url: doom_art.logo.clone(),
            cover_url: doom_art.cover.clone(),
            hero_url: doom_art.hero.clone(),
            sources: vec![RecompSource::DecompBuddy, RecompSource::Recomplauncher],
            ..entry(DOOM64EX_PLUS, "Doom64EX+", "Doom 64")
        },
        RecompEntry {
            author: "svkaiser".into(),
            blurb: "The original Doom 64 source port, faithful to the N64 release.".into(),
            description: "A reverse-engineered recreation of Doom 64 for modern systems. Development has slowed; \
                          Doom64EX+ carries it on."
                .into(),
            features: strings(&["Widescreen", "Mouse look"]),
            tags: tags(&[
                ("Playable", Status),
                ("Needs your game files", Setup),
                ("Easy setup", Setup),
                ("Archived", Warning),
            ]),
            latest_tag: Some("2.5.1".into()),
            released: Some(days_ago(1900.0)),
            download_bytes: Some(6 * MB),
            stars: Some(280),
            downloads: Some(41_000),
            license: Some("GPL-2.0".into()),
            asset_pattern: Some("doom64ex-*-win32.zip".into()),
            exe: Some("doom64ex.exe".into()),
            needs: vec![GameFileNeed {
                how: GameFileHow::Folder,
                folder: Some(".".into()),
                file_name: Some("doom64.rom".into()),
                flag: None,
                ..doom64_rom()
            }],
            setup_notes: strings(&[
                "PlayOut copies your ROM next to the game as doom64.rom; it builds its WAD from it.",
            ]),
            save_paths: strings(&["{install}\\saves"]),
            archived: true,
            icon_url: doom_art.logo,
            cover_url: doom_art.cover,
            hero_url: doom_art.hero,
            ..entry(DOOM64EX, "Doom64EX", "Doom 64")
        },
        RecompEntry {
            system_id: "genesis".into(),
            console: "Sega Genesis".into(),
            repo: "Rubberduckycooly/Sonic-1-2-2013-Decompilation".into(),
            repo_url: "https://github.com/Rubberduckycooly/Sonic-1-2-2013-Decompilation".into(),
            author: "Rubberduckycooly".into(),
            blurb: "The 2013 remaster of Sonic 2 decompiled: widescreen, 60 fps and mod loader.".into(),
            description: "A full decompilation of the Retro Engine v4 that runs Christian Whitehead's 2013 \
                          remasters of Sonic 1 and Sonic 2. Needs the data file from your own copy of the mobile \
                          release."
                .into(),
            features: strings(&["Widescreen", "Mod loader", "Controller support"]),
            tags: tags(&[
                ("Playable", Status),
                ("Needs your game files", Setup),
                ("Easy setup", Setup),
                ("Widescreen", Feature),
            ]),
            latest_tag: Some("v1.3.2".into()),
            released: Some(days_ago(240.0)),
            download_bytes: Some(9 * MB),
            stars: Some(1450),
            downloads: Some(212_000),
            license: Some("Custom".into()),
            recommended: true,
            asset_pattern: Some("Sonic1-2-Windows-x64.zip".into()),
            exe: Some("RSDKv4.exe".into()),
            scanned_sha256: Some(
                "0b8e5c3a1f9d7b5e3c1a9f7d5b3e1c9a7f5d3b1e9c7a5f3d1b9e7c5a3f1d9b7e".into(),
            ),
            needs: vec![sonic2_data()],
            setup_notes: strings(&[
                "Copy Data.rsdk out of your Sonic 2 (2013) app and pick it here; PlayOut puts it next to the game.",
            ]),
            save_paths: strings(&["{install}\\SData.bin"]),
            icon_url: sonic_art.logo,
            cover_url: sonic_art.cover,
            hero_url: sonic_art.hero,
            sources: vec![RecompSource::DecompBuddy, RecompSource::Recomplauncher],
            ..entry(
                SONIC2_DECOMP,
                "Sonic 2 (RSDKv4 Decompilation)",
                "Sonic the Hedgehog 2",
            )
        },
        RecompEntry {
            system_id: "genesis".into(),
            console: "Sega Genesis".into(),
            repo: "Rubberduckycooly/Sonic-1-2-2013-Decompilation".into(),
            repo_url: "https://github.com/Rubberduckycooly/Sonic-1-2-2013-Decompilation".into(),
            author: "Rubberduckycooly".into(),
            blurb: "The 2013 remaster of Sonic 1 decompiled.".into(),
            latest_tag: Some("v1.3.2".into()),
            released: Some(days_ago(240.0)),
            download_bytes: Some(9 * MB),
            stars: Some(1450),
            downloads: Some(212_000),
            recommended: true,
            exe: Some("RSDKv4.exe".into()),
            needs: vec![GameFileNeed {
                description: "The Data.rsdk file from your copy of Sonic 1 (2013).".into(),
                ..sonic2_data()
            }],
            ..entry(
                SONIC1_DECOMP,
                "Sonic 1 (RSDKv4 Decompilation)",
                "Sonic the Hedgehog",
            )
        },
    ]
}

pub(super) fn catalog_titles() -> Vec<RecompTitle> {
    let title =
        |key: &str, game: &str, system_id: &str, console: &str, entries: &[&str]| RecompTitle {
            key: key.into(),
            game: game.into(),
            system_id: system_id.into(),
            console: console.into(),
            aliases: None,
            entries: strings(entries),
        };
    vec![
        title(
            "xbox360:burnout revenge",
            "Burnout Revenge",
            "xbox360",
            "Xbox 360",
            &[XERENGE],
        ),
        title(
            "n64:doom 64",
            "Doom 64",
            "n64",
            "Nintendo 64",
            &[DOOM64EX_PLUS, DOOM64EX],
        ),
        title(
            "genesis:sonic the hedgehog 2",
            "Sonic the Hedgehog 2",
            "genesis",
            "Sega Genesis",
            &[SONIC2_DECOMP],
        ),
        title(
            "genesis:sonic the hedgehog",
            "Sonic the Hedgehog",
            "genesis",
            "Sega Genesis",
            &[SONIC1_DECOMP],
        ),
    ]
}

pub(super) fn releases_for(e: &RecompEntry) -> Vec<RecompRelease> {
    let make = |tag: &str, days: f64, notes: &str, size: u64, sha256: Option<&str>| RecompRelease {
        tag: tag.into(),
        name: format!("{} {tag}", e.name),
        published_at: Some(days_ago(days)),
        prerelease: false,
        notes: notes.into(),
        url: format!("{}/releases/tag/{tag}", e.repo_url),
        asset: Some(RecompReleaseAsset {
            name: e
                .asset_pattern
                .clone()
                .unwrap_or_else(|| format!("{}-*-win64.zip", e.name))
                .replacen('*', tag.strip_prefix('v').unwrap_or(tag), 1),
            size,
            sha256: sha256.map(str::to_string),
        }),
        newest: None,
        pins: None,
    };
    match e.id.as_str() {
        DOOM64EX_PLUS => vec![
            RecompRelease {
                prerelease: true,
                ..make(
                    "v4.0.0.5-beta",
                    3.0,
                    "## Beta\n- Vulkan renderer (experimental)\n- Do not use for long runs yet.",
                    29 * MB,
                    None,
                )
            },
            make(
                "v4.0.0.4",
                12.0,
                "## Fixes\n- Fixed the sky on MAP28 at ultrawide resolutions.\n- Controller rumble on Xbox pads.\n\n## New\n- Optional N64-style dithering.",
                28 * MB,
                Some("a3c9e1b7d4a2c8e6f0b1d3a5c7e9f1b3d5f7a9c1e3b5d7f9a1c3e5b7d9f1a5f0"),
            ),
            RecompRelease {
                asset: None,
                ..make(
                    "v4.0.0.3a",
                    40.0,
                    "## Hotfix\n- Linux and macOS builds only: fixes a crash on Wayland.",
                    0,
                    None,
                )
            },
            make(
                "v4.0.0.3",
                64.0,
                "- Faster WAD building on first start.\n- Lost Levels selectable from the main menu.",
                27 * MB,
                Some("5f0a3c9e1b7d4a2c8e6f0b1d3a5c7e9f1b3d5f7a9c1e3b5d7f9a1c3e5b7d9f1a"),
            ),
            make(
                "v4.0.0.2",
                130.0,
                "- First release with mod folders.",
                27 * MB,
                None,
            ),
            make("v4.0.0.1", 220.0, "- Initial 4.x release.", 26 * MB, None),
        ],
        XERENGE => vec![make(
            "v0.9.0",
            20.0,
            "- First Windows setup.",
            84 * MB,
            None,
        )],
        DOOM64EX => vec![
            make(
                "2.5.1",
                1900.0,
                "- Last release: crash fixes on Windows 10.",
                6 * MB,
                None,
            ),
            make("2.5", 2100.0, "- SDL2 port.", 6 * MB, None),
        ],
        _ => vec![
            make(
                "v1.3.2",
                240.0,
                "## Fixes\n- Controller hot-plugging.\n- Save slots on Windows.",
                9 * MB,
                Some("0b8e5c3a1f9d7b5e3c1a9f7d5b3e1c9a7f5d3b1e9c7a5f3d1b9e7c5a3f1d9b7e"),
            ),
            make("v1.3.1", 400.0, "- Mod loader fixes.", 9 * MB, None),
        ],
    }
}

pub(super) fn readme_for(e: &RecompEntry) -> String {
    let mut lines = vec![
        format!("# {}", e.name),
        String::new(),
        e.blurb.clone(),
        String::new(),
        "## Features".into(),
    ];
    lines.extend(e.features.iter().map(|feature| format!("- {feature}")));
    lines.extend([String::new(), "## Setup".into()]);
    lines.extend(e.setup_notes.iter().map(|note| format!("1. {note}")));
    lines.extend(strings(&[
        "",
        "## Building",
        "",
        "```",
        "cmake -B build",
        "cmake --build build --config Release",
        "```",
        "",
    ]));
    lines.push(format!(
        "Licensed under {}. See [the project page]({}).",
        e.license.as_deref().unwrap_or("its own terms"),
        e.repo_url
    ));
    lines.join("\n")
}

/// A new install's save-copy state: on, as in the core.
pub(super) fn empty_cloud() -> RecompCloudState {
    RecompCloudState {
        enabled: true,
        synced_hash: None,
        local_hash: None,
        synced_at: None,
        pending: false,
        error: None,
        conflict: None,
        fresh_start: None,
    }
}

pub(super) fn safe_folder(e: &RecompEntry) -> String {
    static NOT_IN_NAMES: LazyLock<Regex> = LazyLock::new(|| re(r#"[<>:"/\\|?*]+"#));
    let name = NOT_IN_NAMES.replace_all(&e.name, " ");
    let id = HOST_PREFIX.replace(&e.id, "").replace(['/', '#'], "-");
    format!("{} ({id})", name.trim())
}

/// Expands the mock's save templates to this pretend PC's folders.
pub(super) fn expand_template(template: &str, install: &str) -> String {
    static IN_APPDATA: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)%APPDATA%"));
    static IN_LOCALAPPDATA: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)%LOCALAPPDATA%"));
    static IN_DOCUMENTS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)%DOCUMENTS%|\{documents\}"));
    static IN_INSTALL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\{install\}"));
    let text = IN_APPDATA.replace_all(template, NoExpand(APPDATA));
    let text = IN_LOCALAPPDATA.replace_all(&text, NoExpand(LOCALAPPDATA));
    let text = IN_DOCUMENTS.replace_all(&text, NoExpand(DOCUMENTS));
    IN_INSTALL
        .replace_all(&text, NoExpand(install))
        .into_owned()
}
