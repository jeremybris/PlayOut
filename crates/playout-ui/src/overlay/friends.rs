//! The Friends tab's sections and words (docs/home-overlay.md, "Friends"): pure, so they are tested without a page.
//! Playing: online friends in a game; Online: every other online state (busy, away, snooze, looking to trade or to
//! play); Offline: the rest, most recently online first.

use std::cmp::Ordering;

use icu_collator::CollatorBorrowed;
use playout_shared::friends::{FriendPresence, SteamFriend};
use playout_shared::translate_vars;

use crate::i18n::{t, tv};
use crate::lib::format::intl::system_locale;
use crate::lib::platforms::{base_collator, locale_compare};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FriendSections {
    pub playing: Vec<SteamFriend>,
    pub online: Vec<SteamFriend>,
    pub offline: Vec<SteamFriend>,
}

fn by_name(collator: &CollatorBorrowed<'_>, a: &SteamFriend, b: &SteamFriend) -> Ordering {
    collator
        .compare(&a.name, &b.name)
        .then_with(|| locale_compare(&a.steam_id, &b.steam_id))
}

/// The game a friend plays, when Steam names one.
pub fn game_of(friend: &SteamFriend) -> Option<&str> {
    friend.game.as_deref().filter(|game| !game.is_empty())
}

pub fn friend_sections(friends: &[SteamFriend]) -> FriendSections {
    let mut sections = FriendSections::default();
    for f in friends {
        if f.presence == FriendPresence::Offline {
            sections.offline.push(f.clone());
        } else if game_of(f).is_some() {
            sections.playing.push(f.clone());
        } else {
            sections.online.push(f.clone());
        }
    }
    // `localeCompare(b, undefined, { sensitivity: 'base' })`: one collator for the three lists.
    let collator = base_collator(Some(system_locale()));
    sections.playing.sort_by(|a, b| by_name(&collator, a, b));
    sections.online.sort_by(|a, b| by_name(&collator, a, b));
    // Most recently online first; friends Steam gives no time for go last, by name.
    sections.offline.sort_by(|a, b| {
        b.last_online_at
            .unwrap_or(0)
            .cmp(&a.last_online_at.unwrap_or(0))
            .then_with(|| by_name(&collator, a, b))
    });
    sections
}

/// A status in the current language (built per call, so a language change shows at the next render).
pub fn presence_word(presence: FriendPresence) -> String {
    match presence {
        FriendPresence::Offline => t("overlay.friends.presence.offline"),
        FriendPresence::Online => t("overlay.friends.presence.online"),
        FriendPresence::Busy => t("overlay.friends.presence.busy"),
        FriendPresence::Away => t("overlay.friends.presence.away"),
        FriendPresence::Snooze => t("overlay.friends.presence.snooze"),
        FriendPresence::Trade => t("overlay.friends.presence.trade"),
        FriendPresence::Play => t("overlay.friends.presence.play"),
    }
}

/// "3 h ago", "25 min ago", "2 days ago", "just now".
pub fn ago_text(ms: i64) -> String {
    let s = ms.div_euclid(1000).max(0);
    if s < 60 {
        return t("overlay.friends.ago.justNow");
    }
    let min = s / 60;
    if min < 60 {
        return tv(
            "overlay.friends.ago.minutes",
            translate_vars! { "count" => min },
        );
    }
    let h = min / 60;
    if h < 24 {
        return tv(
            "overlay.friends.ago.hours",
            translate_vars! { "count" => h },
        );
    }
    tv(
        "overlay.friends.ago.days",
        translate_vars! { "count" => h / 24 },
    )
}

/// An offline friend's detail line: "Last online 3 h ago", or "Offline" when Steam gives no time.
pub fn last_online_text(friend: &SteamFriend, now: i64) -> String {
    match friend.last_online_at.filter(|at| *at != 0) {
        Some(at) => tv(
            "overlay.friends.lastOnline",
            translate_vars! { "ago" => ago_text(now - at) },
        ),
        None => t("overlay.friends.presence.offline"),
    }
}

/// The tab's freshness line: "Updated just now", "Updated 12 s ago", "Updated 3 min ago".
pub fn updated_text(fetched_at: i64, now: i64) -> String {
    let s = (now - fetched_at).div_euclid(1000).max(0);
    if s < 5 {
        return t("overlay.friends.updatedJustNow");
    }
    if s < 60 {
        return tv(
            "overlay.friends.updatedSeconds",
            translate_vars! { "count" => s },
        );
    }
    tv(
        "overlay.friends.updated",
        translate_vars! { "ago" => ago_text(now - fetched_at) },
    )
}

/// What JS `trim()` strips: a byte order mark counts as white space there, U+0085 does not.
fn is_js_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// The first letter of a name, for a friend without a picture.
pub fn initial_of(name: &str) -> String {
    match name.trim_start_matches(is_js_space).chars().next() {
        Some(first) => first.to_uppercase().collect(),
        None => "?".to_string(),
    }
}
