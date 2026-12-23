use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;

use crate::host::{
    host, CustomScheme, Privileges, ProtocolBody, ProtocolHandler, ProtocolRequest,
    ProtocolResponse,
};
use crate::logger::{create_logger, Logger};
use crate::media::music_protocol::MUSIC_SCHEME;
use crate::scrapers::image_cache::MEDIA_SCHEME;
use crate::streaming::remote_library::is_media_revision;

/// Must run before the host is ready. Every custom scheme goes in this one call.
pub fn register_media_scheme() {
    host().register_schemes_as_privileged(&[
        CustomScheme {
            scheme: MEDIA_SCHEME,
            privileges: Privileges {
                standard: true,
                secure: true,
                support_fetch_api: true,
                stream: true,
                bypass_csp: false,
                cors_enabled: false,
            },
        },
        // The overlay's music player (media/music_protocol.rs).
        MUSIC_SCHEME,
    ]);
}

/// A paired host's image (Streaming): `media://remote/<hostId>/<hostGameId>/<kind>` resolved to a local file, fetched
/// through the host connection and cached first. `None` = 404 (host unknown or offline with nothing cached). `rev`:
/// the URL's `?v=`, the host's revision of the image (a replaced image is fetched again). The file may be an earlier
/// revision's (the host could not be reached): that answer is not to be kept under the new revision's URL.
///
/// Arguments: `(host_id, host_game_id, kind, rev)`. An `Err` counts as `None`.
pub type RemoteMediaResolver = Arc<
    dyn Fn(
            String,
            String,
            String,
            Option<String>,
        ) -> BoxFuture<'static, anyhow::Result<Option<PathBuf>>>
        + Send
        + Sync,
>;

/// The three parts of a `media://remote/...` path, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMediaParts {
    pub host_id: String,
    pub host_game_id: String,
    pub kind: String,
}

/// JS `decodeURIComponent`: `None` where it throws (a `%` without two hex digits, bytes that are not UTF-8).
fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The three parts of a `media://remote/...` path, decoded; `None` when the path is not exactly that.
pub fn remote_media_parts(pathname: &str) -> Option<RemoteMediaParts> {
    let parts: Vec<&str> = pathname.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() != 3 {
        return None;
    }
    let host_id = decode_uri_component(parts[0])?;
    let host_game_id = decode_uri_component(parts[1])?;
    let kind = decode_uri_component(parts[2])?;
    if host_id.is_empty() || host_game_id.is_empty() || kind.is_empty() {
        return None;
    }
    Some(RemoteMediaParts {
        host_id,
        host_game_id,
        kind,
    })
}

/// The Cache-Control of a served image: kept for good (its URL names its revision), except a stand-in for a revision
/// that could not be fetched, which must not stay bound to that revision's URL.
pub fn remote_media_cache_control(stale: bool) -> &'static str {
    if stale {
        "no-store"
    } else {
        "public, max-age=31536000, immutable"
    }
}

/// The Content-Type of a served file, from its extension (what Chromium's `net.fetch` of a `file:` URL answered).
fn content_type_of(file: &Path) -> Option<&'static str> {
    let ext = file.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" | "pjpeg" | "pjp" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "tif" | "tiff" => "image/tiff",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "json" => "application/json",
        "txt" => "text/plain",
        _ => return None,
    })
}

type ResolveMediaFile = Box<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// The `media://` handler ([`install_media_protocol`] registers it with the host).
pub struct MediaProtocolHandler {
    resolve_file: ResolveMediaFile,
    remote: Option<RemoteMediaResolver>,
    log: Logger,
}

/// PORT-NOTE: split out of `installMediaProtocol` so the handler can be called without a host (the TS test caught
/// the handler by mocking `protocol.handle`).
pub fn create_media_handler<P: Into<PathBuf>>(
    resolve_file: impl Fn(&str) -> Option<P> + Send + Sync + 'static,
    remote: Option<RemoteMediaResolver>,
) -> MediaProtocolHandler {
    MediaProtocolHandler {
        resolve_file: Box::new(move |path| resolve_file(path).map(Into::into)),
        remote,
        log: create_logger("media"),
    }
}

#[async_trait]
impl ProtocolHandler for MediaProtocolHandler {
    async fn handle(&self, request: ProtocolRequest) -> ProtocolResponse {
        let Ok(url) = url::Url::parse(&request.url) else {
            return ProtocolResponse::text(400, "Bad request");
        };
        let file: Option<PathBuf>;
        // An earlier revision's file served for a new revision's URL (the host did not answer): asked for again next
        // time.
        let mut stale = false;
        if url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("remote"))
        {
            let parts = match &self.remote {
                Some(_) => remote_media_parts(url.path()),
                None => None,
            };
            let rev: Option<String> = url
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned());
            file = match (parts, &self.remote) {
                (Some(parts), Some(remote)) => {
                    remote(parts.host_id, parts.host_game_id, parts.kind, rev.clone())
                        .await
                        .unwrap_or(None)
                }
                _ => None,
            };
            if let Some(file) = &file {
                stale = !is_media_revision(&file.to_string_lossy(), rev.as_deref());
            }
        } else {
            file = (self.resolve_file)(url.path());
        }
        // An empty path is no file (TS: `if (!file)`).
        let Some(file) = file.filter(|f| !f.as_os_str().is_empty()) else {
            return ProtocolResponse::not_found();
        };
        match tokio::fs::metadata(&file).await {
            Ok(meta) if meta.is_file() => {
                let mut response = ProtocolResponse::new(200, ProtocolBody::file(&file));
                if let Some(content_type) = content_type_of(&file) {
                    response.set_header("Content-Type", content_type);
                }
                response.set_header("Content-Length", meta.len().to_string());
                response.set_header("Cache-Control", remote_media_cache_control(stale));
                response
            }
            Ok(_) => {
                self.log
                    .warn(format!("cannot serve {}: not a file", file.display()));
                ProtocolResponse::not_found()
            }
            Err(err) => {
                self.log
                    .warn(format!("cannot serve {}: {err}", file.display()));
                ProtocolResponse::not_found()
            }
        }
    }
}

/// Serve media://cache/<safeGameId>/<file> from the image cache. `resolve_file` maps the URL path to an absolute file
/// inside the cache or returns `None` (traversal attempts, unknown files). With `remote`, media://remote/... serves a
/// paired host's art (validated and cached by the streaming service).
pub fn install_media_protocol<P: Into<PathBuf>>(
    resolve_file: impl Fn(&str) -> Option<P> + Send + Sync + 'static,
    remote: Option<RemoteMediaResolver>,
) {
    host().register_protocol(
        MEDIA_SCHEME,
        Arc::new(create_media_handler(resolve_file, remote)),
    );
}
