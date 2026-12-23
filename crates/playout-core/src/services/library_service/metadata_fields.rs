//! GameMetadata field by field: TS merged metadata by looping over an object's keys (part of library_service.rs).

use indexmap::IndexMap;
use playout_shared::types::{
    DifficultyLevel, GameMetadata, GameMetadataAchievements, GameMetadataCoverMissing,
    GameMetadataCurrentPlayers, GameMetadataHltb, GameMetadataLaunchboxGenres, GameMetadataLinks,
    GameMetadataLocalPlayers, GameMetadataNameMatchChecked, GameMetadataRematchTried,
    GameMetadataReviewScore, GameMetadataScrapeMissed, GameMetadataSteamScreenshots,
    GameMetadataSteamTags, GameMetadataStorage, GameRecompInfo,
};
use serde_json::Value;

/// What JS asks of a field's value before it merges it.
trait FieldValue {
    /// `Array.isArray(value) && value.length === 0`.
    fn is_empty_list(&self) -> bool {
        false
    }

    /// An empty list or an empty string: as good as absent.
    fn is_blank(&self) -> bool {
        self.is_empty_list()
    }
}

impl FieldValue for String {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}

impl FieldValue for Vec<String> {
    fn is_empty_list(&self) -> bool {
        self.is_empty()
    }
}

/// A field this version does not know (GameMetadata.unknown).
impl FieldValue for Value {
    fn is_empty_list(&self) -> bool {
        self.as_array().is_some_and(Vec::is_empty)
    }

    fn is_blank(&self) -> bool {
        self.is_null() || self.is_empty_list() || self.as_str() == Some("")
    }
}

// GameMetadataPeakPlayers is GameMetadataCurrentPlayers under another name.
macro_rules! plain_values {
    ($($ty:ty),* $(,)?) => {
        $(impl FieldValue for $ty {})*
    };
}

plain_values!(
    f64,
    i64,
    DifficultyLevel,
    GameMetadataAchievements,
    GameMetadataCoverMissing,
    GameMetadataCurrentPlayers,
    GameMetadataHltb,
    GameMetadataLaunchboxGenres,
    GameMetadataLinks,
    GameMetadataLocalPlayers,
    GameMetadataNameMatchChecked,

    GameMetadataRematchTried,
    GameMetadataReviewScore,
    GameMetadataScrapeMissed,
    GameMetadataSteamScreenshots,
    GameMetadataSteamTags,
    GameMetadataStorage,
    GameRecompInfo,
    IndexMap<String, String>,
);

macro_rules! metadata_fields {
    ($($field:ident => $key:literal),* $(,)?) => {
        /// Lay `update`'s fields over `next`: an empty list never replaces anything, and a field `next` already has is
        /// only replaced when `overwrite`.
        pub(super) fn apply_fields(next: &mut GameMetadata, update: GameMetadata, overwrite: bool) {
            // Every field by name: one added to GameMetadata must be added to the list below.
            let GameMetadata { $($field,)* unknown } = update;
            $(
                if let Some(value) = $field {
                    let empty = next.$field.as_ref().is_none_or(FieldValue::is_blank);
                    if !value.is_empty_list() && (overwrite || empty) {
                        next.$field = Some(value);
                    }
                }
            )*
            for (key, value) in unknown {
                let empty = next.unknown.get(&key).is_none_or(FieldValue::is_blank);
                if !value.is_null() && !value.is_empty_list() && (overwrite || empty) {
                    next.unknown.insert(key, value);
                }
            }
        }

        /// `{ ...from, ...target }`: only the fields `target` does not have.
        pub(super) fn fill_missing_fields(target: &mut GameMetadata, from: &GameMetadata) {
            $(
                if target.$field.is_none() {
                    target.$field.clone_from(&from.$field);
                }
            )*
            for (key, value) in &from.unknown {
                if !target.unknown.contains_key(key) {
                    target.unknown.insert(key.clone(), value.clone());
                }
            }
        }

        /// Whether the field named `key` (its name in library.json) is set.
        pub(super) fn has_field(metadata: &GameMetadata, key: &str) -> bool {
            match key {
                $($key => metadata.$field.is_some(),)*
                _ => metadata.unknown.contains_key(key),
            }
        }

        /// `delete metadata[key]`.
        pub(super) fn clear_field(metadata: &mut GameMetadata, key: &str) {
            match key {
                $($key => metadata.$field = None,)*
                _ => {
                    metadata.unknown.shift_remove(key);
                }
            }
        }
    };
}

metadata_fields! {
    description => "description",
    short_description => "shortDescription",
    release_date => "releaseDate",
    developers => "developers",
    publishers => "publishers",
    genres => "genres",
    tags => "tags",
    rating => "rating",
    players => "players",
    name_match_rules => "nameMatchRules",
    name_match_checked => "nameMatchChecked",
    rematch => "rematch",
    rematch_tried => "rematchTried",
    scrape_missed => "scrapeMissed",
    cover_missing => "coverMissing",
    hltb => "hltb",
    local_players => "localPlayers",
    launchbox_genres => "launchboxGenres",
    recomp => "recomp",
    review_score => "reviewScore",
    steam_tags => "steamTags",
    difficulty => "difficulty",
    achievements => "achievements",
    current_players => "currentPlayers",
    peak_players => "peakPlayers",
    steam_screenshots => "steamScreenshots",
    storage => "storage",
    links => "links",
    sources => "sources",
    updated_at => "updatedAt",
}
