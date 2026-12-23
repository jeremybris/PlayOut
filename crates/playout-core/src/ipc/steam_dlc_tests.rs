// Port of src/main/ipc/steam-dlc.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::PlayOutApi;
use playout_shared::types::{SteamDlcInfo, SteamDlcResult};

use crate::ipc::handlers::testing::{unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, SteamDlcApi};

struct FakeSteamDlc {
    calls: Calls,
}

#[async_trait]
impl SteamDlcApi for FakeSteamDlc {
    async fn steam_dlc(&self, game_id: &str) -> anyhow::Result<SteamDlcInfo> {
        self.calls.push(format!("steamDlc {game_id}"));
        Ok(SteamDlcInfo::default())
    }

    async fn set_steam_dlc(
        &self,
        game_id: &str,
        disabled: &[i64],
    ) -> anyhow::Result<SteamDlcResult> {
        self.calls
            .push(format!("setSteamDlc {game_id} {disabled:?}"));
        Ok(SteamDlcResult {
            ok: true,
            ..Default::default()
        })
    }

    async fn open_steam_dlc_page(&self, game_id: &str) -> anyhow::Result<()> {
        self.calls.push(format!("openSteamDlcPage {game_id}"));
        Ok(())
    }
}

fn services() -> (Calls, ApiHandlers) {
    let calls = Calls::default();
    let handlers = create_handlers(AppServices {
        steam_dlc: Arc::new(FakeSteamDlc {
            calls: calls.clone(),
        }),
        ..unfaked_services()
    });
    (calls, handlers)
}

#[tokio::test]
async fn pass_a_game_id_and_the_dlc_to_turn_off() {
    let (steam_dlc, handlers) = services();
    handlers.steam_dlc("steam:251470").await.unwrap();
    handlers
        .set_steam_dlc("steam:251470", &[337840, 337850])
        .await
        .unwrap();
    handlers.set_steam_dlc("steam:251470", &[]).await.unwrap();
    handlers.open_steam_dlc_page("steam:251470").await.unwrap();
    assert_eq!(steam_dlc.of("steamDlc"), vec!["steamDlc steam:251470"]);
    assert_eq!(
        steam_dlc.of("setSteamDlc"),
        vec![
            "setSteamDlc steam:251470 [337840, 337850]",
            "setSteamDlc steam:251470 []"
        ]
    );
    assert_eq!(
        steam_dlc.of("openSteamDlcPage"),
        vec!["openSteamDlcPage steam:251470"]
    );
}

#[tokio::test]
async fn refuses_bad_ids_and_dlc_lists() {
    let (steam_dlc, handlers) = services();
    // PORT-NOTE: the original also sent `42` / `null` as ids and `[1.5]`, `['1']`, `'x'`, `null` as lists: not
    // values of `&str` and `&[i64]`.
    let long = "x".repeat(501);
    for bad in ["", long.as_str()] {
        assert!(handlers.steam_dlc(bad).await.is_err());
        assert!(handlers.open_steam_dlc_page(bad).await.is_err());
        assert!(handlers.set_steam_dlc(bad, &[]).await.is_err());
    }
    let too_many = vec![1_i64; 2001];
    for bad in [&[0_i64][..], &[-1_i64][..], too_many.as_slice()] {
        assert!(handlers.set_steam_dlc("steam:1", bad).await.is_err());
    }
    assert!(steam_dlc.is_empty());
}
