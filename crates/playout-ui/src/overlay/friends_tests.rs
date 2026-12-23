use playout_shared::friends::{FriendPresence, SteamFriend};

use super::friends::{
    ago_text, friend_sections, initial_of, last_online_text, presence_word, updated_text,
};

fn f(steam_id: &str, name: &str) -> SteamFriend {
    SteamFriend {
        steam_id: steam_id.to_string(),
        name: name.to_string(),
        avatar_url: None,
        presence: FriendPresence::Online,
        game: None,
        game_id: None,
        last_online_at: None,
    }
}

fn names(friends: &[SteamFriend]) -> Vec<&str> {
    friends.iter().map(|x| x.name.as_str()).collect()
}

#[test]
fn friend_sections_put_friends_in_a_game_first_other_online_states_next_offline_last() {
    let sections = friend_sections(&[
        SteamFriend {
            game: Some("Hades II".into()),
            ..f("1", "zed")
        },
        SteamFriend {
            game: Some("Helldivers 2".into()),
            presence: FriendPresence::Away,
            ..f("2", "Amy")
        },
        SteamFriend {
            presence: FriendPresence::Busy,
            ..f("3", "bob")
        },
        SteamFriend {
            presence: FriendPresence::Play,
            ..f("4", "Ann")
        },
        SteamFriend {
            presence: FriendPresence::Offline,
            last_online_at: Some(1000),
            ..f("5", "Old")
        },
        SteamFriend {
            presence: FriendPresence::Offline,
            last_online_at: Some(5000),
            ..f("6", "New")
        },
        SteamFriend {
            presence: FriendPresence::Offline,
            ..f("7", "Unknown")
        },
    ]);
    assert_eq!(names(&sections.playing), ["Amy", "zed"]);
    assert_eq!(names(&sections.online), ["Ann", "bob"]);
    assert_eq!(names(&sections.offline), ["New", "Old", "Unknown"]);
}

#[test]
fn friend_sections_word_every_status() {
    let words: Vec<String> = [
        FriendPresence::Online,
        FriendPresence::Busy,
        FriendPresence::Away,
        FriendPresence::Snooze,
        FriendPresence::Trade,
        FriendPresence::Play,
        FriendPresence::Offline,
    ]
    .into_iter()
    .map(presence_word)
    .collect();
    assert_eq!(
        words,
        [
            "Online",
            "Busy",
            "Away",
            "Snooze",
            "Looking to trade",
            "Looking to play",
            "Offline"
        ]
    );
}

#[test]
fn friend_sections_say_how_long_ago() {
    assert_eq!(ago_text(30_000), "just now");
    assert_eq!(ago_text(25 * 60_000), "25 min ago");
    assert_eq!(ago_text(3 * 3_600_000 + 59 * 60_000), "3 h ago");
    assert_eq!(ago_text(26 * 3_600_000), "1 day ago");
    assert_eq!(ago_text(40 * 86_400_000), "40 days ago");
    let now = 10 * 86_400_000;
    let seen = SteamFriend {
        last_online_at: Some(now - 3 * 3_600_000),
        ..f("1", "a")
    };
    assert_eq!(last_online_text(&seen, now), "Last online 3 h ago");
    let unknown = SteamFriend {
        presence: FriendPresence::Offline,
        ..f("1", "a")
    };
    assert_eq!(last_online_text(&unknown, now), "Offline");
    assert_eq!(updated_text(now, now + 2000), "Updated just now");
    assert_eq!(updated_text(now, now + 12_000), "Updated 12 s ago");
    assert_eq!(updated_text(now, now + 3 * 60_000), "Updated 3 min ago");
}

#[test]
fn friend_sections_draw_an_initial_for_a_friend_without_a_picture() {
    assert_eq!(initial_of(" kestrel"), "K");
    assert_eq!(initial_of(""), "?");
}
