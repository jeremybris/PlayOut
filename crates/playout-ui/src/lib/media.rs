//! Media URL helpers. `Game.media` already contains opaque image URLs (media:// from the core, https:// in the mock);
//! custom user art is applied by the core, so the UI never looks at `user.custom_media`.
//!
//! The URLs are the API's own: wrap them in `assets::media_url` / `css_url` where they go into the page.

use playout_shared::types::Game;

/// Portrait 2:3 cover, or `None` when none is cached.
pub fn cover_url(game: &Game) -> Option<String> {
    non_empty(game.media.cover.as_deref())
}

/// Wide hero art; falls back to the first screenshot, then to the cover.
pub fn hero_url(game: &Game) -> Option<String> {
    non_empty(game.media.hero.as_deref())
        .or_else(|| screenshot_urls(game).into_iter().next())
        .or_else(|| cover_url(game))
}

/// Transparent logo, or `None` (callers render the title text instead).
pub fn logo_url(game: &Game) -> Option<String> {
    non_empty(game.media.logo.as_deref())
}

/// Small square icon, falling back to the cover.
pub fn icon_url(game: &Game) -> Option<String> {
    non_empty(game.media.icon.as_deref()).or_else(|| cover_url(game))
}

/// Screenshot URLs (never empty entries).
pub fn screenshot_urls(game: &Game) -> Vec<String> {
    game.media
        .screenshots
        .iter()
        .flatten()
        .filter(|url| !url.is_empty())
        .cloned()
        .collect()
}

/// True when the hero should be drawn from a blurred cover because no wide art exists.
pub fn hero_is_cover_fallback(game: &Game) -> bool {
    non_empty(game.media.hero.as_deref()).is_none() && screenshot_urls(game).is_empty()
}

fn non_empty(url: Option<&str>) -> Option<String> {
    url.filter(|url| !url.is_empty()).map(str::to_string)
}
