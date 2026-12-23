//! Which multiplayer services a game uses, from the files in its folder (the SDK libraries each service ships), the
//! text "demonware.net" in its program (Activision's Demonware has no library of its own) and its store (an Xbox app
//! game). PeerParty stands in for these services on a local network; a game with none of them is not offered.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use playout_shared::peerparty::PeerPartyService;
use regex::Regex;

use crate::logger::Logger;
use crate::upgrades::anticheat::{FsIo, NodeFsIo};

/// How many folder levels below the game's folder are opened: Unreal keeps EOSSDK at
/// Engine\Binaries\ThirdParty\EOSSDK\Win64 (5) and steam_api at Engine\Binaries\ThirdParty\Steamworks\SteamvNNN\Win64 (6).
pub const SDK_SCAN_DEPTH: usize = 6;
/// How many folders are opened at most (nearest the top first).
pub const SDK_SCAN_LIMIT: usize = 20000;
/// Programs larger than this are not searched for "demonware.net".
pub const DEMONWARE_MAX_BYTES: u64 = 768 * 1024 * 1024;

/// The file-name rules (lowercased names) of the services found from files.
static FILE_RULES: LazyLock<Vec<(PeerPartyService, Regex)>> = LazyLock::new(|| {
    let rule = |service: PeerPartyService, pattern: &str| {
        (service, Regex::new(pattern).expect("static regex"))
    };
    vec![
        rule(PeerPartyService::Steamworks, r"^steam_api(64)?\.dll$"),
        rule(PeerPartyService::Eos, r"^eossdk-win(64|32)-shipping\.dll$"),
        rule(
            PeerPartyService::Playfab,
            r"^(playfabparty.*\.dll|playfabmultiplayerwin\.dll|playfabcore.*\.dll|playfab.*\.dll)$",
        ),
        rule(PeerPartyService::Galaxy, r"^galaxy(64)?\.dll$"),
        rule(
            PeerPartyService::Photon,
            r"^(photon3unity3d\.dll|photonrealtime\.dll|photonunitynetworking.*\.dll|fusion.*\.dll)$",
        ),
        rule(PeerPartyService::Ugs, r"^unity\.services\..*\.dll$"),
    ]
});

/// The services a file name shows (lowercased before testing).
pub fn services_of_file(name: &str) -> Vec<PeerPartyService> {
    let n = name.to_lowercase();
    FILE_RULES
        .iter()
        .filter(|(_, pattern)| pattern.is_match(&n))
        .map(|(service, _)| *service)
        .collect()
}

const ORDER: [PeerPartyService; 8] = [
    PeerPartyService::Steamworks,
    PeerPartyService::Eos,
    PeerPartyService::Playfab,
    PeerPartyService::Galaxy,
    PeerPartyService::Photon,
    PeerPartyService::Ugs,
    PeerPartyService::Demonware,
    PeerPartyService::Xbox,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkScan {
    /// The services found, in a fixed order, each once.
    pub services: Vec<PeerPartyService>,
    /// False when the folder limit was reached or a subfolder could not be read.
    pub complete: bool,
}

/// Lowercases ASCII letters in place. UTF-16LE text of ASCII characters is the same bytes with a zero after each, so
/// one pass serves both encodings.
fn lower_ascii(buf: &mut [u8]) {
    buf.make_ascii_lowercase();
}

/// `Buffer.includes(needle)`.
fn includes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let mut from = 0;
    while haystack.len() - from >= needle.len() {
        // The last place the needle could still start at.
        let end = haystack.len() - rest.len();
        let Some(at) = haystack[from..end].iter().position(|&b| b == first) else {
            return false;
        };
        let start = from + at;
        if &haystack[start + 1..start + needle.len()] == rest {
            return true;
        }
        from = start + 1;
    }
    false
}

