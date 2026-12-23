use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::DateTime;
use futures::future::{BoxFuture, FutureExt};
use parking_lot::Mutex;
use sha1::{Digest, Sha1};
use tokio_util::sync::CancellationToken;

use super::rules::scope_for;
use super::scan::{HashIndex, ScanError};
use super::{
    create_emulation_sync, is_local_file_error, EmulationCommit, EmulationDelete,
    EmulationManifest, EmulationSync, EmulationSyncDeps, EmulationTransport, FreeBytesFn,
    LocalFileError, SyncRefused, SyncSummary, SyncWithHostOptions, MAX_CLIENT_UPLOADS,
};
use crate::emulation::emulation_move::utimes;
use crate::emulator_setup::junction::symlink_junction;
use crate::logger::Logger;
use crate::streaming::host_client::HostRequestError;

/// A temp folder, removed when the test ends, and a clock both PCs read (with an offset for the host), moved on by
/// hand.
struct Fixture {
    tmp: tempfile::TempDir,
    t: Arc<AtomicI64>,
}

impl Fixture {
    fn new() -> Self {
        let start = DateTime::parse_from_rfc3339("2026-11-12T12:00:00Z").expect("a date");
        Fixture {
            tmp: tempfile::Builder::new()
                .prefix("playout-emusync-")
                .tempdir()
                .expect("temp dir"),
            t: Arc::new(AtomicI64::new(start.timestamp_millis())),
        }
    }

    fn dir(&self) -> &Path {
        self.tmp.path()
    }

    fn pass_time(&self, ms: i64) {
        self.t.fetch_add(ms, Ordering::SeqCst);
    }

    fn engine(&self, name: &str, offset_ms: i64, free_bytes: Option<FreeBytesFn>) -> EmulationSync {
        let t = self.t.clone();
        create_emulation_sync(EmulationSyncDeps {
            state_dir: self.dir().join(name).join("state"),
            log: Logger::silent(),
            now: Some(Arc::new(move || t.load(Ordering::SeqCst) + offset_ms)),
            settle_ms: Some(30_000),
            free_bytes,
        })
    }

    fn pc_at(&self, name: &str, offset_ms: i64) -> Pc {
        let root = self.dir().join(name).join("Emulation");
        std::fs::create_dir_all(&root).expect("root");
        Pc {
            name: name.to_string(),
            root,
            sync: self.engine(name, offset_ms, None),
            roms_root: None,
            state: self.dir().join(name).join("state"),
            t: self.t.clone(),
        }
    }

    fn pc(&self, name: &str) -> Pc {
        self.pc_at(name, 0)
    }
}

#[derive(Clone)]
struct Pc {
    name: String,
    root: PathBuf,
    sync: EmulationSync,
    /// Its ROM folder (left out of the sync when inside its Emulation folder).
    roms_root: Option<PathBuf>,
    state: PathBuf,
    t: Arc<AtomicI64>,
}

fn at(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(root.to_path_buf(), |p, part| p.join(part))
}

/// Every file under `root`, relative with forward slashes, sorted; links are not followed.
fn walk(root: &Path) -> Vec<String> {
    fn into(dir: &Path, rel: &str, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                into(&entry.path(), &r, out);
            } else {
                out.push(r);
            }
        }
    }
    let mut out = Vec::new();
    into(root, "", &mut out);
    out.sort();
    out
}

fn staged(root: &Path) -> usize {
    walk(&root.join("uploads.playout-sync"))
        .iter()
        .filter(|n| n.ends_with(".part"))
        .count()
}

impl Pc {
    /// Write a file with a modified time `ago_ms` before the clock.
    async fn put_ago(&self, rel: &str, text: &str, ago_ms: i64) {
        let file = at(&self.root, rel);
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
        std::fs::write(&file, text).expect("write");
        let ms = self.t.load(Ordering::SeqCst) - ago_ms;
        let time = UNIX_EPOCH + Duration::from_millis(ms as u64);
        utimes(&file, time, time).await.expect("utimes");
    }

    /// Old enough to sync.
    async fn put(&self, rel: &str, text: &str) {
        self.put_ago(rel, text, 120_000).await;
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(at(&self.root, rel)).ok()
    }

    fn files(&self) -> Vec<String> {
        let mut files = walk(&self.root);
        files.retain(|f| f.rsplit('/').next() != Some(".playout-sync-id"));
        files
    }

