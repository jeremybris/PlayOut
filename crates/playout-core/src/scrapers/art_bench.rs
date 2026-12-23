// `--art-bench` (docs/ARCHITECTURE.md §7, `npm run scan-art-bench`): the real, local-only probe of the cover lane.
// In a throw-away user-data folder it reads the Steam client's `librarycache` on this PC, builds owned-not-installed
// records for every appid there that no `appmanifest_*.acf` lists (plus the installed ones, reported separately),
// runs `enqueue(ids, { coverOnly: true, offline: true })` and reports covers found, time to first cover and total
// time per local source. No window, no network, no sign-in; the real `library.json` and `settings.json` are never
// opened because `--user-data-dir` points elsewhere.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use futures::future::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    ArtKind, Game, OwnedGame, PlayOutEvent, PlayOutEventName, SourceId, StoreSourceId,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

use super::cover_lane::LocalArtLookup;
use super::local_art::esde_media::EsdeMediaOptions;
use super::local_art::galaxy_cache::GalaxyCacheOptions;
use super::local_art::playnite_files::PlayniteFilesOptions;
use super::local_art::steam_cache::SteamCacheOptions;
use super::local_art::{
    create_esde_media_source, create_galaxy_cache_source, create_local_art_registry,
    create_playnite_files_source, create_steam_cache_source, LocalArtRegistry,
    LocalArtRegistryDeps,
};
use super::metadata_service::{create_metadata_service, MetadataServiceOptions};
use super::types::{
    ArtCandidates, ArtIds, EnqueueOptions, ImageCache, LocalArtSource, MetadataDeps,
};
use crate::achievements::gog::js::js_date_parse;
use crate::events::EventBus;
use crate::logger::Logger;
use crate::providers::steam::{detect_steam, parse_library_folders};
use crate::services::library_service::{LibraryService, MergeOwnedOptions};
use crate::store::settings_store::SettingsStore;
use crate::util::fs::{list_dir, read_json, read_text_if_exists};

pub struct ArtBenchDeps {
    pub settings: Arc<SettingsStore>,
    pub library: Arc<LibraryService>,
    pub image_cache: Arc<ImageCache>,
    pub events: Arc<EventBus>,
    pub resources_dir: PathBuf,
    /// The throw-away user-data folder; `art-bench.json` is written there.
    pub user_data: PathBuf,
    pub log: Logger,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArtBenchGroup {
    pub app_ids: i64,
    pub covers: i64,
    /// Covers per local source (`metadata.sources['art:cover']`).
    pub by_source: IndexMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArtBenchReport {
    pub steam_root: Option<String>,
    pub not_installed: ArtBenchGroup,
    pub installed: ArtBenchGroup,
    /// Wall-clock from `enqueue` to the drain event.
    pub total_ms: i64,
    /// Wall-clock from `enqueue` to the first cover written.
    pub first_cover_ms: Option<i64>,
    /// Time the first local lookup took (the registry's index build is memoised behind it).
    pub index_ms: Option<i64>,
    pub started_at: String,
    /// When the previous probe in this user-data folder ran, and whether that was recent enough (`WARM_WINDOW_MS`)
    /// for the OS file cache to still hold the librarycache (or the index build was fast enough to prove it did): a
    /// warm run reads ~10,000 headers from memory and is about twice as fast as a cold one, so a cited number must
    /// say which it is (ARCHITECTURE.md §4.6 acceptance).
    pub previous_run_at: Option<String>,
    pub warm: bool,
}

/// A probe this soon after the previous one is counted as warm (the file cache is unlikely to have been evicted).
pub const WARM_WINDOW_MS: i64 = 60 * 60_000;
/// An index build under this is one served from the file cache (cold: ~1,060 ms on this PC, warm: ~45 ms).
pub const WARM_INDEX_MS: i64 = 300;

static MANIFEST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^appmanifest_([0-9]+)\.acf$").expect("MANIFEST_RE"));
static FLAT_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]+)_").expect("FLAT_FILE_RE"));

/// `Date.parse`, in milliseconds; None is JavaScript's NaN.
fn date_parse_ms(iso: &str) -> Option<i64> {
    js_date_parse(iso).map(|at| at.timestamp_millis())
}

fn elapsed_ms(since: Instant) -> i64 {
    since.elapsed().as_millis() as i64
}

