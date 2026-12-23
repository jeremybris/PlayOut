use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::SaveConflictKeep;
use playout_shared::types::SourceId;

use super::data::{build_game, Seed};
use super::emitter::create_emitter;
use super::pc_saves::{create_pc_saves_mock, PcSavesMock, PcSavesMockDeps};
use crate::testing::ui_test;

fn setup() -> PcSavesMock {
    let games: IndexMap<_, _> = [
        (SourceId::Manual, "hk", "Hollow Knight"),
        (SourceId::Steam, "1", "Portal"),
    ]
    .into_iter()
    .map(|(source, external_id, title)| {
        let game = build_game(Seed {
            source,
            external_id: external_id.into(),
            title: title.into(),
            ..Default::default()
        });
        (game.id.clone(), game)
    })
    .collect();
    create_pc_saves_mock(PcSavesMockDeps {
        emitter: create_emitter(),
        games: Arc::new(Mutex::new(games)),
        emulation_dir: Arc::new(|| "C:\\Users\\me\\Documents\\Emulation".into()),
        feature_on: Arc::new(|| true),
        running_id: Arc::new(|| None),
        now: Arc::new(|| "2026-11-26T10:00:00.000Z".into()),
    })
}

#[test]
fn copies_asks_about_large_folders_and_blocks_play_while_a_question_is_open() {
    ui_test(async {
        let m = setup();
        let hk = "manual:hk";
        assert_eq!(m.api.get_pc_saves("steam:1").await.unwrap(), None);
        let view = m.api.get_pc_saves(hk).await.unwrap().unwrap();
        assert_eq!(view.folder, None);
        let big = m.api.inspect_pc_save_folder(hk, "D:\\big saves").await;
        assert!(big.unwrap().large);
        let root = m.api.inspect_pc_save_folder(hk, "D:\\").await;
        assert!(root.unwrap_err().message().contains("too broad"));
        let set = m.api.set_pc_save_folder(hk, Some("D:\\HK")).await.unwrap();
        assert!(set.synced_at.is_some());
        assert!(!m.blocks_launch(hk));
        let conflict = m
            .api
            .set_pc_save_folder(hk, Some("D:\\conflict"))
            .await
            .unwrap();
        assert_eq!(conflict.conflict.unwrap().cloud_device, "LIVING-ROOM");
        assert!(m.blocks_launch(hk));
        let kept = m
            .api
            .resolve_pc_save_conflict(hk, SaveConflictKeep::Local)
            .await
            .unwrap();
        assert_eq!(kept.conflict, None);
        let other = m
            .api
            .set_pc_save_folder(hk, Some("D:\\other"))
            .await
            .unwrap();
        assert_eq!(other.confirm.unwrap().machine, "LIVING-ROOM");
        let used = m.api.answer_pc_save_copy(hk, true).await.unwrap();
        assert_eq!(used.copy_machine.as_deref(), Some("LIVING-ROOM"));
        let cleared = m.api.set_pc_save_folder(hk, None).await.unwrap();
        assert_eq!(cleared.folder, None);
    });
}