    fn backups(&self) -> Vec<String> {
        let mut out: Vec<String> = walk(&self.state.join("backups"))
            .iter()
            .filter_map(|f| f.split_once('/').map(|(_, rest)| rest.to_string()))
            .collect();
        out.sort();
        out
    }
}

/// The host's engine behind the transport a client uses, its refusals turned into the host's answers.
#[derive(Clone)]
struct HostTransport {
    host: Pc,
    client_id: String,
}

fn answer<T>(result: anyhow::Result<T>) -> anyhow::Result<T> {
    result.map_err(|err| match err.downcast_ref::<SyncRefused>() {
        Some(e) => HostRequestError::new(e.status, &e.code, None).into(),
        None => err,
    })
}

impl HostTransport {
    fn scope(&self) -> super::rules::SyncScope {
        scope_for(&self.host.root, self.host.roms_root.as_deref())
    }
}

#[async_trait]
impl EmulationTransport for HostTransport {
    async fn manifest(&self, _: Option<&CancellationToken>) -> anyhow::Result<EmulationManifest> {
        answer(
            self.host
                .sync
                .host
                .manifest(&self.host.root, &self.scope())
                .await,
        )
    }

    async fn download(
        &self,
        path: &str,
        dest: &Path,
        _: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        let file = self
            .host
            .sync
            .host
            .file(&self.host.root, &self.scope(), path)
            .await
            .ok_or_else(|| HostRequestError::new(404, "not-found", None))?;
        tokio::fs::copy(file, dest).await?;
        Ok(())
    }

    async fn upload_chunk(
        &self,
        id: &str,
        offset: u64,
        total: u64,
        data: &[u8],
        _: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        let host = &self.host.sync.host;
        answer(
            host.upload_chunk(&self.client_id, &self.host.root, id, offset, total, data)
                .await,
        )
    }

    async fn commit(
        &self,
        commit: &EmulationCommit,
        _: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        let host = &self.host.sync.host;
        answer(
            host.commit(&self.client_id, &self.host.root, &self.scope(), commit)
                .await,
        )
    }

    async fn remove(
        &self,
        request: &EmulationDelete,
        _: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        let host = &self.host.sync.host;
        answer(
            host.remove(&self.client_id, &self.host.root, &self.scope(), request)
                .await,
        )
    }
}

type DownloadHook = Box<
    dyn Fn(HostTransport, String, PathBuf) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync,
>;
type CommitHook = Box<
    dyn Fn(HostTransport, EmulationCommit) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync,
>;
type RemoveHook = Box<
    dyn Fn(HostTransport, EmulationDelete) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync,
>;

/// A transport with some of its methods replaced (`{ ...t, download: ... }`).
struct Hooked {
    inner: HostTransport,
    download: Option<DownloadHook>,
    commit: Option<CommitHook>,
    remove: Option<RemoveHook>,
}

impl Hooked {
    fn new(inner: HostTransport) -> Self {
        Hooked {
            inner,
            download: None,
            commit: None,
            remove: None,
        }
    }
}

