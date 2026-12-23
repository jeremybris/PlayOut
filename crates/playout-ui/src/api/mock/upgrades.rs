//! Upgrades in the mock (the core's upgrades): an NVIDIA GeForce RTX 4070 runs the games. Cyberpunk 2077 ships DLSS,
//! DLSS Frame Generation, FSR 3.1 and XeSS files older than the newest, so Update / Restore can be tried; Helldivers 2
//! has multiplayer Steam tags and GameGuard in its folder (the ban-risk warning); every other installed PC game has no
//! upscaler files. Actions run on timers and emit 'upgrades:progress' like the core does.

use std::collections::HashMap;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::types::{Game, PlayOutEvent};
use playout_shared::upgrades::{
    risk_tags_of, upgrade_of, CompressState, CompressStateState, DllKindSummary, DllUpgradeState,
    Dlss5State, FoundUpscalerDll, GpuInfo, GpuInfoVendor, OptiScalerState,
    OptiScalerStateInstalled, ShaderState, UpgradeAction, UpgradeId, UpgradeProgress,
    UpgradeProgressState, UpgradeRisk, UpgradeStatus, UpscalerDllKind,
};

use super::emitter::MockEmitter;
use super::metadata_cloud::iso_now;
use super::{js_round, MockGames, MockLog};
use crate::rt;

pub struct UpgradesMockDeps {
    pub emitter: MockEmitter,
    pub games: MockGames,
    pub log: Option<MockLog>,
}

const GB: i64 = 1024 * 1024 * 1024;
const TICK_MS: u64 = 700;

/// The newest version of a kind of file, as far as the mock knows it.
fn latest_of(kind: UpscalerDllKind) -> Option<&'static str> {
    match kind {
        UpscalerDllKind::Dlss | UpscalerDllKind::Dlssg => Some("310.9.16.0"),
        UpscalerDllKind::FsrDx12 => Some("1.0.1.41314"),
        UpscalerDllKind::Xess => Some("2.0.2.68"),
        _ => None,
    }
}

/// FSR 3.1 files by their FSR version (the core's dlls module knows the whole list).
fn fsr_version(version: &str) -> Option<&'static str> {
    match version {
        "1.0.0.33896" => Some("3.1.0"),
        "1.0.1.41314" => Some("3.1.4"),
        _ => None,
    }
}

/// A file version as the menu shows it (the core's display_version, for the mock's files): an FSR file's own FSR
/// version, others without a trailing ".0".
fn display_of(kind: UpscalerDllKind, version: &str) -> String {
    let fsr = if kind.as_str().starts_with("fsr") {
        fsr_version(version)
    } else {
        None
    };
    fsr.unwrap_or_else(|| version.strip_suffix(".0").unwrap_or(version))
        .to_string()
}

/// Per game: what the mock remembers between calls.
#[derive(Debug, Clone)]
struct MockGameState {
    found: Vec<FoundUpscalerDll>,
    optiscaler: Option<OptiScalerStateInstalled>,
    compiled_at: Option<String>,
    compressed: CompressStateState,
    anti_cheat: Vec<String>,
}

fn seed(game: &Game) -> MockGameState {
    let file = |kind: UpscalerDllKind, name: &str, version: &str| FoundUpscalerDll {
        kind,
        rel_path: format!("bin\\x64\\{name}"),
        version: Some(version.to_string()),
        swapped: false,
    };
    MockGameState {
        found: if game.title == "Cyberpunk 2077" {
            vec![
                file(UpscalerDllKind::Dlss, "nvngx_dlss.dll", "3.5.10.0"),
                file(UpscalerDllKind::Dlssg, "nvngx_dlssg.dll", "3.5.10.0"),
                file(
                    UpscalerDllKind::FsrDx12,
                    "amd_fidelityfx_dx12.dll",
                    "1.0.0.33896",
                ),
                file(UpscalerDllKind::Xess, "libxess.dll", "1.3.0.28"),
            ]
        } else {
            Vec::new()
        },
        optiscaler: None,
        compiled_at: None,
        compressed: CompressStateState::None,
        anti_cheat: if game.title == "Helldivers 2" {
            vec!["nProtect GameGuard".to_string()]
        } else {
            Vec::new()
        },
    }
}

struct Running {
    upgrade: UpgradeId,
    timer: rt::Timer,
}

#[derive(Default)]
struct State {
    games: HashMap<String, MockGameState>,
    busy: HashMap<String, Running>,
}

struct Inner {
    deps: UpgradesMockDeps,
    state: Mutex<State>,
}

/// The Upgrade menu's part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct UpgradesApi {
    inner: Arc<Inner>,
}

/// What [`create_upgrades_mock`] returns.
#[derive(Clone)]
pub struct UpgradesMock {
    pub api: UpgradesApi,
}

