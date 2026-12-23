// The overlay's Music section (docs/home-overlay.md, Media): what Windows is playing (SMTC, through the native
// host) and the local music folder.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use playout_shared::overlay::{MediaAction, MediaSession, MusicLibrary, MusicTrack};
use playout_shared::types::Settings;

use super::music_library::list_music;
use crate::logger::Logger;
use crate::store::settings_store::SettingsStore;

/// The part of the native host this needs (`Pick<NativeOps, 'mediaSession' | 'mediaControl'>`); the host's ops
/// object (`create_native_ops`) is what the app passes in.
#[async_trait]
pub trait MediaNative: Send + Sync {
    /// What Windows is playing, or `None` for nothing.
    async fn media_session(&self) -> anyhow::Result<Option<MediaSession>>;
    async fn media_control(&self, action: MediaAction) -> anyhow::Result<()>;
}

/// The settings as this module reads them (`{ get(): Settings }`): the settings store, or a test's own.
pub trait MediaServiceSettings: Send + Sync {
    fn get(&self) -> Settings;
}

impl MediaServiceSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }
}

/// The folder scan (`(folder) => Promise<MusicTrack[]>`).
pub type ListMusicFn =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Vec<MusicTrack>>> + Send + Sync>;
/// The pause before re-reading the session (`(ms) => Promise<void>`).
pub type WaitFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct MediaServiceDeps {
    pub native: Arc<dyn MediaNative>,
    pub settings: Arc<dyn MediaServiceSettings>,
    pub log: Logger,
    /// Tests: the folder scan and the pause before re-reading the session.
    pub list_music: Option<ListMusicFn>,
    pub wait: Option<WaitFn>,
}

/// Apps update SMTC a moment after a command; reading at once would show the old track or state.
pub const CONTROL_SETTLE_MS: u64 = 300;

pub struct MediaService {
    native: Arc<dyn MediaNative>,
    settings: Arc<dyn MediaServiceSettings>,
    log: Logger,
    list: ListMusicFn,
    wait: WaitFn,
}

pub fn create_media_service(deps: MediaServiceDeps) -> MediaService {
    let list: ListMusicFn = match deps.list_music {
        Some(list) => list,
        None => Arc::new(
            |folder: String| -> BoxFuture<'static, anyhow::Result<Vec<MusicTrack>>> {
                async move {
                    let tracks = list_music(&folder, None).await;
                    Ok::<_, anyhow::Error>((*tracks).clone())
                }
                .boxed()
            },
        ),
    };
    let wait: WaitFn = match deps.wait {
        Some(wait) => wait,
        None => Arc::new(|ms: u64| -> BoxFuture<'static, ()> {
            tokio::time::sleep(Duration::from_millis(ms)).boxed()
        }),
    };
    MediaService {
        native: deps.native,
        settings: deps.settings,
        log: deps.log,
        list,
        wait,
    }
}

impl MediaService {
    /// What Windows is playing, or `None` (nothing, or the host is not running).
    pub async fn session(&self) -> Option<MediaSession> {
        match self.native.media_session().await {
            Ok(session) => session,
            Err(err) => {
                self.log.warn(format!("media session: {err}"));
                None
            }
        }
    }

    /// Send play/pause/next/previous, then the session as it is after the app reacted.
    pub async fn control(&self, action: MediaAction) -> Option<MediaSession> {
        if let Err(err) = self.native.media_control(action).await {
            // Still answer with the session, so the overlay shows the real state rather than an error.
            self.log.warn(format!("media {}: {err}", action.as_str()));
        }
        (self.wait)(CONTROL_SETTLE_MS).await;
        self.session().await
    }

    /// The music folder's tracks; no folder chosen gives none.
    pub async fn library(&self) -> MusicLibrary {
        let folder = match self.settings.get().music.folder {
            Some(folder) if !folder.is_empty() => folder,
            _ => {
                return MusicLibrary {
                    folder: None,
                    tracks: Vec::new(),
                }
            }
        };
        match (self.list)(folder.clone()).await {
            Ok(tracks) => MusicLibrary {
                folder: Some(folder),
                tracks,
            },
            Err(err) => {
                self.log.warn(format!("music folder {folder}: {err}"));
                MusicLibrary {
                    folder: Some(folder),
                    tracks: Vec::new(),
                }
            }
        }
    }
}
