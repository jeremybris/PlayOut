use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use flate2::Compression;
use indexmap::IndexMap;
use tempfile::TempDir;

use super::tar::{
    normalize_tar_name, read_tar_gz_entries, ReadTarGzEntriesOptions, TarError, TarLimits,
};
use super::tar_fixture::{pax, tar, TarEntry};

fn temp() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-tar-")
        .tempdir()
        .unwrap()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn archive(dir: &Path, entries: &[TarEntry], end: bool) -> PathBuf {
    let file = dir.join("a.tar.gz");
    std::fs::write(&file, gzip(&tar(entries, end))).unwrap();
    file
}

fn want(pairs: &[(&str, PathBuf)]) -> IndexMap<String, PathBuf> {
    pairs
        .iter()
        .map(|(name, dest)| (name.to_string(), dest.clone()))
        .collect()
}

fn none() -> ReadTarGzEntriesOptions {
    ReadTarGzEntriesOptions::default()
}

/// The TarError the read failed with (panics when it succeeded, or failed with anything else).
async fn tar_error(
    file: &Path,
    wanted: &IndexMap<String, PathBuf>,
    options: ReadTarGzEntriesOptions,
) -> String {
    let err = read_tar_gz_entries(file, wanted, options)
        .await
        .expect_err("the read should fail");
    err.downcast_ref::<TarError>()
        .unwrap_or_else(|| panic!("not a TarError: {err}"))
        .message
        .clone()
}

