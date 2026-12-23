//! PC Saves in the mock (the core's pc_saves): a game you added gets a save folder from its Edit sheet. The folder
//! picked decides what happens, so every state can be tried: a path with "big" in it is 150 MB (the confirm question),
//! "huge" is refused as too large, a drive root as too broad; "conflict" leaves a conflict after the first copy and
//! "other" asks "Use the copy from <PC>?". Play of a game with either question open is refused with a 'save-conflict'
//! error.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult, SaveConflictKeep};
use playout_shared::pc_saves::{
    PcSaveFolderCheck, PcSaveView, PcSaveViewConfirm, PcSaveViewConflict, PC_SAVES_CONFIRM_BYTES,
    PC_SAVES_FOLDER,
};
use playout_shared::types::{Game, PcSavesChangedPayload, PlayOutEvent, SourceId};

use super::emitter::MockEmitter;
use super::metadata_cloud::iso_time;
use super::MockGames;
use crate::lib::format::intl::{js_slice_to, js_trim};
use crate::rt;

pub struct PcSavesMockDeps {
    pub emitter: MockEmitter,
    pub games: MockGames,
    pub emulation_dir: Arc<dyn Fn() -> String + Send + Sync>,
    pub feature_on: Arc<dyn Fn() -> bool + Send + Sync>,
    pub running_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// The time now, as an ISO timestamp.
    pub now: Arc<dyn Fn() -> String + Send + Sync>,
}

struct Inner {
    deps: PcSavesMockDeps,
    views: Mutex<HashMap<String, PcSaveView>>,
}

/// PC Saves' part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct PcSavesApi {
    inner: Arc<Inner>,
}

/// What [`create_pc_saves_mock`] returns.
#[derive(Clone)]
pub struct PcSavesMock {
    pub api: PcSavesApi,
}

const MB: f64 = 1024.0 * 1024.0;

/// A game the user added on this PC: the only ones whose saves can be copied.
fn is_eligible(game: &Game) -> bool {
    game.source == SourceId::Manual && game.remote.is_none()
}

/// A drive's root: `/^[a-z]:\\?$/i`.
fn is_drive_root(path: &str) -> bool {
    match js_trim(path).as_bytes() {
        [drive, b':'] | [drive, b':', b'\\'] => drive.is_ascii_alphabetic(),
        _ => false,
    }
}

/// `/word/i.test(path)`.
fn mentions(path: &str, word: &str) -> bool {
    path.to_lowercase().contains(word)
}

/// The size of the folder picked: (bytes, files).
fn measure(path: &str) -> ApiResult<(i64, i64)> {
    if is_drive_root(path) {
        return Err(ApiError::new(
            "That folder is too broad to copy (pick the game’s own save folder).",
        ));
    }
    if mentions(path, "huge") {
        return Err(ApiError::new(
            "That folder takes 900 MB, more than the 512 MB PlayOut copies.",
        ));
    }
    if mentions(path, "big") {
        return Ok(((150.0 * MB) as i64, 340));
    }
    Ok(((2.4 * MB).round() as i64, 12))
}

pub fn create_pc_saves_mock(deps: PcSavesMockDeps) -> PcSavesMock {
    PcSavesMock {
        api: PcSavesApi {
            inner: Arc::new(Inner {
                deps,
                views: Mutex::new(HashMap::new()),
            }),
        },
    }
}

impl PcSavesMock {
    /// A question waiting before the game may start (Play is refused with 'save-conflict').
    pub fn blocks_launch(&self, game_id: &str) -> bool {
        let inner = &self.api.inner;
        let asks = inner
            .views
            .lock()
            .get(game_id)
            .is_some_and(|v| v.conflict.is_some() || v.confirm.is_some());
        asks && (inner.deps.feature_on)()
    }
}

impl PcSavesApi {
    fn game(&self, game_id: &str) -> Option<Game> {
        self.inner
            .deps
            .games
            .lock()
            .get(game_id)
            .filter(|game| is_eligible(game))
            .cloned()
    }

    fn eligible(&self, game_id: &str) -> ApiResult<Game> {
        self.game(game_id)
            .ok_or_else(|| ApiError::new("Only the saves of PC games you added can be copied."))
    }

    fn is_running(&self, game_id: &str) -> bool {
        (self.inner.deps.running_id)().as_deref() == Some(game_id)
    }

    fn blank(&self, game_id: &str) -> PcSaveView {
        PcSaveView {
            game_id: game_id.to_string(),
            feature_on: (self.inner.deps.feature_on)(),
            folder: None,
            copy_dir: None,
            synced_at: None,
            copy_machine: None,
            pending: false,
            error: None,
            conflict: None,
            confirm: None,
            running: false,
        }
    }

