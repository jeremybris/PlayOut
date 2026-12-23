// Port of src/main/ipc/metadata-edit.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::PlayOutApi;
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField, MetadataLayers};
use playout_shared::types::Game;
use serde_json::json;

use crate::ipc::handlers::testing::{game, message, unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, LibraryApi, StreamingApi};

const HOST_ID: &str = "remote:host-1:steam:620";

fn host_game() -> Game {
    game(json!({ "id": HOST_ID, "title": "Portal 2" }))
}

fn layers(key: &str) -> MetadataLayers {
    MetadataLayers {
        key: Some(key.to_string()),
        ..Default::default()
    }
}

fn edit_json(edit: &MetadataEdit) -> String {
    serde_json::to_string(edit).expect("json")
}

struct FakeLibrary {
    calls: Calls,
}

impl LibraryApi for FakeLibrary {
    fn metadata_layers(&self, id: &str) -> anyhow::Result<MetadataLayers> {
        self.calls.push(format!("metadataLayers {id}"));
        Ok(layers("local"))
    }

    fn set_metadata_edit(
        &self,
        id: &str,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        self.calls.push(format!(
            "setMetadataEdit {id} {} {clear:?}",
            edit_json(&edit)
        ));
        Ok(game(json!({ "id": "steam:620" })))
    }

    fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        self.calls
            .push(format!("clearMetadataEdit {id} {fields:?}"));
        Ok(game(json!({ "id": "steam:620" })))
    }

    fn remote_metadata_layers(&self, game: &Game) -> anyhow::Result<MetadataLayers> {
        self.calls.push(format!("remoteMetadataLayers {}", game.id));
        Ok(layers("remote"))
    }

    fn set_remote_metadata_edit(
        &self,
        game: &Game,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        self.calls.push(format!(
            "setRemoteMetadataEdit {} {} {clear:?}",
            game.id,
            edit_json(&edit)
        ));
        Ok(host_game())
    }

    fn clear_remote_metadata_edit(
        &self,
        game: &Game,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        self.calls
            .push(format!("clearRemoteMetadataEdit {} {fields:?}", game.id));
        Ok(host_game())
    }
}

struct FakeStreaming {
    calls: Calls,
}

#[async_trait]
impl StreamingApi for FakeStreaming {
    async fn remote_game_base(&self, game_id: &str) -> anyhow::Result<Option<Game>> {
        self.calls.push(format!("remoteGameBase {game_id}"));
        Ok((game_id == HOST_ID).then(host_game))
    }
}

fn services() -> (Calls, Calls, ApiHandlers) {
    let library = Calls::default();
    let streaming = Calls::default();
    let handlers = create_handlers(AppServices {
        library: Arc::new(FakeLibrary {
            calls: library.clone(),
        }),
        streaming: Arc::new(FakeStreaming {
            calls: streaming.clone(),
        }),
        ..unfaked_services()
    });
    (library, streaming, handlers)
}

#[tokio::test]
async fn send_a_paired_hosts_game_to_the_remote_edits_with_the_hosts_copy_of_it() {
    let (library, streaming, handlers) = services();
    assert_eq!(
        handlers.get_metadata_layers(HOST_ID).await.unwrap(),
        layers("remote")
    );
    handlers
        .set_metadata_edit(
            HOST_ID,
            MetadataEdit {
                description: Some("Mine".to_string()),
                ..Default::default()
            },
            Some(&[MetadataEditField::Genres]),
        )
        .await
        .unwrap();
    handlers
        .clear_metadata_edit(HOST_ID, Some(&[MetadataEditField::Description]))
        .await
        .unwrap();
    handlers.clear_metadata_edit(HOST_ID, None).await.unwrap();
    assert!(streaming
        .all()
        .contains(&format!("remoteGameBase {HOST_ID}")));
    assert_eq!(
        library.of("remoteMetadataLayers"),
        vec![format!("remoteMetadataLayers {HOST_ID}")]
    );
    assert_eq!(
        library.of("setRemoteMetadataEdit"),
        vec![format!(
            "setRemoteMetadataEdit {HOST_ID} {{\"description\":\"Mine\"}} Some([Genres])"
        )]
    );
    assert_eq!(
        library.of("clearRemoteMetadataEdit"),
        vec![
            format!("clearRemoteMetadataEdit {HOST_ID} Some([Description])"),
            format!("clearRemoteMetadataEdit {HOST_ID} None"),
        ]
    );
    assert!(library.of("metadataLayers").is_empty());
    assert!(library.of("setMetadataEdit").is_empty());
}

#[tokio::test]
async fn keep_this_pcs_games_on_the_library_and_refuse_an_unknown_host_game() {
    let (library, streaming, handlers) = services();
    assert_eq!(
        handlers.get_metadata_layers("steam:620").await.unwrap(),
        layers("local")
    );
    handlers
        .set_metadata_edit(
            "steam:620",
            MetadataEdit {
                genres: Some(vec!["A".to_string()]),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    handlers
        .clear_metadata_edit("steam:620", Some(&[MetadataEditField::Genres]))
        .await
        .unwrap();
    assert_eq!(
        library.of("setMetadataEdit"),
        vec!["setMetadataEdit steam:620 {\"genres\":[\"A\"]} None"]
    );
    assert_eq!(
        library.of("clearMetadataEdit"),
        vec!["clearMetadataEdit steam:620 Some([Genres])"]
    );
    assert!(streaming.is_empty());
    assert!(
        message(handlers.get_metadata_layers("remote:host-1:nope").await).contains("Unknown game")
    );
    assert!(message(
        handlers
            .set_metadata_edit(
                "remote:host-1:nope",
                MetadataEdit {
                    description: Some("x".to_string()),
                    ..Default::default()
                },
                None,
            )
            .await
    )
    .contains("Unknown game"));
    assert!(library.of("setRemoteMetadataEdit").is_empty());
}
