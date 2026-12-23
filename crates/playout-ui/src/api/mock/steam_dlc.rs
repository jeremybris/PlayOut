//! Steam DLC in the mock (the core's steam_dlc): a few Steam games have made-up DLC lists so the install-time picker
//! and Manage DLC can be tried. Cyberpunk 2077 (installed) shows every kind of row: installed, turned off, no
//! download, Steam-only, plus two DLC the account does not own; Helldivers 2 (installed) has a long list of DLC
//! without a download (scrolling, All on / All off); Red Dead Redemption 2 (not installed) has DLC with ownership
//! unknown (the install-time picker); Resident Evil 4 cannot read its list (the error state, Install anyway). Other
//! Steam games have no DLC, so their install starts straight away. Steam counts as running; a running game blocks
//! applying.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::types::{
    Game, PlayOutEvent, SourceId, SteamDlcAppliedPayload, SteamDlcInfo, SteamDlcItem,
    SteamDlcResult,
};

use super::emitter::MockEmitter;
use super::{js_round, locale_compare, MockGames, MockLog};

pub struct SteamDlcMockDeps {
    pub emitter: MockEmitter,
    pub games: MockGames,
    /// The title of the game running now, or None (applying a change closes Steam: never during a game).
    pub running_title: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub open_external: Arc<dyn Fn(&str) -> BoxFuture<'static, ApiResult<()>> + Send + Sync>,
    pub log: Option<MockLog>,
}

const MB: i64 = 1024 * 1024;

fn gb(size: f64) -> i64 {
    js_round(size * 1024.0 * 1024.0 * 1024.0) as i64
}

const LIST_ERROR: &str = "Could not read the DLC list from Steam’s info service. (mock)";

#[derive(Debug, Clone)]
struct DlcSeed {
    app_id: i64,
    name: String,
    size_bytes: Option<i64>,
    /// None: ownership unknown (TS null; a seed without it is owned).
    owned: Option<bool>,
    /// Turned off in Steam (installed games only).
    off: bool,
    installed: bool,
    steam_only: bool,
}

/// An owned DLC, on, without content on disk.
fn dlc(app_id: i64, name: &str, size_bytes: Option<i64>) -> DlcSeed {
    DlcSeed {
        app_id,
        name: name.to_string(),
        size_bytes,
        owned: Some(true),
        off: false,
        installed: false,
        steam_only: false,
    }
}

impl DlcSeed {
    /// Owned, or ownership unknown: listed.
    fn is_listed(&self) -> bool {
        self.owned != Some(false)
    }

    /// Its content follows the choice made in PlayOut.
    fn has_managed_content(&self) -> bool {
        self.is_listed() && self.size_bytes.is_some() && !self.steam_only
    }
}

/// A game's DLC list (owned and not), or a list that cannot be read (TS 'error').
#[derive(Debug, Clone, Copy)]
enum DlcSeeds {
    List(&'static [DlcSeed]),
    Error,
}

/// Steam app id -> its DLC (owned and not), or None for a list that cannot be read.
static DLC: LazyLock<HashMap<i64, Option<Vec<DlcSeed>>>> = LazyLock::new(|| {
    HashMap::from([
        // Cyberpunk 2077
        (
            1091500,
            Some(vec![
                DlcSeed {
                    installed: true,
                    ..dlc(2138330, "Cyberpunk 2077: Phantom Liberty", Some(gb(31.0)))
                },
                DlcSeed {
                    steam_only: true,
                    off: true,
                    ..dlc(2060310, "REDmod", Some(gb(6.3)))
                },
                DlcSeed {
                    off: true,
                    ..dlc(1477390, "Cyberpunk 2077: Bonus Content", Some(gb(1.4)))
                },
                dlc(1477391, "Cyberpunk 2077: Digital Goodies", None),
                DlcSeed {
                    owned: Some(false),
                    ..dlc(1477392, "Cyberpunk 2077: Original Score", Some(820 * MB))
                },
                DlcSeed {
                    owned: Some(false),
                    ..dlc(1477393, "Cyberpunk 2077: Art Book", Some(210 * MB))
                },
            ]),
        ),
        // Helldivers 2: many warbonds, none with a download of its own
        (
            553850,
            Some(
                [
                    "Polar Patriots",
                    "Viper Commandos",
                    "Freedom’s Flame",
                    "Chemical Agents",
                    "Truth Enforcers",
                    "Urban Legends",
                    "Servants of Freedom",
                    "Borderline Justice",
                    "Masters of Ceremony",
                    "Force of Law",
                    "Control Group",
                    "Dust Devils",
                ]
                .iter()
                .zip(0_i64..)
                .map(|(name, i)| DlcSeed {
                    off: i == 3,
                    ..dlc(2817200 + i, &format!("HELLDIVERS 2 - {name}"), None)
                })
                .collect(),
            ),
        ),
        // Red Dead Redemption 2 (owned, not installed): ownership of its DLC is unknown here
        (
            1174180,
            Some(vec![
                DlcSeed {
                    owned: None,
                    ..dlc(
                        1404210,
                        "Red Dead Redemption 2: Story Mode Bonus Pack",
                        None,
                    )
                },
                DlcSeed {
                    owned: None,
                    ..dlc(
                        1404211,
                        "Red Dead Redemption 2: Ultimate Edition Content",
                        Some(gb(2.4)),
                    )
                },
                DlcSeed {
                    owned: None,
                    ..dlc(
                        1404212,
                        "Red Dead Redemption 2: Pre-Order Bonus",
                        Some(gb(1.2)),
                    )
                },
                DlcSeed {
                    owned: None,
                    steam_only: true,
                    ..dlc(1404213, "Red Dead Online: Workshop Tools", Some(900 * MB))
                },
            ]),
        ),
        // Resident Evil 4 (2023)
        (2050650, None),
    ])
});

#[derive(Debug, Default)]
struct DlcState {
    /// UserConfig.DisabledDLC of an installed game.
    disabled: IndexSet<i64>,
    installed: HashSet<i64>,
    /// Turned off at install time, applied when the install finishes.
    planned: Option<Vec<i64>>,
}

struct Inner {
    deps: SteamDlcMockDeps,
    state: Mutex<HashMap<String, DlcState>>,
}

/// Steam DLC's part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct SteamDlcApi {
    inner: Arc<Inner>,
}