/// Appids with an `appmanifest_<appid>.acf` in any Steam library: the installed set of the report.
async fn installed_app_ids(root: &str) -> anyhow::Result<BTreeSet<i64>> {
    let text =
        read_text_if_exists(Path::new(root).join("steamapps").join("libraryfolders.vdf")).await;
    let libraries = match text {
        None => vec![root.to_string()],
        Some(text) => parse_library_folders(&text, root)?,
    };
    let mut out = BTreeSet::new();
    for library in libraries {
        for entry in list_dir(Path::new(&library).join("steamapps")).await {
            let Some(m) = MANIFEST_RE.captures(&entry.name) else {
                continue;
            };
            if !entry.is_file() {
                continue;
            }
            if let Ok(id) = m[1].parse::<i64>() {
                out.insert(id);
            }
        }
    }
    Ok(out)
}

/// Appids with a folder (or an old flat `<appid>_*` file) in `librarycache`.
async fn cached_app_ids(root: &str) -> Vec<i64> {
    let mut out = BTreeSet::new();
    for entry in list_dir(Path::new(root).join("appcache").join("librarycache")).await {
        if entry.is_directory()
            && !entry.name.is_empty()
            && entry.name.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(id) = entry.name.parse::<i64>() {
                out.insert(id);
            }
        } else if entry.is_file() {
            if let Some(m) = FLAT_FILE_RE.captures(&entry.name) {
                if let Ok(id) = m[1].parse::<i64>() {
                    out.insert(id);
                }
            }
        }
    }
    // Ascending, as the sorted list of the original.
    out.into_iter().collect()
}

/// `startedAt` of the report a previous probe left in the user-data folder, or None.
async fn previous_started_at(file: &Path) -> Option<String> {
    let previous: Value = read_json(file).await?;
    let at = previous.get("startedAt")?.as_str()?;
    date_parse_ms(at).map(|_| at.to_string())
}

/// The registry wrapped so the first lookup (which builds every source's index) can be timed.
struct TimedLocalArt {
    registry: LocalArtRegistry,
    first_lookup: AtomicBool,
    index_ms: Arc<Mutex<Option<i64>>>,
}

#[async_trait]
impl LocalArtLookup for TimedLocalArt {
    async fn lookup(
        &self,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        if !self.first_lookup.swap(true, Ordering::SeqCst) {
            let t = Instant::now();
            LocalArtLookup::lookup(&self.registry, game, ids, kinds).await?;
            *self.index_ms.lock() = Some(elapsed_ms(t));
        }
        LocalArtLookup::lookup(&self.registry, game, ids, kinds).await
    }

    fn reset(&self) {
        LocalArtLookup::reset(&self.registry)
    }
}