fn file_contains_blocking(path: &Path, needle: &str, max_bytes: u64) -> anyhow::Result<bool> {
    let lowered = needle.to_lowercase();
    // `Buffer.from(text, 'latin1')`: the low byte of each UTF-16 unit.
    let ascii: Vec<u8> = lowered.encode_utf16().map(|unit| unit as u8).collect();
    let wide: Vec<u8> = lowered
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    let overlap: usize = 32;
    if wide.len() > overlap + 1 {
        anyhow::bail!("needle too long");
    }
    let mut handle = std::fs::File::open(path)?;
    let size = handle.metadata()?.len();
    if size > max_bytes {
        return Ok(false);
    }
    let piece: usize = 1024 * 1024;
    let mut buf = vec![0u8; piece + overlap];
    let mut carried: usize = 0;
    loop {
        let bytes_read = match handle.read(&mut buf[carried..carried + piece]) {
            Ok(read) => read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if bytes_read == 0 {
            return Ok(false);
        }
        let len = carried + bytes_read;
        let view = &mut buf[..len];
        lower_ascii(view);
        if includes(view, &ascii) || includes(view, &wide) {
            return Ok(true);
        }
        carried = overlap.min(len);
        buf.copy_within(len - carried..len, 0);
    }
}

/// Whether a file holds `needle` (ASCII, any case) as ASCII or UTF-16LE text. Reads it in 1 MiB pieces that overlap by
/// 32 bytes, so a match across two pieces is found. Files above `max_bytes` (default DEMONWARE_MAX_BYTES) are not
/// read (false).
pub async fn file_contains(
    path: &Path,
    needle: &str,
    max_bytes: Option<u64>,
) -> anyhow::Result<bool> {
    let path = path.to_path_buf();
    let needle = needle.to_string();
    let max_bytes = max_bytes.unwrap_or(DEMONWARE_MAX_BYTES);
    crate::main_process::spawn_blocking(move || file_contains_blocking(&path, &needle, max_bytes))
        .await?
}

/// The game [`scan_network_services`] looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkScanTarget {
    pub install_dir: PathBuf,
    pub exe: Option<PathBuf>,
    /// The game's source ('steam', 'xbox', …): a `SourceId`'s text, or any other.
    pub source: String,
}

/// `contains(path, needle)`: the seam of [`file_contains`] (tests pass a fake).
pub type ContainsFn =
    Arc<dyn Fn(PathBuf, String) -> BoxFuture<'static, anyhow::Result<bool>> + Send + Sync>;

/// The multiplayer services of a game: its folder walked breadth first (SDK_SCAN_DEPTH levels, at most SDK_SCAN_LIMIT
/// folders, never through links or junctions, never into WindowsApps folders, stopping once every file-found service
/// is found), its program searched for "demonware.net", and 'xbox' for an Xbox app game. `io` defaults to the real
/// file system, `contains` to [`file_contains`].
pub async fn scan_network_services(
    target: &NetworkScanTarget,
    io: Option<&dyn FsIo>,
    log: Option<&Logger>,
    contains: Option<ContainsFn>,
) -> NetworkScan {
    let io: &dyn FsIo = io.unwrap_or(&NodeFsIo);
    let mut found: HashSet<PeerPartyService> = HashSet::new();
    let mut complete = true;
    let mut opened: usize = 0;
    let mut queue: Vec<PathBuf> = vec![target.install_dir.clone()];
    let mut depth: usize = 0;
    'walk: while depth <= SDK_SCAN_DEPTH && !queue.is_empty() {
        let mut next: Vec<PathBuf> = Vec::new();
        for dir in &queue {
            if found.len() == FILE_RULES.len() {
                break 'walk;
            }
            if opened >= SDK_SCAN_LIMIT {
                complete = false;
                break 'walk;
            }
            opened += 1;
            let entries = match io.readdir(dir).await {
                Ok(entries) => entries,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            for e in entries {
                if e.is_link {
                    continue;
                }
                if e.is_directory {
                    if depth < SDK_SCAN_DEPTH && e.name.to_lowercase() != "windowsapps" {
                        next.push(dir.join(&e.name));
                    }
                } else {
                    found.extend(services_of_file(&e.name));
                }
            }
        }
        queue = next;
        depth += 1;
    }
    // `if (target.exe)`: an empty path is none.
    if let Some(exe) = target
        .exe
        .as_ref()
        .filter(|exe| !exe.as_os_str().is_empty())
    {
        let searched = match &contains {
            Some(contains) => contains(exe.clone(), "demonware.net".to_string()).await,
            None => file_contains(exe, "demonware.net", None).await,
        };
        match searched {
            Ok(true) => {
                found.insert(PeerPartyService::Demonware);
            }
            Ok(false) => {}
            Err(err) => {
                if let Some(log) = log {
                    log.info(format!(
                        "PeerParty: {} could not be searched: {err}",
                        exe.display()
                    ));
                }
            }
        }
    }
    if target.source == "xbox" {
        found.insert(PeerPartyService::Xbox);
    }
    NetworkScan {
        services: ORDER
            .iter()
            .copied()
            .filter(|s| found.contains(s))
            .collect(),
        complete,
    }
}
