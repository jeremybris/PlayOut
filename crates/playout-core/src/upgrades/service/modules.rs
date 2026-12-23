//! The module calls the service makes (tests replace some with fakes; the real ones are the default).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use tokio_util::sync::CancellationToken;

use playout_shared::upgrades::{CompressAlgorithm, OptiScalerStateInstalled, UpscalerDllKind};

use super::{FetchJsonFn, VendorFiles};
use crate::upgrades::aio::{
    ensure_aio_swapper, latest_aio_swapper, open_aio_swapper, AioRelease, EnsureAioSwapperDeps,
    LatestAioSwapperDeps, OpenAioSwapperDeps,
};
use crate::upgrades::anticheat::{scan_anti_cheat, AntiCheatScan};
use crate::upgrades::compress::{
    compress_folder, compress_unavailable, uncompress_folder, CompactDeps, CompressFolderOptions,
    CompressOutcome, CompressProgress, UnavailableDeps, UncompressFolderOptions,
};
use crate::upgrades::dlls::{
    ensure_vendor_dll, latest_vendor_dlls, restore_dlls, scan_upscaler_dlls, swap_dlls,
    DllReplacement, LatestVendorDllsDeps, OnVendorFailed, RestoreDllsResult, ScannedUpscalerDll,
    SwapDllsResult, VendorDll, VendorDllDeps,
};
use crate::upgrades::optiscaler::{
    ensure_opti_scaler, find_opti_scaler_install, install_opti_scaler, latest_opti_scaler,
    opti_scaler_files, pick_exe_dir, remove_opti_scaler, EnsureOptiScalerDeps,
    InstallOptiScalerOptions, LatestOptiScalerDeps, OptiScalerRelease,
};
use crate::upgrades::scskiller::{
    compile_shaders, disable_recorder, ensure_scs_killer, latest_scs_killer, CompileShadersDeps,
    EnsureScsKillerDeps, LatestScsKillerDeps, OnShaderProgress, ScsKillerRelease, ShaderResult,
    ShaderTarget,
};

/// An upscaler file found in the game, with its full path.
pub type ScannedDll = ScannedUpscalerDll;

/// What a module call resolves to.
///
/// PORT-NOTE: every call can fail, also where the real function never does: a TS fake could reject any of them, and
/// the service handles that.
pub type Work<T> = BoxFuture<'static, anyhow::Result<T>>;

/// A module call.
type Call<F> = Arc<F>;

