use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::overlay::{
    MediaAction, MediaSession, MediaSessionStatus, MusicLibrary, MusicTrack,
};
use playout_shared::types::Settings;

use super::media_service::{
    create_media_service, ListMusicFn, MediaNative, MediaService, MediaServiceDeps,
    MediaServiceSettings, WaitFn, CONTROL_SETTLE_MS,
};
use crate::logger::{create_logger, Logger};

// ---------------------------------------------------------------------------------------------------------------
// The logger the TS tests made of `vi.fn()`s: the lines logged on this thread
// ---------------------------------------------------------------------------------------------------------------

pub(super) struct LogCapture {
    lines: Arc<Mutex<Vec<(tracing::Level, String)>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    pub(super) fn warns(&self) -> Vec<String> {
        self.lines
            .lock()
            .iter()
            .filter(|(level, _)| *level == tracing::Level::WARN)
            .map(|(_, text)| text.clone())
            .collect()
    }
}

struct CaptureSubscriber {
    lines: Arc<Mutex<Vec<(tracing::Level, String)>>>,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.lines
            .lock()
            .push((*event.metadata().level(), visitor.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger whose lines are collected (on this thread) until the capture is dropped.
pub(super) fn capturing_logger(scope: &str) -> (Logger, LogCapture) {
    let log = create_logger(scope);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(CaptureSubscriber {
        lines: lines.clone(),
    });
    (
        log,
        LogCapture {
            lines,
            _guard: guard,
        },
    )
}

// ---------------------------------------------------------------------------------------------------------------

fn playing() -> MediaSession {
    MediaSession {
        app: "Spotify.exe".to_string(),
        title: "Song".to_string(),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        status: MediaSessionStatus::Playing,
        art: None,
        can_next: true,
        can_previous: true,
    }
}

struct SettingsWith(Option<String>);

impl MediaServiceSettings for SettingsWith {
    fn get(&self) -> Settings {
        let mut settings = default_settings();
        settings.music.folder = self.0.clone();
        settings
    }
}

type SessionFn = Box<dyn Fn() -> anyhow::Result<Option<MediaSession>> + Send + Sync>;
type ControlFn = Box<dyn Fn(MediaAction) -> anyhow::Result<()> + Send + Sync>;

/// `Partial<MediaNative>`: what is not given answers no session and accepts every command.
#[derive(Default)]
struct FakeNative {
    media_session: Option<SessionFn>,
    media_control: Option<ControlFn>,
}

#[async_trait]
impl MediaNative for FakeNative {
    async fn media_session(&self) -> anyhow::Result<Option<MediaSession>> {
        match &self.media_session {
            Some(f) => f(),
            None => Ok(None),
        }
    }

    async fn media_control(&self, action: MediaAction) -> anyhow::Result<()> {
        match &self.media_control {
            Some(f) => f(action),
            None => Ok(()),
        }
    }
}

struct Made {
    svc: MediaService,
    /// The arguments `wait` was called with.
    waits: Arc<Mutex<Vec<u64>>>,
    /// The arguments `listMusic` was called with.
    listed: Arc<Mutex<Vec<String>>>,
    /// `listMusic.mockRejectedValueOnce(..)`.
    list_fails_once: Arc<AtomicBool>,
}

fn make_with(
    native: FakeNative,
    folder: Option<&str>,
    log: Logger,
    on_wait: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Made {
    let waits = Arc::new(Mutex::new(Vec::new()));
    let listed = Arc::new(Mutex::new(Vec::new()));
    let list_fails_once = Arc::new(AtomicBool::new(false));
    let wait: WaitFn = {
        let waits = waits.clone();
        Arc::new(move |ms: u64| {
            waits.lock().push(ms);
            if let Some(on_wait) = &on_wait {
                on_wait();
            }
            async {}.boxed()
        })
    };
    let list_music: ListMusicFn = {
        let listed = listed.clone();
        let fails = list_fails_once.clone();
        Arc::new(move |folder: String| {
            listed.lock().push(folder);
            let fail = fails.swap(false, Ordering::SeqCst);
            async move {
                if fail {
                    anyhow::bail!("denied");
                }
                Ok(vec![MusicTrack {
                    path: "a/b.mp3".to_string(),
                    title: "b".to_string(),
                    folder: "a".to_string(),
                }])
            }
            .boxed()
        })
    };
    let svc = create_media_service(MediaServiceDeps {
        native: Arc::new(native),
        settings: Arc::new(SettingsWith(folder.map(str::to_string))),
        log,
        wait: Some(wait),
        list_music: Some(list_music),
    });
    Made {
        svc,
        waits,
        listed,
        list_fails_once,
    }
}

fn make(native: FakeNative, folder: Option<&str>) -> Made {
    make_with(native, folder, Logger::silent(), None)
}

#[tokio::test]
async fn reads_the_session_null_when_the_host_fails() {
    let (log, logs) = capturing_logger("media-test");
    let reading = make(
        FakeNative {
            media_session: Some(Box::new(|| Ok(Some(playing())))),
            ..Default::default()
        },
        None,
    );
    assert_eq!(reading.svc.session().await, Some(playing()));
    let failing = make_with(
        FakeNative {
            media_session: Some(Box::new(|| Err(anyhow::anyhow!("host down")))),
            ..Default::default()
        },
        None,
        log,
        None,
    );
    assert_eq!(failing.svc.session().await, None);
    assert!(logs.warns().iter().any(|line| line.contains("host down")));
}

#[tokio::test]
async fn sends_the_command_waits_for_the_app_then_re_reads() {
    let order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let native = {
        let on_control = order.clone();
        let on_read = order.clone();
        FakeNative {
            media_control: Some(Box::new(move |a| {
                on_control.lock().push(format!("control {}", a.as_str()));
                Ok(())
            })),
            media_session: Some(Box::new(move || {
                on_read.lock().push("read".to_string());
                Ok(Some(MediaSession {
                    status: MediaSessionStatus::Paused,
                    ..playing()
                }))
            })),
        }
    };
    let on_wait = order.clone();
    let made = make_with(
        native,
        None,
        Logger::silent(),
        Some(Arc::new(move || on_wait.lock().push("wait".to_string()))),
    );
    assert_eq!(
        made.svc
            .control(MediaAction::Toggle)
            .await
            .map(|s| s.status),
        Some(MediaSessionStatus::Paused)
    );
    assert_eq!(*order.lock(), vec!["control toggle", "wait", "read"]);
    assert_eq!(*made.waits.lock(), vec![CONTROL_SETTLE_MS]);
}

#[tokio::test]
async fn still_answers_with_the_session_when_the_command_fails() {
    let made = make(
        FakeNative {
            media_control: Some(Box::new(|_| Err(anyhow::anyhow!("no session")))),
            media_session: Some(Box::new(|| Ok(Some(playing())))),
        },
        None,
    );
    assert_eq!(made.svc.control(MediaAction::Next).await, Some(playing()));
}

#[tokio::test]
async fn lists_the_music_folder_none_without_one() {
    let none = make(FakeNative::default(), None);
    assert_eq!(
        none.svc.library().await,
        MusicLibrary {
            folder: None,
            tracks: vec![]
        }
    );
    assert!(none.listed.lock().is_empty());

    let some = make(FakeNative::default(), Some("D:\\Music"));
    assert_eq!(
        some.svc.library().await,
        MusicLibrary {
            folder: Some("D:\\Music".to_string()),
            tracks: vec![MusicTrack {
                path: "a/b.mp3".to_string(),
                title: "b".to_string(),
                folder: "a".to_string(),
            }],
        }
    );
    assert_eq!(*some.listed.lock(), vec!["D:\\Music"]);
}

#[tokio::test]
async fn gives_an_empty_list_when_the_scan_fails() {
    let made = make(FakeNative::default(), Some("X:\\Gone"));
    made.list_fails_once.store(true, Ordering::SeqCst);
    assert_eq!(
        made.svc.library().await,
        MusicLibrary {
            folder: Some("X:\\Gone".to_string()),
            tracks: vec![]
        }
    );
}

#[tokio::test(start_paused = true)]
async fn waits_for_real_by_default() {
    let reads = Arc::new(AtomicUsize::new(0));
    let native = {
        let reads = reads.clone();
        FakeNative {
            media_session: Some(Box::new(move || {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(playing()))
            })),
            ..Default::default()
        }
    };
    let svc = create_media_service(MediaServiceDeps {
        native: Arc::new(native),
        settings: Arc::new(SettingsWith(None)),
        log: Logger::silent(),
        list_music: None,
        wait: None,
    });
    let p = tokio::spawn(async move { svc.control(MediaAction::Play).await });
    // Let the command go out and the wait start before the clock moves.
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_millis(CONTROL_SETTLE_MS - 1)).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(p.await.unwrap(), Some(playing()));
}
