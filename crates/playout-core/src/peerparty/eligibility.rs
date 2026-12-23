//! Whether PeerParty may be offered for a game. Only an installed PC game qualifies, and only one that has
//! multiplayer, carries no competitive or free-to-play tag, has no anti-cheat in its folder (an unknown answer counts
//! as anti-cheat, so no one is banned for a modified game), has a program PeerParty can start, and uses one of the
//! multiplayer services PeerParty stands in for. The cheap checks come first; the folder is scanned only when the
//! game's metadata passes.
//!
//! Port of `src/main/peerparty/eligibility.ts`.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use playout_shared::peerparty::{
    is_xbox360_backward_compatible, peer_party_block_tags, peer_party_has_multiplayer,
    peer_party_kernel_anti_cheat, PeerPartyBlock, PeerPartyService,
};
use playout_shared::recomp_play::recomp_only_key;
use playout_shared::translate_vars;
use playout_shared::types::{Game, LaunchSpec, SourceId};
use serde::{Deserialize, Serialize};

use crate::i18n::t_main;

/// The fields of a game the checks read (TS: a `Pick` of `Game`).
pub type EligibilityGame = Game;

/// What the scan of a game's folder found.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyProbe {
    /// Anti-cheat names found in its folder.
    pub anti_cheat: Vec<String>,
    /// False when the anti-cheat scan did not read every folder in reach, or could not read the folder at all.
    pub anti_cheat_complete: bool,
    /// The folder could not be checked for anti-cheat (a protected WindowsApps folder, or an unreadable one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anti_cheat_error: Option<bool>,
    #[serde(default)]
    pub exe: Option<String>,
    pub services: Vec<PeerPartyService>,
    /// False when the multiplayer-service scan stopped at its folder limit or passed over an unreadable folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_complete: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyVerdict {
    #[serde(default)]
    pub blocked: Option<PeerPartyBlock>,
    #[serde(default)]
    pub reason: Option<String>,
    pub services: Vec<PeerPartyService>,
    pub anti_cheat: Vec<String>,
    #[serde(default)]
    pub exe: Option<String>,
    /// The metadata checks passed and the folder has not been scanned yet (no probe given).
    pub needs_scan: bool,
}

/// The sentence for a block (TS `REASONS`): read in PlayOut's language when a game is checked, not when this module
/// loads.
fn reason_for(block: PeerPartyBlock) -> String {
    let key = match block {
        PeerPartyBlock::Remote => "mainPeerParty.blocked.remote",
        PeerPartyBlock::Rom => "mainPeerParty.blocked.rom",
        PeerPartyBlock::Recomp => "mainPeerParty.blocked.recomp",
        PeerPartyBlock::NotInstalled => "mainPeerParty.blocked.notInstalled",
        PeerPartyBlock::NoFolder => "mainPeerParty.blocked.noFolder",
        PeerPartyBlock::Competitive => "mainPeerParty.blocked.competitive",
        PeerPartyBlock::NoMultiplayer => "mainPeerParty.blocked.noMultiplayer",
        PeerPartyBlock::AntiCheat => "mainPeerParty.blocked.antiCheat",
        PeerPartyBlock::AntiCheatUnknown => "mainPeerParty.blocked.antiCheatUnknown",
        PeerPartyBlock::NoExe => "mainPeerParty.blocked.noExe",
        PeerPartyBlock::NoService => "mainPeerParty.blocked.noService",
    };
    t_main(key, None)
}

/// What a verdict is for: 'lan' (the L.A.N. Party and split-screen squares: multiplayer games using a service
/// PeerParty covers) or 'offline' (Offline Mode: any PC game PeerParty can start, so neither multiplayer nor a found
/// service is needed; every anti-cheat check stays, an unknown answer still counting as anti-cheat).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EligibilityPurpose {
    #[default]
    #[serde(rename = "lan")]
    Lan,
    #[serde(rename = "offline")]
    Offline,
}