pub async fn run_art_bench(deps: ArtBenchDeps) -> anyhow::Result<ArtBenchReport> {
    let log = deps.log.clone();
    let library = deps.library.clone();
    let settings = deps.settings.clone();
    let started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let root = detect_steam(Some(log.clone())).await.root;
    let previous_run_at = previous_started_at(&deps.user_data.join("art-bench.json")).await;
    let warm = match (&previous_run_at, date_parse_ms(&started_at)) {
        (Some(previous), Some(started)) => {
            date_parse_ms(previous).is_some_and(|previous| started - previous < WARM_WINDOW_MS)
        }
        _ => false,
    };
    let mut report = ArtBenchReport {
        steam_root: root.clone(),
        not_installed: ArtBenchGroup::default(),
        installed: ArtBenchGroup::default(),
        total_ms: 0,
        first_cover_ms: None,
        index_ms: None,
        started_at,
        previous_run_at,
        warm,
    };
    let Some(root) = root.filter(|r| !r.is_empty()) else {
        log.warn("art-bench: Steam is not installed on this PC; nothing to probe");
        return finish(&deps, report).await;
    };
    let installed = installed_app_ids(&root).await?;
    let app_ids = cached_app_ids(&root).await;
    let not_installed_count = app_ids.iter().filter(|id| !installed.contains(id)).count();
    let installed_cached_count = app_ids.iter().filter(|id| installed.contains(id)).count();
    report.not_installed.app_ids = not_installed_count as i64;
    report.installed.app_ids = installed_cached_count as i64;
    log.info(format!(
        "art-bench: {} appids in librarycache ({} not installed, {} installed)",
        app_ids.len(),
        not_installed_count,
        installed_cached_count
    ));

    // A previous probe left its records and media in this throw-away folder: they go first, so this run measures the
    // lookups and the copies again instead of finding every cover already in place (and `mergeOwned` would queue
    // nothing, since none of the records would be new).
    let stale: Vec<Game> = library
        .games()
        .into_iter()
        .filter(|g| g.source == SourceId::Steam)
        .collect();
    if !stale.is_empty() {
        let t = Instant::now();
        for game in &stale {
            library.remove_game(&game.id);
            if let Err(err) = deps.image_cache.remove(&game.id, None, None).await {
                log.debug(format!(
                    "art-bench: could not remove media of {}: {}",
                    game.id, err
                ));
            }
        }
        log.info(format!(
            "art-bench: dropped {} record(s) of the previous probe in {} ms",
            stale.len(),
            elapsed_ms(t)
        ));
    }

    // Owned-not-installed records, the way a Steam import would create them (owned: true, installed: false). The
    // installed ones are owned records too: this probe never scans, so nothing is launched or marked installed.
    let owned: Vec<OwnedGame> = app_ids
        .iter()
        .map(|id| {
            let mut extra = IndexMap::new();
            extra.insert("steamAppId".to_string(), Value::from(*id));
            OwnedGame {
                external_id: id.to_string(),
                title: format!("App {id}"),
                extra: Some(extra),
                ..Default::default()
            }
        })
        .collect();
    let t_merge = Instant::now();
    let merge = library.merge_owned(StoreSourceId::Steam, &owned, MergeOwnedOptions::default());
    let ids: Vec<String> = merge.new_game_ids;
    log.info(format!(
        "art-bench: merged {} owned record(s) in {} ms",
        ids.len(),
        elapsed_ms(t_merge)
    ));
    settings.mutate(|s| {
        s.scrapers.local_art = true;
    });
    if ids.is_empty() {
        log.warn("art-bench: nothing to queue");
        return finish(&deps, report).await;
    }

    // The registry is wrapped so the first lookup (which builds every source's index) can be timed. The Steam root
    // detected above is handed to the Steam source, as the app's own detection is memoised across scans too.
    let steam_root = root.clone();
    let sources: Vec<Arc<dyn LocalArtSource>> = vec![
        Arc::new(create_steam_cache_source(Some(SteamCacheOptions {
            log: Some(log.clone()),
            steam_root: Some(Arc::new(move || {
                let root = steam_root.clone();
                async move { Some(root) }.boxed()
            })),
        }))),
        Arc::new(create_galaxy_cache_source(Some(GalaxyCacheOptions {
            log: Some(log.clone()),
            ..Default::default()
        }))),
        Arc::new(create_esde_media_source(Some(EsdeMediaOptions {
            log: Some(log.clone()),
            ..Default::default()
        }))),
        Arc::new(create_playnite_files_source(Some(PlayniteFilesOptions {
            log: Some(log.clone()),
            ..Default::default()
        }))),
    ];
    let registry = create_local_art_registry(LocalArtRegistryDeps {
        settings: settings.clone(),
        log: log.clone(),
        sources: Some(sources),
    });
    let index_ms: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
    let local_art: Arc<dyn LocalArtLookup> = Arc::new(TimedLocalArt {
        registry,
        first_lookup: AtomicBool::new(false),
        index_ms: index_ms.clone(),
    });

    let metadata = create_metadata_service(
        MetadataDeps {
            settings: deps.settings.clone(),
            library: deps.library.clone(),
            image_cache: deps.image_cache.clone(),
            events: deps.events.clone(),
            resources_dir: deps.resources_dir.clone(),
            log: log.clone(),
            game_database: None,
        },
        MetadataServiceOptions {
            local_art: Some(local_art),
            direct_sources: Some(Vec::new()),
            resume_pending: Some(false),
            ..Default::default()
        },
    );
    let t0 = Instant::now();
    // PORT-NOTE: TS removed the listener from inside it at the drain event; here the drain is signalled once and the
    // listener is removed right after the wait, so the event bus is never re-entered from its own listener.
    let (drained_tx, drained) = oneshot::channel::<()>();
    let drained_tx = Mutex::new(Some(drained_tx));
    let off = deps
        .events
        .on(PlayOutEventName::MetadataProgress, move |event| {
            let PlayOutEvent::MetadataProgress(p) = event else {
                return;
            };
            if p.queued == Some(0) {
                if let Some(tx) = drained_tx.lock().take() {
                    let _ = tx.send(());
                }
            }
        });
    let first_cover_ms: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
    let off_changed = deps.events.on(PlayOutEventName::LibraryChanged, {
        let first_cover_ms = first_cover_ms.clone();
        let library = library.clone();
        move |event| {
            let PlayOutEvent::LibraryChanged(payload) = event else {
                return;
            };
            if first_cover_ms.lock().is_some() {
                return;
            }
            for id in payload.game_ids.iter().flatten() {
                let covered = library
                    .get_game(id)
                    .is_some_and(|g| g.media.cover.as_deref().is_some_and(|c| !c.is_empty()));
                if covered {
                    *first_cover_ms.lock() = Some(elapsed_ms(t0));
                    break;
                }
            }
        }
    });
    metadata.enqueue(
        &ids,
        Some(EnqueueOptions {
            cover_only: Some(true),
            offline: Some(true),
            ..Default::default()
        }),
    );
    let _ = drained.await;
    off();
    report.total_ms = elapsed_ms(t0);
    report.index_ms = *index_ms.lock();
    report.first_cover_ms = *first_cover_ms.lock();
    // The file cache outlives the hour window at times (a 47 ms index an hour after the previous probe): an index
    // far below the measured cold figure (1,060 ms) is read from memory, whatever the clock says.
    if report.index_ms.is_some_and(|ms| ms < WARM_INDEX_MS) {
        report.warm = true;
    }
    off_changed();
    metadata.dispose();

    for game in library.games() {
        // `Number(game.externalId)`: an id that is no number belongs to no installed app.
        let app_id = game.external_id.trim().parse::<i64>().ok();
        let group = if app_id.is_some_and(|id| installed.contains(&id)) {
            &mut report.installed
        } else {
            &mut report.not_installed
        };
        if !game.media.cover.as_deref().is_some_and(|c| !c.is_empty()) {
            continue;
        }
        group.covers += 1;
        let source = game
            .metadata
            .sources
            .as_ref()
            .and_then(|s| s.get("art:cover"))
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        *group.by_source.entry(source).or_insert(0) += 1;
    }
    finish(&deps, report).await
}

