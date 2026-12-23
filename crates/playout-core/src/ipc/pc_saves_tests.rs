// Port of src/main/ipc/pc-saves.test.ts.
//
// PORT-NOTE: the TS fakes answered `{}` for a view; a `PcSaveView` has no such empty value, so the fakes here record
// the call and have no answer (`no_answer`): the assertions are on what reached the service, as in the original.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::{PlayOutApi, SaveConflictKeep};
use playout_shared::pc_saves::{PcSaveFolderCheck, PcSaveView};

use crate::ipc::handlers::testing::{no_answer, unfaked_services, Calls};
use crate::ipc::handlers::{
    create_handlers, ApiHandlers, AppServices, EmulationMoveApi, PcSavesApi,
};

struct FakePcSaves {
    calls: Calls,
}

#[async_trait]
impl PcSavesApi for FakePcSaves {
    async fn view(&self, game_id: &str) -> anyhow::Result<Option<PcSaveView>> {
        self.calls.push(format!("view {game_id}"));
        Ok(None)
    }

    async fn inspect(&self, game_id: &str, path: &str) -> anyhow::Result<PcSaveFolderCheck> {
        self.calls.push(format!("inspect {game_id} {path}"));
        no_answer()
    }

    async fn set_folder(&self, game_id: &str, path: Option<&str>) -> anyhow::Result<PcSaveView> {
        self.calls.push(format!("setFolder {game_id} {path:?}"));
        no_answer()
    }

    async fn sync_now(&self, game_id: &str) -> anyhow::Result<PcSaveView> {
        self.calls.push(format!("syncNow {game_id}"));
        no_answer()
    }

    async fn resolve(&self, game_id: &str, keep: SaveConflictKeep) -> anyhow::Result<PcSaveView> {
        self.calls
            .push(format!("resolve {game_id} {}", keep.as_str()));
        no_answer()
    }

    async fn answer_copy(&self, game_id: &str, use_: bool) -> anyhow::Result<PcSaveView> {
        self.calls.push(format!("answerCopy {game_id} {use_}"));
        no_answer()
    }
}

struct FakeMove {
    moving: bool,
}

impl EmulationMoveApi for FakeMove {
    fn moving(&self) -> bool {
        self.moving
    }
}

fn services(moving: bool) -> (Calls, ApiHandlers) {
    let calls = Calls::default();
    let handlers = create_handlers(AppServices {
        pc_saves: Arc::new(FakePcSaves {
            calls: calls.clone(),
        }),
        emulation_move: Some(Arc::new(FakeMove { moving })),
        ..unfaked_services()
    });
    (calls, handlers)
}

#[tokio::test]
async fn pass_the_game_id_the_folder_and_the_answers_on() {
    let (pc_saves, handlers) = services(false);
    let _ = handlers.get_pc_saves("manual:a").await;
    let _ = handlers
        .inspect_pc_save_folder("manual:a", "C:\\Saves")
        .await;
    let _ = handlers
        .set_pc_save_folder("manual:a", Some("C:\\Saves"))
        .await;
    let _ = handlers.set_pc_save_folder("manual:a", None).await;
    let _ = handlers.sync_pc_saves("manual:a").await;
    let _ = handlers
        .resolve_pc_save_conflict("manual:a", SaveConflictKeep::Cloud)
        .await;
    let _ = handlers.answer_pc_save_copy("manual:a", false).await;
    assert_eq!(pc_saves.of("view"), vec!["view manual:a"]);
    assert_eq!(pc_saves.of("inspect"), vec!["inspect manual:a C:\\Saves"]);
    assert_eq!(
        pc_saves.of("setFolder"),
        vec![
            "setFolder manual:a Some(\"C:\\\\Saves\")",
            "setFolder manual:a None"
        ]
    );
    assert_eq!(pc_saves.of("syncNow"), vec!["syncNow manual:a"]);
    assert_eq!(pc_saves.of("resolve"), vec!["resolve manual:a cloud"]);
    assert_eq!(pc_saves.of("answerCopy"), vec!["answerCopy manual:a false"]);
}

#[tokio::test]
async fn refuses_bad_ids_paths_and_answers() {
    let (pc_saves, handlers) = services(false);
    // PORT-NOTE: the original also sent numbers, `null` / `undefined` where a string goes, `'both'` as the copy to
    // keep and `'yes'` as the answer: none is a value of the typed parameters.
    let long_id = "x".repeat(501);
    for bad in ["", long_id.as_str()] {
        assert!(handlers.get_pc_saves(bad).await.is_err());
        assert!(handlers.sync_pc_saves(bad).await.is_err());
    }
    let long_path = "x".repeat(4097);
    for bad in ["", long_path.as_str()] {
        assert!(handlers
            .set_pc_save_folder("manual:a", Some(bad))
            .await
            .is_err());
        assert!(handlers
            .inspect_pc_save_folder("manual:a", bad)
            .await
            .is_err());
    }
    assert!(pc_saves.is_empty());
}

#[tokio::test]
async fn copies_nothing_while_the_emulation_folder_moves() {
    let (pc_saves, handlers) = services(true);
    assert!(handlers.sync_pc_saves("manual:a").await.is_err());
    assert!(handlers
        .resolve_pc_save_conflict("manual:a", SaveConflictKeep::Local)
        .await
        .is_err());
    assert!(handlers
        .answer_pc_save_copy("manual:a", true)
        .await
        .is_err());
    assert!(pc_saves.of("syncNow").is_empty());
    // Choosing a folder mid-move is refused (it would be checked against the folder being left); Clear is not.
    assert!(handlers
        .set_pc_save_folder("manual:a", Some("C:\\Saves"))
        .await
        .is_err());
    let _ = handlers.set_pc_save_folder("manual:a", None).await;
    assert_eq!(pc_saves.all(), vec!["setFolder manual:a None"]);
}
