//! Filters > Local Multiplayer: "All Local Multiplayer" (Steam's local multiplayer tags), then the player counts
//! (shown as a controller with the number above it).

use std::collections::HashSet;
use std::sync::LazyLock;

use playout_shared::translate_vars;
use playout_shared::types::Game;

use super::format::intl::js_trim;
use super::hltb::{hltb_bucket_of, hltb_hours};
use super::local_players::local_players_shown;
use crate::i18n::{t, tv};

pub const LOCAL_ALL: &str = "local-all";

/// One player count of the filter (`PLAYER_BANDS`): `min` to `max` players, both included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayerBand {
    pub id: &'static str,
    pub badge: &'static str,
    pub min: i64,
    /// `i64::MAX`: no upper end.
    pub max: i64,
}

impl PlayerBand {
    /// "3-4 Players", in the language shown.
    pub fn label(&self) -> String {
        tv("lib.players.band", translate_vars! { "players" => self.id })
    }
}

/// The player counts (labels read in the language shown).
pub const PLAYER_BANDS: &[PlayerBand] = &[
    PlayerBand {
        id: "2",
        badge: "2",
        min: 2,
        max: 2,
    },
    PlayerBand {
        id: "3-4",
        badge: "3-4",
        min: 3,
        max: 4,
    },
    PlayerBand {
        id: "5+",
        badge: "5+",
        min: 5,
        max: i64::MAX,
    },
];

/// The player bands before 0.9.88 ("2-4 Players", "4+ Players"), as saved in tabs: they become the band that replaced
/// each one ("3-4 Players", "5+ Players"). Any other id is itself.
fn renamed_player_band(id: &str) -> &str {
    match id {
        "2-4" => "3-4",
        "4+" => "5+",
        other => other,
    }
}

/// Steam tags that mark a game as played together on one PC (compared case-insensitively).
pub const LOCAL_MULTIPLAYER_TAGS: &[&str] = &[
    "4 Player Local",
    "Co-Op Campaign",
    "Local Co-Op",
    "Local Multiplayer",
    "Split Screen",
];

static LOCAL_TAGS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    LOCAL_MULTIPLAYER_TAGS
        .iter()
        .map(|t| t.to_lowercase())
        .collect()
});

/// One of `LOCAL_LENGTH_CHOICES`: a How Long To Beat length, as `HLTB_BUCKETS` ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalLengthChoice {
    pub id: &'static str,
    label_key: &'static str,
    pub buckets: &'static [&'static str],
}

impl LocalLengthChoice {
    /// "Party Games", in the language shown.
    pub fn label(&self) -> String {
        t(self.label_key)
    }
}

/// "All Local Multiplayer" games of a How Long To Beat length (lib/hltb.rs HLTB_BUCKETS ids): Party Games, short enough
/// for an evening or a few with friends (0-3 and 3-10 hours), and S.O. Games, long ones to play through with a
/// significant other (10 hours and more). A game without an HLTB time is in neither.
pub const LOCAL_LENGTH_CHOICES: &[LocalLengthChoice] = &[
    LocalLengthChoice {
        id: "party",
        label_key: "lib.players.party",
        buckets: &["h-0-3", "h-3-10"],
    },
    LocalLengthChoice {
        id: "so",
        label_key: "lib.players.so",
        buckets: &["h-10-20", "h-20-50", "h-50-100", "h-100"],
    },
];

/// A choice matched by the core's PeerParty list, not by a game's metadata (`LAN_PARTY`, `SPLIT_SCREEN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerPartyChoice {
    pub id: &'static str,
    label_key: &'static str,
}

impl PeerPartyChoice {
    /// "L.A.N. Party", in the language shown.
    pub fn label(&self) -> String {
        t(self.label_key)
    }
}

