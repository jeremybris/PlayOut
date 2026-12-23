// <generated-mods> (keep this block; module list is generated)
pub mod asus;
pub mod backends;
pub mod dynamic;
pub mod helper;
pub mod helper_client;
pub mod install;
pub mod limits;
pub mod memory;
pub mod msr;
pub mod native;
pub mod powercfg;
pub mod presentmon;
pub mod profiles;
pub mod service;
pub mod smu;
#[cfg(test)]
mod asus_tests;
#[cfg(test)]
mod backends_tests;
#[cfg(test)]
mod dynamic_tests;
#[cfg(test)]
mod helper_client_tests;
#[cfg(test)]
mod install_tests;
#[cfg(test)]
mod msr_tests;
#[cfg(test)]
mod native_tests;
#[cfg(test)]
mod powercfg_tests;
#[cfg(test)]
mod presentmon_tests;
#[cfg(test)]
mod profiles_tests;
#[cfg(test)]
mod service_tests;
#[cfg(test)]
mod smu_tests;
// </generated-mods>

// The overlay's Power section (docs/home-overlay.md): power profiles, per-game profiles and watts.
pub use native::PERF_NATIVE_INIT;
pub use service::{
    create_performance_service, PerformanceIo, PerformanceService, PerformanceServiceDeps,
    WATTS_REAPPLY_MS,
};
