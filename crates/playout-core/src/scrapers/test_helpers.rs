// Fixture builders shared by the art pipeline tests: synthetic image headers with real dimensions (the sniffer
// reads only headers, so a 600x900 "JPEG" is a few dozen bytes), a binary KeyValues encoder for a fake
// `assetcache.vdf`, and a fetch stub that routes by URL prefix. Not used by production code.
use std::path::Path;

use indexmap::IndexMap;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    Game, GameMedia, GameMetadata, GameMetadataStatus, GameUserData, LaunchSpec, ScrapersSettings,
    Settings, SourceId, TrackingSpec,
};
use serde_json::Value;

use super::gmr::{GmrData, GmrDataGames, GmrDataReviews};
use super::local_art::steam_cache::{BinaryVdfObject, BinaryVdfValue};
use crate::logger::Logger;

#[cfg(test)]
pub use fetch_stub::{json_response, stub_fetch, FetchRoute, FetchStub};

/// JPEG: SOI, an APP0 segment, then SOF0 with the height / width.
pub fn jpeg_bytes(width: u16, height: u16) -> Vec<u8> {
    let mut out: Vec<u8> = vec![0xff, 0xd8];
    out.extend_from_slice(&[
        0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0, 1, 1, 0, 0, 1, 0, 1, 0, 0,
    ]);
    let mut sof = [0u8; 2 + 17];
    sof[0] = 0xff;
    sof[1] = 0xc0;
    sof[2..4].copy_from_slice(&17u16.to_be_bytes());
    sof[4] = 8;
    sof[5..7].copy_from_slice(&height.to_be_bytes());
    sof[7..9].copy_from_slice(&width.to_be_bytes());
    sof[9] = 3;
    out.extend_from_slice(&sof);
    out.extend_from_slice(&[0xff, 0xd9]);
    out
}

