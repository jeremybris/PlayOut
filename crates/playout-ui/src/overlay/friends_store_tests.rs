use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use futures::channel::oneshot;
use playout_shared::api::{ApiError, ApiResult, GetSteamFriendsOptions};
use playout_shared::friends::{FriendPresence, FriendsErrorCode, SteamFriend, SteamFriendsStatus};

use super::friends_store::{FriendsStoreState, FRIENDS_POLL_MS, FRIENDS_STORE, GET_STEAM_FRIENDS};
use crate::rt;
use crate::testing::{advance, ui_test};
use crate::window_local::WindowLocal;

/// What a mocked `getSteamFriends` call does.
enum Answer {
    Status(SteamFriendsStatus),
    /// `new Promise((r) => (resolveFirst = r))`.
    Later(oneshot::Receiver<SteamFriendsStatus>),
    Fails,
}

#[derive(Default)]
struct MockApi {
    /// The options `getSteamFriends` was called with.
    calls: Vec<Option<GetSteamFriendsOptions>>,
    /// `mockImplementationOnce` / `mockResolvedValueOnce` / `mockRejectedValueOnce`.
    once: VecDeque<Answer>,
}

static MOCK: WindowLocal<RefCell<MockApi>> = WindowLocal::new(|| RefCell::new(MockApi::default()));

/// The original's `beforeEach`. Without an answer queued a call gets one read now.
fn before_each() {
    GET_STEAM_FRIENDS.set(Rc::new(|options| {
        let next = MOCK.with_mut(|mock| {
            mock.calls.push(options);
            mock.once.pop_front()
        });
        Box::pin(async move {
            match next {
                Some(Answer::Status(status)) => Ok(status),
                Some(Answer::Later(status)) => {
                    status.await.map_err(|_| ApiError::new("never answered"))
                }
                Some(Answer::Fails) => Err(ApiError::new("ipc")),
                None => ApiResult::Ok(answer(rt::date_now())),
            }
        })
    }));
    FRIENDS_STORE.set_state(|s| *s = FriendsStoreState::default());
}

fn answers_once(answer: Answer) {
    MOCK.with_mut(|mock| mock.once.push_back(answer));
}

fn calls() -> usize {
    MOCK.with_ref(|mock| mock.calls.len())
}

fn answer(fetched_at: i64) -> SteamFriendsStatus {
    SteamFriendsStatus {
        friends: vec![SteamFriend {
            steam_id: "76561198000000001".into(),
            name: "Kestrel".into(),
            avatar_url: None,
            presence: FriendPresence::Online,
            game: None,
            game_id: None,
            last_online_at: None,
        }],
        fetched_at,
        error: None,
    }
}

#[test]
fn reads_on_open_and_every_60_s_while_the_tab_is_open_and_never_after() {
    ui_test(async {
        before_each();
        let stop = FRIENDS_STORE.watch();
        advance(0).await;
        assert_eq!(calls(), 1);
        assert_eq!(
            FRIENDS_STORE.with(|s| s.status.as_ref().map(|status| status.friends.len())),
            Some(1)
        );
        advance(FRIENDS_POLL_MS - 1).await;
        assert_eq!(calls(), 1);
        advance(1).await;
        assert_eq!(calls(), 2);
        advance(FRIENDS_POLL_MS).await;
        assert_eq!(calls(), 3);
        // The tab closed (or the overlay did): nothing reads Steam any more.
        stop();
        advance(FRIENDS_POLL_MS * 10).await;
        assert_eq!(calls(), 3);
        // The last answer stays for the next open.
        assert!(FRIENDS_STORE.with(|s| s.status.is_some()));
    });
}

#[test]
fn asks_past_the_cache_only_on_refresh() {
    ui_test(async {
        before_each();
        FRIENDS_STORE.refresh(false).await;
        FRIENDS_STORE.refresh(true).await;
        assert_eq!(
            MOCK.with_ref(|mock| mock.calls.clone()),
            [
                None,
                Some(GetSteamFriendsOptions {
                    refresh: Some(true)
                })
            ]
        );
    });
}

#[test]
fn keeps_the_newest_answer_when_an_older_one_comes_back_last() {
    ui_test(async {
        before_each();
        let (resolve_first, first_answer) = oneshot::channel();
        answers_once(Answer::Later(first_answer));
        answers_once(Answer::Status(answer(2)));
        let first = FRIENDS_STORE.refresh(false);
        FRIENDS_STORE.refresh(true).await;
        resolve_first
            .send(answer(1))
            .expect("the first call still waits");
        first.await;
        assert_eq!(
            FRIENDS_STORE.with(|s| s.status.as_ref().map(|status| status.fetched_at)),
            Some(2)
        );
        assert!(!FRIENDS_STORE.with(|s| s.busy));
    });
}

#[test]
fn keeps_the_friends_shown_when_the_call_itself_fails() {
    ui_test(async {
        before_each();
        answers_once(Answer::Status(answer(5)));
        answers_once(Answer::Fails);
        FRIENDS_STORE.refresh(false).await;
        FRIENDS_STORE.refresh(false).await;
        let status = FRIENDS_STORE
            .with(|s| s.status.clone())
            .expect("a status is shown");
        assert_eq!(status.friends.len(), 1);
        assert_eq!(
            status.error.as_ref().map(|error| error.code),
            Some(FriendsErrorCode::Network)
        );
    });
}