/// What [`create_steam_dlc_mock`] returns.
#[derive(Clone)]
pub struct SteamDlcMock {
    pub api: SteamDlcApi,
}

pub fn create_steam_dlc_mock(deps: SteamDlcMockDeps) -> SteamDlcMock {
    SteamDlcMock {
        api: SteamDlcApi {
            inner: Arc::new(Inner {
                deps,
                state: Mutex::new(HashMap::new()),
            }),
        },
    }
}

/// PORT-NOTE: an external id that is not a number gave NaN in TS (shown as such); app ids are integers here, so it is
/// 0. Either way the game has no DLC.
fn app_id_of(game: &Game) -> i64 {
    game.external_id.trim().parse().unwrap_or(0)
}

fn seeds_of(game: &Game) -> DlcSeeds {
    match DLC.get(&app_id_of(game)) {
        Some(Some(list)) => DlcSeeds::List(list),
        Some(None) => DlcSeeds::Error,
        None => DlcSeeds::List(&[]),
    }
}

impl Inner {
    fn log(&self, line: &str) {
        if let Some(log) = &self.deps.log {
            log(line);
        }
    }

    fn steam_game(&self, game_id: &str) -> ApiResult<Game> {
        let game = self.deps.games.lock().get(game_id).cloned();
        let game = game.ok_or_else(|| ApiError::new(format!("Unknown game {game_id}")))?;
        if game.source != SourceId::Steam {
            return Err(ApiError::new(format!("{} is not a Steam game", game.title)));
        }
        Ok(game)
    }

    /// Run `f` on the game's state, made from its seeds the first time.
    fn with_state<R>(&self, game: &Game, f: impl FnOnce(&mut DlcState) -> R) -> R {
        let mut states = self.state.lock();
        let state = states.entry(game.id.clone()).or_insert_with(|| {
            let list = match seeds_of(game) {
                DlcSeeds::List(list) if game.installed => list,
                _ => &[],
            };
            let ids = |pick: fn(&DlcSeed) -> bool| {
                list.iter()
                    .filter(move |d| d.is_listed() && pick(d))
                    .map(|d| d.app_id)
            };
            DlcState {
                disabled: ids(|d| d.off).collect(),
                installed: ids(|d| d.installed).collect(),
                planned: None,
            }
        });
        f(state)
    }

    fn blocked(&self) -> Option<String> {
        (self.deps.running_title)()
            .filter(|title| !title.is_empty())
            .map(|title| {
                format!("{title} is running. Quit it first: PlayOut closes Steam to apply this.")
            })
    }

    fn info(&self, game: &Game) -> SteamDlcInfo {
        let base = SteamDlcInfo {
            game_id: game.id.clone(),
            app_id: app_id_of(game),
            installed: game.installed,
            steam_running: true,
            blocked: if game.installed { self.blocked() } else { None },
            ..Default::default()
        };
        let DlcSeeds::List(seeds) = seeds_of(game) else {
            return SteamDlcInfo {
                error: Some(LIST_ERROR.to_string()),
                ..base
            };
        };
        let (mut dlc, planned_disabled) = self.with_state(game, |s| {
            let dlc: Vec<SteamDlcItem> = seeds
                .iter()
                .filter(|d| d.is_listed())
                .map(|d| SteamDlcItem {
                    app_id: d.app_id,
                    name: d.name.clone(),
                    size_bytes: d.size_bytes,
                    owned: d.owned,
                    enabled: !s.disabled.contains(&d.app_id),
                    installed: s.installed.contains(&d.app_id),
                    pending: false,
                    steam_only: d.steam_only,
                })
                .collect();
            (dlc, s.planned.clone())
        });
        dlc.sort_by(|a, b| locale_compare(&a.name, &b.name));
        SteamDlcInfo {
            not_owned_count: (seeds.len() - dlc.len()) as i64,
            dlc,
            planned_disabled,
            ..base
        }
    }

