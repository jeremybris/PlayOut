//! Which document may drive the backend (port of `src/main/util/app-origin.ts`).

use url::Url;

use crate::host::host;

/// The one document allowed to drive the main process: the dev server origin in development
/// (`http://localhost:5173`, named by `ELECTRON_RENDERER_URL`) or the packaged renderer entry (the host's
/// [`app_url`](crate::host::AppHost::app_url), what `file:///.../out/renderer/index.html` was).
///
/// Shared by the IPC layer (every invoke must come from this document) and the window (navigation anywhere else is
/// blocked), so a URL or HTML file dropped onto the window can never reach the API.
pub fn app_origin() -> String {
    let host = host();
    if !host.is_packaged() {
        if let Ok(dev) = std::env::var("ELECTRON_RENDERER_URL") {
            if !dev.is_empty() {
                // `new URL(dev).origin` threw on a malformed address; the packaged entry is the safe answer here.
                if let Ok(url) = Url::parse(&dev) {
                    return url.origin().ascii_serialization();
                }
            }
        }
    }
    host.app_url()
}

/// Is `url` the app document? For an http(s) origin the URL's origin must match exactly (any path, query or hash);
/// for the app's own entry the URL without query/hash must be the index.html itself. Such URLs have the origin
/// 'null', so they are compared whole, case-insensitively on Windows.
///
/// PORT-NOTE: the TypeScript cached `app_origin()` in a module variable; it is computed on each call here (it is a
/// constant plus one environment read), so a test's host override is always honoured.
pub fn is_app_url(url: Option<&str>, origin: Option<&str>) -> bool {
    let Some(url) = url.filter(|u| !u.is_empty()) else {
        return false;
    };
    let allowed = match origin {
        Some(origin) => origin.to_string(),
        None => app_origin(),
    };
    if is_http(&allowed) {
        return match Url::parse(url) {
            Ok(parsed) => parsed.origin().ascii_serialization() == allowed,
            Err(_) => false,
        };
    }
    let document = url.split(['?', '#']).next().unwrap_or("");
    normalize_file_url(document) == normalize_file_url(&allowed)
}

/// `/^https?:\/\//i`
fn is_http(url: &str) -> bool {
    // Bytes, not a `str` slice: byte 8 may fall inside a character ("http://é").
    let bytes = url.as_bytes();
    let starts = |prefix: &[u8]| {
        bytes
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    starts(b"http://") || starts(b"https://")
}

fn normalize_file_url(url: &str) -> String {
    // A malformed escape keeps the raw form.
    let out = decode_uri_component(url).unwrap_or_else(|| url.to_string());
    if cfg!(windows) {
        out.to_lowercase()
    } else {
        out
    }
}

/// JS `decodeURIComponent`: `None` where it throws (a `%` without two hex digits, or bytes that are not UTF-8).
fn decode_uri_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16))?;
            let lo = bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16))?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_http_origin_matches_any_path_of_that_origin_only() {
        let origin = Some("http://localhost:5173");
        assert!(is_app_url(Some("http://localhost:5173/"), origin));
        assert!(is_app_url(Some("http://localhost:5173/a/b?x=1#h"), origin));
        assert!(!is_app_url(Some("http://localhost:5174/"), origin));
        assert!(!is_app_url(Some("https://localhost:5173/"), origin));
        assert!(!is_app_url(Some("not a url"), origin));
        assert!(!is_app_url(None, origin));
        assert!(!is_app_url(Some(""), origin));
    }

    #[test]
    fn a_file_entry_matches_itself_without_query_or_hash() {
        let origin = Some("file:///C:/app/out/renderer/index.html");
        assert!(is_app_url(
            Some("file:///C:/app/out/renderer/index.html?x=1#/game/2"),
            origin
        ));
        assert!(is_app_url(
            Some("file:///C:/app/out/renderer/index%2Ehtml"),
            origin
        ));
        assert!(!is_app_url(
            Some("file:///C:/app/out/renderer/other.html"),
            origin
        ));
        assert_eq!(decode_uri_component("%E0%A4%A"), None);
        assert_eq!(decode_uri_component("a%20b").as_deref(), Some("a b"));
    }
}
