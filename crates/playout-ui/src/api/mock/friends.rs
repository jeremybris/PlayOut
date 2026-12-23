//! The overlay's Friends tab in the mock (the core's friends/steam_friends): a made-up Steam friends list with friends
//! in a game, online, busy, away, looking to play and offline, so every section of the tab shows. No network: the
//! pictures are Steam's default avatar, or none (the tab draws the initial). `friends=empty` lists no friends,
//! `friends=private` answers like a private friends list, `friends=nokey` like Settings without the Steam key.

use std::sync::Arc;

use futures::future::BoxFuture;

use playout_shared::api::{ApiError, ApiResult, GetSteamFriendsOptions};
use playout_shared::friends::{
    friends_error_text, FriendPresence, FriendsError, FriendsErrorCode, SteamFriend,
    SteamFriendsStatus, STEAM_ID64,
};
use playout_shared::i18n::core::{Translate, TranslateVars};

use crate::{i18n, rt};

/// `friends=` in the query: the list's state in the preview (`None`: the sample friends).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MockFriendsMode {
    Empty,
    Private,
    Nokey,
}

impl MockFriendsMode {
    pub const fn as_str(&self) -> &'static str {
        match self {
            MockFriendsMode::Empty => "empty",
            MockFriendsMode::Private => "private",
            MockFriendsMode::Nokey => "nokey",
        }
    }
}

impl std::str::FromStr for MockFriendsMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "empty" => Ok(MockFriendsMode::Empty),
            "private" => Ok(MockFriendsMode::Private),
            "nokey" => Ok(MockFriendsMode::Nokey),
            _ => Err(anyhow::anyhow!("unknown MockFriendsMode value: {s:?}")),
        }
    }
}

pub struct FriendsMockDeps {
    pub mode: Option<MockFriendsMode>,
    /// The overlay closes before Steam's chat opens (as the core does).
    pub close_overlay: Arc<dyn Fn() -> BoxFuture<'static, ApiResult<()>> + Send + Sync>,
    /// Epoch milliseconds; `None`: the window's clock.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub log: Option<Arc<dyn Fn(&str) + Send + Sync>>,
}

const DEFAULT_AVATAR: &str =
    "https://avatars.steamstatic.com/fef49e7fa7e1997310d705b2a6158ff8dc1cdfeb_medium.jpg";
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

/// A friend who is not offline. `game` is its title and Steam id.
fn friend(
    n: u32,
    name: &str,
    presence: FriendPresence,
    game: Option<(&str, &str)>,
    avatar: bool,
) -> SteamFriend {
    SteamFriend {
        steam_id: format!("765611980{n:08}"),
        name: name.to_string(),
        avatar_url: avatar.then(|| DEFAULT_AVATAR.to_string()),
        presence,
        game: game.map(|(title, _)| title.to_string()),
        game_id: game.map(|(_, id)| id.to_string()),
        last_online_at: None,
    }
}

/// The sample friends; `ago` is how long ago an offline friend was last online.
fn sample_friends(now: i64) -> Vec<SteamFriend> {
    let offline = |n: u32, name: &str, ago: i64, avatar: bool| SteamFriend {
        last_online_at: Some(now - ago),
        ..friend(n, name, FriendPresence::Offline, None, avatar)
    };
    use FriendPresence::{Away, Busy, Online, Play, Snooze};
    let helldivers = Some(("Helldivers 2", "553850"));
    let hades = Some(("Hades II", "1145350"));
    let stardew = Some(("Stardew Valley", "413150"));
    vec![
        friend(1, "Kestrel", Online, helldivers, true),
        friend(2, "mossy_tim", Online, hades, false),
        friend(3, "Aurora", Away, stardew, false),
        friend(4, "Big Lou", Online, None, true),
        friend(5, "pixelwitch", Busy, None, false),
        friend(6, "Dario", Away, None, false),
        friend(7, "Nightjar", Play, None, false),
        friend(8, "snoozy", Snooze, None, false),
        offline(9, "Quinn", 3 * HOUR, true),
        offline(10, "Teodora", 25 * MIN, false),
        offline(11, "Hollis", 2 * DAY, false),
        offline(12, "grumble", 40 * DAY, false),
        offline(13, "Mira", 9 * HOUR, false),
    ]
}

/// The renderer's `t` as the shared helpers take it.
fn translate() -> Translate {
    Arc::new(|key: &str, vars: Option<&TranslateVars>| match vars {
        Some(vars) => i18n::tv(key, vars.clone()),
        None => i18n::t(key),
    })
}

