//! The Steam screenshot mirror: a public Google Drive folder holding PlayOut's saved screenshot thumbnails, one
//! `steam_<appId>` folder per game (its `steam-thumb-<key>.jpg` files, named as the image cache names them), plus
//! `steam-screenshots.json`: the games' screenshot lists with the Drive file of each thumbnail. A first-time setup
//! takes both from it: no Steam store read per game (one a second at most) and no Steam CDN download. A game the
//! manifest does not cover (uploaded after it was made) still gets its thumbnails from its folder; only its list
//! comes from Steam. Steam stays the source for anything the mirror lacks or fails to give.
//!
//! Port of `src/main/scrapers/screenshot-mirror.ts`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, bail, Context};
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::types::SteamScreenshot;
use regex::Regex;
use serde_json::Value;

use super::http::{http_text, HttpOptions, RequestInit, USER_AGENT};
use crate::logger::Logger;
use crate::util::google_drive::{drive_file_url, drive_listing_url, parse_drive_listing};

pub const SCREENSHOT_MIRROR_FOLDER_ID: &str = "17I39D1VSUFZ2SK_8271tjcG6_BL_ekGk";
pub const SCREENSHOT_MANIFEST_NAME: &str = "steam-screenshots.json";
/// A failed folder read is tried again after this long (not on every game).
const RETRY_AFTER_MS: i64 = 15 * 60 * 1000;
const LISTING_TIMEOUT_MS: u64 = 30_000;
const MANIFEST_TIMEOUT_MS: u64 = 2 * 60_000;

static GAME_FOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^steam_([0-9]+)$").expect("static regex"));
static THUMB_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^steam-thumb-([A-Za-z0-9_-]{16})\.jpg$").expect("static regex"));
static DRIVE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("static regex"));

/// Steam's own image hosts: the list is shown and downloaded from, so nothing else is taken from the file.
const STEAM_HOSTS: [&str; 4] = [
    "steamstatic.com",
    "akamaihd.net",
    "steampowered.com",
    "steamusercontent.com",
];

fn steam_url(s: &str) -> bool {
    let Ok(url) = url::Url::parse(s) else {
        return false;
    };
    let host = url.host_str().unwrap_or("").to_lowercase();
    url.scheme() == "https"
        && STEAM_HOSTS.iter().any(|h| {
            host.strip_suffix(h)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        })
}

/// A screenshot as the manifest lists it: Steam's own URLs, plus the Drive file of its thumbnail when mirrored.
///
/// PORT-NOTE: TS extends SteamScreenshot, whose other fields (`local`, `missing`, `failures`) a manifest entry never
/// has; [`MirroredScreenshot::screenshot`] gives the plain one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirroredScreenshot {
    pub thumbnail: String,
    pub full: String,
    pub drive: Option<String>,
}

impl MirroredScreenshot {
    /// The screenshot without its Drive file.
    pub fn screenshot(&self) -> SteamScreenshot {
        SteamScreenshot {
            thumbnail: self.thumbnail.clone(),
            full: self.full.clone(),
            ..Default::default()
        }
    }
}

/// What the mirror has for a game.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorEntry {
    /// The game's screenshot list (the manifest's), `None` when the manifest does not cover the game.
    pub list: Option<Vec<MirroredScreenshot>>,
    /// Drive files of the game's folder by thumbnail key (`steam-thumb-<key>.jpg`), for a game the manifest lacks.
    pub files: HashMap<String, String>,
}

#[async_trait]
pub trait ScreenshotMirror: Send + Sync {
    /// The game's mirrored list and files (`None`: the mirror has nothing for it, or could not be read).
    async fn for_app(&self, app_id: i64) -> anyhow::Result<Option<MirrorEntry>>;
    /// A mirrored thumbnail's download URL.
    fn file_url(&self, drive_id: &str) -> String;
    /// Lets the folder listing and the manifest (about 25 MB parsed) go; the next for_app reads them from Drive
    /// again. A failed read's wait stands. Called a while after the last pass that used the mirror
    /// (steam_screenshots.rs).
    fn release(&self) {}
}

/// `(url, timeoutMs) => Promise<string>`.
pub type FetchText =
    Arc<dyn Fn(String, u64) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>;

