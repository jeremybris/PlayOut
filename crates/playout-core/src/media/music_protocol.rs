// playout-music://track/<relative path> (docs/home-overlay.md, Media): the overlay's <audio> element plays files
// from the music folder through this scheme. Only audio files strictly inside the folder are served, with byte
// ranges so seeking works and long files start at once.
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use regex::Regex;

use super::music_library::music_extension;
use crate::host::{
    CustomScheme, Privileges, ProtocolBody, ProtocolHandler, ProtocolRequest, ProtocolResponse,
    WindowHost,
};
use crate::logger::Logger;
use crate::util::google_drive::encode_uri_component;
use crate::util::paths::lexical_normalize;

pub const MUSIC_SCHEME_NAME: &str = "playout-music";

/// Must be passed to `register_schemes_as_privileged` before the host is ready, in the same call as the other schemes
/// (only the last call is kept). `stream` is what lets `<audio>` seek with ranges; `standard` gives the URL a
/// host ('track') and a normal path.
pub const MUSIC_SCHEME: CustomScheme = CustomScheme {
    scheme: MUSIC_SCHEME_NAME,
    privileges: Privileges {
        standard: true,
        secure: true,
        support_fetch_api: true,
        stream: true,
        bypass_csp: false,
        cors_enabled: false,
    },
};

/// The URL that plays `track_path` (a `MusicTrack.path`). Each segment is encoded so '#', '?' and '%' survive.
pub fn music_track_url(track_path: &str) -> String {
    format!(
        "{MUSIC_SCHEME_NAME}://track/{}",
        track_path
            .split('/')
            .map(encode_uri_component)
            .collect::<Vec<_>>()
            .join("/")
    )
}

fn content_type_of(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        "opus" => "audio/ogg",
        "wav" => "audio/wav",
        _ => return None,
    })
}

/// The Content-Type for a music file, or `None` when it is not one PlayOut serves.
pub fn music_content_type(file: &str) -> Option<&'static str> {
    music_extension(file).and_then(content_type_of)
}

/// JS `decodeURIComponent`: `None` where it throws (a `%` without two hex digits, bytes that are not UTF-8).
fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Node's `path.isAbsolute` for the platform PlayOut runs on.
fn node_is_absolute(text: &str) -> bool {
    let bytes = text.as_bytes();
    if cfg!(windows) {
        match bytes.first() {
            Some(b'/' | b'\\') => true,
            Some(first) => {
                first.is_ascii_alphabetic()
                    && bytes.get(1) == Some(&b':')
                    && matches!(bytes.get(2), Some(b'/' | b'\\'))
            }
            None => false,
        }
    } else {
        bytes.first() == Some(&b'/')
    }
}

/// The relative path from a playout-music:// URL path, or `None` when it is not a plain path inside the folder:
/// empty, '..' or '.' segments, absolute, a drive letter, a UNC or device prefix, NUL, or bad percent-encoding.
/// Both per-segment encoding and a fully encoded path ('%2F') are accepted. Returns forward slashes.
pub fn music_relative_path(url_path: &str) -> Option<String> {
    let decoded = decode_uri_component(url_path.trim_start_matches('/'))?;
    if decoded.is_empty() || decoded.contains('\0') {
        return None;
    }
    let normal = decoded.replace('\\', "/");
    let bytes = normal.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if normal.starts_with('/') || drive || node_is_absolute(&decoded) {
        return None;
    }
    let parts: Vec<&str> = normal.split('/').collect();
    // ':' anywhere would also open an NTFS alternate stream ("song.mp3:secret").
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains(':'))
    {
        return None;
    }
    Some(parts.join("/"))
}

/// True when `child` is strictly below `root` (both absolute, already real paths; the root itself is not inside).
/// Only a whole '..' segment means outside: a file named '..intro.mp3' in the root is inside.
///
/// PORT-NOTE: the TS looked at `path.relative(root, child)`; this walks the two paths' parts, which says the same:
/// the relative path is empty when they are equal, starts with '..' when the root has a part the child does not
/// share, and is absolute when they are on different drives. Names compare without case on Windows, as Node's do.
pub fn is_inside(root: impl AsRef<Path>, child: impl AsRef<Path>) -> bool {
    let root = lexical_normalize(root);
    let child = lexical_normalize(child);
    let same = |a: &Component<'_>, b: &Component<'_>| {
        if cfg!(windows) {
            a.as_os_str().to_string_lossy().to_lowercase()
                == b.as_os_str().to_string_lossy().to_lowercase()
        } else {
            a == b
        }
    };
    let mut rest = child.components();
    for part in root.components() {
        match rest.next() {
            Some(other) if same(&part, &other) => {}
            // The child ended (the root itself, or above it), or the paths part ways here.
            _ => return false,
        }
    }
    // What is left is the relative path: there must be some, and none of it a '..'.
    let mut left = rest.peekable();
    left.peek().is_some() && left.all(|part| matches!(part, Component::Normal(_)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

/// What [`parse_range`] found (the TS `ByteRange | 'unsatisfiable'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedRange {
    Range(ByteRange),
    /// Answer 416.
    Unsatisfiable,
}

static RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*bytes\s*=\s*([0-9]*)\s*-\s*([0-9]*)\s*$").expect("a valid pattern")
});

/// `Number(digits)` for a run of digits: a number too big for `u64` is as good as the biggest (it is only ever
/// compared with a file size).
fn number(digits: &str) -> u64 {
    digits.parse::<u64>().unwrap_or(u64::MAX)
}