pub fn create_upgrades_mock(deps: UpgradesMockDeps) -> UpgradesMock {
    UpgradesMock {
        api: UpgradesApi {
            inner: Arc::new(Inner {
                deps,
                state: Mutex::new(State::default()),
            }),
        },
    }
}

impl Inner {
    /// Run `f` on what the mock remembers of the game, made the first time.
    fn with_state<R>(&self, game: &Game, f: impl FnOnce(&mut MockGameState) -> R) -> R {
        let mut state = self.state.lock();
        f(state
            .games
            .entry(game.id.clone())
            .or_insert_with(|| seed(game)))
    }

    fn game_of(&self, game_id: &str) -> ApiResult<Game> {
        let game = self.deps.games.lock().get(game_id).cloned();
        game.ok_or_else(|| ApiError::new("Unknown game"))
    }

    fn emit(
        &self,
        game_id: &str,
        upgrade: UpgradeId,
        state: UpgradeProgressState,
        progress: Option<f64>,
        message: impl Into<String>,
    ) {
        self.deps
            .emitter
            .emit(PlayOutEvent::UpgradesProgress(UpgradeProgress {
                game_id: game_id.to_string(),
                upgrade,
                state,
                progress,
                message: message.into(),
            }));
    }

    fn status_of(&self, game: &Game) -> UpgradeStatus {
        let s = self.with_state(game, |s| s.clone());
        let busy = self.state.lock().busy.get(&game.id).map(|b| b.upgrade);
        let meta = &game.metadata;
        let tags: Vec<&String> = [
            meta.steam_tags.as_ref().map(|steam| &steam.tags),
            meta.genres.as_ref(),
            meta.tags.as_ref(),
        ]
        .into_iter()
        .flatten()
        .flatten()
        .collect();
        let latest: IndexMap<UpscalerDllKind, Option<String>> = s
            .found
            .iter()
            .map(|f| (f.kind, latest_of(f.kind).map(str::to_string)))
            .collect();
        let is_old = |f: &FoundUpscalerDll| {
            !f.swapped
                && latest_of(f.kind).is_some_and(|newest| f.version.as_deref() != Some(newest))
        };
        let kinds: IndexSet<UpscalerDllKind> = s.found.iter().map(|f| f.kind).collect();
        let kinds: Vec<DllKindSummary> = kinds
            .into_iter()
            .filter_map(|kind| s.found.iter().find(|f| f.kind == kind))
            .map(|file| DllKindSummary {
                kind: file.kind,
                version: file.version.as_deref().map(|v| display_of(file.kind, v)),
                latest: latest_of(file.kind).map(|v| display_of(file.kind, v)),
                updatable: is_old(file),
            })
            .collect();
        let size = game
            .install_size
            .as_ref()
            .map(|size| size.bytes)
            .filter(|bytes| *bytes != 0)
            .unwrap_or(64 * GB);
        UpgradeStatus {
            game_id: game.id.clone(),
            gpu: Some(GpuInfo {
                vendor: GpuInfoVendor::Nvidia,
                name: "NVIDIA GeForce RTX 4070".to_string(),
                rtx_series: Some(40),
                driver: Some("581.57".to_string()),
            }),
            risk: UpgradeRisk {
                tags: risk_tags_of(&tags),
                anti_cheat: s.anti_cheat,
            },
            blocked: None,
            dlls: DllUpgradeState {
                updatable: s.found.iter().any(is_old),
                restorable: s.found.iter().any(|f| f.swapped),
                kinds,
                latest,
                found: s.found.clone(),
            },
            dlss5: Dlss5State {
                unavailable: None,
                app_ready: false,
            },
            shaders: ShaderState {
                unavailable: None,
                compiled_at: s.compiled_at,
                note: None,
            },
            optiscaler: OptiScalerState {
                installed: s.optiscaler,
                latest: Some("0.9.5".to_string()),
                has_inputs: !s.found.is_empty(),
            },
            compress: CompressState {
                state: s.compressed,
                size: Some(size),
                on_disk: Some(if s.compressed == CompressStateState::None {
                    size
                } else {
                    js_round(size as f64 * 0.74) as i64
                }),
                estimated_saving: Some(0.26),
                unavailable: None,
            },
            busy,
            scanning: false,
        }
    }

