// <generated-mods> (keep this block; module list is generated)
pub mod about;
pub mod appearance;
pub mod cloud_metadata;
pub mod controller_wake_text;
pub mod convert;
pub mod emulator_update_text;
pub mod emulators;
pub mod input;
pub mod library;
pub mod memory_text;
pub mod metadata;
pub mod metadata_cloud_text;
pub mod recomp_text;
pub mod recompilations;
pub mod storage;
pub mod storage_view;
pub mod streaming;
pub mod streaming_text;
pub mod system;
pub mod tabs;
pub mod vr;
#[cfg(test)]
mod controller_wake_text_tests;
#[cfg(test)]
mod convert_toggles_tests;
#[cfg(test)]
mod emulator_update_text_tests;
#[cfg(test)]
mod igdb_rejected_tests;
#[cfg(test)]
mod memory_text_tests;
#[cfg(test)]
mod metadata_cloud_text_tests;
#[cfg(test)]
mod offline_mode_tests;
#[cfg(test)]
mod recomp_text_tests;
#[cfg(test)]
mod storage_view_tests;
#[cfg(test)]
mod streaming_text_tests;
// </generated-mods>

// Not a port of a file: the guard for promises that outlive their component (see alive.rs).
mod alive;
