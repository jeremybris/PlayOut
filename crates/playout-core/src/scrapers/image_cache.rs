// The media cache (userData/media): one folder per game with the scraped, copied and custom images, served to the UI as
// media://cache/<game folder>/<file>?v=<mtime>.
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::MediaKind;

use super::http::{
    http_bytes, redact_url, HttpError, HttpOptions, Limiter, RequestInit, USER_AGENT,
};
use super::types::{ImageCacheRemoveOptions, MediaPolicy};
use crate::convert::convert_service::ConvertImageCache;
use crate::logger::Logger;
use crate::util::fs::{ensure_dir, is_missing, list_dir, StatsExt};
use crate::util::text::js_trim;

const DOWNLOAD_TIMEOUT_MS: u64 = 45_000;
/// Extra attempts for 429 / 5xx and network errors (ScreenScraper answers 429 when its thread limit is hit).
const DOWNLOAD_RETRIES: u32 = 3;
/// Statuses that are an answer about the URL itself; any other failure may pass (see `MediaPolicy.on_network_error`).
const MISSING_STATUSES: [u16; 3] = [400, 404, 410];

pub const MEDIA_SCHEME: &str = "media";
pub const MEDIA_URL_PREFIX: &str = "media://cache/";

/// Game ids contain ':' which cannot appear in file names or URL hosts; map them to a safe folder name.
pub fn safe_game_id(game_id: &str) -> String {
    let mut out = String::with_capacity(game_id.len());
    for c in game_id.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else {
            // JS replaces UTF-16 units: a character outside the BMP becomes two underscores.
            out.extend(std::iter::repeat_n('_', c.len_utf16()));
        }
    }
    out
}

fn ext_by_type(content_type: &str) -> Option<&'static str> {
    Some(match content_type {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "image/svg+xml" => ".svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => ".ico",
        "video/mp4" => ".mp4",
        "video/webm" => ".webm",
        _ => return None,
    })
}

const KNOWN_EXTS: [&str; 9] = [
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".svg", ".ico", ".mp4", ".webm",
];

/// Node's `path.extname`: from the last '.' of the base name, '' when there is none or it is the name's first
/// character.
fn extname(path: &str) -> &str {
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let path = path.trim_end_matches(is_sep);
    let base = path.rsplit(is_sep).next().unwrap_or("");
    match base.rfind('.') {
        None | Some(0) => "",
        Some(_) if base == ".." => "",
        Some(at) => &base[at..],
    }
}

fn ext_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let ext = extname(parsed.path()).to_lowercase();
    if !KNOWN_EXTS.contains(&ext.as_str()) {
        return None;
    }
    Some(if ext == ".jpeg" {
        ".jpg".to_string()
    } else {
        ext
    })
}

/// File stem of scraped art: `cover`, `screenshot-N`.
fn stem_of(kind: MediaKind, index: Option<i64>) -> String {
    if kind == MediaKind::Screenshot {
        format!("screenshot-{}", index.unwrap_or(0))
    } else {
        kind.as_str().to_string()
    }
}

const STEAM_THUMB_PREFIX: &str = "steam-thumb-";

/// File stem of a Steam store screenshot's thumbnail (the game page's screenshot row): never starts like a scraped
/// kind's stem, so removing a kind's files (`remove`) leaves it alone.
pub fn steam_thumbnail_stem(key: &str) -> String {
    format!("{STEAM_THUMB_PREFIX}{key}")
}

/// File stem of the user's own art (`custom-cover`): never touched by the scraped `cover.*` writes or removals.
/// Never asked for a screenshot.
pub fn custom_stem(kind: MediaKind) -> String {
    format!("custom-{}", kind.as_str())
}

/// `fs.rm(path, { force: true })`: a file that is not there is no failure.
async fn rm_force(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(err) if !is_missing(&err) => Err(err),
        _ => Ok(()),
    }
}

/// `decodeURIComponent`; `None` where it throws.
fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'%'
            && !bytes
                .get(at + 1..at + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        {
            return None;
        }
    }
    percent_encoding::percent_decode_str(text)
        .decode_utf8()
        .ok()
        .map(|text| text.into_owned())
}

/// The parameter of [`create_image_cache`].
pub struct CreateImageCacheDeps {
    pub dir: PathBuf,
    pub log: Logger,
}