    /// Runs `finish` after a few progress ticks, like a real upgrade.
    fn simulate(
        self: &Arc<Self>,
        game: &Game,
        upgrade: UpgradeId,
        steps: &'static [&'static str],
        finish: impl FnOnce(&mut MockGameState) -> String + 'static,
    ) {
        self.emit(
            &game.id,
            upgrade,
            UpgradeProgressState::Running,
            Some(0.0),
            steps.first().copied().unwrap_or("Working…"),
        );
        let mut i = 0;
        let mut finish = Some(finish);
        let timer = rt::set_interval(TICK_MS, {
            let inner = Arc::clone(self);
            let game = game.clone();
            move || {
                i += 1;
                if let Some(step) = steps.get(i) {
                    inner.emit(
                        &game.id,
                        upgrade,
                        UpgradeProgressState::Running,
                        Some(i as f64 / steps.len() as f64),
                        *step,
                    );
                    return;
                }
                let running = inner.state.lock().busy.remove(&game.id);
                rt::clear_interval(running.map(|r| r.timer));
                if let Some(finish) = finish.take() {
                    let message = inner.with_state(&game, finish);
                    inner.emit(
                        &game.id,
                        upgrade,
                        UpgradeProgressState::Done,
                        Some(1.0),
                        message,
                    );
                }
            }
        });
        self.state
            .lock()
            .busy
            .insert(game.id.clone(), Running { upgrade, timer });
    }
}

impl UpgradesApi {
    pub async fn upgrade_status(&self, game_id: &str) -> ApiResult<UpgradeStatus> {
        let game = self.inner.game_of(game_id)?;
        Ok(self.inner.status_of(&game))
    }

    pub async fn run_upgrade(
        &self,
        game_id: &str,
        action: UpgradeAction,
    ) -> ApiResult<UpgradeStatus> {
        let inner = &self.inner;
        let game = inner.game_of(game_id)?;
        if inner.state.lock().busy.contains_key(game_id) {
            return Err(ApiError::new(
                "An upgrade is already running for this game.",
            ));
        }
        if let Some(log) = &inner.deps.log {
            log(&format!(
                "mock runUpgrade {game_id} {}",
                serde_json::to_string(&action)?
            ));
        }
        let upgrade = upgrade_of(&action);
        let title = game.title.clone();
        match action {
            UpgradeAction::DllsUpdate => inner.simulate(
                &game,
                upgrade,
                &[
                    "Downloading DLSS 310.9.16…",
                    "Checking signatures…",
                    "Replacing files…",
                ],
                move |s| {
                    for f in &mut s.found {
                        f.swapped = true;
                        if let Some(newest) = latest_of(f.kind) {
                            f.version = Some(newest.to_string());
                        }
                    }
                    format!("{title}: DLSS, FSR and XeSS updated")
                },
            ),
            UpgradeAction::DllsRestore => {
                inner.with_state(&game, |s| s.found = seed(&game).found);
                inner.emit(
                    game_id,
                    upgrade,
                    UpgradeProgressState::Done,
                    Some(1.0),
                    format!("{title}: original files restored"),
                );
            }
            UpgradeAction::Dlss5Open => {
                inner.simulate(&game, upgrade, &["Downloading DLSS AiO Swapper…"], |_| {
                    "DLSS AiO Swapper opened".to_string()
                })
            }
            UpgradeAction::ShadersCompile => inner.simulate(
                &game,
                upgrade,
                &[
                    "Downloading SCSKiller…",
                    "Reading shaders…",
                    "Compiling 1,204 of 4,816…",
                    "Compiling 3,611 of 4,816…",
                ],
                move |s| {
                    s.compiled_at = Some(iso_now());
                    format!("{title}: 4,816 shaders precompiled")
                },
            ),
            UpgradeAction::OptiscalerInstall => inner.simulate(
                &game,
                upgrade,
                &["Downloading OptiScaler 0.9.5…", "Installing…"],
                move |s| {
                    s.optiscaler = Some(OptiScalerStateInstalled {
                        rel_dir: "bin\\x64".to_string(),
                        as_name: "dxgi.dll".to_string(),
                        version: "0.9.5".to_string(),
                    });
                    format!("{title}: OptiScaler installed (press Insert in the game for its menu)")
                },
            ),
            UpgradeAction::OptiscalerRemove => {
                inner.with_state(&game, |s| s.optiscaler = None);
                inner.emit(
                    game_id,
                    upgrade,
                    UpgradeProgressState::Done,
                    Some(1.0),
                    format!("{title}: OptiScaler removed"),
                );
            }
            UpgradeAction::Compress { .. } => inner.simulate(
                &game,
                upgrade,
                &["Compressing 12%…", "Compressing 48%…", "Compressing 87%…"],
                move |s| {
                    s.compressed = CompressStateState::Compressed;
                    format!("{title} compressed")
                },
            ),
            UpgradeAction::Uncompress => {
                inner.simulate(&game, upgrade, &["Uncompressing…"], move |s| {
                    s.compressed = CompressStateState::None;
                    format!("{title} uncompressed")
                })
            }
        }
        Ok(inner.status_of(&game))
    }

    pub async fn cancel_upgrade(&self, game_id: &str) -> ApiResult<()> {
        let Some(running) = self.inner.state.lock().busy.remove(game_id) else {
            return Ok(());
        };
        rt::clear_interval(running.timer);
        self.inner.emit(
            game_id,
            running.upgrade,
            UpgradeProgressState::Failed,
            None,
            "Stopped",
        );
        Ok(())
    }
}