/// The Friends tab's part of the API (`Pick<PlayOutApi, 'getSteamFriends' | 'messageSteamFriend'>`): the mock API's
/// methods of the same names pass on to these.
#[derive(Clone)]
pub struct FriendsApi {
    deps: Arc<FriendsMockDeps>,
}

impl FriendsApi {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => rt::date_now(),
        }
    }

    fn log(&self, message: &str) {
        if let Some(log) = &self.deps.log {
            log(message);
        }
    }

    fn error(&self, code: FriendsErrorCode) -> SteamFriendsStatus {
        SteamFriendsStatus {
            friends: Vec::new(),
            fetched_at: self.now(),
            error: Some(FriendsError {
                code,
                message: friends_error_text(code, &translate()),
            }),
        }
    }

    pub async fn get_steam_friends(
        &self,
        options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus> {
        let refresh = options.and_then(|o| o.refresh).unwrap_or(false);
        self.log(if refresh {
            "getSteamFriends(refresh)"
        } else {
            "getSteamFriends()"
        });
        Ok(match self.deps.mode {
            Some(MockFriendsMode::Nokey) => self.error(FriendsErrorCode::NoCredentials),
            Some(MockFriendsMode::Private) => self.error(FriendsErrorCode::Private),
            Some(MockFriendsMode::Empty) => SteamFriendsStatus {
                friends: Vec::new(),
                fetched_at: self.now(),
                error: None,
            },
            None => SteamFriendsStatus {
                friends: sample_friends(self.now()),
                fetched_at: self.now(),
                error: None,
            },
        })
    }

    pub async fn message_steam_friend(&self, steam_id: &str) -> ApiResult<()> {
        if !STEAM_ID64.is_match(steam_id) {
            return Err(ApiError::new("Not a SteamID64"));
        }
        (self.deps.close_overlay)().await?;
        self.log(&format!(
            "messageSteamFriend: Steam would open its chat (steam://friends/message/{steam_id})"
        ));
        Ok(())
    }
}

/// What [`create_friends_mock`] returns.
#[derive(Clone)]
pub struct FriendsMock {
    pub api: FriendsApi,
}

pub fn create_friends_mock(deps: FriendsMockDeps) -> FriendsMock {
    FriendsMock {
        api: FriendsApi {
            deps: Arc::new(deps),
        },
    }
}

// PORT-NOTE: friends.ts has no test file of its own (overlay/FriendsTab.test.tsx uses it).
#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    const NOW: i64 = 1_795_608_000_000;

    fn mock(mode: Option<MockFriendsMode>, log: &Arc<Mutex<Vec<String>>>) -> FriendsMock {
        let closed = log.clone();
        let lines = log.clone();
        create_friends_mock(FriendsMockDeps {
            mode,
            close_overlay: Arc::new(move || {
                closed.lock().push("closeOverlay".into());
                Box::pin(async { Ok(()) })
            }),
            now: Some(Arc::new(|| NOW)),
            log: Some(Arc::new(move |line: &str| lines.lock().push(line.into()))),
        })
    }

    #[tokio::test]
    async fn lists_the_sample_friends_with_valid_ids() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let refresh = Some(GetSteamFriendsOptions {
            refresh: Some(true),
        });
        let status = mock(None, &log)
            .api
            .get_steam_friends(refresh)
            .await
            .unwrap();
        let friends = &status.friends;
        assert_eq!(status.fetched_at, NOW);
        assert_eq!(friends.len(), 13);
        assert!(friends.iter().all(|f| STEAM_ID64.is_match(&f.steam_id)));
        assert_eq!(friends[0].game_id.as_deref(), Some("553850"));
        assert_eq!(friends[9].last_online_at, Some(NOW - 25 * MIN));
        assert_eq!(*log.lock(), ["getSteamFriends(refresh)"]);
    }

    #[tokio::test]
    async fn closes_the_overlay_before_the_chat_and_refuses_a_bad_id() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let api = mock(Some(MockFriendsMode::Empty), &log).api;
        let status = api.get_steam_friends(None).await.unwrap();
        assert!(status.friends.is_empty() && status.error.is_none());
        let refused = api.message_steam_friend("12345").await.unwrap_err();
        assert_eq!(refused.message(), "Not a SteamID64");
        api.message_steam_friend("76561198000000001").await.unwrap();
        assert_eq!(
            *log.lock(),
            [
                "getSteamFriends()",
                "closeOverlay",
                "messageSteamFriend: Steam would open its chat (steam://friends/message/76561198000000001)",
            ]
        );
    }
}
