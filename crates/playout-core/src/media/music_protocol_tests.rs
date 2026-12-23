use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;

use super::media_service_tests::{capturing_logger, LogCapture};
use super::music_library_tests::make_junction;
use super::music_protocol::{
    create_music_handler, is_inside, music_content_type, music_relative_path, music_track_url,
    parse_range, register_music_protocol, ByteRange, MusicHandler, MusicProtocolDeps, ParsedRange,
    MUSIC_SCHEME,
};
use crate::host::{AppHost, HeadlessHost, ProtocolRequest, ProtocolResponse};
use crate::logger::Logger;
use crate::util::google_drive::encode_uri_component;
use crate::util::paths::resolve;

fn bytes() -> Vec<u8> {
    (0..1000).map(|i| (i % 256) as u8).collect()
}

// PORT-NOTE: the TS tests shared one folder and one handler made in `beforeAll`; Rust tests run side by side, so
// each makes its own.
struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
    folder: Arc<Mutex<Option<String>>>,
    handler: MusicHandler,
    logs: LogCapture,
    log: Logger,
}

fn fixture() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("playout-musicproto-")
        .tempdir()
        .unwrap();
    let base = tmp.path().to_path_buf();
    let root = base.join("Music");
    std::fs::create_dir_all(root.join("Art #1")).unwrap();
    std::fs::write(root.join("Art #1").join("Song 100%.mp3"), bytes()).unwrap();
    std::fs::write(root.join("empty.ogg"), "").unwrap();
    std::fs::write(root.join("cover.jpg"), "x").unwrap();
    std::fs::create_dir(base.join("Outside")).unwrap();
    std::fs::write(base.join("Outside").join("secret.mp3"), "secret").unwrap();
    std::fs::write(base.join("next.mp3"), "sibling").unwrap();
    make_junction(&base.join("Outside"), &root.join("Escape"));
    std::fs::create_dir(root.join("Inner")).unwrap();
    std::fs::write(root.join("Inner").join("in.flac"), "inner").unwrap();
    make_junction(&root.join("Inner"), &root.join("Alias"));

    let folder = Arc::new(Mutex::new(Some(root.to_string_lossy().into_owned())));
    let (log, logs) = capturing_logger("music-protocol-test");
    let handler = create_music_handler(MusicProtocolDeps {
        folder: {
            let folder = folder.clone();
            Arc::new(move || folder.lock().clone())
        },
        log: log.clone(),
    });
    Fixture {
        _tmp: tmp,
        base,
        root,
        folder,
        handler,
        logs,
        log,
    }
}

impl Fixture {
    async fn request(&self, url: &str, headers: &[(&str, &str)], method: &str) -> ProtocolResponse {
        let mut request = ProtocolRequest::get(url);
        request.method = method.to_string();
        for (name, value) in headers {
            request
                .headers
                .insert((*name).to_string(), (*value).to_string());
        }
        self.handler.handle(request).await
    }

    async fn get(&self, url: &str) -> ProtocolResponse {
        self.request(url, &[], "GET").await
    }
}

async fn body(res: ProtocolResponse) -> Vec<u8> {
    res.body.into_bytes().await.unwrap()
}

fn song() -> String {
    music_track_url("Art #1/Song 100%.mp3")
}

// --- music path checks -------------------------------------------------------------------------------------------

#[test]
fn accepts_plain_relative_paths_encoded_either_way() {
    assert_eq!(
        music_relative_path("/a/b%20c.mp3").as_deref(),
        Some("a/b c.mp3")
    );
    assert_eq!(
        music_relative_path("/a%2Fb.mp3").as_deref(),
        Some("a/b.mp3")
    );
    assert_eq!(
        music_relative_path("/a%5Cb.mp3").as_deref(),
        Some("a/b.mp3")
    );
}

#[test]
fn refuses_traversal_absolute_paths_drives_streams_and_bad_encoding() {
    for p in [
        "/",
        "/..%2Fx.mp3",
        "/a/%2E%2E/%2E%2E/x.mp3",
        "/%2Fetc%2Fx.mp3",
        "/C%3A%5Cx.mp3",
        "/c:/x.mp3",
        "/%5C%5Cserver%5Cshare%5Cx.mp3",
        "/a.mp3:secret",
        "/a%00.mp3",
        "/a//b.mp3",
        "/%E0%A4%A.mp3",
        "/./a.mp3",
    ] {
        assert_eq!(music_relative_path(p), None, "{p}");
    }
}