/// PNG: signature + IHDR (colour type 6 with alpha, 2 without). `alpha`: default true.
pub fn png_bytes(width: u32, height: u32, alpha: Option<bool>) -> Vec<u8> {
    let mut header = vec![0u8; 8 + 4 + 4 + 13 + 4];
    header[..8].copy_from_slice(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    header[8..12].copy_from_slice(&13u32.to_be_bytes());
    header[12..16].copy_from_slice(b"IHDR");
    header[16..20].copy_from_slice(&width.to_be_bytes());
    header[20..24].copy_from_slice(&height.to_be_bytes());
    header[24] = 8;
    header[25] = if alpha.unwrap_or(true) { 6 } else { 2 };
    header
}

/// WebP with a VP8X chunk (extended format, as Galaxy's files are). `alpha`: default false.
pub fn webp_bytes(width: u32, height: u32, alpha: Option<bool>) -> Vec<u8> {
    let mut buf = vec![0u8; 30];
    buf[..4].copy_from_slice(b"RIFF");
    buf[4..8].copy_from_slice(&22u32.to_le_bytes());
    buf[8..12].copy_from_slice(b"WEBP");
    buf[12..16].copy_from_slice(b"VP8X");
    buf[16..20].copy_from_slice(&10u32.to_le_bytes());
    buf[20] = if alpha.unwrap_or(false) { 0x10 } else { 0 };
    buf[24..27].copy_from_slice(&(width - 1).to_le_bytes()[..3]);
    buf[27..30].copy_from_slice(&(height - 1).to_le_bytes()[..3]);
    buf
}

pub fn ico_bytes(size: u32) -> Vec<u8> {
    let mut buf = vec![0u8; 22];
    buf[2..4].copy_from_slice(&1u16.to_le_bytes());
    buf[4..6].copy_from_slice(&1u16.to_le_bytes());
    // 256 is written as 0 (what the low byte of 256 is).
    buf[6] = size as u8;
    buf[7] = size as u8;
    buf
}

/// Encode an object as Valve's binary KeyValues (strings and int32 only; nested objects).
pub fn binary_vdf_bytes(value: &BinaryVdfObject) -> Vec<u8> {
    fn text(out: &mut Vec<u8>, value: &str) {
        out.extend_from_slice(value.as_bytes());
        out.push(0);
    }
    fn encode(out: &mut Vec<u8>, object: &BinaryVdfObject) {
        for (key, value) in object {
            match value {
                BinaryVdfValue::Object(child) => {
                    out.push(0x00);
                    text(out, key);
                    encode(out, child);
                }
                BinaryVdfValue::Number(n) => {
                    out.push(0x02);
                    text(out, key);
                    out.extend_from_slice(&(*n as i32).to_le_bytes());
                }
                BinaryVdfValue::String(s) => {
                    out.push(0x01);
                    text(out, key);
                    text(out, s);
                }
            }
        }
        out.push(0x08);
    }
    let mut out = Vec::new();
    encode(&mut out, value);
    out
}

/// Write files into a fixture tree, creating folders as needed.
pub async fn write_tree(root: &Path, files: &[(&str, Vec<u8>)]) -> std::io::Result<()> {
    for (rel, data) in files {
        let path = root.join(rel);
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(&path, data).await?;
    }
    Ok(())
}

/// The fetch stub: the HTTP module's transport seam (`set_fetch_for_tests`) exists in test builds only.
#[cfg(test)]
mod fetch_stub {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use futures::FutureExt;
    use parking_lot::Mutex;
    use serde_json::Value;

    use crate::scrapers::http::{set_fetch_for_tests, FetchRequest, FetchResponse};

    type RouteFn =
        dyn Fn(FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>> + Send + Sync;

    /// What answers the requests of a URL prefix.
    #[derive(Clone)]
    pub enum FetchRoute {
        /// This value as a 200 JSON answer.
        Json(Value),
        /// The answer made from the request.
        Handler(Arc<RouteFn>),
    }

    impl FetchRoute {
        /// A route answering at once.
        pub fn new(
            handler: impl Fn(&FetchRequest) -> FetchResponse + Send + Sync + 'static,
        ) -> Self {
            FetchRoute::Handler(Arc::new(move |request| {
                let response = handler(&request);
                async move { Ok(response) }.boxed()
            }))
        }

        /// A route that may wait or fail before it answers.
        pub fn new_async(
            handler: impl Fn(FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>>
                + Send
                + Sync
                + 'static,
        ) -> Self {
            FetchRoute::Handler(Arc::new(handler))
        }
    }

    impl From<Value> for FetchRoute {
        fn from(value: Value) -> Self {
            FetchRoute::Json(value)
        }
    }

    /// `new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })`.
    pub fn json_response(body: &Value, status: u16) -> FetchResponse {
        FetchResponse {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: body.to_string().into_bytes(),
            ..FetchResponse::default()
        }
    }

    /// The installed stub; dropping it puts the real transport back (`vi.unstubAllGlobals()`).
    pub struct FetchStub {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FetchStub {
        /// The requested URLs, in order.
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().clone()
        }
    }

    impl Drop for FetchStub {
        fn drop(&mut self) {
            set_fetch_for_tests(None);
        }
    }

    /// Stub `fetch` (of this test's thread) with routes keyed by URL prefix (longest match wins); unmatched URLs
    /// answer 404. Returns the list of requested URLs so tests can assert request counts and shapes. Drop the stub
    /// before installing another in the same test.
    pub fn stub_fetch(routes: Vec<(&str, FetchRoute)>) -> FetchStub {
        let mut routes: Vec<(String, FetchRoute)> = routes
            .into_iter()
            .map(|(prefix, route)| (prefix.to_string(), route))
            .collect();
        routes.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let recorded = Arc::clone(&calls);
        set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
            recorded.lock().push(request.url.clone());
            let route = routes
                .iter()
                .find(|(prefix, _)| request.url.starts_with(prefix.as_str()))
                .map(|(_, route)| route.clone());
            match route {
                None => async {
                    Ok(FetchResponse {
                        status: 404,
                        body: b"not found".to_vec(),
                        ..FetchResponse::default()
                    })
                }
                .boxed(),
                Some(FetchRoute::Json(body)) => {
                    async move { Ok(json_response(&body, 200)) }.boxed()
                }
                Some(FetchRoute::Handler(handler)) => handler(request),
            }
        })));
        FetchStub { calls }
    }
}

/// `testLog`: no test reads what was logged, so it is a logger that writes nowhere.
pub fn test_log() -> Logger {
    Logger::silent()
}

