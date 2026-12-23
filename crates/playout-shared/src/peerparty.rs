use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::i18n::core::js_trim;
use crate::online_multiplayer::{ONLINE_ALL, ONLINE_TAGS};
use crate::types::{string_enum, Game, LaunchResult};

string_enum! {
    /// The multiplayer services PeerParty can stand in for (README, "What it covers").
    PeerPartyService {
        Steamworks => "steamworks",
        Eos => "eos",
        Playfab => "playfab",
        Galaxy => "galaxy",
        Photon => "photon",
        Ugs => "ugs",
        Demonware => "demonware",
        Xbox => "xbox",
    }
}

impl PeerPartyService {
    /// The service's name as shown (`PEERPARTY_SERVICE_LABELS`).
    pub fn label(&self) -> &'static str {
        match self {
            PeerPartyService::Steamworks => "Steamworks",
            PeerPartyService::Eos => "Epic Online Services",
            PeerPartyService::Playfab => "PlayFab",
            PeerPartyService::Galaxy => "GOG Galaxy",
            PeerPartyService::Photon => "Photon",
            PeerPartyService::Ugs => "Unity Gaming Services",
            PeerPartyService::Demonware => "Demonware",
            PeerPartyService::Xbox => "Xbox app",
        }
    }
}

pub static PEERPARTY_SERVICE_LABELS: LazyLock<IndexMap<PeerPartyService, &'static str>> =
    LazyLock::new(|| {
        PeerPartyService::ALL
            .iter()
            .map(|s| (*s, s.label()))
            .collect()
    });

string_enum! {
    /// Why the PeerParty square is not offered for a game.
    PeerPartyBlock {
        Remote => "remote",
        Rom => "rom",
        Recomp => "recomp",
        NotInstalled => "not-installed",
        NoFolder => "no-folder",
        Competitive => "competitive",
        NoMultiplayer => "no-multiplayer",
        AntiCheat => "anti-cheat",
        AntiCheatUnknown => "anti-cheat-unknown",
        NoExe => "no-exe",
        NoService => "no-service",
    }
}

/// Tags that block PeerParty: games whose online play is likely protected by server-side or kernel anti-cheat (Free to
/// Play, Competitive, eSports, MMO). A plain "PvP" tag does not block: many LAN-friendly games without anti-cheat carry
/// it (TowerFall, Spelunky 2, Age of Mythology); anti-cheat itself is found by the folder scan, Valve Anti-Cheat by
/// Steam's listing, and anti-cheat that leaves no files by PEERPARTY_KERNEL_ANTICHEAT.
pub static PEERPARTY_BLOCK_TAGS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut tags = vec!["Free to Play", "Competitive", "eSports"];
    tags.extend(ONLINE_TAGS.get("mmo").into_iter().flatten().copied());
    tags
});

/// One entry of `PEERPARTY_KERNEL_ANTICHEAT`: the anti-cheat's name and the titles it is in.
#[derive(Debug, Clone)]
pub struct KernelAntiCheat {
    pub name: &'static str,
    pub title: Regex,
}

/// Games whose kernel anti-cheat leaves no file in their folder for the scan to find, by title: Activision's Ricochet,
/// in Call of Duty since 2019 (Modern Warfare, Modern Warfare II and III, Black Ops Cold War, 6 and 7, Vanguard, Warzone
/// and the Call of Duty HQ app). Not Call of Duty 4: Modern Warfare or Modern Warfare Remastered, which have none.
pub static PEERPARTY_KERNEL_ANTICHEAT: LazyLock<Vec<KernelAntiCheat>> = LazyLock::new(|| {
    vec![KernelAntiCheat {
        name: "Ricochet",
        title: Regex::new(concat!(
            r"(?i)^call of duty[®™]?(?:\s*hq)?$",
            r"|^call of duty[®™]?:\s*(?:",
            r"modern warfare[®™]?(?:\s*(?:ii|iii|2|3)[®™]?)?",
            r"|black ops(?:[®™]?\s*(?:cold war|6|7))",
            r"|vanguard",
            r"|warzone(?:\s*[0-9]+(?:\.0)?)?",
            r")\s*$"
        ))
        .expect("valid kernel anti-cheat title pattern"),
    }]
});