#[async_trait]
impl EmulationTransport for Hooked {
    async fn manifest(
        &self,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<EmulationManifest> {
        self.inner.manifest(signal).await
    }

    async fn download(
        &self,
        path: &str,
        dest: &Path,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        match &self.download {
            Some(hook) => hook(self.inner.clone(), path.to_string(), dest.to_path_buf()).await,
            None => self.inner.download(path, dest, signal).await,
        }
    }

    async fn upload_chunk(
        &self,
        id: &str,
        offset: u64,
        total: u64,
        data: &[u8],
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        self.inner
            .upload_chunk(id, offset, total, data, signal)
            .await
    }

    async fn commit(
        &self,
        commit: &EmulationCommit,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        match &self.commit {
            Some(hook) => hook(self.inner.clone(), commit.clone()).await,
            None => self.inner.commit(commit, signal).await,
        }
    }

    async fn remove(
        &self,
        request: &EmulationDelete,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        match &self.remove {
            Some(hook) => hook(self.inner.clone(), request.clone()).await,
            None => self.inner.remove(request, signal).await,
        }
    }
}

fn transport(host: &Pc, client: &Pc) -> HostTransport {
    HostTransport {
        host: host.clone(),
        client_id: client.name.clone(),
    }
}

async fn sync_over(
    client: &Pc,
    host: &Pc,
    transport: Arc<dyn EmulationTransport>,
) -> anyhow::Result<SyncSummary> {
    client
        .sync
        .sync_with_host(SyncWithHostOptions {
            host_id: host.name.clone(),
            transport,
            root: client.root.clone(),
            scope: scope_for(&client.root, None),
            signal: None,
            on_progress: None,
        })
        .await
}

async fn try_sync(client: &Pc, host: &Pc) -> anyhow::Result<SyncSummary> {
    sync_over(client, host, Arc::new(transport(host, client))).await
}

async fn sync(client: &Pc, host: &Pc) -> SyncSummary {
    try_sync(client, host).await.expect("the pass runs")
}

fn refused_with<T: std::fmt::Debug>(result: anyhow::Result<T>, status: u16, code: &str) {
    let err = result.expect_err("refused");
    let refused = err.downcast_ref::<SyncRefused>().expect("a SyncRefused");
    assert_eq!((refused.status, refused.code.as_str()), (status, code));
}

#[tokio::test]
async fn first_sync_merges_both_folders_both_ways_leaving_roms_and_texturepacks_alone() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("bios/scph1001.bin", "bios").await;
    host.put("saves/duckstation/saves/a.mcd", "host save").await;
    host.put("roms/psx/game.chd", "host rom").await;
    host.put("texturepacks/dolphin/t.png", "host tex").await;
    client.put("saves/pcsx2/saves/b.ps2", "client save").await;
    client.put("ROMS/ps2/other.iso", "client rom").await;
    client.put("TexturePacks/x.png", "client tex").await;

    let r = sync(&client, &host).await;
    assert_eq!(
        (r.downloaded, r.uploaded, r.deleted, r.conflicts),
        (2, 1, 0, 0)
    );
    assert_eq!(
        client.files(),
        [
            "ROMS/ps2/other.iso",
            "TexturePacks/x.png",
            "bios/scph1001.bin",
            "saves/duckstation/saves/a.mcd",
            "saves/pcsx2/saves/b.ps2"
        ]
    );
    assert_eq!(
        host.files(),
        [
            "bios/scph1001.bin",
            "roms/psx/game.chd",
            "saves/duckstation/saves/a.mcd",
            "saves/pcsx2/saves/b.ps2",
            "texturepacks/dolphin/t.png"
        ]
    );
    // A second pass finds nothing to do.
    let r = sync(&client, &host).await;
    assert_eq!((r.downloaded, r.uploaded, r.deleted), (0, 0, 0));
}

#[tokio::test]
async fn carries_edits_and_deletions_both_ways_keeping_deleted_files_in_the_backups() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/one.srm", "v1").await;
    host.put("saves/two.srm", "v1").await;
    host.put("saves/three.srm", "v1").await;
    sync(&client, &host).await;

    fx.pass_time(600_000);
    client.put("saves/one.srm", "v2 from client").await;
    std::fs::remove_file(at(&client.root, "saves/two.srm")).unwrap();
    std::fs::remove_file(at(&host.root, "saves/three.srm")).unwrap();
    let r = sync(&client, &host).await;
    assert_eq!((r.uploaded, r.deleted, r.conflicts), (1, 2, 0));
    assert_eq!(
        host.read("saves/one.srm").as_deref(),
        Some("v2 from client")
    );
    assert_eq!(host.read("saves/two.srm"), None);
    assert_eq!(client.read("saves/three.srm"), None);
    assert_eq!(host.backups(), ["saves/two.srm"]);
    assert_eq!(client.backups(), ["saves/three.srm"]);
}

#[tokio::test]
async fn a_conflict_keeps_the_newer_copy_and_backs_up_the_other_on_its_own_pc() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/s.srm", "v1").await;
    sync(&client, &host).await;

    fx.pass_time(600_000);
    host.put_ago("saves/s.srm", "host edit", 200_000).await;
    client
        .put_ago("saves/s.srm", "client edit, newer", 100_000)
        .await;
    let r = sync(&client, &host).await;
    assert_eq!((r.uploaded, r.conflicts), (1, 1));
    assert_eq!(
        host.read("saves/s.srm").as_deref(),
        Some("client edit, newer")
    );
    assert_eq!(host.backups(), ["saves/s.srm"]);

    fx.pass_time(600_000);
    host.put_ago("saves/s.srm", "host edit, newer", 100_000)
        .await;
    client.put_ago("saves/s.srm", "client edit", 200_000).await;
    let r = sync(&client, &host).await;
    assert_eq!((r.downloaded, r.conflicts), (1, 1));
    assert_eq!(
        client.read("saves/s.srm").as_deref(),
        Some("host edit, newer")
    );
    assert_eq!(client.backups(), ["saves/s.srm"]);
}