pub struct ScreenshotMirrorDeps {
    pub log: Logger,
    pub folder_id: Option<String>,
    /// Tests.
    pub fetch_text: Option<FetchText>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

type Games = HashMap<String, Vec<MirroredScreenshot>>;

struct Root {
    /// Game folders by app id.
    folders: HashMap<String, String>,
    /// The manifest's games (empty without a manifest, or with an unreadable one).
    games: Games,
}

type Loading = Shared<BoxFuture<'static, Option<Arc<Root>>>>;

#[derive(Default)]
struct State {
    loaded: Option<Arc<Root>>,
    loading: Option<Loading>,
    failed_at: Option<i64>,
    /// Bumped by release(): a read still in flight then serves its callers but is not kept.
    generation: u64,
}

struct Inner {
    log: Logger,
    folder_id: String,
    fetch_text: FetchText,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    state: Mutex<State>,
}

/// The mirror over Google Drive (the object `createScreenshotMirror` returns in TS).
pub struct DriveScreenshotMirror {
    inner: Arc<Inner>,
}

pub fn create_screenshot_mirror(deps: ScreenshotMirrorDeps) -> DriveScreenshotMirror {
    let log = deps.log;
    let fetch_text = deps.fetch_text.unwrap_or_else(|| {
        let log = log.clone();
        Arc::new(move |url: String, timeout_ms: u64| {
            http_text(
                &url,
                RequestInit {
                    headers: [("User-Agent".to_string(), USER_AGENT.to_string())]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
                HttpOptions {
                    timeout_ms: Some(timeout_ms),
                    retries: Some(2),
                    log: Some(log.clone()),
                    ..Default::default()
                },
            )
            .boxed()
        })
    });
    DriveScreenshotMirror {
        inner: Arc::new(Inner {
            log,
            folder_id: deps
                .folder_id
                .unwrap_or_else(|| SCREENSHOT_MIRROR_FOLDER_ID.to_string()),
            fetch_text,
            now: deps
                .now
                .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
            state: Mutex::new(State::default()),
        }),
    }
}

/// The manifest's schema: `{ version: 1, games: { <app id>: [{ thumbnail, full, drive? }] } }`. One entry that does
/// not fit refuses the whole file; unknown fields are dropped.
fn parse_manifest(raw: &str) -> anyhow::Result<Games> {
    let value: Value = serde_json::from_str(raw.strip_prefix('\u{FEFF}').unwrap_or(raw))?;
    if value.get("version").and_then(Value::as_f64) != Some(1.0) {
        bail!("version: expected 1");
    }
    let games = value
        .get("games")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("games: expected an object"))?;
    let mut out = Games::with_capacity(games.len());
    for (app_id, shots) in games {
        if app_id.is_empty() || !app_id.bytes().all(|b| b.is_ascii_digit()) {
            bail!("games: {app_id:?} is not an app id");
        }
        let shots = shots
            .as_array()
            .ok_or_else(|| anyhow!("games.{app_id}: expected a list"))?
            .iter()
            .map(parse_shot)
            .collect::<anyhow::Result<Vec<_>>>()
            .with_context(|| format!("games.{app_id}"))?;
        out.insert(app_id.clone(), shots);
    }
    Ok(out)
}

fn parse_shot(value: &Value) -> anyhow::Result<MirroredScreenshot> {
    let steam = |field: &str| -> anyhow::Result<String> {
        value
            .get(field)
            .and_then(Value::as_str)
            .filter(|url| steam_url(url))
            .map(str::to_string)
            .ok_or_else(|| anyhow!("{field}: expected a Steam URL"))
    };
    let drive = match value.get("drive") {
        None => None,
        Some(Value::String(id)) if DRIVE_ID.is_match(id) => Some(id.clone()),
        Some(_) => bail!("drive: expected a Drive file id"),
    };
    Ok(MirroredScreenshot {
        thumbnail: steam("thumbnail")?,
        full: steam("full")?,
        drive,
    })
}

impl Inner {
    async fn fetch(&self, url: String, timeout_ms: u64) -> anyhow::Result<String> {
        (self.fetch_text)(url, timeout_ms).await
    }