/// `x.toFixed(1)`: the nearest tenth of the exact value (1.15 is a little under it, so "1.1"); a value exactly between
/// two tenths (x.25, x.75) goes up, where Rust's formatting goes to the even digit.
fn to_fixed_1(x: f64) -> String {
    let tie = (x * 4.0).fract() == 0.0 && (x * 2.0).fract() != 0.0;
    if tie {
        format!("{:.1}", (x * 10.0).ceil() / 10.0)
    } else {
        format!("{x:.1}")
    }
}

fn pct(n: i64, of: i64) -> String {
    if of != 0 {
        format!("{} %", to_fixed_1((100 * n) as f64 / of as f64))
    } else {
        "-".to_string()
    }
}

fn sources_text(group: &ArtBenchGroup) -> String {
    let text = group
        .by_source
        .iter()
        .map(|(source, n)| format!("{source} {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    if text.is_empty() {
        "none".to_string()
    } else {
        text
    }
}

fn ms_text(ms: Option<i64>) -> String {
    ms.map(|ms| ms.to_string())
        .unwrap_or_else(|| "-".to_string())
}

async fn finish(deps: &ArtBenchDeps, report: ArtBenchReport) -> anyhow::Result<ArtBenchReport> {
    let previous = match report.previous_run_at.as_deref().filter(|p| !p.is_empty()) {
        Some(previous) => format!(", previous run {previous}"),
        None => String::new(),
    };
    deps.log.info(format!(
        "art-bench ({}{}): not-installed {} appids, covers {} ({}) in {} ms (first {} ms), index {} ms [{}]; installed {}, covers {} [{}]",
        if report.warm { "warm" } else { "cold" },
        previous,
        report.not_installed.app_ids,
        report.not_installed.covers,
        pct(report.not_installed.covers, report.not_installed.app_ids),
        report.total_ms,
        ms_text(report.first_cover_ms),
        ms_text(report.index_ms),
        sources_text(&report.not_installed),
        report.installed.app_ids,
        report.installed.covers,
        sources_text(&report.installed),
    ));
    let file = deps.user_data.join("art-bench.json");
    tokio::fs::write(&file, serde_json::to_string_pretty(&report)?).await?;
    deps.log
        .info(format!("art-bench: report written to {}", file.display()));
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::pct;

    #[test]
    fn writes_a_share_as_to_fixed_does() {
        assert_eq!(pct(0, 0), "-");
        assert_eq!(pct(1, 1), "100.0 %");
        // 1.15 as a double is a little under it; 0.25 and 0.75 are exact ties.
        assert_eq!(pct(23, 2000), "1.1 %");
        assert_eq!(pct(1, 400), "0.3 %");
        assert_eq!(pct(3, 400), "0.8 %");
    }
}
