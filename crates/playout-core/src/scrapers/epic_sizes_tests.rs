use std::io::Write;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use serde_json::json;
use sha1::{Digest, Sha1};

use super::epic_sizes::{
    blob_to_number, epic_install_size, parse_epic_manifest_size, EpicBuildSize, EpicGameRef,
};
use crate::scrapers::http::{set_fetch_for_tests, FetchRequest, FetchResponse};

fn u32le(n: u32) -> Vec<u8> {
    n.to_le_bytes().to_vec()
}

fn i32le(n: i32) -> Vec<u8> {
    n.to_le_bytes().to_vec()
}

fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

/// An FString: ASCII with its null, or UTF-16 (negative length) with its two-byte null.
fn fstring(s: &str, utf16: bool) -> Vec<u8> {
    if s.is_empty() {
        return i32le(0);
    }
    if utf16 {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut out = i32le(-(units.len() as i32 + 1));
        for unit in units {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&[0, 0]);
        return out;
    }
    let mut out = i32le(s.len() as i32 + 1);
    out.extend(s.bytes().map(|b| b & 0x7f));
    out.push(0);
    out
}

/// A section that starts with its own size (the size field counted).
fn section(body: &[u8]) -> Vec<u8> {
    concat(&[u32le(body.len() as u32 + 4), body.to_vec()])
}

/// A chunk part: struct size, guid, offset, size (and `extra` unknown trailing bytes, which are skipped).
fn part(size: u32, extra: usize) -> Vec<u8> {
    concat(&[
        u32le(28 + extra as u32),
        vec![7; 16],
        u32le(0),
        u32le(size),
        vec![9; extra],
    ])
}

#[derive(Clone)]
struct File {
    name: &'static str,
    parts: Vec<Vec<u8>>,
    tags: Option<Vec<&'static str>>,
}

fn file_list(files: &[File]) -> Vec<u8> {
    let mut body: Vec<u8> = vec![2]; // version
    body.extend(u32le(files.len() as u32));
    for (i, f) in files.iter().enumerate() {
        body.extend(fstring(f.name, i == 1));
    }
    for _ in files {
        body.extend(fstring("", false));
    }
    for _ in files {
        body.extend(vec![1u8; 20]);
    }
    for _ in files {
        body.push(0);
    }
    for f in files {
        let tags = f.tags.clone().unwrap_or_default();
        body.extend(u32le(tags.len() as u32));
        for t in tags {
            body.extend(fstring(t, false));
        }
    }
    for f in files {
        body.extend(u32le(f.parts.len() as u32));
        for p in &f.parts {
            body.extend(p.clone());
        }
    }
    // Version 1: an MD5 (the first file has one) and a MIME type per file; version 2: a SHA-256 per file.
    for (i, _) in files.iter().enumerate() {
        if i == 0 {
            body.extend(u32le(1));
            body.extend(vec![4u8; 16]);
        } else {
            body.extend(u32le(0));
        }
    }
    for _ in files {
        body.extend(fstring("application/octet-stream", false));
    }
    body.extend(vec![3u8; files.len() * 32]);
    section(&body)
}

#[derive(Default)]
struct ManifestOptions {
    compressed: Option<bool>,
    version: Option<u32>,
    bad_hash: bool,
}

fn deflate(body: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(body).expect("deflate");
    encoder.finish().expect("deflate")
}

fn binary_manifest(files: &[File], opts: ManifestOptions) -> Vec<u8> {
    let meta = section(&concat(&[
        vec![0],
        u32le(18),
        vec![0],
        fstring("Fennel", false),
    ]));
    let cdl = section(&concat(&[vec![3], u32le(2), vec![5; 100]]));
    let body = concat(&[meta, cdl, file_list(files), section(&[0u8; 8])]);
    let compressed = opts.compressed.unwrap_or(true);
    let stored = if compressed {
        deflate(&body)
    } else {
        body.clone()
    };
    let version = opts.version.unwrap_or(21);
    let mut sha = Sha1::digest(&body).to_vec();
    if opts.bad_hash {
        sha[0] ^= 0xff;
    }
    let tail = if version >= 22 { vec![0u8; 32] } else { vec![] };
    let header_size = 41 + tail.len() as u32;
    let header = concat(&[
        u32le(0x44be_c00c),
        u32le(header_size),
        u32le(body.len() as u32),
        u32le(stored.len() as u32),
        sha,
        vec![u8::from(compressed)],
        u32le(version),
        tail,
    ]);
    concat(&[header, stored])
}

fn files() -> Vec<File> {
    vec![
        File {
            name: "Game.exe",
            parts: vec![part(1000, 0), part(24, 0)],
            tags: None,
        },
        File {
            name: "Content/Paks/Spiel-Ä.pak",
            parts: vec![part(5_000_000, 4)],
            tags: Some(vec!["ondemand"]),
        },
        File {
            name: "readme.txt",
            parts: vec![],
            tags: None,
        },
    ]
}

// --- parseEpicManifestSize ----------------------------------------------------------------------------------------

#[test]
fn adds_up_the_chunk_parts_of_every_file_of_a_compressed_binary_manifest() {
    assert_eq!(
        parse_epic_manifest_size(&binary_manifest(&files(), ManifestOptions::default())).unwrap(),
        EpicBuildSize {
            bytes: 5_001_024,
            optional: 5_000_000
        }
    );
}