/// L.A.N. Party: the games the game page offers PeerParty for (LAN play). The core scans the games' folders for that,
/// so it matches by the ids the core sends (TabCardFilters.lan_party), never by a game's metadata alone.
pub const LAN_PARTY: PeerPartyChoice = PeerPartyChoice {
    id: "lan-party",
    label_key: "lib.players.lanParty",
};

/// PeerParty (called "Split-screen" up to 0.9.137, hence its id, which saved tabs hold): the games the game page offers
/// PeerParty split-screen for. PeerParty's split-screen copies join each other over the same LAN hook, so these are
/// L.A.N. Party's games, matched by the same ids the core sends. Old tabs that had Nucleus Co-op's choice on have this
/// one instead (the core's settings schema).
pub const SPLIT_SCREEN: PeerPartyChoice = PeerPartyChoice {
    id: "split-screen",
    label_key: "lib.players.splitScreen",
};

/// The choices matched by the core's PeerParty list (TabCardFilters.lan_party), not by a game's metadata.
pub fn is_peer_party_choice(id: &str) -> bool {
    id == LAN_PARTY.id || id == SPLIT_SCREEN.id
}

/// The choices this version knows (a tab saved with one since dropped, such as '1', loses it).
pub fn known_local_multiplayer_ids(ids: &[String]) -> Vec<String> {
    let mut known: Vec<String> = Vec::new();
    for id in ids {
        let id = renamed_player_band(id);
        let is_known = id == LOCAL_ALL
            || PLAYER_BANDS.iter().any(|b| b.id == id)
            || LOCAL_LENGTH_CHOICES.iter().any(|c| c.id == id)
            || is_peer_party_choice(id);
        if is_known && !known.iter().any(|k| k == id) {
            known.push(id.to_string());
        }
    }
    known
}

pub fn local_multiplayer_label(id: &str) -> String {
    if id == LOCAL_ALL {
        return t("lib.players.all");
    }
    if id == LAN_PARTY.id {
        return LAN_PARTY.label();
    }
    if id == SPLIT_SCREEN.id {
        return SPLIT_SCREEN.label();
    }
    if let Some(band) = PLAYER_BANDS.iter().find(|b| b.id == id) {
        return band.label();
    }
    if let Some(length) = LOCAL_LENGTH_CHOICES.iter().find(|c| c.id == id) {
        return length.label();
    }
    id.to_string()
}

/// Most players on one PC: LaunchBox's count (the game page's players badge).
pub fn local_player_count(game: &Game) -> Option<i64> {
    local_players_shown(&game.metadata)
}

/// Steam says the game is played together on one PC (one of LOCAL_MULTIPLAYER_TAGS).
pub fn has_local_multiplayer_tag(game: &Game) -> bool {
    game.metadata.steam_tags.as_ref().is_some_and(|st| {
        st.tags
            .iter()
            .any(|t| LOCAL_TAGS.contains(&js_trim(t).to_lowercase()))
    })
}

/// Whether a game falls under one Local Multiplayer choice (LOCAL_ALL, a PLAYER_BANDS id, or a LOCAL_LENGTH_CHOICES id:
/// All Local Multiplayer and that How Long To Beat length).
pub fn matches_local_multiplayer(game: &Game, id: &str) -> bool {
    if id == LOCAL_ALL {
        return has_local_multiplayer_tag(game);
    }
    // By the core's list of ids (lib/library_filter.rs), not by metadata.
    if is_peer_party_choice(id) {
        return false;
    }
    if let Some(length) = LOCAL_LENGTH_CHOICES.iter().find(|c| c.id == id) {
        let bucket = hltb_bucket_of(hltb_hours(game));
        return matches_local_multiplayer(game, LOCAL_ALL)
            && bucket.is_some_and(|bucket| length.buckets.iter().any(|b| *b == bucket));
    }
    let band = PLAYER_BANDS.iter().find(|b| b.id == id);
    let count = local_player_count(game);
    match (band, count) {
        (Some(band), Some(count)) => count >= band.min && count <= band.max,
        _ => false,
    }
}
