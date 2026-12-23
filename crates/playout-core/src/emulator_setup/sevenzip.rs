use std::borrow::Borrow;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::download::{download_file, AbortError, HttpDeps, HttpError};
use super::types::ResolvedDownload;
use crate::util::fs::path_exists;

/// 7-Zip's standalone console extractor (7zr.exe: 7z archives only, LGPL), pinned by version, size and SHA-256 and
/// downloaded once on demand: most emulators ship as .7z.
pub static SEVEN_ZIP: LazyLock<ResolvedDownload> = LazyLock::new(|| ResolvedDownload {
    version: "26.06".to_string(),
    url: "https://github.com/ip7z/7zip/releases/download/26.06/7zr.exe".to_string(),
    file_name: "7zr.exe".to_string(),
    size: Some(600064),
    sha256: Some("e80db2dad715a6c5adabe292d31ed54e11f4e9b99ca349827b50573b175891bc".to_string()),
});

async fn sha256_of(file: &Path) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    let mut input = tokio::fs::File::open(file).await?;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hex::encode(hash.finalize()))
}

/// The failure of a shared download, handed to every caller waiting for it.
#[derive(Clone)]
struct SharedError(Arc<anyhow::Error>);

impl SharedError {
    /// The error for one caller: the same text, and still an [`AbortError`] / [`HttpError`] when it was one.
    fn into_anyhow(self) -> anyhow::Error {
        let message = self.0.to_string();
        if self.0.downcast_ref::<AbortError>().is_some() {
            let err = anyhow::Error::new(AbortError);
            return if err.to_string() == message {
                err
            } else {
                err.context(message)
            };
        }
        if let Some(http) = self.0.downcast_ref::<HttpError>() {
            return http.clone().into();
        }
        anyhow::anyhow!(message)
    }
}

type Job = Shared<BoxFuture<'static, Result<PathBuf, SharedError>>>;

static IN_FLIGHT: LazyLock<Mutex<HashMap<String, Job>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `.finally(() => inFlight.delete(key))`.
struct Forget(String);

impl Drop for Forget {
    fn drop(&mut self) {
        let removed = IN_FLIGHT.lock().remove(&self.0);
        drop(removed);
    }
}

/// `downloadFile(d, dir, deps)` (the seam the tests replace).
pub(crate) type DownloadFn = Arc<
    dyn Fn(ResolvedDownload, PathBuf, HttpDeps) -> BoxFuture<'static, anyhow::Result<PathBuf>>
        + Send
        + Sync,
>;

fn real_download() -> DownloadFn {
    Arc::new(|d: ResolvedDownload, dir: PathBuf, deps: HttpDeps| {
        async move { download_file(&d, &dir, &deps, None).await }.boxed()
    })
}

/// [`ensure_seven_zip`] for a given pinned file and downloader. The job is registered before this returns, so
/// concurrent calls share it, and it runs to its end whether or not the callers keep waiting.
pub(crate) fn ensure_seven_zip_with(
    work_dir: &Path,
    deps: HttpDeps,
    pinned: ResolvedDownload,
    download: DownloadFn,
) -> impl Future<Output = anyhow::Result<PathBuf>> + Send + 'static {
    let exe = work_dir.join(&pinned.file_name);
    let key = exe.to_string_lossy().to_lowercase();
    let work_dir = work_dir.to_path_buf();
    let job = {
        let mut in_flight = IN_FLIGHT.lock();
        match in_flight.get(&key) {
            Some(running) => running.clone(),
            None => {
                let forget = Forget(key.clone());
                let job: Job = async move {
                    let _forget = forget;
                    let work = async {
                        if path_exists(&exe).await
                            && pinned.sha256.is_some()
                            && sha256_of(&exe).await.ok() == pinned.sha256
                        {
                            return Ok(exe);
                        }
                        deps.log
                            .info(format!("downloading 7-Zip {} (7zr.exe)", pinned.version));
                        download(pinned, work_dir, deps).await
                    };
                    // A panic is the job's error too: one that left a shared future would reach only one of its callers.
                    crate::main_process::caught(work)
                        .await
                        .map_err(|err| SharedError(Arc::new(err)))
                }
                .boxed()
                .shared();
                in_flight.insert(key, job.clone());
                // As a JS promise: the job goes on even when no caller is waiting any more.
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    crate::main_process::spawn_awaited_on(&runtime, job.clone().map(|_| ()));
                }
                job
            }
        }
    };
    async move { job.await.map_err(SharedError::into_anyhow) }
}

/// The path of 7zr.exe in `work_dir`, downloading it first when it is missing or not the pinned file. Concurrent
/// calls for the same folder share one download.
pub async fn ensure_seven_zip(
    work_dir: impl AsRef<Path>,
    deps: impl Borrow<HttpDeps>,
) -> anyhow::Result<PathBuf> {
    let job = ensure_seven_zip_with(
        work_dir.as_ref(),
        deps.borrow().clone(),
        SEVEN_ZIP.clone(),
        real_download(),
    );
    job.await
}
