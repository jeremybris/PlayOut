//! How hard a game is: Filters > Difficulty and the Edit sheet's Difficulty choice. Every game has one: the user's own
//! pick (a local edit, else the PlayOut cloud's: GameMetadata.difficulty, laid over by shared metadata_edit), else
//! the level a Steam tag gives it (TAG_DIFFICULTIES: Visual Novel = Story, Casual, Free to Play and Relaxing = Easy,
//! Souls-like and Difficult = Hard), else Medium. Nothing looks difficulty up on the web (no source PlayOut can read
//! without a browser has it).
//!
//! A game Steam tags Utilities (a tool, not a game) is labelled N/A (Tools) instead (TOOLS_DIFFICULTY): a label, not
//! a level. It is never a pick (DIFFICULTY_IDS, is_difficulty_id and picked_difficulty leave it out, so it is never
//! saved or sent to the cloud), no Filters > Difficulty level shows it, and the Difficulty sort puts it last.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::types::{string_enum, DifficultyLevel, Game};

pub type DifficultyId = DifficultyLevel;

/// The levels, easiest first (the Filters sub-menu's and the Edit sheet's order).
pub const DIFFICULTY_IDS: &[DifficultyId] = &[
    DifficultyLevel::Story,
    DifficultyLevel::Easy,
    DifficultyLevel::Medium,
    DifficultyLevel::Hard,
    DifficultyLevel::Impossible,
];

/// One entry of DIFFICULTIES: a level and its English name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DifficultyEntry {
    pub id: DifficultyId,
    pub label: &'static str,
}

pub const DIFFICULTIES: &[DifficultyEntry] = &[
    DifficultyEntry {
        id: DifficultyLevel::Story,
        label: "Story",
    },
    DifficultyEntry {
        id: DifficultyLevel::Easy,
        label: "Easy",
    },
    DifficultyEntry {
        id: DifficultyLevel::Medium,
        label: "Medium",
    },
    DifficultyEntry {
        id: DifficultyLevel::Hard,
        label: "Hard",
    },
    DifficultyEntry {
        id: DifficultyLevel::Impossible,
        label: "Impossible",
    },
];

/// The label-only "N/A (Tools)" a game tagged Utilities gets when nobody picked a level for it; never a pick.
pub const TOOLS_DIFFICULTY: &str = "tools";

string_enum! {
    /// A game's level as PlayOut labels it: a level, or N/A (Tools). Only DifficultyId is ever picked or sent to the
    /// cloud.
    EffectiveDifficulty {
        Story => "story",
        Easy => "easy",
        Medium => "medium",
        Hard => "hard",
        Impossible => "impossible",
        Tools => "tools",
    }
}

impl EffectiveDifficulty {
    /// Whether this is the N/A (Tools) label.
    pub fn is_tools(&self) -> bool {
        matches!(self, EffectiveDifficulty::Tools)
    }

    /// The level, or None for the N/A (Tools) label.
    pub fn level(&self) -> Option<DifficultyId> {
        match self {
            EffectiveDifficulty::Story => Some(DifficultyLevel::Story),
            EffectiveDifficulty::Easy => Some(DifficultyLevel::Easy),
            EffectiveDifficulty::Medium => Some(DifficultyLevel::Medium),
            EffectiveDifficulty::Hard => Some(DifficultyLevel::Hard),
            EffectiveDifficulty::Impossible => Some(DifficultyLevel::Impossible),
            EffectiveDifficulty::Tools => None,
        }
    }
}

impl From<DifficultyLevel> for EffectiveDifficulty {
    fn from(level: DifficultyLevel) -> Self {
        match level {
            DifficultyLevel::Story => EffectiveDifficulty::Story,
            DifficultyLevel::Easy => EffectiveDifficulty::Easy,
            DifficultyLevel::Medium => EffectiveDifficulty::Medium,
            DifficultyLevel::Hard => EffectiveDifficulty::Hard,
            DifficultyLevel::Impossible => EffectiveDifficulty::Impossible,
        }
    }
}