/// The upgrade modules' functions, as the service calls them.
///
/// PORT-NOTE: TS `Partial<UpgradeModules>` (only the replaced functions) is
/// `UpgradeModules { scan_dlls: .., ..Default::default() }`.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct UpgradeModules {
    /// `(install_dir)`
    pub scan_dlls: Call<dyn Fn(&Path) -> Work<Vec<ScannedDll>> + Send + Sync>,
    /// `(fetch_json, on_vendor_failed)`
    pub latest_vendor_dlls:
        Call<dyn Fn(FetchJsonFn, OnVendorFailed) -> Work<VendorFiles> + Send + Sync>,
    /// `(file, cache_dir, deps)`
    pub ensure_vendor_dll:
        Call<dyn Fn(&VendorDll, &Path, VendorDllDeps) -> Work<PathBuf> + Send + Sync>,
    /// `(install_dir, found, files)`
    pub swap_dlls: Call<
        dyn Fn(
                &Path,
                &[ScannedDll],
                IndexMap<UpscalerDllKind, DllReplacement>,
            ) -> Work<SwapDllsResult>
            + Send
            + Sync,
    >,
    /// `(install_dir, found)`
    pub restore_dlls: Call<dyn Fn(&Path, &[ScannedDll]) -> Work<RestoreDllsResult> + Send + Sync>,
    /// `(install_dir)`
    pub scan_anti_cheat: Call<dyn Fn(&Path) -> Work<AntiCheatScan> + Send + Sync>,
    /// `(install_dir)`
    pub find_opti_scaler_install:
        Call<dyn Fn(&Path) -> Work<Option<OptiScalerStateInstalled>> + Send + Sync>,
    /// `(install_dir)`
    pub opti_scaler_files: Call<dyn Fn(&Path) -> Work<Vec<String>> + Send + Sync>,
    /// `(fetch_json)`
    pub latest_opti_scaler:
        Call<dyn Fn(FetchJsonFn) -> Work<Option<OptiScalerRelease>> + Send + Sync>,
    /// `(release, cache_dir, deps)`
    pub ensure_opti_scaler: Call<
        dyn Fn(&OptiScalerRelease, &Path, EnsureOptiScalerDeps) -> Work<PathBuf> + Send + Sync,
    >,
    /// `(install_dir, exe_path)`
    pub pick_exe_dir: Call<dyn Fn(&Path, Option<&str>) -> Work<Option<PathBuf>> + Send + Sync>,
    /// `(exe_dir, package_dir, options)`
    pub install_opti_scaler: Call<
        dyn Fn(&Path, &Path, InstallOptiScalerOptions) -> Work<OptiScalerStateInstalled>
            + Send
            + Sync,
    >,
    /// `(install_dir)`
    pub remove_opti_scaler: Call<dyn Fn(&Path) -> Work<Vec<String>> + Send + Sync>,
    /// `(fetch_json)`
    pub latest_scs_killer:
        Call<dyn Fn(FetchJsonFn) -> Work<Option<ScsKillerRelease>> + Send + Sync>,
    /// `(release, tools_dir, deps)`
    pub ensure_scs_killer:
        Call<dyn Fn(&ScsKillerRelease, &Path, EnsureScsKillerDeps) -> Work<PathBuf> + Send + Sync>,
    /// `(state_dir)`
    pub disable_recorder: Call<dyn Fn(&Path) -> Work<()> + Send + Sync>,
    /// `(exe, target, on_progress, signal, deps)`
    pub compile_shaders: Call<
        dyn Fn(
                &Path,
                ShaderTarget,
                OnShaderProgress,
                CancellationToken,
                CompileShadersDeps,
            ) -> Work<ShaderResult>
            + Send
            + Sync,
    >,
    /// `(fetch_json)`
    pub latest_aio_swapper: Call<dyn Fn(FetchJsonFn) -> Work<Option<AioRelease>> + Send + Sync>,
    /// `(release, tools_dir, deps)`
    pub ensure_aio_swapper:
        Call<dyn Fn(&AioRelease, &Path, EnsureAioSwapperDeps) -> Work<PathBuf> + Send + Sync>,
    /// `(exe, install_dir, deps)`
    pub open_aio_swapper: Call<dyn Fn(&Path, &Path, OpenAioSwapperDeps) -> Work<()> + Send + Sync>,
    /// `(dir, algorithm, on_progress, signal, deps, options)`
    pub compress_folder: Call<
        dyn Fn(
                &Path,
                CompressAlgorithm,
                CompressProgress,
                CancellationToken,
                CompactDeps,
                CompressFolderOptions,
            ) -> Work<CompressOutcome>
            + Send
            + Sync,
    >,
    /// `(dir, on_progress, signal, deps, options)`
    pub uncompress_folder: Call<
        dyn Fn(
                &Path,
                CompressProgress,
                CancellationToken,
                CompactDeps,
                UncompressFolderOptions,
            ) -> Work<CompressOutcome>
            + Send
            + Sync,
    >,
    /// `(dir, deps)`
    pub compress_unavailable:
        Call<dyn Fn(&Path, UnavailableDeps) -> Work<Option<String>> + Send + Sync>,
}

