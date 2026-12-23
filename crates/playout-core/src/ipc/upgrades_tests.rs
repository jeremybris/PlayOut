// Port of src/main/ipc/upgrades.test.ts.
//
// PORT-NOTE: the TS fakes answered `{}` for a status; an `UpgradeStatus` has no such empty value, so the fake
// records the call and has no answer (`no_answer`): the assertions are on what reached the service.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::PlayOutApi;
use playout_shared::i18n::Translate;
use playout_shared::peerparty::{PeerPartyMode, PeerPartyPlayOptions};
use playout_shared::types::LaunchResult;
use playout_shared::upgrades::{
    upgrade_running_message, CompressAlgorithm, UpgradeAction, UpgradeStatus,
};

use crate::i18n::t_main;
use crate::ipc::handlers::testing::{message, no_answer, unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, PeerPartyApi, UpgradesApi};

struct FakeUpgrades {
    calls: Calls,
    busy: bool,
}

#[async_trait]
impl UpgradesApi for FakeUpgrades {
    async fn upgrade_status(&self, game_id: &str) -> anyhow::Result<UpgradeStatus> {
        self.calls.push(format!("upgradeStatus {game_id}"));
        no_answer()
    }

    async fn run_upgrade(
        &self,
        game_id: &str,
        action: UpgradeAction,
    ) -> anyhow::Result<UpgradeStatus> {
        self.calls.push(format!(
            "runUpgrade {game_id} {}",
            serde_json::to_string(&action).expect("json")
        ));
        no_answer()
    }

    async fn cancel_upgrade(&self, game_id: &str) -> anyhow::Result<()> {
        self.calls.push(format!("cancelUpgrade {game_id}"));
        Ok(())
    }

    fn is_busy_for(&self, _game_id: &str) -> bool {
        self.busy
    }
}

struct FakePeerParty {
    calls: Calls,
}

#[async_trait]
impl PeerPartyApi for FakePeerParty {
    async fn play(
        &self,
        game_id: &str,
        options: PeerPartyPlayOptions,
    ) -> anyhow::Result<LaunchResult> {
        self.calls.push(format!(
            "{game_id} {}",
            serde_json::to_string(&options).expect("json")
        ));
        Ok(LaunchResult {
            ok: true,
            error: None,
            started_at: None,
        })
    }
}

struct Services {
    upgrades: Calls,
    peer_party: Calls,
    handlers: ApiHandlers,
}

fn services(busy: bool) -> Services {
    let upgrades = Calls::default();
    let peer_party = Calls::default();
    let handlers = create_handlers(AppServices {
        upgrades: Arc::new(FakeUpgrades {
            calls: upgrades.clone(),
            busy,
        }),
        peer_party: Arc::new(FakePeerParty {
            calls: peer_party.clone(),
        }),
        ..unfaked_services()
    });
    Services {
        upgrades,
        peer_party,
        handlers,
    }
}

fn running_message() -> String {
    let t: Translate = Arc::new(|key, vars| t_main(key, vars));
    upgrade_running_message(&t)
}

#[tokio::test]
async fn pass_a_game_id_and_a_valid_action_to_the_upgrades_service() {
    let s = services(false);
    let _ = s.handlers.upgrade_status("steam:620").await;
    let _ = s
        .handlers
        .run_upgrade(
            "steam:620",
            UpgradeAction::Compress {
                algorithm: CompressAlgorithm::Lzx,
            },
        )
        .await;
    let _ = s
        .handlers
        .run_upgrade("steam:620", UpgradeAction::DllsUpdate)
        .await;
    s.handlers.cancel_upgrade("steam:620").await.unwrap();
    assert_eq!(
        s.upgrades.of("upgradeStatus"),
        vec!["upgradeStatus steam:620"]
    );
    assert_eq!(
        s.upgrades.of("runUpgrade"),
        vec![
            "runUpgrade steam:620 {\"kind\":\"compress\",\"algorithm\":\"lzx\"}",
            "runUpgrade steam:620 {\"kind\":\"dlls-update\"}"
        ]
    );
    assert_eq!(
        s.upgrades.of("cancelUpgrade"),
        vec!["cancelUpgrade steam:620"]
    );
}

#[tokio::test]
async fn refuses_unknown_actions_algorithms_and_bad_ids() {
    let s = services(false);
    // PORT-NOTE: an unknown action kind, an unknown algorithm, a compress without one and a number as the id are
    // not values of `UpgradeAction` / `&str`: they are refused where the call is decoded. What is left to refuse
    // here is the id.
    assert!(serde_json::from_str::<UpgradeAction>("{\"kind\":\"format-drive\"}").is_err());
    assert!(serde_json::from_str::<UpgradeAction>(
        "{\"kind\":\"compress\",\"algorithm\":\"lznt1\"}"
    )
    .is_err());
    assert!(serde_json::from_str::<UpgradeAction>("{\"kind\":\"compress\"}").is_err());
    assert!(s
        .handlers
        .run_upgrade("", UpgradeAction::DllsUpdate)
        .await
        .is_err());
    assert!(s.upgrades.of("runUpgrade").is_empty());
}

#[tokio::test]
async fn refuses_peer_party_while_an_upgrade_is_changing_the_game_and_starts_it_otherwise() {
    let busy = services(true);
    assert_eq!(
        message(busy.handlers.play_with_peer_party("steam:620", None).await),
        running_message()
    );
    assert!(busy.peer_party.is_empty());
    let idle = services(false);
    idle.handlers
        .play_with_peer_party("steam:620", None)
        .await
        .unwrap();
    assert_eq!(idle.peer_party.all(), vec!["steam:620 {\"mode\":\"lan\"}"]);
}

#[tokio::test]
async fn refuses_split_screen_while_an_upgrade_is_changing_the_game_and_passes_its_controllers_otherwise(
) {
    let split = |pads: i64| {
        Some(PeerPartyPlayOptions {
            mode: PeerPartyMode::Split,
            pads: Some(pads),
        })
    };
    let busy = services(true);
    assert_eq!(
        message(
            busy.handlers
                .play_with_peer_party("steam:620", split(3))
                .await
        ),
        running_message()
    );
    assert!(busy.peer_party.is_empty());
    let idle = services(false);
    idle.handlers
        .play_with_peer_party("steam:620", split(3))
        .await
        .unwrap();
    assert_eq!(
        idle.peer_party.all(),
        vec!["steam:620 {\"mode\":\"split\",\"pads\":3}"]
    );
    // PORT-NOTE: `{ mode: 'couch' }` and an extra key are not values of `PeerPartyPlayOptions`.
    assert!(serde_json::from_str::<PeerPartyPlayOptions>("{\"mode\":\"couch\"}").is_err());
    assert!(idle
        .handlers
        .play_with_peer_party("steam:620", split(-1))
        .await
        .is_err());
    assert_eq!(idle.peer_party.len(), 1);
}