#[test]
fn tells_inside_from_outside() {
    assert!(is_inside(resolve("/m"), resolve("/m/a.mp3")));
    assert!(!is_inside(resolve("/m"), resolve("/m")));
    assert!(!is_inside(resolve("/m"), resolve("/m2/a.mp3")));
    assert!(!is_inside(resolve("/m"), resolve("/a.mp3")));
    // A name that merely starts with two dots is still inside.
    assert!(is_inside(resolve("/m"), resolve("/m/..intro.mp3")));
    assert!(!is_inside(resolve("/m"), resolve("/m/../x.mp3")));
}

#[test]
fn maps_content_types() {
    assert_eq!(music_content_type("a.MP3"), Some("audio/mpeg"));
    assert_eq!(music_content_type("a.m4a"), Some("audio/mp4"));
    assert_eq!(music_content_type("a.flac"), Some("audio/flac"));
    assert_eq!(music_content_type("a.opus"), Some("audio/ogg"));
    assert_eq!(music_content_type("a.wav"), Some("audio/wav"));
    assert_eq!(music_content_type("a.jpg"), None);
}

#[test]
fn builds_track_urls_that_round_trip() {
    let url = music_track_url("Art #1/Song 100%.mp3");
    assert_eq!(url, "playout-music://track/Art%20%231/Song%20100%25.mp3");
    assert_eq!(
        music_relative_path(url::Url::parse(&url).unwrap().path()).as_deref(),
        Some("Art #1/Song 100%.mp3")
    );
}

// --- parseRange --------------------------------------------------------------------------------------------------

fn range(start: u64, end: u64) -> Option<ParsedRange> {
    Some(ParsedRange::Range(ByteRange { start, end }))
}

#[test]
fn parses_the_forms_audio_sends() {
    assert_eq!(parse_range(None, 100), None);
    assert_eq!(parse_range(Some("bytes=0-"), 100), range(0, 99));
    assert_eq!(parse_range(Some("bytes=10-19"), 100), range(10, 19));
    assert_eq!(parse_range(Some("bytes=90-500"), 100), range(90, 99));
    assert_eq!(parse_range(Some("bytes=-10"), 100), range(90, 99));
    assert_eq!(parse_range(Some("bytes=-500"), 100), range(0, 99));
}

#[test]
fn ignores_what_it_does_not_understand_and_refuses_what_cannot_be_served() {
    assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), None);
    assert_eq!(parse_range(Some("items=0-1"), 100), None);
    assert_eq!(parse_range(Some("bytes=-"), 100), None);
    assert_eq!(parse_range(Some("bytes=20-10"), 100), None);
    assert_eq!(
        parse_range(Some("bytes=100-"), 100),
        Some(ParsedRange::Unsatisfiable)
    );
    assert_eq!(
        parse_range(Some("bytes=-0"), 100),
        Some(ParsedRange::Unsatisfiable)
    );
    assert_eq!(
        parse_range(Some("bytes=0-"), 0),
        Some(ParsedRange::Unsatisfiable)
    );
}

// --- playout-music:// handler ------------------------------------------------------------------------------------

#[tokio::test]
async fn serves_the_whole_file() {
    let fx = fixture();
    let res = fx.get(&song()).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("audio/mpeg"));
    assert_eq!(res.header("accept-ranges"), Some("bytes"));
    assert_eq!(res.header("content-length"), Some("1000"));
    assert_eq!(body(res).await, bytes());
}

#[tokio::test]
async fn serves_byte_ranges() {
    let fx = fixture();
    let res = fx
        .request(&song(), &[("Range", "bytes=100-199")], "GET")
        .await;
    assert_eq!(res.status, 206);
    assert_eq!(res.header("content-range"), Some("bytes 100-199/1000"));
    assert_eq!(res.header("content-length"), Some("100"));
    assert_eq!(body(res).await, bytes()[100..200].to_vec());

    let tail = fx.request(&song(), &[("Range", "bytes=-10")], "GET").await;
    assert_eq!(tail.status, 206);
    assert_eq!(body(tail).await, bytes()[990..].to_vec());

    let open = fx.request(&song(), &[("Range", "bytes=995-")], "GET").await;
    assert_eq!(open.header("content-range"), Some("bytes 995-999/1000"));
    assert_eq!(body(open).await.len(), 5);
}

