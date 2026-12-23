//! The ban-risk signals of a game, shown before an upgrade is turned on (docs/research/upgrades/gpu-anticheat.md,
//! part B): its multiplayer tags (RISK_TAGS) and the anti-cheat found in its folder. The folder rules follow
//! SteamDB's FileDetectionRuleSets (MIT; reimplemented, not copied) with a few precise additions: every path inside
//! the folder, lowercased with "/" separators and folders ending in "/", is tested against them. Anti-cheat built
//! into the game's program (VAC, Denuvo Anti-Cheat) or installed only system-wide (FACEIT) leaves nothing to find
//! there.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use playout_shared::types::Game;
use playout_shared::upgrades::risk_tags_of;
use regex::{Regex, RegexSet};

use crate::util::fs::error_code;

/// One entry of a folder, as [`FsIo::readdir`] gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsIoEntry {
    pub name: String,
    pub is_directory: bool,
    /// A symbolic link, junction or other reparse point (never followed).
    pub is_link: bool,
}

/// The file system access find_anti_cheat needs (tests pass a fake).
#[async_trait]
pub trait FsIo: Send + Sync {
    /// The entries of a folder.
    async fn readdir(&self, dir: &Path) -> anyhow::Result<Vec<FsIoEntry>>;
}

/// Whether a folder entry is a link as Node's `Dirent` says it: on Windows any reparse point (a symbolic link, a
/// junction, a cloud placeholder ...), not only the kinds Rust's `is_symlink` knows.
pub(super) fn entry_is_link(entry: &std::fs::DirEntry) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        // From the listing itself on Windows: no file is opened.
        Ok(entry.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        Ok(entry.file_type()?.is_symlink())
    }
}

/// The real file system (`nodeFsIo`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeFsIo;

#[async_trait]
impl FsIo for NodeFsIo {
    async fn readdir(&self, dir: &Path) -> anyhow::Result<Vec<FsIoEntry>> {
        let dir = dir.to_path_buf();
        let entries = crate::main_process::spawn_blocking(move || -> io::Result<Vec<FsIoEntry>> {
            std::fs::read_dir(&dir)?
                .map(|entry| {
                    let entry = entry?;
                    let is_link = entry_is_link(&entry)?;
                    Ok(FsIoEntry {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        is_directory: !is_link && entry.file_type()?.is_dir(),
                        is_link,
                    })
                })
                .collect()
        })
        .await??;
        Ok(entries)
    }
}

/// How many folder levels below the game's folder find_anti_cheat opens: 4 lists names up to five deep (ACE's folder
/// sits at Game\DeltaForce\Binaries\Win64\AntiCheatExpert).
pub const ANTICHEAT_SCAN_DEPTH: usize = 4;

/// How many folders find_anti_cheat opens, at most (nearest the top first); files do not count.
pub const ANTICHEAT_SCAN_LIMIT: usize = 20000;

/// One anti-cheat: its name as the player knows it and the paths that show it is there.
struct AntiCheatRule {
    name: &'static str,
    patterns: &'static [&'static str],
}