/// The kernel anti-cheat a game's title is listed with (PEERPARTY_KERNEL_ANTICHEAT), else null.
pub fn peer_party_kernel_anti_cheat(title: &str) -> Option<String> {
    let t = js_trim(title);
    PEERPARTY_KERNEL_ANTICHEAT
        .iter()
        .find(|k| k.title.is_match(t))
        .map(|k| k.name.to_string())
}

static XBOX360_PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)xbox360backwardcompatib").expect("valid Xbox 360 package pattern")
});
static EMU_MENU_EXE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[\\/])emumenu\.exe$").expect("valid EmuMenu pattern"));

/// An Xbox 360 game that Windows runs in its backward-compatibility emulator (an Xbox app package named
/// "Xbox360BackwardCompatibility…", started through EmuMenu.exe): not a PC game, so PeerParty cannot carry it.
pub fn is_xbox360_backward_compatible(game: &Game, exe: Option<&str>) -> bool {
    if game.source.as_str() != "xbox" {
        return false;
    }
    if XBOX360_PACKAGE.is_match(&game.external_id) {
        return true;
    }
    exe.is_some_and(|exe| !exe.is_empty() && EMU_MENU_EXE.is_match(exe))
}

/// Kept equal to the UI's local multiplayer LOCAL_MULTIPLAYER_TAGS (a UI test checks it).
pub const PEERPARTY_LOCAL_TAGS: &[&str] = &[
    "4 Player Local",
    "Co-Op Campaign",
    "Local Co-Op",
    "Local Multiplayer",
    "Split Screen",
];

/// Tags (Steam tags, genres, tags; case-insensitive) that mark a game as multiplayer.
pub static PEERPARTY_MULTIPLAYER_TAGS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut tags: Vec<&'static str> = Vec::new();
    let all = ONLINE_TAGS.get(ONLINE_ALL).into_iter().flatten().copied();
    let extra = [
        "Multiplayer",
        "Co-op",
        "LAN",
        "LAN Co-Op",
        "LAN PvP",
        "Online PvP",
        "Asynchronous Multiplayer",
    ];
    for tag in all.chain(PEERPARTY_LOCAL_TAGS.iter().copied()).chain(extra) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags
});

fn lower_tags(game: &Game) -> HashSet<String> {
    let meta = &game.metadata;
    meta.steam_tags
        .iter()
        .flat_map(|st| st.tags.iter())
        .chain(meta.genres.iter().flatten())
        .chain(meta.tags.iter().flatten())
        .map(|t| js_trim(t).to_lowercase())
        .collect()
}

/// The blocking tags a game has (PEERPARTY_BLOCK_TAGS order), from its Steam tags, genres and tags alike, so a game
/// from another store whose genres say PvP or MMO is blocked too.
pub fn peer_party_block_tags(game: &Game) -> Vec<String> {
    let have = lower_tags(game);
    PEERPARTY_BLOCK_TAGS
        .iter()
        .filter(|t| have.contains(&t.to_lowercase()))
        .map(|t| t.to_string())
        .collect()
}

/// The game's known local maximum (metadata.localPlayers.max), as a number.
fn local_players_max(game: &Game) -> Option<f64> {
    game.metadata
        .local_players
        .as_ref()
        .and_then(|lp| lp.max)
        .map(|max| max as f64)
}

/// Online or Local Multiplayer filter, a multiplayer/LAN tag, or LaunchBox's 2+ players.
pub fn peer_party_has_multiplayer(game: &Game) -> bool {
    let have = lower_tags(game);
    PEERPARTY_MULTIPLAYER_TAGS
        .iter()
        .any(|t| have.contains(&t.to_lowercase()))
        || local_players_max(game).unwrap_or(0.0) >= 2.0
}

