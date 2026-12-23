//! Images: the ones bundled with the UI, and the `media://` URLs the API hands out.
//!
//! **Bundled images.** The renderer imported its pictures through the bundler
//! (`import.meta.glob('../assets/console-icons/*.png', { eager: true, query: '?url' })`), which turned each file
//! into a URL. Here every file under `crates/playout-ui/assets/assets` is embedded in the binary and served to the
//! window's own page under `/po-assets/...` (same origin, no file on disk, no `dx` bundling step):
//!
//! ```ignore
//! // TS:  const files = import.meta.glob<string>('../assets/console-icons/*.png', { eager: true, query: '?url', import: 'default' })
//! //      Object.entries(files).map(([path, url]) => [path.slice(path.lastIndexOf('/') + 1, -'.png'.length), url])
//! for file in assets::glob("console-icons", "png") {
//!     url_by_slug.insert(file.stem, file.url);
//! }
//! // one file:  assets::asset_url("system-logos/psx.png")  ->  Some("/po-assets/system-logos/psx.png")
//! ```
//!
//! JSON that the renderer imported (`import iconBySystem from './console-icons.json'`) is not an image: the ported
//! file embeds it itself with `include_str!("../../assets/lib/console-icons.json")` and parses it once.
//!
//! **`media://` and `playout-music://`.** `Game.media.*`, a `MusicTrack`'s URL and the like are URLs of the app's
//! own protocols. WebView2 cannot load a custom scheme directly: wry serves `scheme://host/path` at
//! `http://scheme.host/path` on Windows. So **every URL that came from the API and goes into an `src`, `href`,
//! `poster` attribute or a CSS `url(...)` passes through [`media_url`]**, which rewrites the app's schemes where the
//! platform needs it and leaves every other URL (https, data, blob, relative) as it is:
//!
//! ```ignore
//! // TS:  <img src={coverUrl(game)} />
//! if let Some(cover) = cover_url(&game) { img { src: media_url(&cover) } }
//! // TS:  style={{ backgroundImage: `url("${hero}")` }}
//! div { background_image: css_url(&hero) }
//! ```
//!
//! The binary registers the two protocols on each window (`Config::with_asynchronous_custom_protocol("media", ..)`),
//! answering from the core.

use std::cell::Cell;

use dioxus::desktop::wry::http::Response;
use include_dir::{include_dir, Dir};

use crate::rt;
use crate::window_local::WindowLocal;

static ASSETS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/assets/assets");

/// The name of the asset handler, and the first segment of every bundled image's URL.
pub const ASSET_ROUTE: &str = "po-assets";

/// The app's own URL schemes ([`media_url`] rewrites exactly these).
pub const APP_SCHEMES: &[&str] = &["media", "playout-music"];

/// One bundled file, as `import.meta.glob` listed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetFile {
    /// Path under `assets/assets`, with `/`: `"console-icons/atari-2600.png"`.
    pub path: String,
    /// File name: `"atari-2600.png"`.
    pub name: String,
    /// File name without its last extension: `"atari-2600"` (`"platformer.mask"` for `platformer.mask.png`).
    pub stem: String,
    /// The URL to put in `src`.
    pub url: String,
}

fn encode_segment(segment: &str) -> String {
    url::form_urlencoded::byte_serialize(segment.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

fn url_of(path: &str) -> String {
    let encoded: Vec<String> = path.split('/').map(encode_segment).collect();
    format!("/{ASSET_ROUTE}/{}", encoded.join("/"))
}

/// The URL of one bundled file (`"genre-icons/roguelike.mask.png"`), or `None` when there is no such file.
pub fn asset_url(path: &str) -> Option<String> {
    ASSETS.get_file(path).map(|_| url_of(path))
}

/// The bytes of one bundled file.
pub fn asset_bytes(path: &str) -> Option<&'static [u8]> {
    ASSETS.get_file(path).map(|file| file.contents())
}

/// `import.meta.glob('../assets/<dir>/*.<extension>', { eager: true, query: '?url' })`: the files directly in
/// `dir` with that extension, sorted by name.
pub fn glob(dir: &str, extension: &str) -> Vec<AssetFile> {
    let Some(dir) = ASSETS.get_dir(dir) else {
        return Vec::new();
    };
    let suffix = format!(".{}", extension.trim_start_matches('.'));
    let mut files: Vec<AssetFile> = dir
        .files()
        .filter_map(|file| {
            let path = file.path().to_string_lossy().replace('\\', "/");
            let name = path.rsplit('/').next()?.to_string();
            let stem = name.strip_suffix(&suffix)?.to_string();
            Some(AssetFile {
                url: url_of(&path),
                path,
                name,
                stem,
            })
        })
        .collect();
    files.sort_by(|a, b| a.name.cmp(&b.name));
    files
}

/// `Content-Type` by file extension, for what the UI bundles and what the app's protocols serve.
pub fn content_type(path: &str) -> &'static str {
    let extension = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "json" => "application/json",
        "css" => "text/css",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn percent_decode(segment: &str) -> String {
    // form_urlencoded reads "+" as a space; a path segment does not.
    url::form_urlencoded::parse(segment.replace('+', "%2B").as_bytes())
        .next()
        .map(|(key, _)| key.into_owned())
        .unwrap_or_default()
}

/// The answer to a request for `/po-assets/<path>` (`path`: the part after the route, still percent-encoded).
fn respond(path: &str) -> Response<Vec<u8>> {
    let path = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_decode)
        .collect::<Vec<_>>()
        .join("/");
    let safe = !path
        .split(['/', '\\'])
        .any(|segment| segment == ".." || segment == ".");
    let found = if safe { ASSETS.get_file(&path) } else { None };
    let response = match found {
        Some(file) => Response::builder()
            .status(200)
            .header("Content-Type", content_type(&path))
            // The files only change with the binary; the page lives exactly as long as it.
            .header("Cache-Control", "public, max-age=31536000, immutable")
            .body(file.contents().to_vec()),
        None => Response::builder()
            .status(404)
            .header("Content-Type", "text/plain")
            .body(b"Not found".to_vec()),
    };
    response.unwrap_or_else(|_| Response::new(Vec::new()))
}