/// Paths are tested lowercased, "/"-separated, folders ending in "/"; `(?:^|/)` means at any depth.
const RULES: &[AntiCheatRule] = &[
    AntiCheatRule {
        name: "Easy Anti-Cheat",
        patterns: &[
            r"(?:^|/)easyanticheat/",
            r"(?:^|/)easyanticheat_(?:eos_)?setup\.exe$",
            r"(?:^|/)(?:easyanticheat(?:_x64)?|eac_server64)\.dll$",
            r"^start_protected_game\.exe$",
        ],
    },
    AntiCheatRule {
        name: "BattlEye",
        patterns: &[
            r"(?:^|/)battleye/",
            r"(?:^|/)beservice(?:_x64)?\.exe$",
            r"(?:^|/)beclient(?:_x64)?\.dll$",
        ],
    },
    AntiCheatRule {
        name: "EA Javelin Anticheat",
        patterns: &[
            r"(?:^|/)eaanticheat\.installer\.exe$",
            r"(?:^|/)eaanticheat\.gameservicelauncher\.(?:exe|dll)$",
        ],
    },
    AntiCheatRule {
        // Vanguard is installed system-wide; VALORANT and League of Legends need it.
        name: "Riot Vanguard",
        patterns: &[
            r"(?:^|/)valorant(?:-win64-shipping)?\.exe$",
            r"(?:^|/)league of legends\.exe$",
        ],
    },
    AntiCheatRule {
        name: "nProtect GameGuard",
        patterns: &[
            r"(?:^|/)gameguard\.des$",
            r"(?:^|/)gameguard/gamemon(?:64)?\.des$",
        ],
    },
    AntiCheatRule {
        name: "XIGNCODE3",
        patterns: &[r"\.xem$", r"(?:^|/)xhunter1\.sys$"],
    },
    AntiCheatRule {
        name: "PunkBuster",
        patterns: &[
            r"(?:^|/)(?:pnkbstra|pbsvc)\.exe$",
            r"(?:^|/)pbsv\.dll$",
            r"(?:^|/)punkbuster(?:$|/)",
            r"(?:^|/)pb/(?:pbcl|pbag)\.dll$",
        ],
    },
    AntiCheatRule {
        name: "ACE",
        patterns: &[r"(?:^|/)anticheatexpert/", r"(?:^|/)aceantibotclient/"],
    },
    AntiCheatRule {
        name: "Ricochet",
        patterns: &[r"(?:^|/)randgrid\.sys$"],
    },
    AntiCheatRule {
        name: "HoYoKProtect",
        patterns: &[r"(?:^|/)(?:mhyprot[0-9]?\.sys|hoyokprotect\.sys|mhypbase\.dll)$"],
    },
    AntiCheatRule {
        name: "TenProtect",
        patterns: &[r"(?:^|/)tp3helper\.exe$"],
    },
    AntiCheatRule {
        name: "NetEase Anti-Cheat",
        patterns: &[r"(?:^|/)neacsafe64(?:_ex)?\.sys$", r"(?:^|/)nep2\.dll$"],
    },
    AntiCheatRule {
        name: "EQU8",
        patterns: &[r"(?:^|/)equ8_conf\.json$"],
    },
    AntiCheatRule {
        name: "HackShield",
        patterns: &[r"(?:^|/)hshield/hsinst\.dll$"],
    },
    AntiCheatRule {
        name: "BlackCipher",
        patterns: &[r"(?:^|/)blackcall(?:64)?\.aes$", r"(?:^|/)blackcat64\.sys$"],
    },
    AntiCheatRule {
        name: "AnyBrain",
        patterns: &[r"(?:^|/)anybrainsdk\.dll$", r"(?:^|/)cerebro\.dll$"],
    },
    AntiCheatRule {
        name: "Fredaikis Anti-Cheat",
        patterns: &[r"(?:^|/)fredaikisanticheat/"],
    },
];

/// Every pattern of RULES in one set (a path is tested against all of them in one pass), and the rule each one
/// belongs to.
static PATTERNS: LazyLock<(RegexSet, Vec<usize>)> = LazyLock::new(|| {
    let set = RegexSet::new(RULES.iter().flat_map(|rule| rule.patterns)).expect("static patterns");
    let rule_of = RULES
        .iter()
        .enumerate()
        .flat_map(|(index, rule)| rule.patterns.iter().map(move |_| index))
        .collect();
    (set, rule_of)
});

/// The rules some path met, by their place in RULES.
#[derive(Default)]
struct Found(HashSet<usize>);

impl Found {
    /// Tests one path (lowercase, "/", a folder ending in "/").
    fn test(&mut self, path: &str) {
        let (set, rule_of) = &*PATTERNS;
        for pattern in set.matches(path) {
            self.0.insert(rule_of[pattern]);
        }
    }

