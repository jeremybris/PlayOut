// <generated-mods> (keep this block; module list is generated)
pub mod disc_id;
#[cfg(test)]
mod disc_id_tests;
pub mod disc_test_helpers;
pub mod emulation_dir;
#[cfg(test)]
mod emulation_dir_tests;
pub mod emulation_folders;
pub mod emulation_location;
#[cfg(test)]
mod emulation_location_tests;
pub mod emulation_move;
#[cfg(test)]
mod emulation_move_regressions_tests;
#[cfg(test)]
mod emulation_move_safety_tests;
pub mod emulation_move_service;
#[cfg(test)]
mod emulation_move_tests;
pub mod esde_import;
#[cfg(test)]
mod esde_import_tests;
pub mod find_rules;
#[cfg(test)]
mod find_rules_tests;
pub mod generated_folders;
#[cfg(test)]
mod generated_folders_tests;
#[cfg(test)]
mod index_tests;
pub mod launch_command;
#[cfg(test)]
mod launch_command_tests;
pub mod ps3_hdd;
#[cfg(test)]
mod ps3_hdd_tests;
pub mod ps3_installed;
#[cfg(test)]
pub(crate) mod ps3_installed_tests;
pub mod ps3_update_service;
#[cfg(test)]
mod ps3_update_service_tests;
pub mod ps3_updates;
#[cfg(test)]
mod ps3_updates_tests;
pub mod rom_scanner;
#[cfg(test)]
mod rom_scanner_tests;
pub mod sfo;
pub mod systems;
#[cfg(test)]
mod systems_tests;
pub mod types;
pub mod updates_dlc;
#[cfg(test)]
mod updates_dlc_tests;
// </generated-mods>

// Port of src/main/emulation/index.ts

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::translate_vars;
use playout_shared::types::{
    EmulatorStatus, Game, LaunchError, LaunchErrorKind, LaunchSpec, Platform, ScannedGame,
    Settings, SystemDefinition, SystemInfo,
};

use crate::emulator_setup::catalog::spec_of;
use crate::host::host;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::providers::types::ScanContext;
use crate::store::settings_store::SettingsStore;

use self::emulation_dir::emulation_dir_of;
use self::launch_command::{bare_command_available, LaunchCommandDeps};
use self::ps3_hdd::active_ps3_hdd_dir;
use self::ps3_installed::scan_installed_ps3_games;
use self::rom_scanner::{RomScanOptions, RomScanProgress};
use self::systems::emulator_ids_in_command;
use self::types::{ImportEsdeResult, ScanRomsResult};

pub use self::esde_import::{import_from_esde, parse_gamelist};
pub use self::find_rules::{
    create_emulator_resolver, load_find_rules, parse_find_rules, EmulatorResolver, FindRulesData,
    FindRulesPaths,
};
pub use self::launch_command::{resolve_launch_command, select_command, tokenize};
pub use self::rom_scanner::{load_mame_assets, parse_mame_assets, scan_rom_root};
pub use self::systems::{
    create_system_catalog, load_system_catalog, parse_system_catalog, SystemCatalog,
};
pub use self::types::{
    EmulationDeps, EmulationService, EsdeImportUpdate, LaunchResolution, ResolvedLaunch,
};

/// `path.dirname` of a path: the path itself for a root, "." when nothing is left.
fn dirname(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None if path.as_os_str().is_empty() => PathBuf::from("."),
        None => path.to_path_buf(),
    }
}

/// Where PlayOut itself lives: the real exe folder for the portable build, the install folder otherwise.
pub fn resolve_paths() -> FindRulesPaths {
    let env = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    // An AppImage runs from a read-only mount: "next to PlayOut" is the folder that holds the .AppImage file.
    let exe_dir = match env("PORTABLE_EXECUTABLE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => match env("APPIMAGE").filter(|_| cfg!(target_os = "linux")) {
            Some(app_image) => dirname(Path::new(&app_image)),
            None => dirname(&host().exe_path()),
        },
    };
    // PORT-NOTE: the TS fell back to %APPDATA%\PlayOut when Electron's app.getPath threw (tests, scripts). The host
    // always answers: outside the app it is the headless host, which gives its own userData folder.
    let user_data_dir = host().user_data_dir();
    FindRulesPaths {
        exe_dir,
        user_data_dir,
    }
}