#[tokio::test]
async fn reads_the_hosts_times_on_its_own_clock_the_pcs_clocks_differ() {
    let fx = Fixture::new();
    // The host's clock is an hour ahead: its file written 200 s ago looks an hour newer than it is.
    let (host, client) = (fx.pc_at("host", 3_600_000), fx.pc("client"));
    host.put_ago("saves/s.srm", "host, older", 200_000 - 3_600_000)
        .await;
    client
        .put_ago("saves/s.srm", "client, newer", 100_000)
        .await;
    let r = sync(&client, &host).await;
    assert_eq!((r.uploaded, r.conflicts), (1, 1));
    assert_eq!(host.read("saves/s.srm").as_deref(), Some("client, newer"));
}

#[tokio::test]
async fn a_change_on_one_pc_reaches_another_client_through_the_host() {
    let fx = Fixture::new();
    let (host, a, b) = (fx.pc("host"), fx.pc("a"), fx.pc("b"));
    a.put("saves/from-a.srm", "a").await;
    sync(&a, &host).await;
    sync(&b, &host).await;
    assert_eq!(b.read("saves/from-a.srm").as_deref(), Some("a"));

    fx.pass_time(600_000);
    std::fs::remove_file(at(&b.root, "saves/from-a.srm")).unwrap();
    sync(&b, &host).await;
    sync(&a, &host).await;
    assert_eq!(a.read("saves/from-a.srm"), None);
}

#[tokio::test]
async fn an_emptied_folder_moved_drive_not_plugged_in_merges_instead_of_deleting_everything() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/a.srm", "a").await;
    host.put("bios/b.bin", "b").await;
    sync(&client, &host).await;

    std::fs::remove_dir_all(&client.root).unwrap();
    std::fs::create_dir(&client.root).unwrap();
    let r = sync(&client, &host).await;
    assert_eq!((r.downloaded, r.deleted), (2, 0));
    assert_eq!(host.files(), ["bios/b.bin", "saves/a.srm"]);
}

#[tokio::test]
async fn a_missing_folder_stops_the_pass() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/a.srm", "a").await;
    std::fs::remove_dir_all(&client.root).unwrap();
    let err = try_sync(&client, &host).await.expect_err("no folder");
    assert!(err.downcast_ref::<ScanError>().is_some());
    assert!(err.to_string().contains("missing"), "{err}");
    assert_eq!(host.files(), ["saves/a.srm"]);
}

#[tokio::test]
async fn leaves_files_written_moments_ago_for_a_later_pass() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    client.put_ago("saves/now.srm", "being saved", 5_000).await;
    host.put_ago("saves/now2.srm", "being saved", 5_000).await;
    let r = sync(&client, &host).await;
    assert_eq!((r.downloaded, r.uploaded), (0, 0));
    fx.pass_time(60_000);
    let r = sync(&client, &host).await;
    assert_eq!((r.downloaded, r.uploaded), (1, 1));
}

#[tokio::test]
async fn the_host_refuses_a_change_when_its_copy_changed_meanwhile_the_next_pass_decides_again() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/s.srm", "v1").await;
    sync(&client, &host).await;
    fx.pass_time(600_000);
    client.put("saves/s.srm", "client v2").await;
    // Between the host's list and the client's upload, the host's copy changes.
    let mut sneaky = Hooked::new(transport(&host, &client));
    sneaky.commit = Some(Box::new(|t, c| {
        async move {
            t.host
                .put_ago("saves/s.srm", "host v2 meanwhile", 1_000)
                .await;
            t.commit(&c, None).await
        }
        .boxed()
    }));
    let r = sync_over(&client, &host, Arc::new(sneaky)).await.unwrap();
    assert_eq!((r.uploaded, r.skipped), (0, 1));
    assert_eq!(
        host.read("saves/s.srm").as_deref(),
        Some("host v2 meanwhile")
    );
    assert_eq!(client.read("saves/s.srm").as_deref(), Some("client v2"));
}

#[tokio::test]
async fn uploads_a_file_larger_than_one_piece() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    let big = "x".repeat(5 * 512 * 1024);
    client.put("storage/big.bin", &big).await;
    assert_eq!(sync(&client, &host).await.uploaded, 1);
    assert!(host.read("storage/big.bin").as_deref() == Some(&big));
}

