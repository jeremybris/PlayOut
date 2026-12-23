//! A public Google Drive folder, read without a key or sign-in: its listing page and its files' download links
//! (port of `src/main/util/google-drive.ts`).

use std::sync::LazyLock;

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    /// Set (true) for a subfolder: its link is a /drive/folders/ link, a file's is /file/d/.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<bool>,
}

/// What JS `encodeURIComponent` leaves alone: `A-Z a-z 0-9 - _ . ! ~ * ' ( )`.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// JS `encodeURIComponent`.
pub(crate) fn encode_uri_component(text: &str) -> String {
    utf8_percent_encode(text, URI_COMPONENT).to_string()
}

/// The listing page of a public folder (its files and subfolders, by id and name).
pub fn drive_listing_url(folder_id: &str) -> String {
    format!(
        "https://drive.google.com/embeddedfolderview?id={}",
        encode_uri_component(folder_id)
    )
}

/// A public file's download link (`confirm=t` skips the virus-scan page Drive shows for large files).
pub fn drive_file_url(file_id: &str) -> String {
    format!(
        "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
        encode_uri_component(file_id)
    )
}

static ENTRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"id="entry-([A-Za-z0-9_-]+)""#).expect("static regex"));
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"class="flip-entry-title">([^<]+)<"#).expect("static regex"));
static HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="([^"]*)""#).expect("static regex"));
static FOLDER_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/drive/(?:u/[0-9]+/)?folders/").expect("static regex"));
static FOLDER_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)aria-label="(?:Shared )?Folder""#).expect("static regex"));

/// The (id, name) pairs of a folder's listing page. Each entry is read on its own (from its `id="entry-..."` up to
/// the next one), so an entry without a title or link never borrows the next entry's.
pub fn parse_drive_listing(html: &str) -> Vec<DriveFile> {
    let mut out = Vec::new();
    let starts: Vec<(usize, &str)> = ENTRY
        .captures_iter(html)
        .filter_map(|c| Some((c.get(0)?.start(), c.get(1)?.as_str())))
        .collect();
    for (i, (at, id)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(html.len(), |next| next.0);
        let chunk = &html[*at..end];
        let Some(title) = TITLE.captures(chunk).and_then(|c| c.get(1)) else {
            continue;
        };
        let href = HREF
            .captures(chunk)
            .and_then(|c| c.get(1))
            .map_or("", |m| m.as_str());
        let folder = FOLDER_LINK.is_match(href)
            || (!href.contains("/file/d/") && FOLDER_LABEL.is_match(chunk));
        out.push(DriveFile {
            id: (*id).to_string(),
            name: decode_html(super::text::js_trim(title.as_str())),
            folder: folder.then_some(true),
        });
    }
    out
}

fn decode_html(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}
