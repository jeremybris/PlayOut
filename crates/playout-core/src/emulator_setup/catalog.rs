use std::sync::LazyLock;

use regex::Regex;

use super::types::{EmulatorSpec, EmulatorSpecUpdate, RuntimeId, SourceSpec};

/// A catalog pattern (written here, so it always compiles). The JS patterns' `\d` and `\w` are spelled out as their
/// ASCII sets, which is what they mean in JS.
fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("catalog pattern")
}

fn spec(id: &str, name: &str, folder: &str, exe: &str, source: SourceSpec) -> EmulatorSpec {
    EmulatorSpec {
        id: id.to_string(),
        name: name.to_string(),
        folder: folder.to_string(),
        exe: exe.to_string(),
        source,
        runtimes: None,
        update: None,
        keep: None,
    }
}

fn update(channel: &str, source: SourceSpec) -> Option<EmulatorSpecUpdate> {
    Some(EmulatorSpecUpdate {
        source,
        channel: channel.to_string(),
        runtimes: None,
    })
}

fn github(repo: &str, asset: &str) -> SourceSpec {
    SourceSpec::Github {
        repo: repo.to_string(),
        asset: re(asset),
    }
}

/// The emulators PlayOut downloads, unpacks and sets up on first-time setup, in the order they are set up (small
/// and popular first, the large RetroArch last). Ids are the find-rules ids, so the launcher finds them.
///
/// Sources were checked on 2026-11-11 (see docs/emulator-setup.md): stable releases, official hosts.
pub static EMULATOR_CATALOG: LazyLock<Vec<EmulatorSpec>> = LazyLock::new(|| {
    vec![
        EmulatorSpec {
            // A rolling release under the fixed tag "latest" (the project's official channel).
            runtimes: Some(vec![RuntimeId::Vcredist]),
            // Its updater's "Preview Releases" channel: a rolling pre-release under the fixed tag "preview".
            update: update(
                "preview",
                SourceSpec::GithubTag {
                    repo: "stenzek/duckstation".to_string(),
                    tag: "preview".to_string(),
                    asset: re(r"(?i)^duckstation-windows-x64-release\.zip$"),
                },
            ),
            ..spec(
                "DUCKSTATION",
                "DuckStation",
                "DuckStation",
                "duckstation-qt-x64-ReleaseLTCG.exe",
                github(
                    "stenzek/duckstation",
                    r"(?i)^duckstation-windows-x64-release\.zip$",
                ),
            )
        },
        EmulatorSpec {
            runtimes: Some(vec![RuntimeId::Vcredist]),
            // The nightlies (a GitHub pre-release per commit), the builds its own updater offers on the nightly
            // channel.
            update: update(
                "nightly",
                SourceSpec::GithubNewest {
                    repo: "PCSX2/pcsx2".to_string(),
                    asset: vec![re(r"(?i)^pcsx2-v[0-9.]+-windows-x64-Qt\.7z$")],
                },
            ),
            ..spec(
                "PCSX2",
                "PCSX2",
                "PCSX2",
                "pcsx2-qt.exe",
                github("PCSX2/pcsx2", r"(?i)^pcsx2-v[0-9.]+-windows-x64-Qt\.7z$"),
            )
        },
        EmulatorSpec {
            runtimes: Some(vec![RuntimeId::Vcredist]),
            // RPCS3's update server (what Help > Check for updates reads): only the program files. The Drive
            // copy's settings, firmware and patches are not in the build, so they stay.
            update: update("nightly", SourceSpec::Rpcs3),
            ..spec(
                "RPCS3",
                "RPCS3",
                "RPCS3",
                "rpcs3.exe",
                // The user's own preconfigured RPCS3 (settings, firmware, patches), an unpacked folder in their
                // public Google Drive, instead of the official GitHub build (docs/emulator-setup.md, "RPCS3 from
                // Google Drive"). Its log folder (the other PC's logs) is left out.
                SourceSpec::DriveFolder {
                    folder_id: "1rabB9ZidwwYTCTwYqNyJ1aMEhumTAUyG".to_string(),
                    skip: Some(vec!["log".to_string()]),
                },
            )
        },
        EmulatorSpec {
            runtimes: Some(vec![RuntimeId::Vcredist]),
            update: update("dev", SourceSpec::DolphinDev),
            ..spec(
                "DOLPHIN",
                "Dolphin",
                "Dolphin",
                "Dolphin.exe",
                SourceSpec::Dolphin,
            )
        },
        EmulatorSpec {
            update: update("dev", SourceSpec::PpssppDev),
            ..spec(
                "PPSSPP",
                "PPSSPP",
                "PPSSPP",
                "PPSSPPWindows64.exe",
                github(
                    "hrydgard/ppsspp",
                    r"(?i)^PPSSPP-v[0-9.]+-Windows-x64\.zip$",
                ),
            )
        },
        EmulatorSpec {
            update: update("dev", SourceSpec::FlycastDev),
            ..spec(
                "FLYCAST",
                "Flycast",
                "Flycast",
                "flycast.exe",
                github(
                    "flyinghead/flycast",
                    r"(?i)^flycast-win64-[A-Za-z0-9_.-]+\.zip$",
                ),
            )
        },
        EmulatorSpec {
            // Its newest pre-release (release candidates; it publishes no nightlies). From 2127 the Windows zip is
            // the MSVC build only (no MSYS2 one), which needs the Visual C++ runtime.
            update: Some(EmulatorSpecUpdate {
                channel: "pre-release".to_string(),
                source: SourceSpec::GithubNewest {
                    repo: "azahar-emu/azahar".to_string(),
                    asset: vec![
                        re(r"(?i)^azahar-windows-msvc-[A-Za-z0-9_.-]+\.zip$"),
                        re(r"(?i)^azahar-windows-msys2-[A-Za-z0-9_.-]+\.zip$"),
                    ],
                },
                runtimes: Some(vec![RuntimeId::Vcredist]),
            }),
            ..spec(
                "AZAHAR",
                "Azahar",
                "Azahar",
                "azahar.exe",
                // The MSYS2 build carries its own runtime DLLs (Azahar's README recommends it).
                github(
                    "azahar-emu/azahar",
                    r"(?i)^azahar-windows-msys2-[^-]+\.zip$",
                ),
            )
        },
        EmulatorSpec {
            update: update("nightly", SourceSpec::MelondsNightly),
            ..spec(
                "MELONDS",
                "melonDS",
                "melonDS",
                "melonDS.exe",
                github(
                    "melonDS-emu/melonDS",
                    r"(?i)^melonDS-[A-Za-z0-9_.]+-windows-x86_64\.zip$",
                ),
            )
        },
        EmulatorSpec {
            // Its own updater's manifest, dev channel.
            update: update("dev", SourceSpec::MgbaDev),
            ..spec(
                "MGBA",
                "mGBA",
                "mGBA",
                "mGBA.exe",
                github("mgba-emu/mgba", r"(?i)^mGBA-[0-9.]+-win64\.7z$"),
            )
        },
        EmulatorSpec {
            // Its own updater's server, canary channel.
            update: update("canary", SourceSpec::RyujinxCanary),
            ..spec(
                "RYUJINX",
                "Ryujinx",
                "Ryujinx",
                "Ryujinx.exe",
                SourceSpec::Forgejo {
                    api: "https://git.ryujinx.app/api/v1/repos/projects/Ryubing/releases/latest"
                        .to_string(),
                    asset: re(r"(?i)^ryujinx-[0-9.]+-win_x64\.zip$"),
                },
            )
        },
        EmulatorSpec {
            // No update channel (Update all emulators skips it): frozen at 1.1a since 2014.
            runtimes: Some(vec![RuntimeId::Directx9]),
            ..spec(
                "M2EMULATOR",
                "Model 2 Emulator",
                "Model2",
                "EMULATOR.EXE",
                SourceSpec::Fixed {
                    url: "https://raw.githubusercontent.com/PhoenixInteractiveNL/edc-repo0004/master/m2emulator/1.1a.7z"
                        .to_string(),
                    version: "1.1a".to_string(),
                    // 529,235 bytes, fetched 2026-11-11.
                    sha256: "338c579a2ce9a9661cc6036999a76b19241140dadce42599a8c9e5fbe990fac3"
                        .to_string(),
                    file_name: "m2emulator-1.1a.7z".to_string(),
                },
            )
        },
        EmulatorSpec {
            update: update("daily", SourceSpec::ScummvmDaily),
            ..spec(
                "SCUMMVM",
                "ScummVM",
                "ScummVM",
                "scummvm.exe",
                SourceSpec::Scummvm,
            )
        },
        EmulatorSpec {
            // MAME publishes no nightlies: its newest release.
            update: update(
                "stable",
                github("mamedev/mame", r"(?i)^mame[0-9]+b_(?:x64|64bit)\.exe$"),
            ),
            ..spec(
                "MAME",
                "MAME",
                "MAME",
                "mame.exe",
                github("mamedev/mame", r"(?i)^mame[0-9]+b_(?:x64|64bit)\.exe$"),
            )
        },
        EmulatorSpec {
            update: update("nightly", SourceSpec::RetroarchNightly),
            keep: Some(vec!["retroarch.cfg".to_string()]),
            ..spec(
                "RETROARCH",
                "RetroArch",
                "RetroArch",
                "retroarch.exe",
                SourceSpec::Retroarch,
            )
        },
    ]
});

pub fn spec_of(id: &str) -> Option<&'static EmulatorSpec> {
    EMULATOR_CATALOG.iter().find(|s| s.id == id)
}