#[tokio::test]
async fn never_follows_or_copies_junctions() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    client.put("saves/rpcs3/saves/game/SAVE.DAT", "save").await;
    std::fs::create_dir_all(at(&client.root, "storage/rpcs3/home")).unwrap();
    symlink_junction(
        &at(&client.root, "saves/rpcs3/saves"),
        &at(&client.root, "storage/rpcs3/home/savedata"),
    )
    .await
    .unwrap();
    sync(&client, &host).await;
    assert_eq!(host.files(), ["saves/rpcs3/saves/game/SAVE.DAT"]);
}

#[tokio::test]
async fn a_host_whose_folder_moved_is_merged_again_from_scratch() {
    let fx = Fixture::new();
    let (mut host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/a.srm", "a").await;
    sync(&client, &host).await;
    // The host now uses another (empty) folder: the client's files go there, nothing here is deleted.
    host.root = fx.dir().join("host").join("Elsewhere");
    std::fs::create_dir(&host.root).unwrap();
    let r = sync(&client, &host).await;
    assert_eq!((r.uploaded, r.deleted), (1, 0));
    assert_eq!(client.read("saves/a.srm").as_deref(), Some("a"));
}

#[tokio::test]
async fn a_junction_made_after_a_sync_holds_that_folder_nothing_under_it_reads_as_deleted() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/game/a.srm", "a").await;
    host.put("saves/game/b.srm", "b").await;
    sync(&client, &host).await;
    // The client's saves\game becomes a junction to a folder elsewhere (the files are still there, another way).
    let elsewhere = fx.dir().join("elsewhere");
    let game = at(&client.root, "saves/game");
    std::fs::rename(&game, &elsewhere).unwrap();
    symlink_junction(&elsewhere, &game).await.unwrap();
    fx.pass_time(600_000);
    let r = sync(&client, &host).await;
    assert_eq!((r.deleted, r.downloaded), (0, 0));
    assert_eq!(host.files(), ["saves/game/a.srm", "saves/game/b.srm"]);
}

#[tokio::test]
async fn never_writes_through_a_junction_on_the_way_to_a_file() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    let elsewhere = fx.dir().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir_all(client.root.join("saves")).unwrap();
    symlink_junction(&elsewhere, &at(&client.root, "saves/linked"))
        .await
        .unwrap();
    host.put("saves/linked/x.srm", "x").await;
    sync(&client, &host).await;
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    // And the host serves nothing through one either.
    std::fs::create_dir_all(host.root.join("storage")).unwrap();
    symlink_junction(&host.root.join("saves"), &at(&host.root, "storage/via"))
        .await
        .unwrap();
    let scope = scope_for(&host.root, None);
    let served = host
        .sync
        .host
        .file(&host.root, &scope, "storage/via/linked/x.srm")
        .await;
    assert_eq!(served, None);
}

#[tokio::test]
async fn a_folder_only_the_host_leaves_out_its_rom_folder_is_not_deleted_on_the_client() {
    let fx = Fixture::new();
    let (mut host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("games/psx/a.chd", "game").await;
    host.put("saves/s.srm", "s").await;
    sync(&client, &host).await;
    assert_eq!(client.read("games/psx/a.chd").as_deref(), Some("game"));
    // The host's ROM folder is now Emulation\games: its list leaves it out.
    host.roms_root = Some(host.root.join("games"));
    fx.pass_time(600_000);
    let r = sync(&client, &host).await;
    assert_eq!((r.deleted, r.uploaded), (0, 0));
    assert_eq!(client.read("games/psx/a.chd").as_deref(), Some("game"));
}

#[tokio::test]
async fn a_file_the_host_cannot_replace_is_skipped_the_others_still_sync() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("bios/locked.bin", "v1").await;
    sync(&client, &host).await;
    fx.pass_time(600_000);
    client.put("bios/locked.bin", "v2").await;
    client.put("saves/z.srm", "z").await;
    // A folder where the host's file was: the host refuses that one file.
    std::fs::remove_file(at(&host.root, "bios/locked.bin")).unwrap();
    std::fs::create_dir(at(&host.root, "bios/locked.bin")).unwrap();
    assert_eq!(sync(&client, &host).await.uploaded, 1);
    assert_eq!(host.read("saves/z.srm").as_deref(), Some("z"));
}

