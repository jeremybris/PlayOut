// What the tests of the local art sources share on top of `scrapers/test_helpers.rs`.
use std::path::Path;

use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, Settings, SourceId};
use serde_json::json;

/// Default settings (`scrapers.localArt` on).
pub(super) fn settings() -> Settings {
    default_settings()
}

/// A minimal library game; the art sources read only its ids.
pub(super) fn game(source: SourceId, external_id: &str) -> Game {
    let source = source.as_str();
    serde_json::from_value(json!({
        "id": format!("{source}:{external_id}"),
        "source": source,
        "externalId": external_id,
        "platformId": source,
        "title": external_id,
        "sortTitle": external_id,
        "installed": false,
        "owned": true,
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-11-02T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {},
        "extra": {}
    }))
    .expect("a game")
}

pub(super) fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("temp dir")
}

/// Write files into a fixture tree, creating folders as needed.
pub(super) fn write_tree<N: AsRef<str>, D: AsRef<[u8]>>(
    root: &Path,
    files: impl IntoIterator<Item = (N, D)>,
) {
    for (rel, data) in files {
        let mut path = root.to_path_buf();
        path.extend(rel.as_ref().split('/'));
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, data).expect("write");
    }
}

/// `$found` has its first candidate of `$kind` at `$path`.
macro_rules! assert_path {
    ($found:expr, $kind:expr, $path:expr) => {
        assert_eq!(
            $found
                .get(&$kind)
                .and_then(|list| list.first())
                .and_then(|c| c.path.as_deref())
                .map(std::path::Path::new),
            Some(std::path::Path::new(&$path))
        )
    };
}

/// `$found` has a first candidate of `$kind` with this width (and height).
macro_rules! assert_size {
    ($found:expr, $kind:expr, $width:expr) => {
        assert_eq!(
            $found[&$kind][0].width.map(|n| n as f64),
            Some(f64::from($width))
        )
    };
    ($found:expr, $kind:expr, $width:expr, $height:expr) => {{
        assert_size!($found, $kind, $width);
        assert_eq!(
            $found[&$kind][0].height.map(|n| n as f64),
            Some(f64::from($height))
        );
    }};
}

pub(super) use {assert_path, assert_size};
