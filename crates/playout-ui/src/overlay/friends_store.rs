//! The overlay's Friends list (docs/home-overlay.md, "Friends"): the port of overlay/friendsStore.ts.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;

use futures::future::LocalBoxFuture;
use playout_shared::api::{ApiResult, GetSteamFriendsOptions};
use playout_shared::friends::{
    friends_error_text, FriendsError, FriendsErrorCode, SteamFriendsStatus,
};

use crate::api::client::api;
use crate::i18n::LANGUAGE_STORE;
use crate::lib::log::{create_log, Log};
use crate::react::Unsubscribe;
use crate::rt;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("overlay-friends");

/// How often the open Friends tab reads the list again (main serves an answer under 30 s old from its cache).
pub const FRIENDS_POLL_MS: u64 = 60_000;

/// The Friends tab's list. The last answer stays here while the tab is closed, so opening it again shows it at once
/// while the fresh one comes. Nothing reads Steam unless the tab is open: `watch` runs only while it is mounted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FriendsStoreState {
    pub status: Option<Shared<SteamFriendsStatus>>,
    /// A read is in flight.
    pub busy: bool,
}

/// Each call's number: only the newest one's answer is kept.
static CALLS: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));

pub(super) type GetSteamFriends = Rc<
    dyn Fn(
        Option<GetSteamFriendsOptions>,
    ) -> LocalBoxFuture<'static, ApiResult<SteamFriendsStatus>>,
>;

/// The one API call of the store, so a test can put its own in (what the test's mocked `api` was).
pub(super) static GET_STEAM_FRIENDS: WindowLocal<RefCell<GetSteamFriends>> =
    WindowLocal::new(|| {
        RefCell::new(Rc::new(|options| {
            Box::pin(async move { api().get_steam_friends(options).await })
        }))
    });

/// `useFriendsStore`.
pub static FRIENDS_STORE: StoreApi<FriendsStoreState> = create(FriendsStoreState::default);

/// `useFriendsStore(selector)`.
pub fn use_friends_store<S: PartialEq + 'static>(
    selector: impl Fn(&FriendsStoreState) -> S + 'static,
) -> S {
    FRIENDS_STORE.use_select(selector)
}

impl StoreApi<FriendsStoreState> {
    /// Read the list (`force`: past main's 30 s cache, the Refresh action).
    ///
    /// PORT-NOTE: the call is made (and numbered) before the returned future is first polled, as the original's async
    /// function ran up to its first `await`.
    pub fn refresh(&'static self, force: bool) -> impl Future<Output = ()> + 'static {
        let call = CALLS.get() + 1;
        CALLS.set(call);
        self.set_state(|s| s.busy = true);
        let get_steam_friends = GET_STEAM_FRIENDS.cloned();
        let answer = get_steam_friends(force.then_some(GetSteamFriendsOptions {
            refresh: Some(true),
        }));
        async move {
            let status = match answer.await {
                Ok(status) => status,
                Err(err) => {
                    // getSteamFriends answers its errors itself; this is the call failing. The friends already shown
                    // stay.
                    LOG.error(format_args!("getSteamFriends failed: {err}"));
                    let previous = self.with(|s| s.status.clone());
                    SteamFriendsStatus {
                        friends: previous
                            .as_ref()
                            .map(|previous| previous.friends.clone())
                            .unwrap_or_default(),
                        fetched_at: previous
                            .map_or_else(rt::date_now, |previous| previous.fetched_at),
                        error: Some(FriendsError {
                            code: FriendsErrorCode::Network,
                            message: LANGUAGE_STORE
                                .with(|s| friends_error_text(FriendsErrorCode::Network, &s.t)),
                        }),
                    }
                }
            };
            if call == CALLS.get() {
                self.set_state(|s| {
                    s.status = Some(Shared::new(status));
                    s.busy = false;
                });
            }
        }
    }

    /// Read now and every [`FRIENDS_POLL_MS`] until the returned stop is called (the tab unmounting).
    pub fn watch(&'static self) -> Unsubscribe {
        rt::spawn_detached(self.refresh(false));
        let timer = rt::set_interval(FRIENDS_POLL_MS, move || {
            rt::spawn_detached(self.refresh(false));
        });
        Box::new(move || rt::clear_interval(timer))
    }
}