/// Parse a Range header against a file of `size` bytes. `None` = no usable range (serve the whole file, which the
/// RFC allows for anything we do not understand, multiple ranges included); `Unsatisfiable` = answer 416.
pub fn parse_range(header: Option<&str>, size: u64) -> Option<ParsedRange> {
    let header = header.filter(|h| !h.is_empty())?;
    let m = RANGE.captures(header)?;
    let a = m.get(1).map_or("", |g| g.as_str());
    let b = m.get(2).map_or("", |g| g.as_str());
    if a.is_empty() && b.is_empty() {
        return None;
    }
    if a.is_empty() {
        // Suffix: the last N bytes.
        let n = number(b);
        if n == 0 || size == 0 {
            return Some(ParsedRange::Unsatisfiable);
        }
        return Some(ParsedRange::Range(ByteRange {
            start: size.saturating_sub(n),
            end: size - 1,
        }));
    }
    let start = number(a);
    if start >= size {
        return Some(ParsedRange::Unsatisfiable);
    }
    let end = if b.is_empty() {
        size - 1
    } else {
        number(b).min(size - 1)
    };
    if end < start {
        return None;
    }
    Some(ParsedRange::Range(ByteRange { start, end }))
}

#[derive(Clone)]
pub struct MusicProtocolDeps {
    /// The music folder now (settings.music.folder), read on every request so a new choice applies at once.
    pub folder: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub log: Logger,
}

/// The request handler of playout-music:// (the TS `(request: Request) => Promise<Response>`).
pub struct MusicHandler {
    deps: MusicProtocolDeps,
}

/// The request handler, without a host (tests call it with a request).
pub fn create_music_handler(deps: MusicProtocolDeps) -> MusicHandler {
    MusicHandler { deps }
}

fn not_found() -> ProtocolResponse {
    ProtocolResponse::text(404, "Not found")
}

impl MusicHandler {
    pub async fn handle(&self, request: ProtocolRequest) -> ProtocolResponse {
        let deps = &self.deps;
        // A Fetch `Request` writes these method names in upper case whatever the caller wrote.
        let is_get = request.method.eq_ignore_ascii_case("GET");
        let is_head = request.method.eq_ignore_ascii_case("HEAD");
        if !is_get && !is_head {
            return ProtocolResponse::text(405, "Method not allowed");
        }
        let Ok(url) = url::Url::parse(&request.url) else {
            return ProtocolResponse::text(400, "Bad request");
        };
        let folder = (deps.folder)().filter(|folder| !folder.is_empty());
        let Some(folder) = folder else {
            return not_found();
        };
        if url.host_str() != Some("track") {
            return not_found();
        }
        let Some(rel) = music_relative_path(url.path()) else {
            return not_found();
        };
        let Some(content_type) = music_content_type(&rel) else {
            return not_found();
        };

        // realpath on both sides: a junction or link inside the folder that leads out of it is refused, and a
        // folder that is itself reached through a link still works.
        let Ok(root) = tokio::fs::canonicalize(&folder).await else {
            return not_found();
        };
        let mut joined: PathBuf = root.clone();
        for part in rel.split('/') {
            joined.push(part);
        }
        let Ok(file) = tokio::fs::canonicalize(&joined).await else {
            return not_found();
        };
        if !is_inside(&root, &file) {
            deps.log
                .warn(format!("refused a music path outside the folder: {rel}"));
            return not_found();
        }
        let size = match tokio::fs::metadata(&file).await {
            Ok(stat) if stat.is_file() => stat.len(),
            _ => return not_found(),
        };

        let mut response = ProtocolResponse::new(200, ProtocolBody::Empty)
            .with_header("Content-Type", content_type)
            .with_header("Accept-Ranges", "bytes")
            .with_header("Cache-Control", "no-cache");
        let range = match parse_range(request.header("range"), size) {
            Some(ParsedRange::Unsatisfiable) => {
                response.set_header("Content-Range", format!("bytes */{size}"));
                response.status = 416;
                return response;
            }
            Some(ParsedRange::Range(range)) => Some(range),
            None => None,
        };
        let start = range.map_or(0, |r| r.start);
        // `size - 1` of an empty file is never used: its length is 0.
        let end = range.map_or(size.saturating_sub(1), |r| r.end);
        let length = if size == 0 { 0 } else { end - start + 1 };
        response.set_header("Content-Length", length.to_string());
        if range.is_some() {
            response.set_header("Content-Range", format!("bytes {start}-{end}/{size}"));
        }
        response.status = if range.is_some() { 206 } else { 200 };
        if is_head || length == 0 {
            return response;
        }
        // PORT-NOTE: the TS made the read stream here and caught what that threw. The body is read by the host
        // when it sends the answer, so the file is opened once now: one that cannot be read is a 404 here too,
        // not an answer whose body fails. When the player seeks or stops, the host drops the body.
        if let Err(err) = tokio::fs::File::open(&file).await {
            deps.log.warn(format!("cannot serve {rel}: {err}"));
            return not_found();
        }
        response.body = ProtocolBody::File {
            path: file,
            start,
            length: Some(length),
        };
        response
    }
}

#[async_trait]
impl ProtocolHandler for MusicHandler {
    async fn handle(&self, request: ProtocolRequest) -> ProtocolResponse {
        MusicHandler::handle(self, request).await
    }
}

/// Serve playout-music:// (after the host is ready; MUSIC_SCHEME must have been registered before it).
/// `protocol` is the host (`Pick<Protocol, 'handle'>` is [`WindowHost::register_protocol`]).
pub fn register_music_protocol<H: WindowHost + ?Sized>(protocol: &H, deps: MusicProtocolDeps) {
    protocol.register_protocol(MUSIC_SCHEME_NAME, Arc::new(create_music_handler(deps)));
}