#[tokio::test]
async fn stages_uploads_inside_the_host_folder_same_drive_and_leaves_nothing_there_afterwards() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    client.put("saves/s.srm", "s").await;
    sync(&client, &host).await;
    assert_eq!(host.read("saves/s.srm").as_deref(), Some("s"));
    assert_eq!(staged(&host.root), 0);
    // The staging folder is never synced.
    let mut listed = host.files();
    listed.retain(|f| !f.starts_with("uploads.playout-sync"));
    assert_eq!(listed, ["saves/s.srm"]);
    assert_eq!(client.files(), ["saves/s.srm"]);
}

#[tokio::test]
async fn a_file_dated_in_the_future_still_syncs_it_is_not_being_written() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    client
        .put_ago("saves/future.srm", "f", -10 * 86_400_000)
        .await;
    assert_eq!(sync(&client, &host).await.uploaded, 1);
}

#[tokio::test]
async fn one_file_whose_transfer_fails_is_retried_next_pass_the_others_still_sync() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put("saves/a.srm", "a").await;
    host.put("saves/b.srm", "b").await;
    let mut flaky = Hooked::new(transport(&host, &client));
    flaky.download = Some(Box::new(|t, path, dest| {
        async move {
            if path == "saves/a.srm" {
                return Err(anyhow!("socket hang up"));
            }
            t.download(&path, &dest, None).await
        }
        .boxed()
    }));
    let r = sync_over(&client, &host, Arc::new(flaky)).await.unwrap();
    assert_eq!((r.downloaded, r.failed), (1, 1));
    assert_eq!(client.read("saves/b.srm").as_deref(), Some("b"));
    assert_eq!(sync(&client, &host).await.downloaded, 1);
    assert_eq!(client.read("saves/a.srm").as_deref(), Some("a"));
}

#[tokio::test]
async fn a_host_that_keeps_failing_ends_the_pass() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    for n in ["a", "b", "c", "d"] {
        host.put(&format!("saves/{n}.srm"), n).await;
    }
    let mut gone = Hooked::new(transport(&host, &client));
    gone.download = Some(Box::new(|_, _, _| {
        async { Err(anyhow!("connect ECONNREFUSED")) }.boxed()
    }));
    let err = sync_over(&client, &host, Arc::new(gone))
        .await
        .expect_err("the pass ends");
    assert!(err.to_string().contains("ECONNREFUSED"), "{err}");
}

#[tokio::test]
async fn a_conflict_whose_replace_keeps_failing_backs_its_copy_up_once() {
    let fx = Fixture::new();
    let (host, client) = (fx.pc("host"), fx.pc("client"));
    host.put_ago("saves/s.srm", "host, newer", 100_000).await;
    client
        .put_ago("saves/s.srm", "client, older", 200_000)
        .await;
    let fail = Arc::new(AtomicBool::new(true));
    let mut stuck = Hooked::new(transport(&host, &client));
    let failing = fail.clone();
    stuck.download = Some(Box::new(move |t, path, dest| {
        let failing = failing.clone();
        async move {
            t.download(&path, &dest, None).await?;
            // The client's copy is held open elsewhere: the rename onto it fails (a folder takes the temp file's
            // place).
            if failing.load(Ordering::SeqCst) {
                std::fs::remove_file(&dest)?;
                std::fs::create_dir(&dest)?;
                std::fs::write(dest.join("x"), "x")?;
            }
            Ok(())
        }
        .boxed()
    }));
    let stuck: Arc<dyn EmulationTransport> = Arc::new(stuck);
    let _ = sync_over(&client, &host, stuck.clone()).await;
    let _ = sync_over(&client, &host, stuck.clone()).await;
    fail.store(false, Ordering::SeqCst);
    sync_over(&client, &host, stuck).await.unwrap();
    assert_eq!(client.read("saves/s.srm").as_deref(), Some("host, newer"));
    assert_eq!(client.backups(), ["saves/s.srm"]);
}