    fn current(&self, game_id: &str) -> PcSaveView {
        let saved = self.inner.views.lock().get(game_id).cloned();
        PcSaveView {
            feature_on: (self.inner.deps.feature_on)(),
            running: self.is_running(game_id),
            ..saved.unwrap_or_else(|| self.blank(game_id))
        }
    }

    fn changed(&self, game_id: &str) {
        self.inner
            .deps
            .emitter
            .emit(PlayOutEvent::PcSavesChanged(PcSavesChangedPayload {
                game_id: game_id.to_string(),
            }));
    }

    fn store(&self, view: PcSaveView) -> PcSaveView {
        let game_id = view.game_id.clone();
        self.inner.views.lock().insert(game_id.clone(), view);
        self.changed(&game_id);
        self.current(&game_id)
    }

    fn copied(&self, view: PcSaveView) -> PcSaveView {
        PcSaveView {
            synced_at: Some((self.inner.deps.now)()),
            copy_machine: Some("THIS-PC".into()),
            pending: false,
            error: None,
            conflict: None,
            confirm: None,
            ..view
        }
    }

    pub async fn get_pc_saves(&self, game_id: &str) -> ApiResult<Option<PcSaveView>> {
        Ok(self.game(game_id).map(|_| self.current(game_id)))
    }

    pub async fn inspect_pc_save_folder(
        &self,
        game_id: &str,
        path: &str,
    ) -> ApiResult<PcSaveFolderCheck> {
        self.eligible(game_id)?;
        let (bytes, files) = measure(path)?;
        Ok(PcSaveFolderCheck {
            path: path.to_string(),
            bytes,
            files,
            large: bytes > PC_SAVES_CONFIRM_BYTES,
        })
    }

    pub async fn set_pc_save_folder(
        &self,
        game_id: &str,
        path: Option<&str>,
    ) -> ApiResult<PcSaveView> {
        let game = self.eligible(game_id)?;
        let Some(path) = path else {
            self.inner.views.lock().remove(game_id);
            self.changed(game_id);
            return Ok(self.current(game_id));
        };
        measure(path)?;
        let base = PcSaveView {
            folder: Some(path.to_string()),
            copy_dir: Some(format!(
                "{}\\{PC_SAVES_FOLDER}\\{} (3fa2c91b0d)",
                (self.inner.deps.emulation_dir)(),
                js_slice_to(&game.title, 40)
            )),
            ..self.blank(game_id)
        };
        if mentions(path, "other") {
            return Ok(self.store(PcSaveView {
                confirm: Some(PcSaveViewConfirm {
                    machine: "LIVING-ROOM".into(),
                    title: game.title,
                }),
                ..base
            }));
        }
        if mentions(path, "conflict") {
            return Ok(self.store(PcSaveView {
                conflict: Some(PcSaveViewConflict {
                    local_at: (self.inner.deps.now)(),
                    cloud_at: iso_time(rt::date_now() - 3 * 3_600_000),
                    cloud_device: "LIVING-ROOM".into(),
                    gone: None,
                }),
                ..base
            }));
        }
        Ok(self.store(self.copied(base)))
    }

    pub async fn sync_pc_saves(&self, game_id: &str) -> ApiResult<PcSaveView> {
        self.eligible(game_id)?;
        if self.is_running(game_id) {
            return Err(ApiError::new(
                "It is running; its saves are copied when you close it.",
            ));
        }
        let view = self.current(game_id);
        let no_folder = view.folder.as_deref().unwrap_or("").is_empty();
        if no_folder || view.conflict.is_some() || view.confirm.is_some() {
            return Ok(view);
        }
        Ok(self.store(self.copied(view)))
    }

    pub async fn resolve_pc_save_conflict(
        &self,
        game_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView> {
        self.eligible(game_id)?;
        let view = self.current(game_id);
        let gone = view.conflict.as_ref().and_then(|c| c.gone).unwrap_or(false);
        if keep == SaveConflictKeep::Fresh && !gone {
            return Err(ApiError::new(
                "The saves came back meanwhile. Choose again.",
            ));
        }
        let copy_machine = if keep == SaveConflictKeep::Cloud {
            view.conflict.as_ref().map(|c| c.cloud_device.clone())
        } else {
            Some("THIS-PC".into())
        };
        Ok(self.store(PcSaveView {
            copy_machine,
            ..self.copied(view)
        }))
    }

    pub async fn answer_pc_save_copy(&self, game_id: &str, use_: bool) -> ApiResult<PcSaveView> {
        self.eligible(game_id)?;
        let view = self.current(game_id);
        let copy_machine = if use_ {
            view.confirm.as_ref().map(|c| c.machine.clone())
        } else {
            Some("THIS-PC".into())
        };
        Ok(self.store(PcSaveView {
            copy_machine,
            ..self.copied(view)
        }))
    }
}