    fn all(&self) -> bool {
        self.0.len() == RULES.len()
    }

    /// The names found, in RULES order.
    fn names(&self) -> Vec<String> {
        RULES
            .iter()
            .enumerate()
            .filter(|(index, _)| self.0.contains(index))
            .map(|(_, rule)| rule.name.to_string())
            .collect()
    }
}

/// The game's tags that may mean an anti-cheat bans modified games: its Steam tags, genres and tags among RISK_TAGS
/// (case-insensitive, in RISK_TAGS order, each once).
pub fn game_risk_tags(game: &Game) -> Vec<String> {
    let m = &game.metadata;
    let steam_tags = m.steam_tags.iter().flat_map(|s| &s.tags);
    let genres = m.genres.iter().flatten();
    let tags = m.tags.iter().flatten();
    risk_tags_of(&steam_tags.chain(genres).chain(tags).collect::<Vec<_>>())
}

/// The anti-cheat names a list of paths inside a game's folder shows (lowercase, "/", folders ending in "/").
pub fn anti_cheat_of_paths<S: AsRef<str>>(paths: &[S]) -> Vec<String> {
    let mut found = Found::default();
    for path in paths {
        found.test(&path.as_ref().to_lowercase());
    }
    found.names()
}

/// Why find_anti_cheat could not check a game's folder.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AntiCheatScanFailure {
    #[serde(rename = "protected")]
    Protected,
    #[serde(rename = "unreadable")]
    Unreadable,
    #[serde(rename = "incomplete")]
    Incomplete,
}

impl AntiCheatScanFailure {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            AntiCheatScanFailure::Protected => "protected",
            AntiCheatScanFailure::Unreadable => "unreadable",
            AntiCheatScanFailure::Incomplete => "incomplete",
        }
    }
}

impl std::str::FromStr for AntiCheatScanFailure {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "protected" => Ok(AntiCheatScanFailure::Protected),
            "unreadable" => Ok(AntiCheatScanFailure::Unreadable),
            "incomplete" => Ok(AntiCheatScanFailure::Incomplete),
            _ => Err(anyhow::anyhow!("not an AntiCheatScanFailure: {s}")),
        }
    }
}

/// The error of find_anti_cheat when the game's folder could not be checked, so "no anti-cheat" is never claimed for
/// it: `protected`, a Microsoft Store / Game Pass folder (inside WindowsApps), which apps may not read; `unreadable`,
/// the folder itself could not be listed (access denied, for one); `incomplete`, the scan reached its limit or passed
/// over a protected subfolder and found nothing in the part it read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AntiCheatScanError {
    /// What stopped the check.
    pub reason: AntiCheatScanFailure,
    message: String,
}

impl AntiCheatScanError {
    pub fn new(reason: AntiCheatScanFailure, install_dir: impl AsRef<Path>) -> Self {
        let dir = install_dir.as_ref().display();
        AntiCheatScanError {
            reason,
            message: match reason {
                AntiCheatScanFailure::Protected => format!("{dir} is a protected folder"),
                AntiCheatScanFailure::Unreadable => format!("{dir} could not be read"),
                AntiCheatScanFailure::Incomplete => {
                    format!("{dir} was too large to check completely")
                }
            },
        }
    }
}

/// What scan_anti_cheat found: the anti-cheat names, and whether every folder in reach was read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AntiCheatScan {
    /// The anti-cheat names found, in a fixed order, each once.
    pub names: Vec<String>,
    /// False when the folder limit was reached or a protected or unreadable subfolder was passed over.
    pub complete: bool,
}

/// A folder inside WindowsApps.
static WINDOWS_APPS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u:(?:^|[\\/])windowsapps(?:[\\/]|$))").expect("static pattern")
});

/// Node's `err.code` of an error a listing gave.
fn code_of(err: &anyhow::Error) -> &'static str {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .map_or("", error_code)
}