#[tokio::test]
async fn a_host_delete_holds_the_file_here_nothing_on_this_pc_puts_it_back_meanwhile() {
    let fx = Fixture::new();
    let (host, middle) = (fx.pc("host"), fx.pc("middle"));
    middle.put("saves/a.srm", "old").await;
    sync(&middle, &host).await;
    std::fs::remove_file(at(&middle.root, "saves/a.srm")).unwrap();
    // While the host deletes its copy, another client commits the same file to this PC (it is a host too).
    let came_back_meanwhile: Arc<Mutex<Option<bool>>> = Arc::default();
    let commit: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::default();
    let mut racing = Hooked::new(transport(&host, &middle));
    racing.remove = Some({
        let (came_back, commit, middle) =
            (came_back_meanwhile.clone(), commit.clone(), middle.clone());
        Box::new(move |inner, request| {
            let (came_back, commit, middle) = (came_back.clone(), commit.clone(), middle.clone());
            async move {
                let mut landing = tokio::spawn(async move {
                    let engine = &middle.sync.host;
                    let data = b"new";
                    engine
                        .upload_chunk("third", &middle.root, "upload-0001", 0, 3, data)
                        .await
                        .expect("the upload");
                    let commit = EmulationCommit {
                        id: "upload-0001".into(),
                        path: "saves/a.srm".into(),
                        size: 3,
                        hash: hex::encode(Sha1::digest(data)),
                        mtime_ms: (middle.t.load(Ordering::SeqCst) - 60_000) as f64,
                        expect: None,
                        backup: None,
                    };
                    engine
                        .commit(
                            "third",
                            &middle.root,
                            &scope_for(&middle.root, None),
                            &commit,
                        )
                        .await
                        .expect("the commit");
                });
                let landed = tokio::time::timeout(Duration::from_millis(300), &mut landing).await;
                *came_back.lock() = Some(landed.is_ok());
                if landed.is_err() {
                    *commit.lock() = Some(landing);
                }
                inner.remove(&request, None).await
            }
            .boxed()
        })
    });
    let result = sync_over(&middle, &host, Arc::new(racing)).await.unwrap();
    assert_eq!(*came_back_meanwhile.lock(), Some(false));
    assert_eq!(result.deleted, 1);
    // The other client's file lands once the delete is through, and reaches the host at the next pass.
    let landing = commit.lock().take().expect("the commit still runs");
    landing.await.expect("the commit lands");
    assert_eq!(middle.read("saves/a.srm").as_deref(), Some("new"));
    fx.pass_time(120_000);
    assert_eq!(sync(&middle, &host).await.uploaded, 1);
    assert_eq!(host.read("saves/a.srm").as_deref(), Some("new"));
}

