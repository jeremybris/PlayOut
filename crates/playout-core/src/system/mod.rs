// <generated-mods> (keep this block; module list is generated)
pub mod bluetooth;
pub mod brightness;
pub mod drives;
pub mod linux;
pub mod linux_autostart;
pub mod network;
pub mod perf;
pub mod power;
pub mod powershell;
pub mod ps_pool;
pub mod ps_worker;
pub mod registry;
pub mod status;
pub mod types;
pub mod uninstall;
pub mod volume;
pub mod windows_settings;
#[cfg(test)]
mod bluetooth_tests;
#[cfg(test)]
mod brightness_tests;
#[cfg(test)]
mod drives_tests;
#[cfg(test)]
mod linux_autostart_tests;
#[cfg(test)]
mod linux_tests;
#[cfg(test)]
mod network_tests;
#[cfg(test)]
mod perf_tests;
#[cfg(test)]
mod power_tests;
#[cfg(test)]
mod powershell_tests;
#[cfg(test)]
mod ps_pool_tests;
#[cfg(test)]
mod ps_worker_tests;
#[cfg(test)]
mod status_tests;
#[cfg(test)]
mod uninstall_tests;
#[cfg(test)]
mod volume_tests;
#[cfg(test)]
mod windows_settings_tests;
// </generated-mods>

// System bar data and controls (docs/ARCHITECTURE.md section 4.7). Windows: status polling through one persistent
// PowerShell worker, plus volume, brightness, power mode, power actions and Windows Settings deep links (status.rs).
// Linux: the same service over sysfs and the desktop's command line tools (linux.rs).

pub use self::powershell::{run_power_shell, run_power_shell_json};
pub use self::ps_worker::{create_ps_worker, PsError, PsRunner, PsWorker};
pub use self::registry::{read_registry_key, registry_value};
pub use self::status::{SystemServiceOptions, WORKER_INIT};
pub use self::types::{SystemDeps, SystemService};

pub fn create_system_service(options: SystemServiceOptions) -> SystemService {
    if cfg!(target_os = "linux") {
        linux::create_linux_system_service(linux::LinuxSystemOptions {
            log: options.log,
            io: None,
            cache_ms: None,
            slow_interval_ms: None,
        })
    } else {
        status::create_system_service(options)
    }
}
