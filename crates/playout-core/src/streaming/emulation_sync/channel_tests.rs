//! The Emulation folder sync over PlayOut's real host service: HTTPS, the pinned client, uploads in pieces.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::anyhow;
use async_trait::async_trait;
use serde_json::Value;

use super::rules::{absolute_path, scope_for, SyncScope};
use super::{
    create_emulation_sync, EmulationCommit, EmulationDelete, EmulationManifest, EmulationSync,
    EmulationSyncDeps, SyncRefused, SyncWithHostOptions,
};
use crate::emulation::emulation_move::utimes;
use crate::logger::Logger;
use crate::streaming::host_client::{
    create_host_client, ConnectOptions, HostClient, HostClientDeps, HostRequestError,
};
use crate::streaming::host_server::{
    create_host_server, ClientRecord, EmulationUpload, HostHandlers, HostInfo, HostServerDeps,
    MediaKindParam, MediaResult, MoonlightPairAnswer, OptionalHandler, PairRequest, PairResult,
    PrepareResult, RequestContext, RomFileList, RomFilesOptions, ScanStatus, StreamStatus,
};
use crate::streaming::pairing::{hash_token, new_token};
use crate::streaming::tls::ensure_host_certificate;

async fn put(root: &Path, rel: &str, data: &[u8]) {
    let file = absolute_path(root, rel);
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
    std::fs::write(&file, data).expect("write");
    let t = SystemTime::now() - Duration::from_millis(120_000);
    utimes(&file, t, t).await.expect("utimes");
}

struct Handlers {
    sync: EmulationSync,
    root: PathBuf,
    scope: SyncScope,
    fingerprint: String,
    busy: Arc<AtomicBool>,
}

impl Handlers {
    fn guard(&self) -> anyhow::Result<()> {
        if self.busy.load(Ordering::SeqCst) {
            return Err(SyncRefused::new(409, "busy", None).into());
        }
        Ok(())
    }
}

fn not_used<T>() -> anyhow::Result<T> {
    Err(anyhow!("not used"))
}

#[async_trait]
impl HostHandlers for Handlers {
    fn has(&self, _handler: OptionalHandler) -> bool {
        false
    }

    fn info(&self) -> HostInfo {
        HostInfo {
            id: "host-1".into(),
            name: "Host".into(),
            version: "1".into(),
            fingerprint: self.fingerprint.clone(),
            external_ip: None,
        }
    }

    async fn pair(&self, _: PairRequest) -> anyhow::Result<PairResult> {
        not_used()
    }

    async fn library(&self, _: &RequestContext) -> anyhow::Result<Vec<Value>> {
        Ok(Vec::new())
    }

    async fn scan(&self, _: &RequestContext) -> anyhow::Result<()> {
        Ok(())
    }

    async fn scan_status(&self, _: &RequestContext) -> anyhow::Result<ScanStatus> {
        Ok(ScanStatus { running: false })
    }

    async fn media(
        &self,
        _: &RequestContext,
        _: &str,
        _: MediaKindParam,
    ) -> anyhow::Result<Option<MediaResult>> {
        Ok(None)
    }

    async fn rom_files(
        &self,
        _: &RequestContext,
        _: &str,
        _: RomFilesOptions,
    ) -> anyhow::Result<Option<RomFileList>> {
        Ok(None)
    }

    async fn rom_file(
        &self,
        _: &RequestContext,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        Ok(None)
    }

    async fn prepare_stream(&self, _: &RequestContext, _: &str) -> anyhow::Result<PrepareResult> {
        not_used()
    }

    async fn stop_stream(&self, _: &RequestContext) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream_status(&self, _: &RequestContext) -> anyhow::Result<StreamStatus> {
        Ok(StreamStatus::default())
    }

    fn logins(&self, _: &RequestContext) -> anyhow::Result<Option<Value>> {
        Ok(None)
    }

    async fn moonlight_pair(
        &self,
        _: &RequestContext,
        _: Option<&str>,
    ) -> anyhow::Result<MoonlightPairAnswer> {
        not_used()
    }

    async fn unpair(&self, _: &RequestContext) -> anyhow::Result<()> {
        Ok(())
    }

    async fn emulation_manifest(&self, _: &RequestContext) -> anyhow::Result<EmulationManifest> {
        self.guard()?;
        self.sync.host.manifest(&self.root, &self.scope).await
    }

    async fn emulation_file(
        &self,
        _: &RequestContext,
        path: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        self.guard()?;
        Ok(self.sync.host.file(&self.root, &self.scope, path).await)
    }