#[tokio::test]
async fn keeps_only_a_few_unfinished_uploads_per_client_starting_another_removes_the_oldest() {
    let fx = Fixture::new();
    let host = fx.pc("host");
    let engine = &host.sync.host;
    let data = b"half";
    let ids: Vec<String> = (0..MAX_CLIENT_UPLOADS + 3)
        .map(|i| format!("upload-000{i}"))
        .collect();
    for id in &ids {
        engine
            .upload_chunk("client", &host.root, id, 0, 8, data)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(staged(&host.root), MAX_CLIENT_UPLOADS);
    // The newest goes on; the oldest is gone. Another client's uploads are counted apart.
    engine
        .upload_chunk("client", &host.root, &ids[ids.len() - 1], 4, 8, data)
        .await
        .unwrap();
    refused_with(
        engine
            .upload_chunk("client", &host.root, &ids[0], 4, 8, data)
            .await,
        409,
        "bad-offset",
    );
    engine
        .upload_chunk("other", &host.root, "upload-0000", 0, 8, data)
        .await
        .unwrap();
    assert_eq!(staged(&host.root), MAX_CLIENT_UPLOADS + 1);
}

const PLENTY: u64 = 1024 * 1024 * 1024 * 1024;

#[tokio::test]
async fn asks_for_room_again_as_an_upload_goes_on_and_drops_what_was_staged_when_the_drive_filled()
{
    let fx = Fixture::new();
    let root = fx.dir().join("host").join("Emulation");
    std::fs::create_dir_all(&root).unwrap();
    let free = Arc::new(AtomicU64::new(PLENTY));
    let asked = Arc::new(AtomicU64::new(0));
    let engine = fx.engine("host", 0, {
        let (free, asked) = (free.clone(), asked.clone());
        Some(Arc::new(move |_: &Path| {
            asked.fetch_add(1, Ordering::SeqCst);
            let free = free.load(Ordering::SeqCst);
            async move { Some(free) }.boxed()
        }))
    });
    let data = [1u8; 1024];
    let send = |offset: u64| {
        engine
            .host
            .upload_chunk("client", &root, "upload-0001", offset, 4096, &data)
    };
    send(0).await.unwrap();
    send(1024).await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    // Something else filled the drive meanwhile.
    free.store(1024, Ordering::SeqCst);
    refused_with(send(2048).await, 507, "no-space");
    assert_eq!(staged(&root), 0);
}

#[tokio::test]
async fn makes_room_for_a_new_upload_from_what_the_same_client_left_unfinished_oldest_first() {
    let fx = Fixture::new();
    let root = fx.dir().join("host").join("Emulation");
    std::fs::create_dir_all(&root).unwrap();
    // A drive that only has room while no more than `room` unfinished uploads are on it.
    let room = Arc::new(AtomicI64::new(i64::MAX));
    let engine = fx.engine("host", 0, {
        let (room, root) = (room.clone(), root.clone());
        Some(Arc::new(move |_: &Path| {
            let full = staged(&root) as i64 > room.load(Ordering::SeqCst);
            async move { Some(if full { 0 } else { PLENTY }) }.boxed()
        }))
    });
    let data = b"half";
    let send = |client: &'static str, id: String, offset: u64| {
        let (engine, root) = (engine.clone(), root.clone());
        async move {
            engine
                .host
                .upload_chunk(client, &root, &id, offset, 8, data)
                .await
        }
    };
    let id = |i: usize| format!("upload-{i:04}");
    let last = MAX_CLIENT_UPLOADS;
    for i in 0..=last {
        send("client", id(i), 0).await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    send("other", id(0), 0).await.unwrap();
    assert_eq!(staged(&root), MAX_CLIENT_UPLOADS + 1);
    room.store(2, Ordering::SeqCst);
    // Its own abandoned uploads go (the other client's stays): the newest of them survives, and the new one starts.
    send("client", id(9), 0).await.unwrap();
    assert_eq!(staged(&root), 3);
    room.store(i64::MAX, Ordering::SeqCst);
    send("client", id(9), 4).await.unwrap();
    send("client", id(last), 4).await.unwrap();
    refused_with(send("client", id(last - 1), 4).await, 409, "bad-offset");
    // Nothing of its own left to give up: refused, and the other client's upload is not touched.
    room.store(-1, Ordering::SeqCst);
    refused_with(send("client", id(10), 0).await, 507, "no-space");
    assert_eq!(staged(&root), 1);
    room.store(i64::MAX, Ordering::SeqCst);
    send("other", id(0), 4).await.unwrap();
}

/// Not in the TypeScript, where a file error's `path` tells: which errors count one file as failed, and which count
/// towards giving the pass up.
#[test]
fn tells_a_file_error_of_this_pc_from_a_failed_transfer() {
    use std::io::{Error, ErrorKind};
    // Any reason, when it was the sync's own call on a file (a full disk while a copy is backed up).
    assert!(is_local_file_error(
        &LocalFileError(Error::other("the disk is full")).into()
    ));
    assert!(is_local_file_error(
        &Error::from(ErrorKind::PermissionDenied).into()
    ));
    assert!(!is_local_file_error(
        &Error::from(ErrorKind::ConnectionReset).into()
    ));
    assert!(!is_local_file_error(&anyhow!("socket hang up")));
    // WSAEACCES: a connection the firewall refuses.
    #[cfg(windows)]
    assert!(!is_local_file_error(
        &Error::from_raw_os_error(10_013).into()
    ));
}

/// Not in the TypeScript, where JSON.parse reads every number back exactly: a time that came back a hair different
/// would have the file hashed again after every start.
#[tokio::test]
async fn remembered_hashes_are_found_again_after_a_restart_at_full_time_precision() {
    let fx = Fixture::new();
    let file = fx.dir().join("index.json");
    // Times in steps of 100 ns, as NTFS keeps them.
    let times: Vec<f64> = (0..2_000u32)
        .map(|i| 1_763_380_800.0 * 1000.0 + f64::from(i * 499_979 % 10_000_000 * 100) / 1_000_000.0)
        .collect();
    let index = HashIndex::new(&file, None);
    index.use_("C:\\Emu").await;
    for (i, time) in times.iter().enumerate() {
        index.set(&format!("saves/{i}"), 1, *time, "hash");
    }
    index.save().await.unwrap();

    let again = HashIndex::new(&file, None);
    again.use_("c:\\emu").await;
    for (i, time) in times.iter().enumerate() {
        let hash = again.get(&format!("saves/{i}"), 1, *time);
        assert_eq!(hash.as_deref(), Some("hash"), "{time}");
    }
}
