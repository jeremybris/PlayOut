// The overlay's Friends tab (docs/home-overlay.md, "Friends"): the user's Steam friends and what they play, read
// with the Steam Web API key and SteamID64 of Settings › Metadata (main/friends/steam-friends.ts). Messaging opens
// Steam's own chat (steam://friends/message/<id>); PlayOut has no chat of its own.

use anyhow::{anyhow, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::types::string_enum;

use crate::i18n::core::Translate;

string_enum! {
    /// Steam's `personastate`, as words the tab can show.
    FriendPresence {
        Offline => "offline",
        Online => "online",
        Busy => "busy",
        Away => "away",
        Snooze => "snooze",
        Trade => "trade",
        Play => "play",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamFriend {
    /// SteamID64: 17 digits.
    pub steam_id: String,
    pub name: String,
    /// Steam's CDN picture (https only); absent when Steam gave none or it was not an https Steam URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub presence: FriendPresence,
    /// The game being played (Steam's `gameextrainfo`); set only while the friend is online and in a game.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    /// Steam's `gameid` of that game (an app id, or a long id for a non-Steam shortcut).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
    /// When the friend was last online (Steam's `lastlogoff`, ms since the epoch); absent when Steam does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_online_at: Option<i64>,
}

string_enum! {
    /// Why the list could not be read: `no-credentials` (no key or SteamID64 in Settings), `private` (Steam answered
    /// 401: the friends list is not public), `key-refused` (403: Steam refused the key), `network` (anything else).
    FriendsErrorCode {
        NoCredentials => "no-credentials",
        Private => "private",
        KeyRefused => "key-refused",
        Network => "network",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FriendsError {
    pub code: FriendsErrorCode,
    /// A sentence for the user.
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamFriendsStatus {
    /// The friends Steam listed (empty on an error).
    pub friends: Vec<SteamFriend>,
    /// When this answer was read from Steam (ms since the epoch).
    pub fetched_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<FriendsError>,
}

/// The sentence for an error code, in the caller's language (tMain in main, t in the renderer). The overlay shows it
/// by `code` in its own language, so a message main wrote before a language change is never shown stale.
pub fn friends_error_text(code: FriendsErrorCode, t: &Translate) -> String {
    match code {
        FriendsErrorCode::NoCredentials => t("friends.errors.noCredentials", None),
        FriendsErrorCode::Private => t("friends.errors.private", None),
        FriendsErrorCode::KeyRefused => t("friends.errors.keyRefused", None),
        FriendsErrorCode::Network => t("friends.errors.network", None),
    }
}

/// A SteamID64: 17 digits.
pub static STEAM_ID64: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[0-9]{17}$").expect("static regex"));

/// Steam's chat with one friend, opened by Steam itself.
pub fn steam_chat_uri(steam_id: &str) -> Result<String> {
    if !STEAM_ID64.is_match(steam_id) {
        return Err(anyhow!("Not a SteamID64"));
    }
    Ok(format!("steam://friends/message/{steam_id}"))
}