type Download = Shared<BoxFuture<'static, Option<String>>>;

struct Inner {
    dir: PathBuf,
    log: Logger,
    inflight: Mutex<HashMap<String, Download>>,
    #[cfg(test)]
    stub: Option<Arc<dyn ImageCacheStub>>,
}

/// Test seam: what answers in the cache's place in the metadata service's tests (the TS tests passed an `ImageCache`
/// object of their own).
#[cfg(test)]
#[async_trait]
pub trait ImageCacheStub: Send + Sync {
    async fn import_remote(
        &self,
        game_id: &str,
        kind: MediaKind,
        url: &str,
        index: Option<i64>,
        policy: Option<&MediaPolicy>,
    ) -> Option<String>;

    async fn import_local(&self, game_id: &str, kind: MediaKind, path: &Path) -> Option<String>;

    async fn remove(&self, game_id: &str, kind: Option<MediaKind>);
}

#[cfg(test)]
impl ImageCache {
    /// A cache whose downloads, copies and removals `stub` answers; nothing is written.
    pub fn stubbed(dir: &Path, stub: Arc<dyn ImageCacheStub>) -> Self {
        ImageCache {
            inner: Arc::new(Inner {
                dir: dir.to_path_buf(),
                log: Logger::silent(),
                inflight: Mutex::new(HashMap::new()),
                stub: Some(stub),
            }),
        }
    }
}

/// The image cache.
///
/// PORT-NOTE: the TS `ImageCache` interface (scrapers/types.ts) had this one implementation; it is a struct here, and
/// what only needs a part of it takes its own narrow trait (`ConvertImageCache`, the IPC handlers' `ImageCacheApi`).
#[derive(Clone)]
pub struct ImageCache {
    inner: Arc<Inner>,
}

/// Forgets a download when it ends, however it ends (TS: `finally`).
struct InflightEntry {
    inner: Arc<Inner>,
    key: String,
}

impl Drop for InflightEntry {
    fn drop(&mut self) {
        self.inner.inflight.lock().remove(&self.key);
    }
}

impl Inner {
    fn to_url(&self, sid: &str, name: &str, mtime_ms: f64) -> String {
        // Math.round
        format!(
            "{MEDIA_URL_PREFIX}{sid}/{name}?v={}",
            (mtime_ms + 0.5).floor() as i64
        )
    }

    /// Remove stale variants of the same media kind (e.g. cover.png once cover.jpg is written), keeping `keep`.
    async fn remove_variants(
        &self,
        game_dir: &Path,
        stem: &str,
        keep: &str,
    ) -> std::io::Result<()> {
        let prefix = format!("{stem}.");
        for entry in list_dir(game_dir).await {
            if entry.is_file() && entry.name != keep && entry.name.starts_with(&prefix) {
                rm_force(&entry.path).await?;
            }
        }
        Ok(())
    }

    /// Write `<stem>.<ext>` atomically (tmp file, then rename over the old file of the same name) and only then drop
    /// the other extensions of the stem: a failed write (ENOSPC, a locked tmp file) leaves the file `media[kind]`
    /// points at in place instead of a URL to a deleted file.
    async fn write_buffer(
        &self,
        game_id: &str,
        stem: &str,
        ext: &str,
        data: &[u8],
    ) -> std::io::Result<String> {
        let sid = safe_game_id(game_id);
        let game_dir = self.dir.join(&sid);
        ensure_dir(&game_dir).await?;
        let name = format!("{stem}{ext}");
        let file = game_dir.join(&name);
        let mut tmp = OsString::from(file.as_os_str());
        tmp.push(format!(".{}.tmp", std::process::id()));
        tokio::fs::write(&tmp, data).await?;
        tokio::fs::rename(&tmp, &file).await?;
        self.remove_variants(&game_dir, stem, &name).await?;
        let stats = tokio::fs::metadata(&file).await?;
        Ok(self.to_url(&sid, &name, stats.mtime_ms()))
    }