    /// Steam applies the choice: content of DLC turned on is downloaded, of DLC turned off removed.
    fn apply(&self, game: &Game, disabled: &[i64]) {
        self.with_state(game, |s| {
            s.disabled = disabled.iter().copied().collect();
            let DlcSeeds::List(seeds) = seeds_of(game) else {
                return;
            };
            for d in seeds.iter().filter(|d| d.has_managed_content()) {
                if s.disabled.contains(&d.app_id) {
                    s.installed.remove(&d.app_id);
                } else {
                    s.installed.insert(d.app_id);
                }
            }
        });
    }
}

impl SteamDlcMock {
    /// A Steam game's install finished: apply the DLC turned off at install time ('steam-dlc:applied').
    pub fn installed(&self, game: &Game) {
        let inner = &self.api.inner;
        if game.source != SourceId::Steam {
            return;
        }
        // Read before the state below is made: a game nobody opened has nothing planned.
        let planned = inner
            .state
            .lock()
            .get_mut(&game.id)
            .and_then(|s| s.planned.take());
        // Steam installs every owned DLC with the game; the picks made at install time are applied after it.
        if let DlcSeeds::List(seeds) = seeds_of(game) {
            inner.with_state(game, |fresh| {
                fresh.installed.extend(
                    seeds
                        .iter()
                        .filter(|d| d.has_managed_content())
                        .map(|d| d.app_id),
                );
            });
        }
        let Some(planned) = planned else {
            return;
        };
        inner.apply(game, &planned);
        let title = game
            .user
            .title_override
            .clone()
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| game.title.clone());
        inner
            .deps
            .emitter
            .emit(PlayOutEvent::SteamDlcApplied(SteamDlcAppliedPayload {
                game_id: game.id.clone(),
                title,
                ok: true,
                error: None,
            }));
    }
}

impl SteamDlcApi {
    pub async fn steam_dlc(&self, game_id: &str) -> ApiResult<SteamDlcInfo> {
        let game = self.inner.steam_game(game_id)?;
        Ok(self.inner.info(&game))
    }

    pub async fn set_steam_dlc(
        &self,
        game_id: &str,
        disabled: &[i64],
    ) -> ApiResult<SteamDlcResult> {
        let inner = &self.inner;
        let game = inner.steam_game(game_id)?;
        let refused = |error: String| SteamDlcResult {
            ok: false,
            error: Some(error),
            ..Default::default()
        };
        let DlcSeeds::List(seeds) = seeds_of(&game) else {
            return Ok(refused(LIST_ERROR.to_string()));
        };
        let steam_only: HashSet<i64> = seeds
            .iter()
            .filter(|d| d.steam_only)
            .map(|d| d.app_id)
            .collect();
        // Steam-only DLC keep their state: only Steam's own page changes them.
        let wanted: IndexSet<i64> = inner.with_state(&game, |s| {
            let keep = s.disabled.iter().filter(|id| steam_only.contains(*id));
            disabled
                .iter()
                .filter(|id| !steam_only.contains(*id))
                .chain(keep)
                .copied()
                .collect()
        });
        let wanted: Vec<i64> = wanted.into_iter().collect();
        if !game.installed {
            let count = wanted.len();
            inner.with_state(&game, |s| {
                s.planned = (!wanted.is_empty()).then_some(wanted);
            });
            inner.log(&format!(
                "steam dlc {}: {count} turned off at install",
                game.title
            ));
            return Ok(SteamDlcResult {
                ok: true,
                planned: Some(true),
                ..Default::default()
            });
        }
        if let Some(why) = inner.blocked() {
            return Ok(refused(why));
        }
        inner.apply(&game, &wanted);
        inner.log(&format!(
            "steam dlc {}: closed and reopened Steam, {} turned off",
            game.title,
            wanted.len()
        ));
        Ok(SteamDlcResult {
            ok: true,
            restarted_steam: Some(true),
            ..Default::default()
        })
    }

    pub async fn open_steam_dlc_page(&self, game_id: &str) -> ApiResult<()> {
        let game = self.inner.steam_game(game_id)?;
        let url = format!("steam://nav/games/details/{}", app_id_of(&game));
        (self.inner.deps.open_external)(&url).await
    }
}
