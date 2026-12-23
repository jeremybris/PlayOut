use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexMap;

use crate::i18n::core::js_trim;
use crate::types::Game;

/// Filters > Online Multiplayer, from the game's Steam tags (compared case-insensitively), A to Z: All Competitive
/// (Competitive, eSports, PvP, Team-Based and Massively Multiplayer), All Cooperative (Online Co-Op), All Online
/// Multiplayer (every tag here), then one choice per Steam tag: eSports, Massively Multiplayer (with MMO), PvP and Team
/// Based.
pub const ONLINE_ALL: &str = "online-all";

const MMO_TAGS: [&str; 2] = ["Massively Multiplayer", "MMO"];

/// The Steam tags each choice takes.
pub static ONLINE_TAGS: LazyLock<IndexMap<&'static str, Vec<&'static str>>> = LazyLock::new(|| {
    let mut tags: IndexMap<&'static str, Vec<&'static str>> = IndexMap::new();
    // 'pvp' keeps its id (saved tabs): All Competitive.
    let mut pvp = vec!["Competitive", "eSports", "PvP", "Team-Based"];
    pvp.extend(MMO_TAGS);
    tags.insert("pvp", pvp);
    tags.insert("coop", vec!["Online Co-Op"]);
    tags.insert("esports", vec!["eSports"]);
    tags.insert("mmo", MMO_TAGS.to_vec());
    tags.insert("versus", vec!["PvP"]);
    tags.insert("team", vec!["Team-Based"]);
    // All Online Multiplayer: every tag above, each once, in the order first met.
    let mut all: Vec<&'static str> = Vec::new();
    for tag in tags.values().flatten() {
        if !all.contains(tag) {
            all.push(tag);
        }
    }
    tags.insert(ONLINE_ALL, all);
    tags
});

/// One choice of the Online Multiplayer sub-menu (`ONLINE_CHOICES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnlineChoice {
    pub id: &'static str,
    pub label: &'static str,
}

/// The sub-menu's choices: All Online Multiplayer first, then the rest A to Z.
pub const ONLINE_CHOICES: &[OnlineChoice] = &[
    OnlineChoice {
        id: ONLINE_ALL,
        label: "All Online Multiplayer",
    },
    OnlineChoice {
        id: "pvp",
        label: "All Competitive",
    },
    OnlineChoice {
        id: "coop",
        label: "All Cooperative",
    },
    OnlineChoice {
        id: "esports",
        label: "eSports",
    },
    OnlineChoice {
        id: "mmo",
        label: "Massively Multiplayer",
    },
    OnlineChoice {
        id: "versus",
        label: "PvP",
    },
    OnlineChoice {
        id: "team",
        label: "Team Based",
    },
];

static LOWERED: LazyLock<IndexMap<&'static str, HashSet<String>>> = LazyLock::new(|| {
    ONLINE_TAGS
        .iter()
        .map(|(id, tags)| (*id, tags.iter().map(|t| t.to_lowercase()).collect()))
        .collect()
});

pub fn online_multiplayer_label(id: &str) -> String {
    if id == ONLINE_ALL {
        return "Online Multiplayer".to_string();
    }
    ONLINE_CHOICES
        .iter()
        .find(|c| c.id == id)
        .map(|c| c.label)
        .unwrap_or(id)
        .to_string()
}

/// The choices this version knows (a saved one it does not know is dropped).
pub fn known_online_multiplayer_ids(ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|id| ONLINE_CHOICES.iter().any(|c| c.id == id.as_str()))
        .cloned()
        .collect()
}

/// A game under Filters > Online Multiplayer > All Competitive. The in-game overlay never pauses one (as with a game
/// under an anti-cheat service): a suspended online game can be flagged by anti-cheat or dropped by its server.
pub fn is_competitive_online(game: &Game) -> bool {
    matches_online_multiplayer(game, "pvp")
}

/// Whether a game has one of a choice's Steam tags.
pub fn matches_online_multiplayer(game: &Game, id: &str) -> bool {
    let Some(wanted) = LOWERED.get(id) else {
        return false;
    };
    game.metadata.steam_tags.as_ref().is_some_and(|st| {
        st.tags
            .iter()
            .any(|t| wanted.contains(&js_trim(t).to_lowercase()))
    })
}
