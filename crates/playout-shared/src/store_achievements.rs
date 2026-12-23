//! Achievements of GOG and Epic Games games, read with the store's account signed in to PlayOut (main
//! achievements/gog.rs, achievements/epic.rs). The game's `metadata.sources[<store>_ACHIEVEMENTS_SOURCE]` is the
//! store's id of the game (GOG's product id, Epic's sandbox id) once the store gave its counts, or
//! STORE_ACHIEVEMENTS_NONE once the store answered that the game has none: for GOG its achievement list was empty and
//! its public product page lists no achievements either; for Epic the game's public achievement definitions state
//! none. Signed out or a failed request never set the mark.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::types::{Game, SourceId};

pub const GOG_ACHIEVEMENTS_SOURCE: &str = "gog-achievements";
pub const EPIC_ACHIEVEMENTS_SOURCE: &str = "epic-achievements";
pub const STORE_ACHIEVEMENTS_NONE: &str = "none";

/// The `metadata.sources` key of a store's own achievements: GOG_ACHIEVEMENTS_SOURCE or EPIC_ACHIEVEMENTS_SOURCE.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StoreAchievementsSource {
    #[serde(rename = "gog-achievements")]
    Gog,
    #[serde(rename = "epic-achievements")]
    Epic,
}

impl StoreAchievementsSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Gog => GOG_ACHIEVEMENTS_SOURCE,
            Self::Epic => EPIC_ACHIEVEMENTS_SOURCE,
        }
    }
}

impl fmt::Display for StoreAchievementsSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StoreAchievementsSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            GOG_ACHIEVEMENTS_SOURCE => Ok(Self::Gog),
            EPIC_ACHIEVEMENTS_SOURCE => Ok(Self::Epic),
            other => Err(format!("unknown store achievements source: {other}")),
        }
    }
}

/// So comparisons with GOG_ACHIEVEMENTS_SOURCE / EPIC_ACHIEVEMENTS_SOURCE read as in the original.
impl PartialEq<str> for StoreAchievementsSource {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for StoreAchievementsSource {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// JavaScript's `String.prototype.trim`: its white space includes U+FEFF and leaves U+0085 out, unlike
/// `char::is_whitespace`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// `/^[A-Za-z0-9_-]{1,128}$/`
fn is_sandbox_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The Epic sandbox id (namespace) of an Epic game, which its achievements are read by; None without one.
pub fn epic_sandbox_of(game: &Game) -> Option<String> {
    if game.source != SourceId::Epic {
        return None;
    }
    let id = game.extra.as_ref()?.get("epicNamespace")?.as_str()?;
    let id = js_trim(id);
    is_sandbox_id(id).then(|| id.to_string())
}

/// The store whose own achievements a game shows; None: none of these.
/// - A GOG game without a Steam app id: GOG's. A GOG game PlayOut knows the Steam app id of keeps Steam's.
/// - An Epic game with its sandbox id: Epic's, also when PlayOut knows a Steam app id for it. Play starts the Epic
///   copy, so Epic's achievements are the ones the play earns (Steam's would be another copy's).
pub fn store_achievements_source(game: &Game) -> Option<StoreAchievementsSource> {
    if game.source == SourceId::Epic {
        return epic_sandbox_of(game).map(|_| StoreAchievementsSource::Epic);
    }
    if game.source != SourceId::Gog {
        return None;
    }
    // A GOG game PlayOut knows the Steam app id of keeps Steam's achievements (the Steam scan reads it).
    let has_steam_app_id = game
        .extra
        .as_ref()
        .is_some_and(|extra| extra.contains_key("steamAppId"));
    (!has_steam_app_id).then_some(StoreAchievementsSource::Gog)
}

/// A GOG or Epic game its store says has no achievements, so its page leaves the Achievements stat out. Counts on the
/// card always win.
pub fn known_without_store_achievements(game: &Game) -> bool {
    if game.metadata.achievements.is_some() {
        return false;
    }
    let Some(source) = store_achievements_source(game) else {
        return false;
    };
    game.metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(source.as_str()))
        .is_some_and(|mark| mark == STORE_ACHIEVEMENTS_NONE)
}
