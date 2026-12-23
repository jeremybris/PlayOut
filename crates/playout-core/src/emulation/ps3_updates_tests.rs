use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures::{FutureExt, StreamExt};
use parking_lot::Mutex;
use sha1::{Digest, Sha1};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::ps3_updates::{
    compare_versions, download_package, fetch_update_list, installed_version, is_sony_package_url,
    package_sha1, parse_update_list, pending_packages, rpcs3_dev0, update_list_url,
    DownloadPackageOptions, FileFetch, FileFetchResponse, OnBytes, PackageSha1, Ps3UpdatePackage,
    TextGet, TextGetResponse,
};

const SAMPLE: &str = r#"<?xml version='1.0' encoding='UTF-8'?><titlepatch status="alive" titleid="BCUS98174"><tag name="BCUS98174_T11" popup="true" signoff="true" popup_delay="15000000"><package version="01.11" size="284414928" sha1sum="5f978c88721962b54f5b12053ee06f896ef3b4a1" url="http://b0.ww.np.dl.playstation.net/tppkg/np/BCUS98174/BCUS98174_T11/e5171f7aa057da9a/UP9000-BCUS98174_00-LASTOFUSPATCH111-A0111-V0100-PE.pkg" ps3_system_ver="04.4000"><paramsfo><TITLE>The Last of Us 1.11</TITLE></paramsfo></package></tag></titlepatch>"#;

const URL_OK: &str = "http://b0.ww.np.dl.playstation.net/tppkg/np/X/x.pkg";

fn sha_a() -> String {
    "a".repeat(40)
}

fn sha_b() -> String {
    "b".repeat(40)
}

fn list(title_id: &str, packages: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><titlepatch titleid="{title_id}"><tag name="t">{packages}</tag></titlepatch>"#
    )
}