    async fn read_manifest(&self, file_id: &str) -> Games {
        let games = self
            .fetch(drive_file_url(file_id), MANIFEST_TIMEOUT_MS)
            .await
            .and_then(|raw| parse_manifest(&raw));
        games.unwrap_or_else(|err| {
            // The game folders still serve: only the lists then come from Steam.
            self.log.warn(format!(
                "screenshot mirror: {SCREENSHOT_MANIFEST_NAME} unreadable: {err:#}"
            ));
            Games::new()
        })
    }

    async fn load(&self) -> anyhow::Result<Root> {
        let mut folders = HashMap::new();
        let mut manifest_id: Option<String> = None;
        let listing = self
            .fetch(drive_listing_url(&self.folder_id), LISTING_TIMEOUT_MS)
            .await?;
        for entry in parse_drive_listing(&listing) {
            if let Some(m) = GAME_FOLDER.captures(&entry.name) {
                folders.insert(m[1].to_string(), entry.id);
            } else if entry.name == SCREENSHOT_MANIFEST_NAME {
                manifest_id = Some(entry.id);
            }
        }
        let games = match manifest_id {
            Some(id) => self.read_manifest(&id).await,
            None => Games::new(),
        };
        self.log.info(format!(
            "screenshot mirror: {} game folder(s), {} game list(s) in the manifest",
            folders.len(),
            games.len()
        ));
        Ok(Root { folders, games })
    }

    /// The folder and manifest: kept, being read (every caller shares the one read), or read now.
    fn root(self: &Arc<Self>) -> Loading {
        let mut state = self.state.lock();
        if let Some(loaded) = &state.loaded {
            return futures::future::ready(Some(loaded.clone()))
                .boxed()
                .shared();
        }
        if state
            .failed_at
            .is_some_and(|at| (self.now)() - at < RETRY_AFTER_MS)
        {
            return futures::future::ready(None).boxed().shared();
        }
        if let Some(loading) = &state.loading {
            return loading.clone();
        }
        let started = state.generation;
        let inner = self.clone();
        let loading = async move {
            let result = crate::main_process::caught(inner.load()).await;
            let mut state = inner.state.lock();
            state.loading = None;
            match result {
                Ok(root) => {
                    let root = Arc::new(root);
                    if started == state.generation {
                        state.loaded = Some(root.clone());
                    }
                    Some(root)
                }
                Err(err) => {
                    inner
                        .log
                        .warn(format!("screenshot mirror unavailable: {err:#}"));
                    state.failed_at = Some((inner.now)());
                    None
                }
            }
        }
        .boxed()
        .shared();
        state.loading = Some(loading.clone());
        loading
    }

    async fn folder_files(&self, id: &str) -> anyhow::Result<HashMap<String, String>> {
        let listing = self
            .fetch(drive_listing_url(id), LISTING_TIMEOUT_MS)
            .await?;
        Ok(parse_drive_listing(&listing)
            .into_iter()
            .filter_map(|entry| {
                let key = THUMB_FILE.captures(&entry.name)?[1].to_string();
                Some((key, entry.id))
            })
            .collect())
    }
}

#[async_trait]
impl ScreenshotMirror for DriveScreenshotMirror {
    async fn for_app(&self, app_id: i64) -> anyhow::Result<Option<MirrorEntry>> {
        let loading = self.inner.root();
        let Some(root) = loading.await else {
            return Ok(None);
        };
        let app_id = app_id.to_string();
        if let Some(list) = root.games.get(&app_id) {
            return Ok(Some(MirrorEntry {
                list: Some(list.clone()),
                files: HashMap::new(),
            }));
        }
        let Some(folder) = root.folders.get(&app_id) else {
            return Ok(None);
        };
        let files = self.inner.folder_files(folder).await?;
        Ok((!files.is_empty()).then_some(MirrorEntry { list: None, files }))
    }

    fn file_url(&self, drive_id: &str) -> String {
        drive_file_url(drive_id)
    }

    fn release(&self) {
        let mut state = self.inner.state.lock();
        state.generation += 1;
        state.loaded = None;
    }
}