string_enum! {
    /// How a game is started through PeerParty: 'lan' plays one copy over the network (the L.A.N. Party square),
    /// 'split' runs several copies on this PC in one shared window (split-screen, `--split-screen`), each joining the
    /// others over PeerParty's LAN hook, which is why the same games qualify for both.
    PeerPartyMode {
        Lan => "lan",
        Split => "split",
    }
}

string_enum! {
    /// What a PeerParty session or progress is for: LAN play, split-screen, or Offline Mode (Settings > Library: every
    /// PC game without anti-cheat starts through code-reviewer-x/PeerParty's build, internet play off). Offline Mode
    /// is never a PeerPartyMode, so `playWithPeerParty` cannot start it; Play does (the core's launchGame).
    PeerPartySessionMode {
        Lan => "lan",
        Split => "split",
        Offline => "offline",
    }
}

impl From<PeerPartyMode> for PeerPartySessionMode {
    fn from(mode: PeerPartyMode) -> Self {
        match mode {
            PeerPartyMode::Lan => PeerPartySessionMode::Lan,
            PeerPartyMode::Split => PeerPartySessionMode::Split,
        }
    }
}

impl PeerPartySessionMode {
    /// The start mode this is; None for Offline Mode.
    pub fn as_mode(&self) -> Option<PeerPartyMode> {
        match self {
            PeerPartySessionMode::Lan => Some(PeerPartyMode::Lan),
            PeerPartySessionMode::Split => Some(PeerPartyMode::Split),
            PeerPartySessionMode::Offline => None,
        }
    }
}

/// What the game page asks of `playWithPeerParty`. `pads`: the controllers connected now (split-screen only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyPlayOptions {
    pub mode: PeerPartyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pads: Option<i64>,
}

/// The most players PeerParty's split-screen runs (2.0: `--instances 1..16`).
pub const PEERPARTY_MAX_PLAYERS: i64 = 16;
/// Split-screen always starts at least this many copies (one controller or none: player 1 plays on keyboard and mouse).
pub const SPLIT_SCREEN_MIN_PLAYERS: i64 = 2;

/// The most split-screen players for a game: its known local maximum (2 or more) when it has one, else 16.
pub fn split_screen_max_players(game: &Game) -> i64 {
    match local_players_max(game) {
        Some(max) if max.is_finite() && max >= SPLIT_SCREEN_MIN_PLAYERS as f64 => {
            PEERPARTY_MAX_PLAYERS.min(max.floor() as i64)
        }
        _ => PEERPARTY_MAX_PLAYERS,
    }
}

/// The automatic split-screen set-up (`split_screen_plan`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SplitScreenPlan {
    pub players: i64,
    pub keyboard_mouse: bool,
}

/// The automatic split-screen set-up: one player per connected controller, at least 2 and at most the game's maximum
/// (splitScreenMaxPlayers). `keyboardMouse`: player 1 keeps the keyboard and mouse unless every player has a pad.
///
/// PORT-NOTE: `pads` is a JS number that may be NaN or infinite (both count as no pads): it takes an `f64` here, so
/// pass an integer count as `count as f64`.
pub fn split_screen_plan(pads: f64, game: &Game) -> SplitScreenPlan {
    let n = if pads.is_finite() && pads > 0.0 {
        pads.floor() as i64
    } else {
        0
    };
    let players = SPLIT_SCREEN_MIN_PLAYERS.max(n.min(split_screen_max_players(game)));
    SplitScreenPlan {
        players,
        keyboard_mouse: n < players,
    }
}

