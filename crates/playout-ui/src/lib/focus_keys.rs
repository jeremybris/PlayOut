//! Focus key conventions shared by components and screens. Modals prefix their children with their own focus key
//! ('settings:...'). The port of lib/focusKeys.ts.

use playout_shared::types::InstallQueueEntry;

/// Focus key of a GameCard: 'card:<rowId>:<gameId>'. Screens use it to restore focus to a specific card.
pub fn card_focus_key(row_id: &str, game_id: &str) -> String {
    format!("card:{row_id}:{game_id}")
}

/// Focus key of the AddGamesTile in a row.
pub fn add_games_tile_focus_key(row_id: &str) -> String {
    card_focus_key(row_id, "add-games")
}

/// Focus key of a Row container: 'row:<id>'. `set_focus(&row_focus_key(id))` lands on the row's remembered card.
pub fn row_focus_key(id: &str) -> String {
    format!("row:{id}")
}

/// What [`parse_card_focus_key`] reads from a card's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardFocusKey {
    pub row_id: String,
    pub game_id: String,
}

/// Parse a card focus key back into its row id and game id, or `None` for any other key.
pub fn parse_card_focus_key(key: Option<&str>) -> Option<CardFocusKey> {
    let rest = key?.strip_prefix("card:")?;
    // Row ids may contain one colon ('platform:steam'); game ids contain colons too ('steam:620',
    // 'rom:snes:hash'), so the split point is the first colon after an optional 'platform:' prefix.
    let from = if rest.starts_with("platform:") {
        "platform:".len()
    } else {
        0
    };
    let row_end = from + rest[from..].find(':')?;
    if row_end == 0 {
        return None;
    }
    Some(CardFocusKey {
        row_id: rest[..row_end].to_string(),
        game_id: rest[row_end + 1..].to_string(),
    })
}

/// A DownloadQueueList row's focus key: its title (`info`, no action) or one of its buttons (`pause`, `up`, `down`,
/// `remove`).
pub fn download_queue_row_key(list_key: &str, game_id: &str, part: &str) -> String {
    format!("{list_key}:{game_id}:{part}")
}

/// A DownloadQueueList's "Pause all" / "Resume all" button above its rows.
pub fn download_queue_all_key(list_key: &str) -> String {
    format!("{list_key}:pause-all")
}

/// An empty DownloadQueueList's "No downloads" line: a focus stop of its own, so focus that entered the list (the
/// overlay's Downloads tab opened on an empty queue, or the last row went while focused) rests somewhere visible.
pub fn download_queue_empty_key(list_key: &str) -> String {
    format!("{list_key}:empty")
}

/// Where focus may safely land in a DownloadQueueList keyed `list_key`: the first row's title (focusable, it does
/// nothing on A), so a press right after opening never stops or reorders a download. `None` while it is empty.
pub fn download_queue_safe_focus_key(
    list_key: &str,
    entries: &[InstallQueueEntry],
) -> Option<String> {
    let first = entries.first()?;
    Some(download_queue_row_key(list_key, &first.game_id, "info"))
}