#[derive(Clone)]
pub struct EmulationServiceDeps {
    pub settings: Arc<SettingsStore>,
    pub resources_dir: PathBuf,
    pub log: Logger,
    /// The executable PlayOut installed for an emulator id (emulator setup), tried before the find rules.
    pub managed: Option<Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>>,
}

/// Marks the emulators PlayOut can download and set up itself.
fn with_installable(mut status: EmulatorStatus) -> EmulatorStatus {
    // The emulators PlayOut sets up are Windows builds.
    if !cfg!(windows) {
        return status;
    }
    if spec_of(&status.id).is_some() {
        status.installable = Some(true);
    }
    status
}

/// The emulation service plus the emulator resolver's cache reset (after PlayOut installed emulators).
///
/// PORT-NOTE: the TS returned an object of closures; this is that object. Its inherent methods are the service's
/// own (the ones that cannot fail return plain values); `impl EmulationService` below is the same service behind
/// the trait of types.rs.
pub struct EmulationServiceWithCache {
    catalog: SystemCatalog,
    arcade_assets: Arc<HashSet<String>>,
    paths: FindRulesPaths,
    resolver: EmulatorResolver,
    get_settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    log: Logger,
}

/// The emulation subsystem: system definitions, emulator discovery, ROM scanning, launch command expansion and the
/// ES-DE importer. Fails at creation when the bundled data files are missing or malformed.
pub fn create_emulation_service(
    deps: EmulationServiceDeps,
) -> anyhow::Result<EmulationServiceWithCache> {
    let log = deps.log.clone();
    // Linux has its own launch commands and find rules (ES-DE's Linux files, scripts/build-systems-linux.mjs); the
    // systems themselves are the same on every platform.
    let platform_dir = if cfg!(target_os = "linux") {
        deps.resources_dir.join("linux")
    } else {
        deps.resources_dir.clone()
    };
    let catalog = load_system_catalog(platform_dir.join("systems.json"))?;
    let rules = load_find_rules(platform_dir.join("find-rules.json"))?;
    let arcade_assets = load_mame_assets(deps.resources_dir.join("mame-assets.json"))?;
    let paths = resolve_paths();
    let settings = deps.settings.clone();
    let get_settings: Arc<dyn Fn() -> Settings + Send + Sync> = Arc::new(move || settings.get());
    let system_count = catalog.systems.len();
    let rule_count = rules.emulators.len();
    let resolver = create_emulator_resolver(find_rules::EmulatorResolverDeps {
        rules,
        paths: paths.clone(),
        get_settings: get_settings.clone(),
        log: log.clone(),
        env: None,
        read_registry: None,
        managed: deps.managed.clone(),
        cache_ms: None,
        now: None,
    });
    let invalidated = resolver.clone();
    // The TS never unsubscribes either: the service lives as long as the app.
    let _unsubscribe = deps.settings.on_change(move |_| invalidated.invalidate());
    log.info(format!(
        "{system_count} systems, {rule_count} emulator rules, {} MAME BIOS/device sets; emulator folders: {}, {}",
        arcade_assets.len(),
        paths.exe_dir.join("Emulators").display(),
        paths.user_data_dir.join("Emulators").display()
    ));

    Ok(EmulationServiceWithCache {
        catalog,
        arcade_assets: Arc::new(arcade_assets),
        paths,
        resolver,
        get_settings,
        log,
    })
}

impl EmulationServiceWithCache {
    /// All system definitions from resources/systems/systems.json.
    pub fn systems(&self) -> Vec<SystemDefinition> {
        self.catalog.systems.clone()
    }

    pub fn find_system(&self, id: &str) -> Option<SystemDefinition> {
        self.catalog.find_system(id).cloned()
    }

    /// Match a ROM-root subfolder name to a system (id or alias, case-insensitive).
    pub fn find_system_for_folder(&self, folder_name: &str) -> Option<SystemDefinition> {
        self.catalog.find_system_for_folder(folder_name).cloned()
    }

    /// Platform rows for the given system ids (kind 'system', manufacturer icon).
    pub fn platforms_for_systems(&self, system_ids: &[String]) -> Vec<Platform> {
        self.catalog.platforms_for_systems(system_ids)
    }

