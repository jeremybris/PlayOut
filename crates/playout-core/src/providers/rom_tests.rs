// Port of src/main/providers/rom.test.ts.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    EmulatorStatus, Game, Platform, ScannedGame, SystemDefinition, SystemInfo,
};

use super::rom::{create_rom_provider, RomGameProvider, RomProviderDeps};
use super::types::{RomProvider, ScanContext};
use crate::emulation::types::{
    EmulationService, ImportEsdeResult, LaunchResolution, ScanRomsResult,
};
use crate::host::testing::TempDir;
use crate::logger::Logger;

/// The TS `{ scanRoms, platformsForSystems: () => [] } as unknown as EmulationService`: the two methods the
/// provider calls; the others are never reached.
#[derive(Default)]
struct FakeEmulation {
    scan_roms_calls: AtomicUsize,
}

#[async_trait]
impl EmulationService for FakeEmulation {
    fn systems(&self) -> Vec<SystemDefinition> {
        unreachable!("the ROM provider never asks for the systems")
    }

    fn find_system(&self, _id: &str) -> Option<SystemDefinition> {
        unreachable!("the ROM provider never looks a system up")
    }

    fn find_system_for_folder(&self, _folder_name: &str) -> Option<SystemDefinition> {
        unreachable!("the ROM provider never matches a folder")
    }

    async fn system_infos(
        &self,
        _game_counts: &IndexMap<String, i64>,
    ) -> anyhow::Result<Vec<SystemInfo>> {
        unreachable!("the ROM provider never asks for system infos")
    }

    fn platforms_for_systems(&self, _system_ids: &[String]) -> Vec<Platform> {
        Vec::new()
    }

    async fn emulators(&self) -> anyhow::Result<Vec<EmulatorStatus>> {
        unreachable!("the ROM provider never asks for the emulators")
    }

    async fn scan_roms(&self, _ctx: &ScanContext) -> anyhow::Result<ScanRomsResult> {
        self.scan_roms_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ScanRomsResult {
            ps3_games_unlisted: true,
            games: Vec::new(),
            unknown_folders: vec!["junk".to_string()],
        })
    }

    async fn resolve_launch(&self, _game: &Game, _emulator_id: Option<&str>) -> LaunchResolution {
        unreachable!("the ROM provider never launches")
    }

    async fn import_esde(&self, _games: &[Game]) -> anyhow::Result<ImportEsdeResult> {
        unreachable!("the ROM provider never imports")
    }
}

fn setup() -> (Arc<FakeEmulation>, RomGameProvider) {
    let emulation = Arc::new(FakeEmulation::default());
    let provider = create_rom_provider(RomProviderDeps {
        emulation: emulation.clone(),
        log: Logger::silent(),
    });
    (emulation, provider)
}

fn ctx(roms_root: Option<&Path>) -> ScanContext {
    let mut settings = default_settings();
    settings.library.roms_root = roms_root.map(|root| root.to_string_lossy().into_owned());
    ScanContext {
        settings,
        log: Logger::silent(),
        resources_dir: Default::default(),
        progress: Arc::new(|_found: usize, _message: Option<&str>| {}),
    }
}

#[tokio::test]
async fn rom_provider_scans_an_existing_rom_folder() {
    let dir = TempDir::new("playout-rom-");
    let (emulation, provider) = setup();
    let games = provider
        .scan_installed(&ctx(Some(dir.path())))
        .await
        .unwrap();
    assert_eq!(games, Vec::<ScannedGame>::new());
    assert_eq!(emulation.scan_roms_calls.load(Ordering::SeqCst), 1);
    assert_eq!(provider.last_unknown_folders(), vec!["junk".to_string()]);
    assert!(RomProvider::ps3_games_unlisted(&provider));
}

#[tokio::test]
async fn rom_provider_reports_no_games_when_no_rom_folder_is_set() {
    let (emulation, provider) = setup();
    let games = provider.scan_installed(&ctx(None)).await.unwrap();
    assert_eq!(games, Vec::<ScannedGame>::new());
    assert_eq!(emulation.scan_roms_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rom_provider_fails_instead_of_reporting_no_games_when_the_rom_folder_is_missing_drive_not_connected(
) {
    let dir = TempDir::new("playout-rom-");
    let (emulation, provider) = setup();
    let err = provider
        .scan_installed(&ctx(Some(&dir.path().join("gone"))))
        .await
        .expect_err("a missing ROM folder fails the scan");
    assert!(err.to_string().contains("ROM folder not found"), "{err}");
    assert_eq!(emulation.scan_roms_calls.load(Ordering::SeqCst), 0);
}