static INSTALLED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// Serve the bundled images to the current window's page. Idempotent; `boot::use_boot` calls it before the first
/// render, so the first `<img>` already loads.
pub fn install() {
    if INSTALLED.get() || !rt::has_runtime() {
        return;
    }
    let desktop =
        rt::in_root_scope(dioxus::core::try_consume_context::<dioxus::desktop::DesktopContext>);
    let Some(desktop) = desktop else { return };
    INSTALLED.set(true);
    rt::in_root_scope(|| {
        desktop.register_asset_handler(ASSET_ROUTE.to_string(), |request, responder| {
            let path = request.uri().path();
            let rest = path
                .trim_start_matches('/')
                .strip_prefix(ASSET_ROUTE)
                .unwrap_or("");
            responder.respond(respond(rest));
        });
    });
}

/// Whether this platform's WebView needs the app's schemes rewritten (wry: Windows and Android).
const fn rewrites_schemes() -> bool {
    cfg!(any(target_os = "windows", target_os = "android"))
}

fn rewrite_scheme(url: &str) -> Option<String> {
    for scheme in APP_SCHEMES {
        if let Some(rest) = url
            .strip_prefix(scheme)
            .and_then(|rest| rest.strip_prefix("://"))
        {
            return Some(format!("http://{scheme}.{rest}"));
        }
    }
    None
}

/// A URL from the API (`media://cache/...`, `media://remote/...`, `playout-music://track/...`, or any other) as
/// this window's page can load it. Every other URL comes back unchanged, so it is safe on anything that goes into
/// `src`.
pub fn media_url(url: &str) -> String {
    if rewrites_schemes() {
        if let Some(rewritten) = rewrite_scheme(url) {
            return rewritten;
        }
    }
    url.to_string()
}

/// [`media_url`] for an optional URL (`src={url}` with `url: string | undefined`): `None` stays `None`, and an
/// empty string is `None` too.
pub fn media_url_opt(url: Option<&str>) -> Option<String> {
    url.filter(|url| !url.is_empty()).map(media_url)
}

/// CSS `url("...")` of a URL from the API, for `background-image` and custom properties:
/// `` `url("${hero}")` `` in the original.
pub fn css_url(url: &str) -> String {
    let escaped = media_url(url)
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\a ");
    format!("url(\"{escaped}\")")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_pictures_are_listed_by_folder() {
        let icons = glob("console-icons", "png");
        assert!(icons.len() > 20);
        let atari = icons.iter().find(|file| file.stem == "atari-2600").unwrap();
        assert_eq!(atari.url, "/po-assets/console-icons/atari-2600.png");
        assert_eq!(
            asset_url("console-icons/atari-2600.png").as_deref(),
            Some(atari.url.as_str())
        );
        assert_eq!(asset_url("console-icons/nope.png"), None);
        assert!(glob("no-such-folder", "png").is_empty());
        // `x.mask.png` keeps ".mask" in its stem, as the original's slice(-'.png'.length) did.
        assert!(glob("genre-icons", "png")
            .iter()
            .all(|file| !file.stem.ends_with(".png")));
    }

    #[test]
    fn a_request_is_answered_from_the_binary() {
        let found = respond("/console-icons/atari-2600.png");
        assert_eq!(found.status(), 200);
        assert_eq!(found.headers()["Content-Type"], "image/png");
        assert_eq!(
            found.body().as_slice(),
            asset_bytes("console-icons/atari-2600.png").unwrap()
        );
        assert_eq!(respond("/console-icons/../../Cargo.toml").status(), 404);
        assert_eq!(respond("/missing.png").status(), 404);
    }

    #[test]
    fn only_the_apps_schemes_are_rewritten() {
        assert_eq!(
            rewrite_scheme("media://cache/steam_10/cover.jpg?v=2").as_deref(),
            Some("http://media.cache/steam_10/cover.jpg?v=2")
        );
        assert_eq!(
            rewrite_scheme("playout-music://track/a%20b.mp3").as_deref(),
            Some("http://playout-music.track/a%20b.mp3")
        );
        assert_eq!(rewrite_scheme("https://example.com/a.png"), None);
        assert_eq!(media_url("https://example.com/a.png"), "https://example.com/a.png");
        assert_eq!(media_url("/po-assets/x.png"), "/po-assets/x.png");
        assert_eq!(media_url_opt(Some("")), None);
        assert_eq!(css_url("https://e.com/a\"b.png"), "url(\"https://e.com/a\\\"b.png\")");
    }
}