    /// Systems with game counts and resolved emulators, for the Settings UI.
    pub async fn system_infos(&self, game_counts: &IndexMap<String, i64>) -> Vec<SystemInfo> {
        let statuses = self.resolver.resolve_all().await;
        let available: HashSet<String> = statuses
            .into_iter()
            .filter(|s| s.path.as_deref().is_some_and(|p| !p.is_empty()))
            .map(|s| s.id)
            .collect();
        // A command is available when every emulator it references was found (its RetroArch core is checked at
        // launch time, where a missing core yields a precise error). One that references none runs its first word, a
        // program on PATH: available when resolve_launch_command would find it (looked up once per command text).
        let mut bare: HashMap<&str, bool> = HashMap::new();
        for system in &self.catalog.systems {
            for emulator in &system.emulators {
                let command = emulator.command.as_str();
                if !bare.contains_key(command) && emulator_ids_in_command(command).is_empty() {
                    bare.insert(
                        command,
                        bare_command_available(command, &self.paths.exe_dir, None).await,
                    );
                }
            }
        }
        self.catalog
            .systems
            .iter()
            .map(|system| {
                let available_emulators: Vec<String> = system
                    .emulators
                    .iter()
                    .filter(|command| {
                        let ids = emulator_ids_in_command(&command.command);
                        if ids.is_empty() {
                            bare.get(command.command.as_str()) == Some(&true)
                        } else {
                            ids.iter().all(|id| available.contains(id))
                        }
                    })
                    .map(|command| command.id.clone())
                    .collect();
                SystemInfo::from_definition(
                    system.clone(),
                    game_counts.get(&system.id).copied().unwrap_or(0),
                    available_emulators,
                )
            })
            .collect()
    }

    /// Resolve every emulator referenced by the systems through find-rules and user overrides.
    pub async fn emulators(&self) -> Vec<EmulatorStatus> {
        self.resolver
            .resolve_all()
            .await
            .into_iter()
            .map(with_installable)
            .collect()
    }

    pub fn invalidate_emulators(&self) {
        self.resolver.invalidate();
    }

    /// Walk the ROM root and return one ScannedGame per ROM plus the subfolders that matched no system.
    pub async fn scan_roms(&self, ctx: &ScanContext) -> ScanRomsResult {
        let Some(roms_root) = ctx
            .settings
            .library
            .roms_root
            .as_deref()
            .filter(|root| !root.is_empty())
        else {
            return ScanRomsResult::default();
        };
        let catalog = self.catalog.clone();
        let report = ctx.progress.clone();
        let progress: RomScanProgress =
            Arc::new(move |found: usize, message: Option<&str>| report(found, message));
        let result = scan_rom_root(RomScanOptions {
            roms_root: PathBuf::from(roms_root),
            find_system_for_folder: Arc::new(move |name: &str| {
                catalog.find_system_for_folder(name).cloned()
            }),
            log: ctx.log.clone(),
            progress: Some(progress),
            max_depth: None,
            arcade_assets: Some(self.arcade_assets.clone()),
        })
        .await;
        let mut games = result.games;
        let installed = self.scan_installed_ps3(ctx, &games).await;
        let ps3_games_unlisted = installed.is_none();
        games.extend(installed.unwrap_or_default());
        ScanRomsResult {
            games,
            ps3_games_unlisted,
            unknown_folders: result.unknown_folders,
        }
    }

    /// The PS3 games installed in RPCS3's hard drive, in the Emulation folder but outside its ROM folder. None
    /// when they could not be listed (the scan then keeps the games it knew there).
    async fn scan_installed_ps3(
        &self,
        ctx: &ScanContext,
        roms: &[ScannedGame],
    ) -> Option<Vec<ScannedGame>> {
        let Some(system) = self.catalog.find_system("ps3") else {
            return Some(Vec::new());
        };
        let emulation_dir = emulation_dir_of(&ctx.settings, &self.paths.user_data_dir);
        let hdd = active_ps3_hdd_dir(emulation_dir).await;
        let games = match scan_installed_ps3_games(system, &hdd, roms).await {
            Ok(games) => games,
            Err(err) => {
                ctx.log.warn(format!(
                    "the games installed in {} could not be listed: {err}",
                    hdd.display()
                ));
                return None;
            }
        };
        if !games.is_empty() {
            ctx.log.info(format!(
                "{} PS3 game(s) installed in {}",
                games.len(),
                hdd.display()
            ));
            (ctx.progress)(roms.len() + games.len(), None);
        }
        Some(games)
    }

