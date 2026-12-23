//! PORT-NOTE: `renderToStaticMarkup` on a mocked store is the component's first render on the real one here: the
//! rendered elements are read before any effect ran (so `watch` never asks the API).

#[allow(dead_code)]
#[path = "../components/console_icon_tests/page.rs"]
mod page;

use std::sync::Arc;

use dioxus::prelude::*;
use playout_shared::friends::{FriendPresence, SteamFriend, SteamFriendsStatus};

use self::page::{page_test, El, Page};
use super::friends::friend_sections;
use super::friends_store::{FriendsStoreState, FRIENDS_STORE};
use super::friends_tab::{FriendList, FriendsTab, OFFLINE_PAGE};
use crate::api::mock::friends::{create_friends_mock, FriendsMockDeps, MockFriendsMode};
use crate::rt;
use crate::store::Shared;

/// `Date.UTC(2026, 10, 25, 12)`.
const NOW: i64 = 1_795_608_000_000;

async fn mock_status(mode: Option<MockFriendsMode>) -> SteamFriendsStatus {
    let mock = create_friends_mock(FriendsMockDeps {
        mode,
        close_overlay: Arc::new(|| Box::pin(async { Ok(()) })),
        now: Some(Arc::new(|| NOW)),
        log: None,
    });
    mock.api
        .get_steam_friends(None)
        .await
        .expect("the mock always answers")
}

fn tab(status: Option<SteamFriendsStatus>, busy: bool) -> El {
    let mut page = Page::new(|| {
        rsx! {
            FriendsTab {}
        }
    });
    page.run(|| {
        // "Updated n s ago" reads the clock: the mock's answers are read at NOW.
        rt::set_system_time(NOW);
        FRIENDS_STORE.set_state(|s| {
            *s = FriendsStoreState {
                status: status.map(Shared::new),
                busy,
            };
        });
    });
    page.render();
    page.host()
}

fn list(friends: &[SteamFriend]) -> El {
    let sections = friend_sections(friends);
    Page::mount(move || {
        rsx! {
            FriendList { sections: sections.clone(), now: NOW }
        }
    })
    .host()
}

/// The section titles and their counts, in order.
fn heads(host: &El) -> Vec<String> {
    host.all(&|el| el.has_class("ov-friends__head"))
        .iter()
        .map(|head| {
            let title = head.class("ov-group__title").expect("a title").text();
            let count = head.class("ov-friends__count").expect("a count").text();
            format!("{title} {count}")
        })
        .collect()
}

#[test]
fn shows_the_mock_friends_in_playing_online_and_offline_offline_folded() {
    page_test(async {
        let host = tab(Some(mock_status(None).await), false);
        let text = host.text();
        assert_eq!(heads(&host), ["Playing 3", "Online 5", "Offline 5"]);
        // Playing: name and game, by name.
        assert!(text.find("Aurora").expect("Aurora") < text.find("Kestrel").expect("Kestrel"));
        assert!(text.contains("Helldivers 2"));
        assert!(text.contains("Stardew Valley"));
        // Online: the status words.
        for word in ["Online", "Busy", "Away", "Snooze", "Looking to play"] {
            assert!(
                host.first(|el| el.tag == "span" && el.text() == word)
                    .is_some(),
                "{word}"
            );
        }
        // Offline: folded behind a button, so none of them is drawn yet.
        assert!(text.contains("Show offline friends (5)"));
        assert!(!text.contains("Last online"));
        assert!(text.contains("Updated just now"));
        assert!(text.contains("Message"));
        // Pictures only from Steam's https CDN, lazily.
        let picture = host.first(|el| el.tag == "img").expect("a picture");
        assert!(picture
            .attr("src")
            .is_some_and(|src| src.starts_with("https://avatars.steamstatic.com/")));
        assert_eq!(picture.attr("alt"), Some(""));
        assert_eq!(picture.attr("loading"), Some("lazy"));
    });
}

#[test]
fn shows_offline_friends_with_their_last_online_time_when_nobody_is_online() {
    page_test(async {
        let status = mock_status(None).await;
        let offline: Vec<SteamFriend> = status
            .friends
            .into_iter()
            .filter(|f| f.presence == FriendPresence::Offline)
            .collect();
        let host = list(&offline);
        let text = host.text();
        assert_eq!(heads(&host), ["Offline 5"]);
        assert!(text.contains("Last online 25 min ago"));
        assert!(text.contains("Last online 3 h ago"));
        assert!(text.contains("Last online 40 days ago"));
    });
}

#[test]
fn draws_a_long_offline_list_a_page_at_a_time() {
    page_test(async {
        let offline: Vec<SteamFriend> = (0..230_i64)
            .map(|i| SteamFriend {
                steam_id: format!("765611980{i:08}"),
                name: format!("Friend {i:03}"),
                avatar_url: None,
                presence: FriendPresence::Offline,
                game: None,
                game_id: None,
                last_online_at: Some(NOW - (i + 1) * 60_000),
            })
            .collect();
        let host = list(&offline);
        assert_eq!(
            host.all(&|el| el.has_class("ov-friend")).len(),
            OFFLINE_PAGE
        );
        assert!(host.text().contains(&format!("Show {OFFLINE_PAGE} more")));
    });
}

#[test]
fn says_it_is_loading_that_there_are_no_friends_or_why_the_list_could_not_be_read() {
    page_test(async {
        assert!(tab(None, true)
            .text()
            .contains("Loading your Steam friends"));
        let empty = mock_status(Some(MockFriendsMode::Empty)).await;
        assert!(tab(Some(empty), false).text().contains("No Steam friends"));
        let private = mock_status(Some(MockFriendsMode::Private)).await;
        let private = tab(Some(private), false).text();
        assert!(private.contains("set Friends List to Public"));
        assert!(!private.contains("No Steam friends"));
        let nokey = mock_status(Some(MockFriendsMode::Nokey)).await;
        let nokey = tab(Some(nokey), false).text();
        assert!(nokey.contains("Add your Steam Web API key and SteamID64"));
        // Without a key there is nothing to be "updated".
        assert!(!nokey.contains("Updated"));
    });
}
