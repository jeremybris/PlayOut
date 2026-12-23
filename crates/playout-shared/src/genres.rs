use crate::types::{Game, SourceId};

/// The genres PlayOut shows and filters a game by. A ROM game: its LaunchBox Games Database genres
/// (metadata.launchboxGenres), else, when LaunchBox has none for it or could not be reached yet, its scraped genres
/// (metadata.genres) as before. Any other game (Steam, GOG, Epic, ...): its scraped genres.
pub fn game_genres(game: &Game) -> Vec<String> {
    let meta = &game.metadata;
    if game.source == SourceId::Rom {
        let from_launch_box: Option<Vec<String>> = meta
            .launchbox_genres
            .as_ref()
            .and_then(|launchbox| launchbox.genres.as_ref())
            .map(|genres| {
                genres
                    .iter()
                    .filter(|g| !js_trim(g).is_empty())
                    .cloned()
                    .collect()
            });
        if let Some(genres) = from_launch_box {
            if !genres.is_empty() {
                return genres;
            }
        }
    }
    meta.genres.clone().unwrap_or_default()
}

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