fn pkg_tag(attrs: &[(&str, &str)]) -> String {
    format!(
        "<package {}/>",
        attrs
            .iter()
            .map(|(k, v)| format!(r#"{k}="{v}""#))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// `{ ...good, key: value }`: the attributes with these ones replaced (or added).
fn with<'a>(
    base: &[(&'a str, &'a str)],
    changes: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut out = base.to_vec();
    for &(key, value) in changes {
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

fn versions(packages: &[Ps3UpdatePackage]) -> Vec<&str> {
    packages.iter().map(|p| p.version.as_str()).collect()
}

/// A PARAM.SFO with these string entries (format 0x0204, utf8 with a trailing null).
fn sfo(entries: &[(&str, &str)]) -> Vec<u8> {
    let key_table: Vec<u8> = entries
        .iter()
        .flat_map(|(k, _)| k.bytes().chain(std::iter::once(0)))
        .collect();
    let values: Vec<Vec<u8>> = entries
        .iter()
        .map(|(_, v)| v.bytes().chain(std::iter::once(0)).collect())
        .collect();
    let index_size = 16 * entries.len();
    let key_start = 20 + index_size;
    let data_start = key_start + key_table.len();
    let mut header = vec![0u8; 20];
    header[0..4].copy_from_slice(&0x0050_5346u32.to_be_bytes());
    header[4..8].copy_from_slice(&0x0101u32.to_le_bytes());
    header[8..12].copy_from_slice(&(key_start as u32).to_le_bytes());
    header[12..16].copy_from_slice(&(data_start as u32).to_le_bytes());
    header[16..20].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    let mut index = vec![0u8; index_size];
    let mut key_offset = 0usize;
    let mut data_offset = 0usize;
    for (i, (k, _)) in entries.iter().enumerate() {
        let at = i * 16;
        index[at..at + 2].copy_from_slice(&(key_offset as u16).to_le_bytes());
        index[at + 2..at + 4].copy_from_slice(&0x0204u16.to_le_bytes());
        index[at + 4..at + 8].copy_from_slice(&(values[i].len() as u32).to_le_bytes());
        index[at + 8..at + 12].copy_from_slice(&(values[i].len() as u32).to_le_bytes());
        index[at + 12..at + 16].copy_from_slice(&(data_offset as u32).to_le_bytes());
        key_offset += k.len() + 1;
        data_offset += values[i].len();
    }
    let mut out = header;
    out.extend(index);
    out.extend(key_table);
    for value in values {
        out.extend(value);
    }
    out
}

/// A fake PKG: `body` and a 32-byte trailer starting with the body's SHA-1 (as a real PKG stores it).
fn fake_pkg(body: &[u8]) -> (Vec<u8>, String) {
    let digest = Sha1::digest(body);
    let mut bytes = body.to_vec();
    let mut trailer = [0u8; 32];
    trailer[..20].copy_from_slice(&digest);
    bytes.extend_from_slice(&trailer);
    (bytes, hex::encode(digest))
}

/// The calls a fake fetch saw: the URLs asked for.
type Calls = Arc<Mutex<Vec<String>>>;

/// A fetch answering `bytes` as a stream, in chunks.
fn streaming_fetch(bytes: &[u8], status: u16) -> (FileFetch, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let bytes = bytes.to_vec();
    let fetch: FileFetch = Arc::new(move |url, _signal| {
        seen.lock().push(url);
        let chunks: Vec<std::io::Result<Bytes>> = bytes
            .chunks(256)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        async move {
            Ok(FileFetchResponse {
                status,
                content_length: None,
                body: Some(futures::stream::iter(chunks).boxed()),
            })
        }
        .boxed()
    });
    (fetch, calls)
}

/// A fetch answering `bytes` whole, with this Content-Length header.
fn fetch_with_content_length(bytes: &[u8], content_length: u64) -> FileFetch {
    let bytes = bytes.to_vec();
    Arc::new(move |_url, _signal| {
        let chunk: std::io::Result<Bytes> = Ok(Bytes::from(bytes.clone()));
        async move {
            Ok(FileFetchResponse {
                status: 200,
                content_length: Some(content_length),
                body: Some(futures::stream::iter(vec![chunk]).boxed()),
            })
        }
        .boxed()
    })
}

fn with_fetch(fetch: FileFetch) -> DownloadPackageOptions {
    DownloadPackageOptions {
        fetch: Some(fetch),
        ..Default::default()
    }
}

fn temp() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-ps3-updates-")
        .tempdir()
        .expect("a temp dir")
}

/// `fs.readdir(dir)`: the names in it, sorted.
fn read_dir(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("the folder")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn message<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    result.expect_err("an error").to_string()
}

// ---- parseUpdateList ----

#[test]
fn reads_sonys_real_update_list() {
    assert_eq!(
        parse_update_list(SAMPLE, "BCUS98174"),
        vec![Ps3UpdatePackage {
            version: "01.11".into(),
            size: 284_414_928,
            sha1: "5f978c88721962b54f5b12053ee06f896ef3b4a1".into(),
            url: "http://b0.ww.np.dl.playstation.net/tppkg/np/BCUS98174/BCUS98174_T11/e5171f7aa057da9a/UP9000-BCUS98174_00-LASTOFUSPATCH111-A0111-V0100-PE.pkg".into(),
            system_version: Some("04.4000".into()),
        }]
    );
    // The title id is compared without regard to case.
    assert_eq!(parse_update_list(SAMPLE, "bcus98174").len(), 1);
}

#[test]
fn lists_nothing_for_another_titles_list_an_empty_one_or_garbage() {
    assert_eq!(parse_update_list(SAMPLE, "BLUS30443"), vec![]);
    assert_eq!(parse_update_list("", "BCUS98174"), vec![]);
    assert_eq!(
        parse_update_list("<html>Not found</html>", "BCUS98174"),
        vec![]
    );
    assert_eq!(
        parse_update_list("\u{0000}\u{0001} garbage <<<>>>", "BCUS98174"),
        vec![]
    );
    assert_eq!(
        parse_update_list(&list("BCUS98174", ""), "BCUS98174"),
        vec![]
    );
}

#[test]
fn skips_packages_with_a_bad_sha1_url_version_or_size() {
    let sha = sha_a();
    let short_sha = &sha[1..];
    let good = [
        ("version", "01.02"),
        ("size", "100"),
        ("sha1sum", sha.as_str()),
        ("url", URL_OK),
    ];
    let xml = list(
        "BLUS30443",
        &[
            pkg_tag(&good),
            pkg_tag(&with(&good, &[("version", "01.03"), ("sha1sum", "xyz")])),
            pkg_tag(&with(
                &good,
                &[("version", "01.04"), ("sha1sum", short_sha)],
            )),
            pkg_tag(&with(
                &good,
                &[
                    ("version", "01.05"),
                    ("url", "http://evil.example.com/x.pkg"),
                ],
            )),
            pkg_tag(&with(
                &good,
                &[
                    ("version", "01.06"),
                    ("url", "http://b0.ww.np.dl.playstation.net/x.exe"),
                ],
            )),
            pkg_tag(&with(&good, &[("version", "01.07"), ("url", "not a url")])),
            pkg_tag(&with(&good, &[("version", "one")])),
            pkg_tag(&with(&good, &[("version", "1.2.3")])),
            pkg_tag(&with(&good, &[("version", "01.08"), ("size", "32")])),
            pkg_tag(&with(&good, &[("version", "01.09"), ("size", "big")])),
        ]
        .join(""),
    );
    assert_eq!(
        versions(&parse_update_list(&xml, "BLUS30443")),
        vec!["01.02"]
    );
    // No ps3_system_ver: null; an upper-case sha1 is lowered.
    let upper = sha.to_uppercase();
    let parsed = parse_update_list(
        &list(
            "BLUS30443",
            &pkg_tag(&with(&good, &[("sha1sum", upper.as_str())])),
        ),
        "BLUS30443",
    );
    assert_eq!(parsed[0].sha1, sha);
    assert_eq!(parsed[0].system_version, None);
}

#[test]
fn sorts_the_packages_oldest_first() {
    let sha = sha_a();
    let xml = list(
        "BLUS30443",
        &["01.10", "01.02", "01.09"]
            .iter()
            .map(|v| {
                pkg_tag(&[
                    ("version", v),
                    ("size", "100"),
                    ("sha1sum", sha.as_str()),
                    ("url", URL_OK),
                ])
            })
            .collect::<Vec<_>>()
            .join(""),
    );
    assert_eq!(
        versions(&parse_update_list(&xml, "BLUS30443")),
        vec!["01.02", "01.09", "01.10"]
    );
}

#[test]
fn decodes_xml_entities_in_attributes() {
    let url = "https://a0.ww.np.dl.playstation.net/x.pkg?a=1&amp;b=&quot;2&quot;";
    let xml = format!(
        "<titlepatch titleid='BLUS30443'><tag><package version='01.01' size='64' sha1sum='{}' url='{url}' ps3_system_ver='&lt;4&gt;&apos;'/></tag></titlepatch>",
        sha_b()
    );
    // The query is not part of the pathname, so this is still a .pkg.
    assert_eq!(
        parse_update_list(&xml, "BLUS30443"),
        vec![Ps3UpdatePackage {
            version: "01.01".into(),
            size: 64,
            sha1: sha_b(),
            url: "https://a0.ww.np.dl.playstation.net/x.pkg?a=1&b=\"2\"".into(),
            system_version: Some("<4>'".into()),
        }]
    );
}

// ---- isSonyPackageUrl ----

#[test]
fn takes_only_pkg_files_on_sonys_download_servers_over_http_s() {
    assert!(is_sony_package_url(URL_OK));
    assert!(is_sony_package_url("https://dl.playstation.net/a/B.PKG"));
    assert!(!is_sony_package_url(
        "http://b0.ww.np.dl.playstation.net/a/b.exe"
    ));
    assert!(!is_sony_package_url(
        "http://dl.playstation.net.evil.com/a.pkg"
    ));
    assert!(!is_sony_package_url("http://evildl.playstation.net/a.pkg"));
    assert!(!is_sony_package_url(
        "ftp://b0.ww.np.dl.playstation.net/a.pkg"
    ));
    assert!(!is_sony_package_url("file:///C:/a.pkg"));
    assert!(!is_sony_package_url(""));
    assert!(!is_sony_package_url("not a url.pkg"));
}

// ---- compareVersions ----

#[test]
fn compares_numerically() {
    assert_eq!(compare_versions("01.11", "01.02"), 1);
    assert_eq!(compare_versions("01.02", "01.11"), -1);
    assert_eq!(compare_versions("01.10", "1.10"), 0);
    assert_eq!(compare_versions("02.00", "01.99"), 1);
    assert_eq!(compare_versions("01", "01.00"), 0);
    assert_eq!(compare_versions("01.01", "01"), 1);
}

// ---- pendingPackages ----

#[test]
fn keeps_the_packages_newer_than_the_installed_version_all_when_unknown() {
    let pkgs: Vec<Ps3UpdatePackage> = ["01.01", "01.02", "01.03"]
        .iter()
        .map(|version| Ps3UpdatePackage {
            version: (*version).to_string(),
            size: 100,
            sha1: sha_a(),
            url: URL_OK.to_string(),
            system_version: None,
        })
        .collect();
    assert_eq!(
        versions(&pending_packages(&pkgs, Some("01.01"))),
        vec!["01.02", "01.03"]
    );
    assert_eq!(pending_packages(&pkgs, Some("01.03")), vec![]);
    assert_eq!(pending_packages(&pkgs, Some("02.00")), vec![]);
    assert_eq!(pending_packages(&pkgs, None).len(), 3);
    assert_eq!(pending_packages(&[], None), vec![]);
}

// ---- installedVersion ----

fn put(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, data).expect("write");
}

#[tokio::test]
async fn takes_the_installed_updates_app_ver_when_it_is_newer_than_the_game_folders() {
    let tmp = temp();
    let dir = tmp.path();
    let dev0 = dir.join("dev_hdd0");
    let game = dir.join("Game");
    put(
        &game.join("PS3_GAME").join("PARAM.SFO"),
        &sfo(&[("TITLE_ID", "BLUS30443"), ("APP_VER", "01.00")]),
    );
    assert_eq!(
        installed_version(&dev0, "BLUS30443", Some(&game)).await,
        Some("01.00".to_string())
    );
    put(
        &dev0.join("game").join("BLUS30443").join("PARAM.SFO"),
        &sfo(&[("TITLE_ID", "BLUS30443"), ("APP_VER", "01.05")]),
    );
    assert_eq!(
        installed_version(&dev0, "BLUS30443", Some(&game)).await,
        Some("01.05".to_string())
    );
    // The disc folder's own version wins when it is the newer one.
    put(
        &game.join("PS3_GAME").join("PARAM.SFO"),
        &sfo(&[("TITLE_ID", "BLUS30443"), ("APP_VER", "01.07")]),
    );
    assert_eq!(
        installed_version(&dev0, "BLUS30443", Some(&game)).await,
        Some("01.07".to_string())
    );
    // Without a game folder (a disc image), the update alone.
    assert_eq!(
        installed_version(&dev0, "BLUS30443", None).await,
        Some("01.05".to_string())
    );
}

#[tokio::test]
async fn reads_a_psn_folder_param_sfo_at_its_top_and_ignores_malformed_versions() {
    let tmp = temp();
    let dir = tmp.path();
    let dev0 = dir.join("dev_hdd0");
    let psn = dir.join("Psn");
    put(
        &psn.join("PARAM.SFO"),
        &sfo(&[("TITLE_ID", "NPUB30024"), ("APP_VER", "01.02")]),
    );
    put(
        &dev0.join("game").join("NPUB30024").join("PARAM.SFO"),
        &sfo(&[("APP_VER", "garbage")]),
    );
    assert_eq!(
        installed_version(&dev0, "NPUB30024", Some(&psn)).await,
        Some("01.02".to_string())
    );
}

#[tokio::test]
async fn is_null_when_neither_has_a_version() {
    let tmp = temp();
    let dir = tmp.path();
    let dev0 = dir.join("dev_hdd0");
    assert_eq!(installed_version(&dev0, "BLUS30443", None).await, None);
    assert_eq!(
        installed_version(&dev0, "BLUS30443", Some(&dir.join("missing"))).await,
        None
    );
    put(
        &dir.join("Game").join("PS3_GAME").join("PARAM.SFO"),
        &sfo(&[("TITLE_ID", "BLUS30443")]),
    );
    assert_eq!(
        installed_version(&dev0, "BLUS30443", Some(&dir.join("Game"))).await,
        None
    );
}

// ---- fetchUpdateList ----

/// The calls a fake GET saw: the URL, and whether a signal came with it.
type GetCalls = Arc<Mutex<Vec<(String, bool)>>>;

fn answer(status: u16, body: &str) -> (TextGet, GetCalls) {
    let calls: GetCalls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let body = body.to_string();
    let get: TextGet = Arc::new(move |url, signal| {
        seen.lock().push((url, signal.is_some()));
        let body = body.clone();
        async move { Ok(TextGetResponse { status, body }) }.boxed()
    });
    (get, calls)
}

#[tokio::test]
async fn asks_sonys_list_url_and_parses_it() {
    let (get, calls) = answer(200, SAMPLE);
    assert_eq!(
        fetch_update_list("BCUS98174", Some(get), None)
            .await
            .expect("the list")
            .len(),
        1
    );
    assert_eq!(*calls.lock(), vec![(update_list_url("BCUS98174"), false)]);
    assert_eq!(
        update_list_url("BCUS98174"),
        "https://a0.ww.np.dl.playstation.net/tpl/np/BCUS98174/BCUS98174-ver.xml"
    );
}

#[tokio::test]
async fn is_empty_for_a_404_or_an_empty_body() {
    for (status, body) in [(404, "Not Found"), (200, ""), (200, "  \n")] {
        let (get, _) = answer(status, body);
        assert_eq!(
            fetch_update_list("BCUS98174", Some(get), None)
                .await
                .expect("an empty list"),
            vec![]
        );
    }
}

#[tokio::test]
async fn throws_for_a_server_error() {
    let (get, _) = answer(500, "oops");
    let error = message(fetch_update_list("BCUS98174", Some(get), None).await);
    assert!(error.contains("500"), "{error}");
}

#[tokio::test]
async fn is_empty_for_a_bad_serial_without_asking_the_server() {
    let (get, calls) = answer(200, SAMPLE);
    for id in ["", "BCUS9817", "bcus98174", "../x", "BCUS98174/../../x"] {
        assert_eq!(
            fetch_update_list(id, Some(get.clone()), None)
                .await
                .expect("an empty list"),
            vec![]
        );
    }
    assert!(calls.lock().is_empty());
}

// ---- packageSha1 ----

#[tokio::test]
async fn hashes_all_but_the_last_32_bytes_and_checks_the_stored_hash() {
    let tmp = temp();
    let (bytes, sha1) = fake_pkg("a PS3 package body ".repeat(50).as_bytes());
    let path = tmp.path().join("a.pkg");
    std::fs::write(&path, &bytes).expect("write");
    assert_eq!(
        package_sha1(&path).await.expect("the hash"),
        PackageSha1 {
            sha1: sha1.clone(),
            trailer_agrees: true
        }
    );
    // A trailer that does not start with that hash.
    let mut bad = bytes.clone();
    let at = bad.len() - 32;
    bad[at] ^= 0xff;
    std::fs::write(&path, &bad).expect("write");
    assert_eq!(
        package_sha1(&path).await.expect("the hash"),
        PackageSha1 {
            sha1,
            trailer_agrees: false
        }
    );
}

#[tokio::test]
async fn refuses_a_file_of_32_bytes_or_less() {
    let tmp = temp();
    let path = tmp.path().join("tiny.pkg");
    std::fs::write(&path, [0u8; 32]).expect("write");
    let error = message(package_sha1(&path).await);
    assert!(error.contains("too small"), "{error}");
}

// ---- rpcs3Dev0 ----

fn exe_dir(dir: &Path) -> PathBuf {
    dir.join("RPCS3")
}

fn exe(dir: &Path) -> PathBuf {
    exe_dir(dir).join("rpcs3.exe")
}

fn vfs(dir: &Path, dev0_line: Option<&str>) {
    std::fs::create_dir_all(exe_dir(dir).join("config")).expect("mkdir");
    let mut lines = vec!["$(EmulatorDir): \"\"".to_string()];
    if let Some(line) = dev0_line {
        lines.push(format!("/dev_hdd0/: {line}"));
    }
    lines.push("/dev_hdd1/: $(EmulatorDir)dev_hdd1/".to_string());
    lines.push("/dev_flash/: \"\"".to_string());
    lines.push(String::new());
    std::fs::write(
        exe_dir(dir).join("config").join("vfs.yml"),
        lines.join("\n"),
    )
    .expect("write");
}

/// The path with forward slashes, as a vfs.yml spells it.
fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[tokio::test]
async fn is_dev_hdd0_next_to_rpcs3_exe_without_a_vfs_yml_or_without_a_dev_hdd0_line() {
    let tmp = temp();
    let dir = tmp.path();
    assert_eq!(rpcs3_dev0(exe(dir)).await, exe_dir(dir).join("dev_hdd0"));
    vfs(dir, None);
    assert_eq!(rpcs3_dev0(exe(dir)).await, exe_dir(dir).join("dev_hdd0"));
    vfs(dir, Some(""));
    assert_eq!(rpcs3_dev0(exe(dir)).await, exe_dir(dir).join("dev_hdd0"));
}

#[tokio::test]
async fn expands_emulator_dir() {
    let tmp = temp();
    let dir = tmp.path();
    vfs(dir, Some("$(EmulatorDir)dev_hdd0/"));
    assert_eq!(rpcs3_dev0(exe(dir)).await, exe_dir(dir).join("dev_hdd0"));
    vfs(dir, Some("$(EmulatorDir)../Shared/hdd0/"));
    assert_eq!(rpcs3_dev0(exe(dir)).await, dir.join("Shared").join("hdd0"));
}

#[tokio::test]
async fn takes_a_custom_absolute_path() {
    let tmp = temp();
    let dir = tmp.path();
    let custom = dir
        .join("Emulation")
        .join("Updates and DLC")
        .join("PS3")
        .join("dev_hdd0");
    vfs(dir, Some(&format!("{}/", slashes(&custom))));
    assert_eq!(rpcs3_dev0(exe(dir)).await, custom);
}

#[tokio::test]
async fn strips_quotes_around_the_value() {
    let tmp = temp();
    let dir = tmp.path();
    vfs(dir, Some("\"$(EmulatorDir)my hdd/\""));
    assert_eq!(rpcs3_dev0(exe(dir)).await, exe_dir(dir).join("my hdd"));
    let custom = dir.join("Quoted HDD");
    vfs(dir, Some(&format!("'{}/'", slashes(&custom))));
    assert_eq!(rpcs3_dev0(exe(dir)).await, custom);
}

#[tokio::test]
async fn reads_a_vfs_yml_with_windows_line_endings() {
    let tmp = temp();
    let dir = tmp.path();
    std::fs::create_dir_all(exe_dir(dir).join("config")).expect("mkdir");
    let custom = dir.join("CRLF HDD");
    std::fs::write(
        exe_dir(dir).join("config").join("vfs.yml"),
        format!(
            "$(EmulatorDir): \"\"\r\n/dev_hdd0/: \"{}/\"\r\n/dev_hdd1/: x\r\n",
            slashes(&custom)
        ),
    )
    .expect("write");
    assert_eq!(rpcs3_dev0(exe(dir)).await, custom);
}

// ---- downloadPackage ----

/// The package the download tests fetch: its bytes, its SHA-1 and its entry of the update list.
fn download_fixture() -> (Vec<u8>, String, Ps3UpdatePackage) {
    let body: Vec<u8> = (0..3000usize).map(|i| (i % 251) as u8).collect();
    let (bytes, sha1) = fake_pkg(&body);
    let pkg = Ps3UpdatePackage {
        version: "01.02".into(),
        size: bytes.len() as i64,
        sha1: sha1.clone(),
        url: URL_OK.into(),
        system_version: None,
    };
    (bytes, sha1, pkg)
}

#[tokio::test]
async fn downloads_into_version_sha1_pkg_and_reports_the_bytes() {
    let tmp = temp();
    let (bytes, sha1, pkg) = download_fixture();
    let (fetch, calls) = streaming_fetch(&bytes, 200);
    let reported: Arc<Mutex<Vec<(i64, i64)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = reported.clone();
    let on_bytes: OnBytes = Arc::new(move |done, total| sink.lock().push((done, total)));
    let out = tmp.path().join("cache");
    let file = download_package(
        &pkg,
        &out,
        DownloadPackageOptions {
            fetch: Some(fetch),
            signal: None,
            on_bytes: Some(on_bytes),
        },
    )
    .await
    .expect("the download");
    assert_eq!(file, out.join(format!("01.02-{sha1}.pkg")));
    assert_eq!(std::fs::read(&file).expect("the file"), bytes);
    assert_eq!(*calls.lock(), vec![URL_OK.to_string()]);
    let reported = reported.lock();
    assert!(!reported.is_empty());
    assert_eq!(
        reported.last(),
        Some(&(bytes.len() as i64, bytes.len() as i64))
    );
    assert_eq!(read_dir(&out), vec![format!("01.02-{sha1}.pkg")]);
}

#[tokio::test]
async fn throws_for_a_wrong_size_and_leaves_no_part_behind() {
    let tmp = temp();
    let (bytes, _, pkg) = download_fixture();
    let out = tmp.path().join("cache");
    let wrong = Ps3UpdatePackage {
        size: pkg.size + 10,
        ..pkg
    };
    let error =
        message(download_package(&wrong, &out, with_fetch(streaming_fetch(&bytes, 200).0)).await);
    assert!(error.contains("incomplete"), "{error}");
    assert_eq!(read_dir(&out), Vec::<String>::new());
}

#[tokio::test]
async fn throws_for_a_wrong_sha1_and_keeps_nothing() {
    let tmp = temp();
    let (bytes, _, pkg) = download_fixture();
    let out = tmp.path().join("cache");
    let wrong = Ps3UpdatePackage {
        sha1: sha_a(),
        ..pkg
    };
    let error =
        message(download_package(&wrong, &out, with_fetch(streaming_fetch(&bytes, 200).0)).await);
    assert!(error.contains("checksum"), "{error}");
    assert_eq!(read_dir(&out), Vec::<String>::new());
}

#[tokio::test]
async fn cuts_off_a_body_longer_than_the_listed_size_and_keeps_nothing() {
    let tmp = temp();
    let (bytes, _, pkg) = download_fixture();
    let out = tmp.path().join("cache");
    let reported: Arc<Mutex<Vec<(i64, i64)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = reported.clone();
    let on_bytes: OnBytes = Arc::new(move |done, total| sink.lock().push((done, total)));
    let mut longer = bytes.clone();
    longer.extend_from_slice(&[0u8; 5000]);
    let error = message(
        download_package(
            &pkg,
            &out,
            DownloadPackageOptions {
                fetch: Some(streaming_fetch(&longer, 200).0),
                signal: None,
                on_bytes: Some(on_bytes),
            },
        )
        .await,
    );
    assert!(error.contains("larger than Sony lists"), "{error}");
    assert_eq!(read_dir(&out), Vec::<String>::new());
    // Never reported past the size.
    for (done, total) in reported.lock().iter() {
        assert!(done <= total);
    }
}

#[tokio::test]
async fn refuses_a_content_length_other_than_the_listed_size_before_writing() {
    let tmp = temp();
    let (bytes, sha1, pkg) = download_fixture();
    let out = tmp.path().join("cache");
    let fetch = fetch_with_content_length(&bytes, bytes.len() as u64 + 1);
    let error = message(download_package(&pkg, &out, with_fetch(fetch)).await);
    assert!(error.contains("wrong size"), "{error}");
    assert_eq!(read_dir(&out), Vec::<String>::new());
    // The right Content-Length is fine.
    let right = fetch_with_content_length(&bytes, bytes.len() as u64);
    assert_eq!(
        download_package(&pkg, &out, with_fetch(right))
            .await
            .expect("the download"),
        out.join(format!("01.02-{sha1}.pkg"))
    );
}

#[tokio::test]
async fn throws_for_an_http_error() {
    let tmp = temp();
    let (bytes, _, pkg) = download_fixture();
    let error = message(
        download_package(
            &pkg,
            tmp.path().join("cache"),
            with_fetch(streaming_fetch(&bytes, 404).0),
        )
        .await,
    );
    assert!(error.contains("404"), "{error}");
}

/// Not in the original: a 204 has no body for `fetch` (`res.body` is null), so the real fetch's answer is a failed
/// download, not an incomplete one.
#[tokio::test]
async fn throws_for_an_answer_without_a_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("its address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("a connection");
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await;
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await
            .expect("the answer");
    });
    let tmp = temp();
    let (_, _, pkg) = download_fixture();
    let pkg = Ps3UpdatePackage {
        url: format!("http://{address}/x.pkg"),
        ..pkg
    };
    let out = tmp.path().join("cache");
    let error = message(download_package(&pkg, &out, DownloadPackageOptions::default()).await);
    assert!(error.contains("204"), "{error}");
    assert_eq!(read_dir(&out), Vec::<String>::new());
    server.await.expect("the server");
}

#[tokio::test]
async fn reuses_a_complete_matching_file_without_downloading() {
    let tmp = temp();
    let (bytes, sha1, pkg) = download_fixture();
    let out = tmp.path().join("cache");
    std::fs::create_dir(&out).expect("mkdir");
    std::fs::write(out.join(format!("01.02-{sha1}.pkg")), &bytes).expect("write");
    let (fetch, calls) = streaming_fetch(&bytes, 200);
    assert_eq!(
        download_package(&pkg, &out, with_fetch(fetch))
            .await
            .expect("the file"),
        out.join(format!("01.02-{sha1}.pkg"))
    );
    assert!(calls.lock().is_empty());
}

#[tokio::test]
async fn downloads_again_over_a_damaged_file_of_the_same_name() {
    let tmp = temp();
    let (bytes, sha1, pkg) = download_fixture();
    let out = tmp.path().join("cache");
    std::fs::create_dir(&out).expect("mkdir");
    let mut damaged = bytes.clone();
    damaged[5] ^= 0xff;
    std::fs::write(out.join(format!("01.02-{sha1}.pkg")), &damaged).expect("write");
    let (fetch, calls) = streaming_fetch(&bytes, 200);
    let file = download_package(&pkg, &out, with_fetch(fetch))
        .await
        .expect("the download");
    assert_eq!(calls.lock().len(), 1);
    assert_eq!(std::fs::read(&file).expect("the file"), bytes);
}