    async fn copy_file(&self, game_id: &str, stem: &str, file_path: &Path) -> Option<String> {
        let copied = async {
            let data = tokio::fs::read(file_path).await?;
            if data.len() < 64 {
                return Ok(None);
            }
            let mut ext = extname(&file_path.to_string_lossy()).to_lowercase();
            if ext == ".jpeg" || !KNOWN_EXTS.contains(&ext.as_str()) {
                ext = ".jpg".to_string();
            }
            self.write_buffer(game_id, stem, &ext, &data)
                .await
                .map(Some)
        };
        let copied: std::io::Result<Option<String>> = copied.await;
        copied.unwrap_or_else(|err| {
            self.log.warn(format!(
                "media copy error {}: {err}",
                file_path.to_string_lossy()
            ));
            None
        })
    }

    async fn fetch_into(
        &self,
        game_id: &str,
        stem: &str,
        url: &str,
        policy: &MediaPolicy,
    ) -> anyhow::Result<Option<String>> {
        let network_error = |status: Option<u16>| {
            if let Some(on_network_error) = &policy.on_network_error {
                on_network_error(url, status);
            }
        };
        let answer = http_bytes(
            url,
            RequestInit {
                headers: IndexMap::from([
                    ("User-Agent".to_string(), USER_AGENT.to_string()),
                    ("Accept".to_string(), "image/*, */*;q=0.8".to_string()),
                ]),
                ..Default::default()
            },
            HttpOptions {
                timeout_ms: Some(policy.timeout_ms.unwrap_or(DOWNLOAD_TIMEOUT_MS)),
                retries: Some(policy.retries.unwrap_or(DOWNLOAD_RETRIES)),
                limiter: policy
                    .limiter
                    .clone()
                    .map(|limiter| limiter as Arc<dyn Limiter>),
                gate: policy.gate.clone(),
                log: Some(self.log.clone()),
                ..Default::default()
            },
        )
        .await?;
        let content_type = answer.content_type.unwrap_or_default();
        let content_type =
            js_trim(content_type.split(';').next().unwrap_or_default()).to_lowercase();
        if policy.image_only == Some(true) && !content_type.starts_with("image/") {
            // An error page in place of the file (Drive's quota and sign-in pages): a failure, never saved as art.
            self.log.debug(format!(
                "media download got {} instead of an image: {}",
                if content_type.is_empty() {
                    "no type"
                } else {
                    &content_type
                },
                redact_url(url)
            ));
            network_error(None);
            return Ok(None);
        }
        let ext = ext_by_type(&content_type)
            .map(str::to_string)
            .or_else(|| ext_from_url(url))
            .unwrap_or_else(|| ".jpg".to_string());
        // Tiny bodies are placeholders or error texts (ScreenScraper answers "NOMEDIA" with status 200).
        if answer.data.len() < 64 {
            return Ok(None);
        }
        Ok(Some(
            self.write_buffer(game_id, stem, &ext, &answer.data).await?,
        ))
    }

    async fn download_now(
        &self,
        game_id: &str,
        stem: &str,
        url: &str,
        policy: &MediaPolicy,
    ) -> Option<String> {
        let err = match self.fetch_into(game_id, stem, url, policy).await {
            Ok(saved) => return saved,
            Err(err) => err,
        };
        let status = err
            .downcast_ref::<HttpError>()
            .map(|http| http.status)
            .filter(|status| *status > 0);
        match status {
            Some(status) => {
                // A 404 is the expected answer for a direct URL that does not exist: debug, not a warning per miss.
                let line = format!("media download failed {status} {}", redact_url(url));
                if status == 404 {
                    self.log.debug(line);
                } else {
                    self.log.warn(line);
                }
                if MISSING_STATUSES.contains(&status) {
                    return None;
                }
            }
            None => self
                .log
                .warn(format!("media download error {}: {err}", redact_url(url))),
        }
        if let Some(on_network_error) = &policy.on_network_error {
            on_network_error(url, status);
        }
        None
    }
}