    /// Expand the system's command template for this game into a spawnable command.
    pub async fn resolve_launch(&self, game: &Game, emulator_id: Option<&str>) -> LaunchResolution {
        let system_id = match &game.launch {
            LaunchSpec::Emulator { system_id, .. } => system_id.as_str(),
            _ => game.platform_id.as_str(),
        };
        let Some(system) = self.catalog.find_system(system_id) else {
            return Err(LaunchError {
                kind: LaunchErrorKind::Failed,
                message: t_main(
                    "mainEmulation.launch.unknownSystem",
                    Some(&translate_vars! {
                        "system" => system_id.to_string(),
                        "title" => game.title.clone(),
                    }),
                ),
                emulator_id: None,
                core_file: None,
            });
        };
        let resolved = resolve_launch_command(
            game,
            system,
            emulator_id,
            &LaunchCommandDeps {
                resolver: Arc::new(self.resolver.clone()),
                get_settings: self.get_settings.clone(),
                exe_dir: self.paths.exe_dir.clone(),
                log: self.log.clone(),
                env: None,
                read_shortcut: None,
            },
        )
        .await;
        // PORT-NOTE: the service's resolve_launch answers a LaunchResolution only (types.rs), so what the TS threw
        // here (a system without any command, an inject file that cannot be read) is a 'failed' launch error
        // carrying the same message, which is what the launcher made of the exception.
        resolved.unwrap_or_else(|err| {
            Err(LaunchError {
                kind: LaunchErrorKind::Failed,
                message: err.to_string(),
                emulator_id: None,
                core_file: None,
            })
        })
    }

    /// Read an existing ES-DE installation's gamelists and downloaded media for the given ROM games.
    pub async fn import_esde(&self, games: &[Game]) -> ImportEsdeResult {
        let settings = (self.get_settings)();
        let result = import_from_esde(esde_import::EsdeImportOptions {
            games: games.to_vec(),
            systems: Some(self.catalog.systems.clone()),
            esde_home: settings.library.esde_home.clone(),
            roms_root: settings.library.roms_root.clone(),
            log: self.log.clone(),
        })
        .await;
        ImportEsdeResult {
            updates: result.updates,
            esde_home: result.esde_home,
            preferred_emulators: result.preferred_emulators,
        }
    }
}

#[async_trait]
impl EmulationService for EmulationServiceWithCache {
    fn systems(&self) -> Vec<SystemDefinition> {
        EmulationServiceWithCache::systems(self)
    }

    fn find_system(&self, id: &str) -> Option<SystemDefinition> {
        EmulationServiceWithCache::find_system(self, id)
    }

    fn find_system_for_folder(&self, folder_name: &str) -> Option<SystemDefinition> {
        EmulationServiceWithCache::find_system_for_folder(self, folder_name)
    }

    async fn system_infos(
        &self,
        game_counts: &IndexMap<String, i64>,
    ) -> anyhow::Result<Vec<SystemInfo>> {
        Ok(EmulationServiceWithCache::system_infos(self, game_counts).await)
    }

    fn platforms_for_systems(&self, system_ids: &[String]) -> Vec<Platform> {
        EmulationServiceWithCache::platforms_for_systems(self, system_ids)
    }

    async fn emulators(&self) -> anyhow::Result<Vec<EmulatorStatus>> {
        Ok(EmulationServiceWithCache::emulators(self).await)
    }

    async fn scan_roms(&self, ctx: &ScanContext) -> anyhow::Result<ScanRomsResult> {
        Ok(EmulationServiceWithCache::scan_roms(self, ctx).await)
    }

    async fn resolve_launch(&self, game: &Game, emulator_id: Option<&str>) -> LaunchResolution {
        EmulationServiceWithCache::resolve_launch(self, game, emulator_id).await
    }

    async fn import_esde(&self, games: &[Game]) -> anyhow::Result<ImportEsdeResult> {
        Ok(EmulationServiceWithCache::import_esde(self, games).await)
    }
}