/// Scans a game's folder for anti-cheat and says whether the scan was complete. Opens folders ANTICHEAT_SCAN_DEPTH
/// levels below it, breadth first, and at most ANTICHEAT_SCAN_LIMIT folders; every file name is tested as it is read
/// (files do not count toward the limit, so a folder of loose assets cannot crowd out the deeper ones) and it stops
/// early once every anti-cheat it knows has been found. Never follows symbolic links or junctions and passes over
/// WindowsApps subfolders and unreadable subfolders (the scan is then not complete). A missing game folder gives no
/// names, complete. Fails (`protected`) for a folder inside WindowsApps and (`unreadable`) when the game's folder
/// itself cannot be listed. `io` defaults to the real file system.
pub async fn scan_anti_cheat(
    install_dir: &Path,
    io: Option<&dyn FsIo>,
) -> Result<AntiCheatScan, AntiCheatScanError> {
    let io: &dyn FsIo = io.unwrap_or(&NodeFsIo);
    if WINDOWS_APPS.is_match(&install_dir.to_string_lossy()) {
        return Err(AntiCheatScanError::new(
            AntiCheatScanFailure::Protected,
            install_dir,
        ));
    }
    let mut found = Found::default();
    let result = |found: &Found, complete: bool| AntiCheatScan {
        names: found.names(),
        complete,
    };
    let mut complete = true;
    let mut opened: usize = 0;
    // Folders to open, each with its path inside the game's folder.
    let mut queue: Vec<(PathBuf, String)> = vec![(install_dir.to_path_buf(), String::new())];
    let mut depth: usize = 0;
    while depth <= ANTICHEAT_SCAN_DEPTH && !queue.is_empty() {
        let mut next: Vec<(PathBuf, String)> = Vec::new();
        for (dir, rel) in &queue {
            if found.all() {
                return Ok(result(&found, true));
            }
            if opened >= ANTICHEAT_SCAN_LIMIT {
                return Ok(result(&found, false));
            }
            opened += 1;
            let entries = match io.readdir(dir).await {
                Ok(entries) => entries,
                Err(_) if depth > 0 => {
                    complete = false;
                    continue;
                }
                Err(err) => {
                    if matches!(code_of(&err), "ENOENT" | "ENOTDIR") {
                        return Ok(result(&found, true));
                    }
                    return Err(AntiCheatScanError::new(
                        AntiCheatScanFailure::Unreadable,
                        install_dir,
                    ));
                }
            };
            for e in entries {
                if e.is_link {
                    continue;
                }
                let name = e.name.to_lowercase();
                let mut rel_path = format!("{rel}{name}");
                if !e.is_directory {
                    found.test(&rel_path);
                    continue;
                }
                rel_path.push('/');
                found.test(&rel_path);
                if depth >= ANTICHEAT_SCAN_DEPTH {
                    continue;
                }
                if name == "windowsapps" {
                    complete = false;
                } else {
                    next.push((dir.join(&e.name), rel_path));
                }
            }
        }
        queue = next;
        depth += 1;
    }
    Ok(result(&found, complete))
}

/// The anti-cheat found in a game's folder ("Easy Anti-Cheat", "BattlEye", …; in a fixed order, each once), by
/// scan_anti_cheat's bounded scan. A missing game folder gives an empty list. Fails with AntiCheatScanError when the
/// folder could not be checked: a protected (WindowsApps) or unreadable game folder, or an incomplete scan that found
/// nothing. An empty list therefore always means the folder was checked and nothing was found; treat the error as
/// "anti-cheat unknown".
pub async fn find_anti_cheat(
    install_dir: &Path,
    io: Option<&dyn FsIo>,
) -> Result<Vec<String>, AntiCheatScanError> {
    let scan = scan_anti_cheat(install_dir, io).await?;
    if !scan.complete && scan.names.is_empty() {
        return Err(AntiCheatScanError::new(
            AntiCheatScanFailure::Incomplete,
            install_dir,
        ));
    }
    Ok(scan.names)
}