#[test]
fn reads_an_uncompressed_one_and_a_version_22_header_encryption_fields() {
    assert_eq!(
        parse_epic_manifest_size(&binary_manifest(
            &files(),
            ManifestOptions {
                compressed: Some(false),
                ..Default::default()
            }
        ))
        .unwrap()
        .bytes,
        5_001_024
    );
    assert_eq!(
        parse_epic_manifest_size(&binary_manifest(
            &files(),
            ManifestOptions {
                version: Some(22),
                ..Default::default()
            }
        ))
        .unwrap()
        .bytes,
        5_001_024
    );
}

#[test]
fn refuses_a_body_that_does_not_match_its_hash_and_a_truncated_one() {
    let err = parse_epic_manifest_size(&binary_manifest(
        &files(),
        ManifestOptions {
            bad_hash: true,
            ..Default::default()
        },
    ))
    .unwrap_err();
    assert!(err.to_string().contains("hash"), "{err}");
    let whole = binary_manifest(
        &files(),
        ManifestOptions {
            compressed: Some(false),
            ..Default::default()
        },
    );
    assert!(parse_epic_manifest_size(&whole[..whole.len() - 300]).is_err());
}

#[test]
fn reads_a_json_manifest_whose_sizes_are_byte_blobs() {
    assert_eq!(blob_to_number("000016000000"), 4096.0);
    assert_eq!(blob_to_number("232003000000"), 1000.0);
    let manifest = json!({
        "ManifestFileVersion": "013000000000",
        "FileManifestList": [
            {
                "Filename": "a.exe",
                "FileChunkParts": [{ "Size": "000016000000" }, { "Size": "232003000000" }]
            },
            {
                "Filename": "b.pak",
                "InstallTags": ["highres"],
                "FileChunkParts": [{ "Size": "000000001000" }]
            }
        ]
    })
    .to_string();
    assert_eq!(
        parse_epic_manifest_size(manifest.as_bytes()).unwrap(),
        EpicBuildSize {
            bytes: 4096 + 1000 + 65536,
            optional: 65536
        }
    );
}

#[test]
fn refuses_a_file_list_that_does_not_end_where_its_size_says() {
    let list = file_list(&files());
    // One byte more in the list than its contents: the layout was misread.
    let padded = concat(&[u32le(list.len() as u32 + 1), list[4..].to_vec(), vec![0]]);
    let meta = section(&[0]);
    let cdl = section(&[3]);
    let body = concat(&[meta, cdl, padded]);
    let header = concat(&[
        u32le(0x44be_c00c),
        u32le(41),
        u32le(body.len() as u32),
        u32le(body.len() as u32),
        Sha1::digest(&body).to_vec(),
        vec![0],
        u32le(21),
    ]);
    let err = parse_epic_manifest_size(&concat(&[header, body])).unwrap_err();
    assert!(err.to_string().contains("file list"), "{err}");
}

#[test]
fn throws_on_something_that_is_not_a_manifest() {
    assert!(parse_epic_manifest_size(b"<html>Access denied</html>").is_err());
}

// --- epicInstallSize ----------------------------------------------------------------------------------------------

/// The fetch stub is one for the whole process: the tests that install one run one after the other.
static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `vi.restoreAllMocks()` when the test ends.
struct Unstub<'a> {
    _serial: tokio::sync::MutexGuard<'a, ()>,
}

impl Drop for Unstub<'_> {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

async fn mock_fetch(
    answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
) -> Unstub<'static> {
    let serial = FETCH.lock().await;
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let (status, body) = answer(&request.url.to_string());
        let response = FetchResponse {
            status,
            headers: Vec::new(),
            body: body.into_bytes(),
            ..Default::default()
        };
        async move { Ok(response) }.boxed()
    })));
    Unstub { _serial: serial }
}

fn game_ref() -> EpicGameRef {
    EpicGameRef {
        app_name: "Fennel".to_string(),
        namespace: "ns".to_string(),
        catalog_item_id: "cat".to_string(),
    }
}

#[tokio::test]
async fn never_puts_the_signed_cdn_address_in_its_error() {
    let _fetch = mock_fetch(|url| {
        if url.contains("/assets/v2/") {
            return (
                200,
                json!({
                    "elements": [
                        {
                            "manifests": [
                                {
                                    "uri": "https://cdn.example.test/Builds/x.manifest",
                                    "queryParams": [{ "name": "f_token", "value": "SECRETSIG" }]
                                }
                            ]
                        }
                    ]
                })
                .to_string(),
            );
        }
        (403, "denied".to_string())
    })
    .await;
    let err = epic_install_size("tok", &game_ref()).await.unwrap_err();
    let message = err.to_string();
    assert!(message.contains("cdn.example.test"), "{message}");
    assert!(!message.contains("SECRETSIG"), "{message}");
}

#[tokio::test]
async fn reads_no_windows_build_404_as_none_and_throws_on_a_403() {
    let status = Arc::new(AtomicU16::new(404));
    let code = status.clone();
    let _fetch = mock_fetch(move |_url| (code.load(Ordering::SeqCst), "{}".to_string())).await;
    assert_eq!(epic_install_size("tok", &game_ref()).await.unwrap(), None);
    status.store(403, Ordering::SeqCst);
    assert!(epic_install_size("tok", &game_ref()).await.is_err());
}