impl ImageCache {
    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// Download a remote image into the game's folder as `<stem>.<ext>` (one download per game, stem and URL at a
    /// time).
    async fn download(
        &self,
        game_id: &str,
        stem: String,
        url: &str,
        policy: Option<&MediaPolicy>,
    ) -> Option<String> {
        let key = format!("{game_id}|{stem}|{url}");
        let task = {
            let mut inflight = self.inner.inflight.lock();
            match inflight.get(&key) {
                Some(existing) => existing.clone(),
                None => {
                    let (inner, entry_key) = (self.inner.clone(), key.clone());
                    let (game_id, url) = (game_id.to_string(), url.to_string());
                    let policy = policy.cloned().unwrap_or_default();
                    // Its own task: like a promise, it goes on when the caller that started it goes away.
                    let handle = crate::main_process::spawn_awaited(async move {
                        // Made in here, not captured: a runtime that shuts down drops the task inside `spawn`, and
                        // the guard's drop would then wait for the lock held around it.
                        let entry = InflightEntry {
                            inner,
                            key: entry_key,
                        };
                        entry
                            .inner
                            .download_now(&game_id, &stem, &url, &policy)
                            .await
                    });
                    let task: Download =
                        async move { handle.await.ok().flatten() }.boxed().shared();
                    inflight.insert(key, task.clone());
                    task
                }
            }
        };
        task.await
    }

    /// Download a remote image into the cache (retrying 429/5xx, through `policy` when the host is rate limited);
    /// returns the media:// URL or `None`.
    pub async fn import_remote(
        &self,
        game_id: &str,
        kind: MediaKind,
        url: &str,
        index: Option<i64>,
        policy: Option<&MediaPolicy>,
    ) -> Option<String> {
        #[cfg(test)]
        if let Some(stub) = &self.inner.stub {
            return stub.import_remote(game_id, kind, url, index, policy).await;
        }
        self.download(game_id, stem_of(kind, index), url, policy)
            .await
    }

    /// Download the thumbnail of a Steam store screenshot (the game page's row) as `steam-thumb-<key>.<ext>`, `key`
    /// naming the screenshot (not its place in the list); returns the media:// URL or `None`.
    pub async fn import_steam_thumbnail(
        &self,
        game_id: &str,
        key: &str,
        url: &str,
        policy: Option<&MediaPolicy>,
    ) -> Option<String> {
        self.download(game_id, steam_thumbnail_stem(key), url, policy)
            .await
    }

    /// Move a game's media folder to another game id (a converted ROM): resolves to the map from each old media URL
    /// to the moved file's. Nothing moves when the target folder exists already (URLs then stay as they were).
    pub async fn move_game(
        &self,
        from_id: &str,
        to_id: &str,
    ) -> Arc<dyn Fn(&str) -> String + Send + Sync> {
        let from = safe_game_id(from_id);
        let to = safe_game_id(to_id);
        let same = || -> Arc<dyn Fn(&str) -> String + Send + Sync> { Arc::new(str::to_string) };
        if from == to {
            return same();
        }
        let source = self.inner.dir.join(&from);
        let target = self.inner.dir.join(&to);
        if tokio::fs::metadata(&target).await.is_ok() {
            return same();
        }
        // Free: the folder moves there.
        if let Err(err) = tokio::fs::rename(&source, &target).await {
            if !is_missing(&err) {
                self.inner
                    .log
                    .warn(format!("media folder of {from_id} could not move: {err}"));
            }
            return same();
        }
        let prefix = format!("{MEDIA_URL_PREFIX}{from}/");
        Arc::new(move |url: &str| match url.strip_prefix(&prefix) {
            Some(rest) => format!("{MEDIA_URL_PREFIX}{to}/{rest}"),
            None => url.to_string(),
        })
    }

    /// Delete the game's saved Steam screenshot thumbnails whose key is not in `keep`.
    pub async fn prune_steam_thumbnails(
        &self,
        game_id: &str,
        keep: &HashSet<String>,
    ) -> anyhow::Result<()> {
        let stems: HashSet<String> = keep.iter().map(|key| steam_thumbnail_stem(key)).collect();
        for entry in list_dir(self.inner.dir.join(safe_game_id(game_id))).await {
            if !entry.is_file() || !entry.name.starts_with(STEAM_THUMB_PREFIX) {
                continue;
            }
            let stem = &entry.name[..entry.name.len() - extname(&entry.name).len()];
            if !stems.contains(stem) {
                rm_force(&entry.path).await?;
            }
        }
        Ok(())
    }

    /// Copy a local file into the cache; returns the media:// URL or `None`.
    pub async fn import_local(
        &self,
        game_id: &str,
        kind: MediaKind,
        file_path: impl AsRef<Path>,
        index: Option<i64>,
    ) -> Option<String> {
        #[cfg(test)]
        if let Some(stub) = &self.inner.stub {
            return stub.import_local(game_id, kind, file_path.as_ref()).await;
        }
        self.inner
            .copy_file(game_id, &stem_of(kind, index), file_path.as_ref())
            .await
    }