/// A minimal library game; the art sources read only `id`, `source`, `externalId` and `extra`. `extra`: a JSON object
/// (default: empty).
pub fn fake_game(source: SourceId, external_id: &str, extra: impl Into<Option<Value>>) -> Game {
    let extra: IndexMap<String, Value> = match extra.into() {
        Some(Value::Object(map)) => map.into_iter().collect(),
        _ => IndexMap::new(),
    };
    Game {
        id: format!("{}:{external_id}", source.as_str()),
        source,
        external_id: external_id.to_string(),
        platform_id: source.as_str().to_string(),
        title: external_id.to_string(),
        sort_title: external_id.to_string(),
        installed: false,
        owned: Some(true),
        install_dir: None,
        exe_path: None,
        rom_path: None,
        rom_removed: None,
        launch: LaunchSpec::Uri {
            uri: "about:blank".to_string(),
        },
        tracking: TrackingSpec::None,
        launch_options: None,
        launch_name: None,
        hidden: false,
        hidden_by_store: None,
        favorite: false,
        favorite_at: None,
        completed: None,
        playtime_minutes: 0,
        store_playtime_minutes: None,
        last_played: None,
        play_count: 0,
        added_at: "2026-11-02T00:00:00.000Z".to_string(),
        metadata: GameMetadata::default(),
        media: GameMedia::default(),
        metadata_status: GameMetadataStatus::None,
        user: GameUserData::default(),
        extra: Some(extra),
        remote: None,
        install_size: None,
        unknown: Default::default(),
    }
}

/// Settings with `scrapers.localArt` on and optional credentials: `patch` changes the scraper settings.
pub fn test_settings(patch: impl FnOnce(&mut ScrapersSettings)) -> Settings {
    let mut settings = default_settings();
    patch(&mut settings.scrapers);
    settings
}

// --- Game Mag Ratings (gmr.rs) ----------------------------------------------------------------------------------

const GMR_MAG: i64 = 0;
const GMR_META: i64 = 9;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GmrEntry {
    pub name: String,
    pub plat: String,
    pub d: Option<i64>,
    pub y: Option<i64>,
    pub reviews: Vec<f64>,
    /// Metacritic's score, if any.
    pub meta: Option<f64>,
    pub alt: Option<Vec<String>>,
}

const GMR_TEST_PLATFORMS: [&str; 8] = [
    "SNES",
    "Mega Drive",
    "GB",
    "GBC",
    "Arcade",
    "Neo-Geo",
    "Windows",
    "NES",
];

/// uvl.json from a list of games (one review per score; magazine 0, Metacritic 9).
pub fn gmr_data(entries: &[GmrEntry]) -> GmrData {
    let mut names: Vec<String> = Vec::new();
    let mut altnames: Vec<String> = Vec::new();
    let mut games = GmrDataGames::default();
    let mut reviews = GmrDataReviews {
        off: vec![0],
        ..Default::default()
    };
    let mut alt: IndexMap<String, Vec<i64>> = IndexMap::new();
    for (i, e) in entries.iter().enumerate() {
        let name = names.iter().position(|n| *n == e.name).unwrap_or_else(|| {
            names.push(e.name.clone());
            names.len() - 1
        });
        games.id.push(1000 + i as i64);
        games.n.push(name as i64);
        games.p.push(
            GMR_TEST_PLATFORMS
                .iter()
                .position(|p| *p == e.plat)
                .map_or(-1, |p| p as i64),
        );
        games.d.push(e.d);
        games.y.push(e.y);
        for &s in &e.reviews {
            reviews.m.push(GMR_MAG);
            reviews.s.push(s);
        }
        if let Some(meta) = e.meta {
            reviews.m.push(GMR_META);
            reviews.s.push(meta);
        }
        reviews.off.push(reviews.m.len() as i64);
        if let Some(alts) = e.alt.as_ref().filter(|alts| !alts.is_empty()) {
            let ids = alts
                .iter()
                .map(|a| {
                    altnames.push(a.clone());
                    altnames.len() as i64 - 1
                })
                .collect();
            alt.insert(i.to_string(), ids);
        }
    }
    GmrData {
        platforms: GMR_TEST_PLATFORMS
            .iter()
            .map(|p| (p.to_string(), "x".to_string()))
            .collect(),
        names,
        altnames,
        games,
        reviews,
        alt: Some(alt),
        aggregators: Some(vec![GMR_META]),
        min_reviews: Some(3),
    }
}