impl EligibilityPurpose {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            EligibilityPurpose::Lan => "lan",
            EligibilityPurpose::Offline => "offline",
        }
    }
}

impl FromStr for EligibilityPurpose {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "lan" => Ok(EligibilityPurpose::Lan),
            "offline" => Ok(EligibilityPurpose::Offline),
            other => Err(anyhow::anyhow!("not an EligibilityPurpose: {other}")),
        }
    }
}

impl fmt::Display for EligibilityPurpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Stores whose games may run anti-cheat that leaves nothing in the game folder to find (Battle.net's Warden runs from
/// the Battle.net client): Offline Mode never starts their games through PeerParty.
pub static OFFLINE_UNKNOWN_STORES: LazyLock<HashSet<SourceId>> =
    LazyLock::new(|| HashSet::from([SourceId::Battlenet]));

/// A block read from the game's own record ([`metadata_block`]).
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataBlock {
    pub block: PeerPartyBlock,
    pub reason: String,
}

/// The block the game's own record shows (steps 1 to 7), else None. `purpose` defaults to 'lan'.
pub fn metadata_block(
    game: &EligibilityGame,
    purpose: Option<EligibilityPurpose>,
) -> Option<MetadataBlock> {
    let purpose = purpose.unwrap_or_default();
    let at = |block: PeerPartyBlock| MetadataBlock {
        block,
        reason: reason_for(block),
    };
    let at_with = |block: PeerPartyBlock, reason: String| MetadataBlock { block, reason };

    if game.remote.is_some() {
        return Some(at(PeerPartyBlock::Remote));
    }
    if game.source == SourceId::Rom || matches!(game.launch, LaunchSpec::Emulator { .. }) {
        return Some(at(PeerPartyBlock::Rom));
    }
    // An empty key counts as none (JS truthiness).
    if recomp_only_key(game).is_some_and(|key| !key.is_empty()) {
        return Some(at(PeerPartyBlock::Recomp));
    }
    if !game.installed {
        return Some(at(PeerPartyBlock::NotInstalled));
    }
    if game.install_dir.as_deref().is_none_or(str::is_empty) {
        return Some(at(PeerPartyBlock::NoFolder));
    }
    // An Xbox 360 game in Windows' backward-compatibility emulator is not a PC game PeerParty can carry.
    if is_xbox360_backward_compatible(game, None) {
        return Some(at_with(
            PeerPartyBlock::NoService,
            t_main("mainPeerParty.blocked.xbox360", None),
        ));
    }
    // Kernel anti-cheat that leaves no file in the folder (Call of Duty's Ricochet): known by the game's title.
    if let Some(kernel) = peer_party_kernel_anti_cheat(&game.title).filter(|k| !k.is_empty()) {
        return Some(at_with(
            PeerPartyBlock::AntiCheat,
            t_main(
                "mainPeerParty.blocked.kernelAntiCheat",
                Some(&translate_vars! { "kernel" => kernel }),
            ),
        ));
    }
    let tags = peer_party_block_tags(game);
    if !tags.is_empty() {
        return Some(at_with(
            PeerPartyBlock::Competitive,
            t_main(
                "mainPeerParty.blocked.competitiveTags",
                Some(&translate_vars! { "tags" => tags.join(", ") }),
            ),
        ));
    }
    if purpose == EligibilityPurpose::Lan && !peer_party_has_multiplayer(game) {
        return Some(at(PeerPartyBlock::NoMultiplayer));
    }
    // Valve Anti-Cheat leaves no files in the folder: Steam's store listing is the only sign of it.
    let vac = game
        .metadata
        .steam_tags
        .as_ref()
        .and_then(|steam| steam.vac);
    if vac == Some(true) {
        return Some(at_with(
            PeerPartyBlock::AntiCheat,
            t_main("mainPeerParty.blocked.vac", None),
        ));
    }
    if game.source == SourceId::Steam && vac.is_none() {
        return Some(at_with(
            PeerPartyBlock::AntiCheatUnknown,
            t_main("mainPeerParty.blocked.vacUnknown", None),
        ));
    }
    // Offline Mode has no multiplayer or service check to screen out online games, so a store whose anti-cheat leaves
    // no file in the folder (Battle.net: Blizzard's Warden) gives no sign to go by: unknown, which counts as
    // anti-cheat.
    if purpose == EligibilityPurpose::Offline && OFFLINE_UNKNOWN_STORES.contains(&game.source) {
        return Some(at_with(
            PeerPartyBlock::AntiCheatUnknown,
            t_main("mainPeerParty.blocked.storeAntiCheatUnknown", None),
        ));
    }
    None
}

/// The verdict for a game, from its record and (once scanned) its folder. `purpose` defaults to 'lan'.
pub fn peer_party_eligibility(
    game: &EligibilityGame,
    probe: Option<&PeerPartyProbe>,
    purpose: Option<EligibilityPurpose>,
) -> PeerPartyVerdict {
    let purpose = purpose.unwrap_or_default();
    let blocked = |block: PeerPartyBlock, reason: Option<String>| PeerPartyVerdict {
        blocked: Some(block),
        reason: Some(reason.unwrap_or_else(|| reason_for(block))),
        services: probe.map(|p| p.services.clone()).unwrap_or_default(),
        anti_cheat: probe.map(|p| p.anti_cheat.clone()).unwrap_or_default(),
        exe: probe.and_then(|p| p.exe.clone()),
        needs_scan: false,
    };
    if let Some(from_record) = metadata_block(game, Some(purpose)) {
        return blocked(from_record.block, Some(from_record.reason));
    }
    let Some(probe) = probe else {
        return PeerPartyVerdict {
            blocked: None,
            reason: None,
            services: Vec::new(),
            anti_cheat: Vec::new(),
            exe: None,
            needs_scan: true,
        };
    };
    if !probe.anti_cheat.is_empty() {
        return blocked(
            PeerPartyBlock::AntiCheat,
            Some(t_main(
                "mainPeerParty.blocked.antiCheatNamed",
                Some(&translate_vars! { "names" => probe.anti_cheat.join(", ") }),
            )),
        );
    }
    if probe.anti_cheat_error == Some(true) || !probe.anti_cheat_complete {
        return blocked(PeerPartyBlock::AntiCheatUnknown, None);
    }
    // An empty path counts as no program (JS truthiness).
    let Some(exe) = probe.exe.as_deref().filter(|exe| !exe.is_empty()) else {
        return blocked(PeerPartyBlock::NoExe, None);
    };
    if is_xbox360_backward_compatible(game, Some(exe)) {
        return blocked(
            PeerPartyBlock::NoService,
            Some(t_main("mainPeerParty.blocked.xbox360", None)),
        );
    }
    if purpose == EligibilityPurpose::Lan && probe.services.is_empty() {
        return blocked(PeerPartyBlock::NoService, None);
    }
    PeerPartyVerdict {
        blocked: None,
        reason: None,
        services: probe.services.clone(),
        anti_cheat: Vec::new(),
        exe: Some(exe.to_string()),
        needs_scan: false,
    }
}

/// Offline Mode: blocks of games it never applies to (not a PC game of this PC: another PC's game, an emulated game, a
/// recompilation, one not installed or with no known folder). Play starts these normally without a notice; every
/// other block (anti-cheat, an unknown anti-cheat answer, no program …) starts the game normally with a notice.
pub fn offline_falls_through(block: Option<PeerPartyBlock>) -> bool {
    matches!(
        block,
        Some(
            PeerPartyBlock::Remote
                | PeerPartyBlock::Rom
                | PeerPartyBlock::Recomp
                | PeerPartyBlock::NotInstalled
                | PeerPartyBlock::NoFolder
        )
    )
}