fn text(path: &Path) -> String {
    String::from_utf8(std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn writes_only_the_wanted_regular_files_to_their_own_paths_ustar_dot_slash_names_directories()
{
    let tmp = temp();
    let dir = tmp.path();
    let file = archive(
        dir,
        &[
            TarEntry::of_type("pkg/", '5'),
            TarEntry::file("./pkg/peerparty", "\x7fELF-program"),
            TarEntry::file("pkg/other.txt", "not wanted"),
            TarEntry {
                prefix: Some("pkg".into()),
                posix: true,
                ..TarEntry::file("peerparty.exe", "MZ-windows")
            },
        ],
        true,
    );
    let a = dir.join("a.part");
    let b = dir.join("b.part");
    let written = read_tar_gz_entries(
        &file,
        &want(&[
            ("pkg/peerparty", a.clone()),
            ("pkg/peerparty.exe", b.clone()),
        ]),
        none(),
    )
    .await
    .unwrap();
    let mut keys: Vec<&String> = written.keys().collect();
    keys.sort();
    assert_eq!(keys, ["pkg/peerparty", "pkg/peerparty.exe"]);
    assert_eq!(text(&a), "\x7fELF-program");
    assert_eq!(text(&b), "MZ-windows");
    assert!(!dir.join("pkg").exists());
    assert!(!dir.join("other.txt").exists());
}

#[tokio::test]
async fn reads_a_gnu_long_name_and_a_pax_path_and_pax_size() {
    let tmp = temp();
    let dir = tmp.path();
    let long = format!("pkg/{}/peerparty", "x".repeat(120));
    let file = archive(
        dir,
        &[
            TarEntry {
                type_: Some('L'),
                ..TarEntry::file("././@LongLink", format!("{long}\0"))
            },
            TarEntry::file("cut-short", "long one"),
            TarEntry {
                type_: Some('x'),
                ..TarEntry::file(
                    "PaxHeaders/p",
                    pax([("path", "pkg/pax-named"), ("size", "3")]),
                )
            },
            TarEntry::file("wrong-name", "abc"),
        ],
        true,
    );
    let a = dir.join("a");
    let b = dir.join("b");
    read_tar_gz_entries(
        &file,
        &want(&[(&long, a.clone()), ("pkg/pax-named", b.clone())]),
        none(),
    )
    .await
    .unwrap();
    assert_eq!(text(&a), "long one");
    assert_eq!(text(&b), "abc");
}

#[tokio::test]
async fn never_writes_dot_dot_or_absolute_names_which_match_no_wanted_name() {
    let tmp = temp();
    let dir = tmp.path();
    let file = archive(
        dir,
        &[
            TarEntry::file("../evil", "x"),
            TarEntry::file("/etc/evil", "x"),
            TarEntry::file("pkg/peerparty", "ok"),
        ],
        true,
    );
    let a = dir.join("sub-a");
    read_tar_gz_entries(&file, &want(&[("pkg/peerparty", a.clone())]), none())
        .await
        .unwrap();
    assert_eq!(text(&a), "ok");
    assert!(!dir.join("..").join("evil").exists());
}

#[tokio::test]
async fn fails_when_a_wanted_name_is_a_symlink_a_hard_link_or_a_device() {
    let tmp = temp();
    let dir = tmp.path();
    for type_ in ['1', '2', '3', '4', '6'] {
        let file = archive(
            dir,
            &[TarEntry {
                linkname: Some("/bin/sh".into()),
                ..TarEntry::of_type("pkg/peerparty", type_)
            }],
            true,
        );
        let dest = dir.join(format!("t{type_}"));
        tar_error(&file, &want(&[("pkg/peerparty", dest.clone())]), none()).await;
        assert!(!dest.exists());
    }
    // A link that is not wanted is skipped, never followed.
    let ok = archive(
        dir,
        &[
            TarEntry {
                linkname: Some("/etc/passwd".into()),
                ..TarEntry::of_type("pkg/link", '2')
            },
            TarEntry::file("pkg/peerparty", "ok"),
        ],
        true,
    );
    let written = read_tar_gz_entries(&ok, &want(&[("pkg/peerparty", dir.join("p"))]), none())
        .await
        .unwrap();
    assert_eq!(written.len(), 1);
}

#[tokio::test]
async fn fails_on_a_bad_header_checksum_a_truncated_archive_a_missing_or_doubled_entry() {
    let tmp = temp();
    let dir = tmp.path();
    let want = want(&[("pkg/peerparty", dir.join("p"))]);
    let bad = archive(
        dir,
        &[TarEntry {
            bad_checksum: true,
            ..TarEntry::file("pkg/peerparty", "a")
        }],
        true,
    );
    assert!(tar_error(&bad, &want, none()).await.contains("checksum"));
    let full = tar(&[TarEntry::file("pkg/peerparty", vec![1u8; 2000])], true);
    let cut = dir.join("cut.tar.gz");
    std::fs::write(&cut, gzip(&full[..1200])).unwrap();
    assert!(tar_error(&cut, &want, none()).await.contains("truncated"));
    let no_end = archive(dir, &[TarEntry::file("pkg/peerparty", "a")], false);
    assert!(tar_error(&no_end, &want, none())
        .await
        .contains("truncated"));
    let other = archive(dir, &[TarEntry::file("pkg/other", "a")], true);
    assert!(tar_error(&other, &want, none())
        .await
        .contains("has no pkg/peerparty"));
    let twice = archive(
        dir,
        &[
            TarEntry::file("pkg/peerparty", "a"),
            TarEntry::file("pkg/peerparty", "b"),
        ],
        true,
    );
    assert!(tar_error(&twice, &want, none()).await.contains("twice"));
    let not_gzip = dir.join("plain");
    std::fs::write(&not_gzip, "not a gzip file").unwrap();
    tar_error(&not_gzip, &want, none()).await;
}

#[tokio::test]
async fn a_missing_optional_entry_is_no_failure() {
    let tmp = temp();
    let dir = tmp.path();
    let file = archive(dir, &[TarEntry::file("pkg/peerparty", "a")], true);
    let written = read_tar_gz_entries(
        &file,
        &want(&[
            ("pkg/peerparty", dir.join("p")),
            ("pkg/NOTICES.md", dir.join("n")),
        ]),
        ReadTarGzEntriesOptions {
            optional: Some(HashSet::from(["pkg/NOTICES.md".to_string()])),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(written.keys().collect::<Vec<_>>(), ["pkg/peerparty"]);
}

#[tokio::test]
async fn caps_the_size_of_an_entry_of_the_whole_archive_and_the_number_of_entries() {
    let tmp = temp();
    let dir = tmp.path();
    let want = want(&[("pkg/peerparty", dir.join("p"))]);
    let limits = || ReadTarGzEntriesOptions {
        limits: Some(TarLimits {
            max_entry_bytes: 1000,
            max_total_bytes: 1500,
            max_entries: 3,
        }),
        ..Default::default()
    };
    let big = archive(
        dir,
        &[TarEntry::file("pkg/peerparty", vec![0u8; 1001])],
        true,
    );
    assert!(tar_error(&big, &want, limits()).await.contains("too large"));
    let both = archive(
        dir,
        &[
            TarEntry::file("a", vec![0u8; 900]),
            TarEntry::file("pkg/peerparty", vec![0u8; 900]),
        ],
        true,
    );
    assert!(tar_error(&both, &want, limits())
        .await
        .contains("too large"));
    // A header may claim a size the data does not have: the cap is read from the header.
    let lying = archive(
        dir,
        &[TarEntry {
            name: "pkg/peerparty".into(),
            size: Some(10_000),
            ..Default::default()
        }],
        true,
    );
    assert!(tar_error(&lying, &want, limits())
        .await
        .contains("too large"));
    let many = archive(
        dir,
        &[
            TarEntry {
                name: "a".into(),
                ..Default::default()
            },
            TarEntry {
                name: "b".into(),
                ..Default::default()
            },
            TarEntry {
                name: "c".into(),
                ..Default::default()
            },
            TarEntry::file("pkg/peerparty", "x"),
        ],
        true,
    );
    assert!(tar_error(&many, &want, limits()).await.contains("too many"));
}

// Not in the TypeScript tests: what Node's gunzip did by itself.
#[tokio::test]
async fn reads_an_archive_gzipped_in_several_members() {
    let tmp = temp();
    let dir = tmp.path();
    let whole = tar(&[TarEntry::file("pkg/peerparty", vec![5u8; 2000])], true);
    let mut data = gzip(&whole[..900]);
    data.extend(gzip(&whole[900..]));
    let file = dir.join("members.tar.gz");
    std::fs::write(&file, data).unwrap();
    let dest = dir.join("p");
    read_tar_gz_entries(&file, &want(&[("pkg/peerparty", dest.clone())]), none())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), vec![5u8; 2000]);
}

#[test]
fn normalizes_leading_dot_slash_only() {
    assert_eq!(normalize_tar_name("././a/b"), "a/b");
    assert_eq!(normalize_tar_name("../a"), "../a");
}