impl Default for UpgradeModules {
    /// The real functions.
    fn default() -> Self {
        UpgradeModules {
            scan_dlls: Arc::new(|dir: &Path| {
                let dir = dir.to_path_buf();
                async move { Ok(scan_upscaler_dlls(&dir, None).await) }.boxed()
            }),
            latest_vendor_dlls: Arc::new(|fetch_json, on_vendor_failed| {
                let deps = LatestVendorDllsDeps {
                    fetch_json,
                    on_vendor_failed: Some(on_vendor_failed),
                };
                async move { Ok(latest_vendor_dlls(deps).await) }.boxed()
            }),
            ensure_vendor_dll: Arc::new(|file: &VendorDll, cache_dir: &Path, deps| {
                let (file, cache_dir) = (file.clone(), cache_dir.to_path_buf());
                async move { ensure_vendor_dll(&file, &cache_dir, &deps, None).await }.boxed()
            }),
            swap_dlls: Arc::new(|dir: &Path, found: &[ScannedDll], files| {
                let (dir, found) = (dir.to_path_buf(), found.to_vec());
                async move { Ok(swap_dlls(&dir, &found, &files, None).await) }.boxed()
            }),
            restore_dlls: Arc::new(|dir: &Path, found: &[ScannedDll]| {
                let (dir, found) = (dir.to_path_buf(), found.to_vec());
                async move { Ok(restore_dlls(&dir, &found, None).await) }.boxed()
            }),
            scan_anti_cheat: Arc::new(|dir: &Path| {
                let dir = dir.to_path_buf();
                async move { Ok(scan_anti_cheat(&dir, None).await?) }.boxed()
            }),
            find_opti_scaler_install: Arc::new(|dir: &Path| {
                let dir = dir.to_path_buf();
                async move { Ok(find_opti_scaler_install(&dir, None).await) }.boxed()
            }),
            opti_scaler_files: Arc::new(|dir: &Path| {
                let dir = dir.to_path_buf();
                async move { Ok(opti_scaler_files(&dir, None).await) }.boxed()
            }),
            latest_opti_scaler: Arc::new(|fetch_json| {
                async move { latest_opti_scaler(&LatestOptiScalerDeps { fetch_json }).await }
                    .boxed()
            }),
            ensure_opti_scaler: Arc::new(|release: &OptiScalerRelease, cache_dir: &Path, deps| {
                let (release, cache_dir) = (release.clone(), cache_dir.to_path_buf());
                async move { ensure_opti_scaler(&release, &cache_dir, &deps, None).await }.boxed()
            }),
            pick_exe_dir: Arc::new(|dir: &Path, exe_path: Option<&str>| {
                let (dir, exe_path) = (dir.to_path_buf(), exe_path.map(str::to_string));
                async move {
                    let exe_dir = pick_exe_dir(&dir, exe_path.as_deref(), None).await;
                    Ok(exe_dir.filter(|dir| !dir.is_empty()).map(PathBuf::from))
                }
                .boxed()
            }),
            install_opti_scaler: Arc::new(|exe_dir: &Path, package_dir: &Path, options| {
                let (exe_dir, package_dir) = (exe_dir.to_path_buf(), package_dir.to_path_buf());
                async move { install_opti_scaler(&exe_dir, &package_dir, options, None).await }
                    .boxed()
            }),
            remove_opti_scaler: Arc::new(|dir: &Path| {
                let dir = dir.to_path_buf();
                async move { remove_opti_scaler(&dir, None).await }.boxed()
            }),
            latest_scs_killer: Arc::new(|fetch_json| {
                latest_scs_killer(LatestScsKillerDeps { fetch_json }).boxed()
            }),
            ensure_scs_killer: Arc::new(|release: &ScsKillerRelease, tools_dir: &Path, deps| {
                let (release, tools_dir) = (release.clone(), tools_dir.to_path_buf());
                async move { ensure_scs_killer(&release, &tools_dir, deps).await }.boxed()
            }),
            disable_recorder: Arc::new(|state_dir: &Path| {
                let state_dir = state_dir.to_path_buf();
                async move { disable_recorder(Some(&state_dir), None).await }.boxed()
            }),
            compile_shaders: Arc::new(|exe: &Path, target, on_progress, signal, deps| {
                let exe = exe.to_path_buf();
                async move { Ok(compile_shaders(&exe, &target, on_progress, &signal, deps).await) }
                    .boxed()
            }),
            latest_aio_swapper: Arc::new(|fetch_json| {
                async move { latest_aio_swapper(&LatestAioSwapperDeps { fetch_json }).await }
                    .boxed()
            }),
            ensure_aio_swapper: Arc::new(|release: &AioRelease, tools_dir: &Path, deps| {
                let (release, tools_dir) = (release.clone(), tools_dir.to_path_buf());
                async move { ensure_aio_swapper(&release, &tools_dir, &deps).await }.boxed()
            }),
            open_aio_swapper: Arc::new(|exe: &Path, install_dir: &Path, deps| {
                let (exe, install_dir) = (exe.to_path_buf(), install_dir.to_path_buf());
                async move { open_aio_swapper(&exe, Some(&install_dir), &deps).await }.boxed()
            }),
            compress_folder: Arc::new(
                |dir: &Path, algorithm, on_progress, signal, deps, options| {
                    let dir = dir.to_path_buf();
                    async move {
                        Ok(
                            compress_folder(&dir, algorithm, &on_progress, &signal, &deps, options)
                                .await,
                        )
                    }
                    .boxed()
                },
            ),
            uncompress_folder: Arc::new(|dir: &Path, on_progress, signal, deps, options| {
                let dir = dir.to_path_buf();
                async move {
                    Ok(uncompress_folder(&dir, &on_progress, &signal, &deps, options).await)
                }
                .boxed()
            }),
            compress_unavailable: Arc::new(|dir: &Path, deps| {
                let dir = dir.to_path_buf();
                async move { Ok(compress_unavailable(&dir, &deps).await) }.boxed()
            }),
        }
    }
}