/// Whether a game's effective level is the N/A (Tools) label.
pub fn is_tools_difficulty(level: &str) -> bool {
    level == TOOLS_DIFFICULTY
}

/// A game without a pick: the middle of the scale, until the user says otherwise.
pub const DEFAULT_DIFFICULTY: DifficultyId = DifficultyLevel::Medium;

pub fn is_difficulty_id(value: &str) -> bool {
    DIFFICULTY_IDS.iter().any(|id| id.as_str() == value)
}

/// "Hard" for 'hard'; an unknown id as it is. The N/A (Tools) label is not a level, so it is not here: callers that
/// can meet it translate it themselves (lib.sections.difficulty.tools, gameDetail.edit.fields.difficulty.tools).
pub fn difficulty_label(id: &str) -> String {
    DIFFICULTIES
        .iter()
        .find(|d| d.id.as_str() == id)
        .map(|d| d.label.to_string())
        .unwrap_or_else(|| id.to_string())
}

/// One rule of TAG_DIFFICULTIES, and tag_difficulty's answer: a Steam tag and the level it gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TagDifficulty {
    pub tag: &'static str,
    pub level: EffectiveDifficulty,
}

/// Steam tags that set a game's level when nobody picked one (the user's rules), strongest first: a game with several
/// takes the first, so a Souls-like or Difficult game also tagged Casual is Hard. Compared case-insensitively.
/// Utilities (a tool, not a game) is the strongest: it labels the game N/A (Tools) whatever else it is tagged.
pub const TAG_DIFFICULTIES: &[TagDifficulty] = &[
    TagDifficulty {
        tag: "Utilities",
        level: EffectiveDifficulty::Tools,
    },
    TagDifficulty {
        tag: "Souls-like",
        level: EffectiveDifficulty::Hard,
    },
    TagDifficulty {
        tag: "Difficult",
        level: EffectiveDifficulty::Hard,
    },
    TagDifficulty {
        tag: "Visual Novel",
        level: EffectiveDifficulty::Story,
    },
    TagDifficulty {
        tag: "Casual",
        level: EffectiveDifficulty::Easy,
    },
    TagDifficulty {
        tag: "Free to Play",
        level: EffectiveDifficulty::Easy,
    },
    TagDifficulty {
        tag: "Relaxing",
        level: EffectiveDifficulty::Easy,
    },
];

/// JavaScript's `text.trim()` (its white space is not Rust's: U+FEFF is, U+0085 is not).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(
            c,
            '\u{0009}'..='\u{000d}'
                | ' '
                | '\u{00a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

/// The level and the Steam tag that gives it to the game, or None when none of TAG_DIFFICULTIES' tags is on it.
pub fn tag_difficulty(game: &Game) -> Option<TagDifficulty> {
    let tags: HashSet<String> = game
        .metadata
        .steam_tags
        .as_ref()
        .map(|steam_tags| steam_tags.tags.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|t| js_trim(t).to_lowercase())
        .collect();
    if tags.is_empty() {
        return None;
    }
    TAG_DIFFICULTIES
        .iter()
        .find(|rule| tags.contains(&rule.tag.to_lowercase()))
        .copied()
}

/// The user's (or the cloud's) pick for the game, without the Medium default. None when there is none, or for a
/// level this version does not know. Pass the game as shown (the edits laid over it). There is no "level or Medium"
/// helper: a card looks at every copy's pick before falling back to DEFAULT_DIFFICULTY (lib/libraryFilter.ts).
pub fn picked_difficulty(game: &Game) -> Option<DifficultyId> {
    // A level this version does not know never gets this far: GameMetadata.difficulty holds a DifficultyLevel.
    let level = game.metadata.difficulty?;
    is_difficulty_id(level.as_str()).then_some(level)
}
