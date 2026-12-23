// <generated-mods> (keep this block; module list is generated)
pub mod battlenet;
pub mod ea;
pub mod epic;
pub mod gog;
pub mod gog_galaxy_hidden;
pub mod heroic;
pub mod manual;
pub mod rom;
pub mod steam;
pub mod types;
pub mod ubisoft;
pub mod xbox;
#[cfg(test)]
mod battlenet_tests;
#[cfg(test)]
mod ea_tests;
#[cfg(test)]
mod epic_size_tests;
#[cfg(test)]
mod epic_tests;
#[cfg(test)]
mod gog_galaxy_hidden_tests;
#[cfg(test)]
mod gog_tests;
#[cfg(test)]
mod heroic_tests;
#[cfg(test)]
mod launch_options_tests;
#[cfg(test)]
mod manual_tests;
#[cfg(test)]
mod rom_tests;
#[cfg(test)]
mod steam_linux_tests;
#[cfg(test)]
mod steam_tests;
#[cfg(test)]
mod ubisoft_tests;
#[cfg(test)]
mod xbox_scan_tests;
#[cfg(test)]
mod xbox_tests;
// </generated-mods>

use std::sync::Arc;

use crate::emulation::types::EmulationService;
use crate::logger::Logger;
use crate::services::library_service::LibraryService;
use crate::store::settings_store::SettingsStore;

use self::battlenet::battlenet_provider;
use self::ea::ea_provider;
use self::epic::epic_provider;
use self::gog::gog_provider;
use self::heroic::{heroic_epic_provider, heroic_gog_provider};
use self::manual::{create_manual_provider, ManualProviderDeps};
use self::rom::{create_rom_provider, RomProviderDeps};
use self::steam::steam_provider;
use self::ubisoft::ubisoft_provider;
use self::xbox::xbox_provider;

pub use self::types::{GameProvider, ManualProvider, ProviderRegistry, RomProvider, ScanContext};

#[derive(Clone)]
pub struct ProviderDeps {
    pub library: Arc<LibraryService>,
    pub emulation: Arc<dyn EmulationService>,
    pub settings: Arc<SettingsStore>,
    pub log: Logger,
}

pub fn create_providers(deps: ProviderDeps) -> ProviderRegistry {
    let manual = Arc::new(create_manual_provider(ManualProviderDeps {
        library: deps.library.clone(),
        log: deps.log.clone(),
        icon_dir: None,
    }));
    let rom = Arc::new(create_rom_provider(RomProviderDeps {
        emulation: deps.emulation.clone(),
        log: deps.log.clone(),
    }));
    // Linux: Steam natively, Epic and GOG through Heroic Games Launcher; the other stores have no Linux client.
    let stores: Vec<Arc<dyn GameProvider>> = if cfg!(target_os = "linux") {
        vec![
            steam_provider(),
            heroic_epic_provider(),
            heroic_gog_provider(),
        ]
    } else {
        vec![
            steam_provider(),
            epic_provider(),
            gog_provider(),
            ea_provider(),
            battlenet_provider(),
            ubisoft_provider(),
            xbox_provider(),
        ]
    };
    let mut all: Vec<Arc<dyn GameProvider>> = stores;
    all.push(manual.clone());
    all.push(rom.clone());
    // `byId` (a map from each provider's id) is the registry's own lookup: `ProviderRegistry::get`.
    ProviderRegistry::new(all, manual, rom)
}