string_enum! {
    /// `PeerPartyProgress.phase`.
    PeerPartyProgressPhase {
        Checking => "checking",
        Downloading => "downloading",
        Verifying => "verifying",
        Installing => "installing",
        Starting => "starting",
        Done => "done",
        Failed => "failed",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyProgress {
    /// The game being started, or null for a download not tied to one.
    #[serde(default)]
    pub game_id: Option<String>,
    /// The start this belongs to (absent: a download not tied to one start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PeerPartySessionMode>,
    pub phase: PeerPartyProgressPhase,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::types::js_num::serialize"
    )]
    pub percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_done: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_total: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Offline Mode's answer for one game (`PeerPartyStatus.offline`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyStatusOffline {
    pub through: bool,
    pub checking: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// What the game page shows for PeerParty ('peerparty:status').
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyStatus {
    pub game_id: String,
    /// The PeerParty square is offered (blocked === null and not checking).
    pub supported: bool,
    /// The game's folder is being scanned for the first time; the square stays empty until 'peerparty:status'.
    pub checking: bool,
    /// Services found (folder files, the exe's demonware.net, an Xbox app game).
    pub services: Vec<PeerPartyService>,
    #[serde(default)]
    pub blocked: Option<PeerPartyBlock>,
    /// One sentence saying why it is blocked (for logs / tooltips), else null.
    #[serde(default)]
    pub reason: Option<String>,
    /// Anti-cheat names found in its folder.
    pub anti_cheat: Vec<String>,
    /// The program PeerParty would start, or null.
    #[serde(default)]
    pub exe: Option<String>,
    /// PlayOut's copy of PeerParty: its release tag, null before the first download.
    #[serde(default)]
    pub installed_version: Option<String>,
    /// A download, check or start running now for this game (or a download for any game).
    #[serde(default)]
    pub busy: Option<PeerPartyProgress>,
    /// This game runs through PeerParty now.
    pub running: bool,
    /// Offline Mode (Settings > Library) while it is on: whether Play starts this game through Offline Mode's PeerParty
    /// (`through`), or starts it normally and why (`reason`). `checking` while its folder is scanned. Null while
    /// Offline Mode is off, and for a game it never applies to (an emulated game, a recompilation, another PC's game,
    /// one that is not installed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<PeerPartyStatusOffline>,
}

/// Filters > Local Multiplayer > L.A.N. Party: the games the game page offers PeerParty for ('peerparty:compatible').
/// `scanning`: folders not scanned before are still being checked, one at a time, so more may follow.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyCompatible {
    pub ids: Vec<String>,
    pub scanning: bool,
}

/// A game running through PeerParty ('peerparty:session').
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartySession {
    pub game_id: String,
    pub title: String,
    pub started_at: String,
    pub exe: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    /// LAN play, split-screen or Offline Mode (absent in a session from before split-screen: LAN).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PeerPartySessionMode>,
    /// Split-screen: the copies started on this PC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub players: Option<i64>,
}

/// Name of PlayOut's PeerParty folder in userData (peerparty.exe, peerparty-data, logs).
pub const PEERPARTY_FOLDER: &str = "PeerParty";
pub const PEERPARTY_REPO_URL: &str = "https://github.com/MaximumFreak/PeerParty";

/// Offline Mode's own PeerParty (code-reviewer-x/PeerParty, a fork of MaximumFreak/PeerParty, MIT): its rolling
/// `nightly` build, downloaded into this folder of userData, apart from the LAN / split-screen copy in
/// PEERPARTY_FOLDER.
pub const PEERPARTY_OFFLINE_FOLDER: &str = "PeerPartyOffline";
pub const PEERPARTY_OFFLINE_REPO_URL: &str = "https://github.com/code-reviewer-x/PeerParty";

/// Offline Mode's PeerParty for Settings > Library ('peerPartyOfflineStatus', 'peerparty:offline').
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OfflineModeStatus {
    /// Its PeerParty is downloaded and checked.
    pub installed: bool,
    /// The release's name ("PeerParty Nightly (111f72c)"), null before the first download.
    #[serde(default)]
    pub name: Option<String>,
    /// The commit the build was made from (from the release's name), else null.
    #[serde(default)]
    pub commit: Option<String>,
    /// When GitHub was last asked about the build (ISO time), else null.
    #[serde(default)]
    pub checked_at: Option<String>,
    /// A download or check running now, else null.
    #[serde(default)]
    pub progress: Option<PeerPartyProgress>,
    /// Why the last download failed (shown with Try again), else null.
    #[serde(default)]
    pub error: Option<String>,
}

