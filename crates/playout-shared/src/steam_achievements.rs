use crate::types::Game;

/// `metadata.sources` key PlayOut sets to STEAM_ACHIEVEMENTS_NONE when Steam itself answered that the game's app has no
/// achievements (main achievements/steam.rs steam_achievement_count: its achievement list is empty). Signed out, a
/// refused key or a failed request never set it: those are not Steam's answer about the game.
pub const STEAM_ACHIEVEMENTS_SOURCE: &str = "steam-achievements";
pub const STEAM_ACHIEVEMENTS_NONE: &str = "none";

/// A game Steam says has no achievements, so its page leaves the Achievements stat out. Counts on the card (a later
/// answer, or another provider's) always win.
pub fn known_without_steam_achievements(game: &Game) -> bool {
    if game.metadata.achievements.is_some() {
        return false;
    }
    game.metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(STEAM_ACHIEVEMENTS_SOURCE))
        .is_some_and(|mark| mark == STEAM_ACHIEVEMENTS_NONE)
}
