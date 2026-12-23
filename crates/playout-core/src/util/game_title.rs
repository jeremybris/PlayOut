//! Port of `src/main/util/game-title.ts`.

use playout_shared::types::Game;

use super::text::js_trim;

/// The user-facing title: the user's override when set, else the scanned/scraped title (as the UI shows it).
pub fn display_title(game: &Game) -> String {
    match game.user.title_override.as_deref().map(js_trim) {
        Some(title) if !title.is_empty() => title.to_string(),
        _ => game.title.clone(),
    }
}
