// media://remote/... (a paired host's art)
//
// PORT-NOTE: the TS test mocked `net.fetch` (every file "exists") and caught the handler from a mocked
// `protocol.handle`. Here the files are real ones in a temporary folder and the handler is registered with a
// `FakeHost`, which answers the request the way a web view would hand it over.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;

use crate::host::testing::FakeHost;
use crate::host::{AppHost, ProtocolRequest, ProtocolResponse};
use crate::media_protocol::{
    install_media_protocol, remote_media_parts, RemoteMediaParts, RemoteMediaResolver,
};

struct Harness {
    host: Arc<FakeHost>,
    asked: Arc<Mutex<Vec<Option<String>>>>,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn get(&self, url: &str) -> ProtocolResponse {
        self.host
            .state()
            .handle_protocol(ProtocolRequest::get(url))
            .await
            .expect("the media handler is installed")
    }
}

fn setup() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let cached: PathBuf = dir
        .path()
        .join("media-cache")
        .join("h1")
        .join("abc-cover.v1700000000000.png");
    let own: PathBuf = dir.path().join("media").join("steam_1").join("cover.png");
    for file in [&cached, &own] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "image").unwrap();
    }
    let asked: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let host = FakeHost::new();
    let guard = host.install();
    let seen = asked.clone();
    let remote: RemoteMediaResolver = Arc::new(move |_host_id, _host_game_id, kind, rev| {
        seen.lock().push(rev);
        let file = (kind == "cover").then(|| cached.clone());
        async move { Ok(file) }.boxed()
    });
    install_media_protocol(move |_path: &str| Some(own.clone()), Some(remote));
    drop(guard);
    Harness {
        host,
        asked,
        _dir: dir,
    }
}

#[test]
fn reads_the_three_parts_of_the_path() {
    assert_eq!(
        remote_media_parts("/h1/rom%3Aps3%3Assx/cover"),
        Some(RemoteMediaParts {
            host_id: "h1".to_string(),
            host_game_id: "rom:ps3:ssx".to_string(),
            kind: "cover".to_string(),
        })
    );
    assert_eq!(remote_media_parts("/h1/cover"), None);
}

#[tokio::test]
async fn lets_the_image_of_the_revision_asked_for_be_kept_for_good() {
    let h = setup();
    let response = h
        .get("media://remote/h1/steam%3A1/cover?v=1700000000000")
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header("Cache-Control"),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(*h.asked.lock(), vec![Some("1700000000000".to_string())]);
    // An older host names no revision: the file first fetched is the image.
    let plain = h.get("media://remote/h1/steam%3A1/cover").await;
    assert!(plain
        .header("Cache-Control")
        .is_some_and(|c| c.contains("immutable")));
    let own = h.get("media://cache/steam_1/cover.png?v=5").await;
    assert!(own
        .header("Cache-Control")
        .is_some_and(|c| c.contains("immutable")));
}

#[tokio::test]
async fn does_not_let_an_earlier_revisions_image_stay_bound_to_the_new_revisions_address() {
    let h = setup();
    // The host could not be reached: the streaming service hands out the file of the revision before.
    let response = h
        .get("media://remote/h1/steam%3A1/cover?v=1800000000000")
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.header("Cache-Control"), Some("no-store"));
    assert_eq!(
        h.get("media://remote/h1/steam%3A1/hero?v=1").await.status,
        404
    );
}