#[tokio::test]
async fn answers_416_past_the_end() {
    let fx = fixture();
    let res = fx
        .request(&song(), &[("Range", "bytes=1000-")], "GET")
        .await;
    assert_eq!(res.status, 416);
    assert_eq!(res.header("content-range"), Some("bytes */1000"));
}

#[tokio::test]
async fn answers_head_without_a_body() {
    let fx = fixture();
    let res = fx.request(&song(), &[], "HEAD").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-length"), Some("1000"));
}

#[tokio::test]
async fn serves_an_empty_file() {
    let fx = fixture();
    let res = fx.get(&music_track_url("empty.ogg")).await;
    assert_eq!(res.status, 200);
    assert_eq!(body(res).await.len(), 0);
}

#[tokio::test]
async fn follows_a_link_that_stays_inside_the_folder() {
    let fx = fixture();
    let res = fx.get(&music_track_url("Alias/in.flac")).await;
    assert_eq!(res.status, 200);
    assert_eq!(body(res).await, b"inner".to_vec());
}

#[tokio::test]
async fn refuses_everything_else_with_404() {
    let fx = fixture();
    for url in [
        music_track_url("Escape/secret.mp3"), // junction out of the folder
        "playout-music://track/..%2Fnext.mp3".to_string(),
        "playout-music://track/%2E%2E/next.mp3".to_string(),
        format!(
            "playout-music://track/{}",
            encode_uri_component(&fx.base.join("next.mp3").to_string_lossy())
        ),
        music_track_url("cover.jpg"), // not audio
        music_track_url("missing.mp3"),
        music_track_url("Art #1"), // a folder
        "playout-music://other/Art%20%231/Song%20100%25.mp3".to_string(),
    ] {
        assert_eq!(fx.get(&url).await.status, 404, "{url}");
    }
    assert!(fx
        .logs
        .warns()
        .iter()
        .any(|line| line.contains("outside the folder")));
}

#[tokio::test]
async fn refuses_when_no_folder_is_chosen_and_follows_a_new_choice_at_once() {
    let fx = fixture();
    *fx.folder.lock() = None;
    assert_eq!(fx.get(&song()).await.status, 404);
    *fx.folder.lock() = Some(fx.base.join("Outside").to_string_lossy().into_owned());
    assert_eq!(fx.get(&music_track_url("secret.mp3")).await.status, 200);
    *fx.folder.lock() = Some(fx.root.to_string_lossy().into_owned());
}

#[tokio::test]
async fn refuses_other_methods() {
    let fx = fixture();
    assert_eq!(fx.request(&song(), &[], "POST").await.status, 405);
}

// --- registration ------------------------------------------------------------------------------------------------

#[test]
fn declares_the_privileges_audio_streaming_needs() {
    assert_eq!(MUSIC_SCHEME.scheme, "playout-music");
    assert!(MUSIC_SCHEME.privileges.standard);
    assert!(MUSIC_SCHEME.privileges.secure);
    assert!(MUSIC_SCHEME.privileges.stream);
    assert!(MUSIC_SCHEME.privileges.support_fetch_api);
}

#[tokio::test]
async fn hands_the_handler_to_protocol_handle() {
    let fx = fixture();
    // `{ handle: vi.fn() }`: a host that only keeps what is registered.
    let host = HeadlessHost::new();
    let root = fx.root.to_string_lossy().into_owned();
    register_music_protocol(
        &host,
        MusicProtocolDeps {
            folder: Arc::new(move || Some(root.clone())),
            log: fx.log.clone(),
        },
    );
    assert_eq!(host.state().protocol_schemes(), vec!["playout-music"]);
    let res = host
        .state()
        .handle_protocol(ProtocolRequest::get(music_track_url("empty.ogg")))
        .await
        .expect("a handler for the scheme");
    assert_eq!(res.status, 200);
}