    /// Copy a host's image of a game into the cache as `<kind>-host.<ext>` (screenshots `screenshot-<n>-host`): a name
    /// the metadata lookups' `<kind>.<ext>` writes never delete, so a lookup landing at the same moment cannot leave
    /// either URL pointing at a deleted file. Removing the kind (`remove`) removes it too.
    pub async fn import_host_copy(
        &self,
        game_id: &str,
        kind: MediaKind,
        file_path: impl AsRef<Path>,
        index: Option<i64>,
    ) -> Option<String> {
        let stem = format!("{}-host", stem_of(kind, index));
        self.inner
            .copy_file(game_id, &stem, file_path.as_ref())
            .await
    }

    /// Copy the user's own art into the cache as `custom-<kind>.<ext>`: a name the scraped art (`<kind>.<ext>`) never
    /// writes over, so a download that was in flight when the user chose a file cannot replace or delete it. Never
    /// asked for a screenshot.
    pub async fn import_custom(
        &self,
        game_id: &str,
        kind: MediaKind,
        file_path: impl AsRef<Path>,
    ) -> Option<String> {
        self.inner
            .copy_file(game_id, &custom_stem(kind), file_path.as_ref())
            .await
    }

    /// Delete the scraped files of one kind (or the game's whole folder); custom copies only go with `custom`.
    pub async fn remove(
        &self,
        game_id: &str,
        kind: Option<MediaKind>,
        options: Option<ImageCacheRemoveOptions>,
    ) -> anyhow::Result<()> {
        #[cfg(test)]
        if let Some(stub) = &self.inner.stub {
            stub.remove(game_id, kind).await;
            return Ok(());
        }
        let game_dir = self.inner.dir.join(safe_game_id(game_id));
        let Some(kind) = kind else {
            return match tokio::fs::remove_dir_all(&game_dir).await {
                Err(err) if !is_missing(&err) => Err(err.into()),
                _ => Ok(()),
            };
        };
        let stem = if options.is_some_and(|options| options.custom == Some(true)) {
            custom_stem(kind)
        } else {
            kind.as_str().to_string()
        };
        for entry in list_dir(&game_dir).await {
            if entry.is_file() && entry.name.starts_with(&stem) {
                rm_force(&entry.path).await?;
            }
        }
        Ok(())
    }

    /// Map a media:// URL path ('/steam_620/cover.jpg') to an absolute file inside the cache, or `None`.
    pub fn resolve(&self, url_path: &str) -> Option<PathBuf> {
        let decoded = decode_uri_component(url_path)?;
        let rel = decoded
            .trim_start_matches('/')
            .replace('/', std::path::MAIN_SEPARATOR_STR);
        if rel.is_empty()
            || rel
                .split(MAIN_SEPARATOR)
                .any(|part| part == ".." || part.is_empty())
        {
            return None;
        }
        // A `rel` with a drive of its own ("C:x") replaces the folder in `join`; the check below refuses it.
        let abs = std::path::absolute(self.inner.dir.join(rel)).ok()?;
        let root = format!(
            "{}{MAIN_SEPARATOR}",
            self.inner.dir.to_string_lossy().to_lowercase()
        );
        if !abs.to_string_lossy().to_lowercase().starts_with(&root) {
            return None;
        }
        Some(abs)
    }
}

/// main_process hands the cache itself to Convert (as the original did).
#[async_trait]
impl ConvertImageCache for ImageCache {
    async fn move_game(
        &self,
        from_id: &str,
        to_id: &str,
    ) -> anyhow::Result<crate::convert::convert_service::MediaUrl> {
        Ok(ImageCache::move_game(self, from_id, to_id).await)
    }
}

pub fn create_image_cache(deps: CreateImageCacheDeps) -> ImageCache {
    // `path.resolve`: absolute, without a separator at the end.
    let dir = std::path::absolute(&deps.dir)
        .unwrap_or(deps.dir)
        .components()
        .collect();
    ImageCache {
        inner: Arc::new(Inner {
            dir,
            log: deps.log,
            inflight: Mutex::new(HashMap::new()),
            #[cfg(test)]
            stub: None,
        }),
    }
}
