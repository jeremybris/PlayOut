use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use indexmap::IndexMap;
use playout_shared::peerparty::PeerPartyService;
use tempfile::TempDir;

use super::scan::{
    file_contains, scan_network_services, services_of_file, ContainsFn, NetworkScan,
    NetworkScanTarget, SDK_SCAN_DEPTH,
};
use crate::upgrades::anticheat::{FsIo, FsIoEntry};

/// A fake folder tree: paths ("a/b/file.dll"); folders are implied.
struct FakeFs {
    root: String,
    files: Vec<String>,
    links: Vec<String>,
}

fn fake_fs(root: &str, files: &[&str], links: &[&str]) -> FakeFs {
    FakeFs {
        root: root.to_string(),
        files: files.iter().map(|f| f.to_string()).collect(),
        links: links.iter().map(|f| f.to_string()).collect(),
    }
}

#[async_trait]
impl FsIo for FakeFs {
    async fn readdir(&self, dir: &Path) -> anyhow::Result<Vec<FsIoEntry>> {
        let dir = dir.to_string_lossy();
        let rel = if dir == self.root.as_str() {
            String::new()
        } else {
            // The separator after the root is a `\` on Windows and a `/` elsewhere: both are one character.
            format!(
                "{}/",
                dir.get(self.root.len() + 1..)
                    .unwrap_or_default()
                    .replace('\\', "/")
            )
        };
        let mut names: IndexMap<String, bool> = IndexMap::new();
        for f in self.files.iter().chain(self.links.iter()) {
            let Some(rest) = f.strip_prefix(rel.as_str()) else {
                continue;
            };
            let mut parts = rest.split('/');
            let head = parts.next().unwrap_or_default();
            let more = parts.next().is_some();
            names.insert(head.to_string(), more || self.links.contains(f));
        }
        if names.is_empty() && !rel.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "nope").into());
        }
        Ok(names
            .into_iter()
            .map(|(name, is_directory)| {
                let is_link = self.links.contains(&format!("{rel}{name}"));
                FsIoEntry {
                    name,
                    is_directory,
                    is_link,
                }
            })
            .collect())
    }
}

fn never() -> ContainsFn {
    Arc::new(|_path: PathBuf, _needle: String| async { Ok(false) }.boxed())
}

fn target(install_dir: &str, exe: Option<&str>, source: &str) -> NetworkScanTarget {
    NetworkScanTarget {
        install_dir: PathBuf::from(install_dir),
        exe: exe.map(PathBuf::from),
        source: source.to_string(),
    }
}

// --- servicesOfFile ---------------------------------------------------------------------------------------------

#[test]
fn knows_each_service_by_its_libraries() {
    assert_eq!(
        services_of_file("steam_api64.dll"),
        [PeerPartyService::Steamworks]
    );
    assert_eq!(
        services_of_file("EOSSDK-Win64-Shipping.dll"),
        [PeerPartyService::Eos]
    );
    assert_eq!(
        services_of_file("PlayFabMultiplayerWin.dll"),
        [PeerPartyService::Playfab]
    );
    assert_eq!(services_of_file("Galaxy64.dll"), [PeerPartyService::Galaxy]);
    assert_eq!(
        services_of_file("Fusion.Runtime.dll"),
        [PeerPartyService::Photon]
    );
    assert_eq!(
        services_of_file("Unity.Services.Lobbies.dll"),
        [PeerPartyService::Ugs]
    );
    assert_eq!(services_of_file("steam_api64.dll.bak"), []);
    assert_eq!(services_of_file("galaxy.exe"), []);
}

// --- scanNetworkServices ----------------------------------------------------------------------------------------

const ROOT: &str = "D:\\G";

#[tokio::test]
async fn finds_libraries_as_deep_as_unreal_keeps_them_and_never_follows_links() {
    let io = fake_fs(
        ROOT,
        &[
            "Engine/Binaries/ThirdParty/Steamworks/Steamv157/Win64/steam_api64.dll",
            "Engine/Binaries/ThirdParty/EOSSDK/Win64/EOSSDK-Win64-Shipping.dll",
            "Game.exe",
        ],
        &["Linked"],
    );
    let r =
        scan_network_services(&target(ROOT, None, "epic"), Some(&io), None, Some(never())).await;
    assert_eq!(
        r,
        NetworkScan {
            services: vec![PeerPartyService::Steamworks, PeerPartyService::Eos],
            complete: true
        }
    );
    assert_eq!(SDK_SCAN_DEPTH, 6);
}

#[tokio::test]
async fn does_not_open_folders_below_the_depth_limit() {
    let io = fake_fs(ROOT, &["a/b/c/d/e/f/g/steam_api.dll"], &[]);
    let r = scan_network_services(&target(ROOT, None, "gog"), Some(&io), None, Some(never())).await;
    assert_eq!(r.services, []);
}

#[tokio::test]
async fn adds_demonware_from_the_program_and_xbox_from_the_store() {
    let io = fake_fs(ROOT, &["Game.exe"], &[]);
    let contains: ContainsFn = Arc::new(|_p: PathBuf, needle: String| {
        async move { Ok(needle == "demonware.net") }.boxed()
    });
    let r = scan_network_services(
        &target(ROOT, Some("D:\\G\\Game.exe"), "xbox"),
        Some(&io),
        None,
        Some(contains),
    )
    .await;
    assert_eq!(
        r.services,
        [PeerPartyService::Demonware, PeerPartyService::Xbox]
    );
}

// --- fileContains -----------------------------------------------------------------------------------------------

/// A scratch folder holding `game.exe` with `data`.
fn file(data: &[u8]) -> (TempDir, PathBuf) {
    let d = tempfile::Builder::new()
        .prefix("playout-pp-scan-")
        .tempdir()
        .expect("temp dir");
    let p = d.path().join("game.exe");
    std::fs::write(&p, data).unwrap();
    (d, p)
}

#[tokio::test]
async fn finds_ascii_and_utf_16_text_in_any_case_also_across_the_1_mib_piece_border() {
    let mib = 1024 * 1024;
    let mut across = vec![0u8; mib + 64];
    let text = b"DemonWare.NET";
    across[mib - 5..mib - 5 + text.len()].copy_from_slice(text);
    let (_keep, path) = file(&across);
    assert!(file_contains(&path, "demonware.net", None).await.unwrap());
    let mut wide = vec![0u8; mib + 64];
    let text: Vec<u8> = "prod.DEMONWARE.net"
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    wide[mib - 11..mib - 11 + text.len()].copy_from_slice(&text);
    let (_keep, path) = file(&wide);
    assert!(file_contains(&path, "demonware.net", None).await.unwrap());
    let (_keep, path) = file(b"demonware.ne");
    assert!(!file_contains(&path, "demonware.net", None).await.unwrap());
}

#[tokio::test]
async fn skips_files_above_the_size_limit() {
    let (_keep, path) = file(b"demonware.net");
    assert!(!file_contains(&path, "demonware.net", Some(5))
        .await
        .unwrap());
}