/// How a Play with Offline Mode on went: started through PeerParty (`started`), refused (`failed`: the error is shown
/// as for any launch), or to be started normally (`normal`), with a notice saying why when the user should know.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum OfflinePlayOutcome {
    Started {
        result: LaunchResult,
    },
    Failed {
        result: LaunchResult,
    },
    Normal {
        #[serde(default)]
        notice: Option<String>,
    },
}

string_enum! {
    /// `PeerPartyOverlayStatus.lan`.
    PeerPartyOverlayStatusLan {
        On => "on",
        Starting => "starting",
        Off => "off",
    }
}

/// The overlay's PeerParty tab ('peerPartyOverlay'), shown in place of Friends while a game runs through PeerParty.
/// `lan`: 'on' while PeerParty's LAN engine runs in the game (its peer board file is held open), 'starting' for a
/// while after the start until it does, else 'off'. `players`: the players of this game PeerParty sees on the network,
/// this PC's included; left out when PeerParty's files could not be read as expected. A split-screen session has
/// `mode: 'split'` and `splitPlayers` instead (its copies share this PC, so there is no one to invite).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyOverlayStatus {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_title: Option<String>,
    pub lan: PeerPartyOverlayStatusLan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub players: Option<i64>,
    /// 'split': a split-screen session (no LAN board or invite; `splitPlayers` copies on this PC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PeerPartyMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_players: Option<i64>,
}

string_enum! {
    /// `PeerPartyInviteResult.result`.
    PeerPartyInviteResultResult {
        Sent => "sent",
        None => "none",
        Error => "error",
    }
}

/// The overlay's "Invite everyone on the LAN" ('peerPartyInvite'): 'sent' when a PeerParty game took the invite,
/// 'none' when none answered, 'error' (with `message`) when it could not be asked.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyInviteResult {
    pub result: PeerPartyInviteResultResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The base name of a Windows or POSIX path, lower-cased.
fn base_name_lower(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_lowercase()
}

/// What the overlay opened over (`peer_party_for_overlay`'s `target`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyOverlayTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

/// Whether the overlay shows the PeerParty tab for a session: the overlay opened over that game (by PlayOut's game id,
/// or by its program when the overlay knows only the program), or over nothing in particular. Never for an Offline Mode
/// session.
pub fn peer_party_for_overlay(
    session: Option<&PeerPartySession>,
    target: &PeerPartyOverlayTarget,
) -> bool {
    // Offline Mode has no LAN to show or invite to: the overlay keeps its Friends tab.
    let Some(session) = session else {
        return false;
    };
    if session.mode == Some(PeerPartySessionMode::Offline) {
        return false;
    }
    // An empty id or program counts as none (JS truthiness).
    if let Some(game_id) = target.game_id.as_deref().filter(|id| !id.is_empty()) {
        return game_id == session.game_id;
    }
    if let Some(program) = target.program.as_deref().filter(|p| !p.is_empty()) {
        return base_name_lower(program) == base_name_lower(&session.exe);
    }
    true
}

/// The game page's Offline Mode state for Play: main's answer, unless another game's PeerParty session runs now (main's
/// answer may be older than that session), when Play starts the game normally, `otherReason` saying why.
pub fn offline_play_state(
    offline: Option<&PeerPartyStatusOffline>,
    session: Option<&PeerPartySession>,
    game_id: &str,
    other_reason: impl Fn(&str) -> String,
) -> Option<PeerPartyStatusOffline> {
    let offline = offline?;
    match session {
        Some(session) if offline.through && session.game_id != game_id => {
            Some(PeerPartyStatusOffline {
                through: false,
                checking: false,
                reason: Some(other_reason(&session.title)),
            })
        }
        _ => Some(offline.clone()),
    }
}
