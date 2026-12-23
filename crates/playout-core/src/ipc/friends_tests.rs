// Port of src/main/ipc/friends.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::{GetSteamFriendsOptions, PlayOutApi};
use playout_shared::friends::SteamFriendsStatus;

use crate::ipc::handlers::testing::{unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, FriendsApi};

struct FakeFriends {
    calls: Calls,
}

#[async_trait]
impl FriendsApi for FakeFriends {
    async fn list(
        &self,
        options: Option<GetSteamFriendsOptions>,
    ) -> anyhow::Result<SteamFriendsStatus> {
        self.calls.push(format!(
            "list {}",
            serde_json::to_string(&options).expect("json")
        ));
        Ok(SteamFriendsStatus {
            friends: Vec::new(),
            fetched_at: 1,
            error: None,
        })
    }

    async fn message(&self, steam_id: &str) -> anyhow::Result<()> {
        self.calls.push(format!("message {steam_id}"));
        Ok(())
    }
}

fn services() -> (Calls, ApiHandlers) {
    let calls = Calls::default();
    let handlers = create_handlers(AppServices {
        friends: Arc::new(FakeFriends {
            calls: calls.clone(),
        }),
        ..unfaked_services()
    });
    (calls, handlers)
}

#[tokio::test]
async fn pass_a_steam_id64_to_steam_chat_and_the_refresh_flag_to_the_list() {
    let (friends, handlers) = services();
    handlers
        .message_steam_friend("76561198000000001")
        .await
        .unwrap();
    handlers.get_steam_friends(None).await.unwrap();
    handlers
        .get_steam_friends(Some(GetSteamFriendsOptions {
            refresh: Some(true),
        }))
        .await
        .unwrap();
    assert_eq!(friends.of("message"), vec!["message 76561198000000001"]);
    assert_eq!(
        friends.of("list"),
        vec!["list null", "list {\"refresh\":true}"]
    );
}

#[tokio::test]
async fn refuse_anything_but_17_digits_so_no_other_uri_can_be_opened() {
    let (friends, handlers) = services();
    // PORT-NOTE: the original also sent `42`, `null`, `{ refresh: 'yes' }` and `{ url: 'x' }`: values the typed
    // API cannot be called with.
    for bad in [
        "",
        "7656119800000000",
        "765611980000000012",
        "steam://friends/message/76561198000000001",
        "https://example.com",
        "76561198000000001\n",
        " 76561198000000001",
    ] {
        assert!(handlers.message_steam_friend(bad).await.is_err(), "{bad:?}");
    }
    assert!(friends.of("message").is_empty());
    assert!(friends.of("list").is_empty());
}