    async fn emulation_upload(
        &self,
        ctx: &RequestContext,
        u: EmulationUpload,
    ) -> anyhow::Result<()> {
        self.guard()?;
        self.sync
            .host
            .upload_chunk(
                &ctx.client.id,
                &self.root,
                &u.id,
                u.offset,
                u.total,
                &u.data,
            )
            .await
    }

    async fn emulation_commit(
        &self,
        ctx: &RequestContext,
        c: EmulationCommit,
    ) -> anyhow::Result<()> {
        self.guard()?;
        self.sync
            .host
            .commit(&ctx.client.id, &self.root, &self.scope, &c)
            .await
    }

    async fn emulation_delete(
        &self,
        ctx: &RequestContext,
        r: EmulationDelete,
    ) -> anyhow::Result<()> {
        self.guard()?;
        self.sync
            .host
            .remove(&ctx.client.id, &self.root, &self.scope, &r)
            .await
    }
}

fn engine(state_dir: PathBuf) -> EmulationSync {
    create_emulation_sync(EmulationSyncDeps {
        state_dir,
        log: Logger::silent(),
        now: None,
        settle_ms: None,
        free_bytes: None,
    })
}

/// The host's refusal behind an error.
fn refusal<T: std::fmt::Debug>(result: anyhow::Result<T>) -> (u16, String) {
    let err = result.expect_err("refused");
    let refused = err
        .downcast_ref::<HostRequestError>()
        .unwrap_or_else(|| panic!("not a HostRequestError: {err:#}"));
    (refused.status, refused.code.clone())
}

#[tokio::test]
async fn syncs_both_ways_through_the_real_server_and_client_and_passes_on_the_hosts_refusals() {
    let tmp = tempfile::Builder::new()
        .prefix("playout-emusync-tls-")
        .tempdir()
        .unwrap();
    let dir = tmp.path();
    let host_root = dir.join("host").join("Emulation");
    let client_root = dir.join("client").join("Emulation");
    std::fs::create_dir_all(&host_root).unwrap();
    std::fs::create_dir_all(&client_root).unwrap();
    let client_sync = engine(dir.join("client").join("state"));
    let busy = Arc::new(AtomicBool::new(false));
    let cert = ensure_host_certificate(dir.join("cert")).await.unwrap();
    let token = new_token();
    let token_hash = hash_token(&token);
    let server = create_host_server(HostServerDeps {
        tls: (&cert).into(),
        port: 0,
        host: Some("127.0.0.1".into()),
        log: Logger::silent(),
        auth: Arc::new(move |t: &str| {
            (hash_token(t) == token_hash).then(|| ClientRecord {
                id: "client-1".into(),
                name: "Client".into(),
            })
        }),
        handlers: Arc::new(Handlers {
            sync: engine(dir.join("host").join("state")),
            scope: scope_for(&host_root, None),
            root: host_root.clone(),
            fingerprint: cert.fingerprint.clone(),
            busy: busy.clone(),
        }),
        now: None,
    });
    server.listen().await.unwrap();
    let conn = create_host_client(HostClientDeps {
        timeout_ms: Some(10_000),
    })
    .connect(ConnectOptions {
        address: "127.0.0.1".into(),
        port: server.port(),
        fingerprint: cert.fingerprint.clone(),
        token,
    });
    let emulation = conn.emulation();

    let big = vec![7u8; 3 * 1024 * 1024 + 17];
    put(&host_root, "bios/scph1001.bin", b"bios").await;
    put(&host_root, "roms/psx/game.chd", b"rom").await;
    put(&client_root, "saves/big.state", &big).await;
    put(&client_root, "texturepacks/x.png", b"tex").await;

    let run = || {
        client_sync.sync_with_host(SyncWithHostOptions {
            host_id: "host-1".into(),
            transport: emulation.clone(),
            root: client_root.clone(),
            scope: scope_for(&client_root, None),
            signal: None,
            on_progress: None,
        })
    };
    let r = run().await.unwrap();
    assert_eq!((r.downloaded, r.uploaded, r.failed), (1, 1, 0));
    assert_eq!(
        std::fs::read(client_root.join("bios").join("scph1001.bin")).unwrap(),
        b"bios"
    );
    assert!(std::fs::read(host_root.join("saves").join("big.state")).unwrap() == big);
    assert!(!host_root.join("texturepacks").exists());
    assert!(!client_root.join("roms").exists());

    // A path outside the folder or into roms is not served.
    let x = dir.join("x");
    for path in ["../cert/key.pem", "roms/psx/game.chd"] {
        assert_eq!(refusal(emulation.download(path, &x, None).await).0, 404);
    }

    // A game running on the host: the client is told, and nothing moves.
    busy.store(true, Ordering::SeqCst);
    assert_eq!(refusal(run().await), (409, "busy".to_string()));
    server.close().await;
}
