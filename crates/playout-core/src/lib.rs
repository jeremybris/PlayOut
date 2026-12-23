#![allow(dead_code, unused_imports, unused_variables, unused_mut, clippy::all)]
// <generated-mods> (keep this block; module list is generated)
pub mod accounts;
pub mod achievements;
pub mod controller_wake;
pub mod convert;
pub mod diag_log;
pub mod emulation;
pub mod emulator_setup;
pub mod events;
pub mod favorites;
pub mod friends;
pub mod full_gc;
pub mod game_database;
pub mod home_button;
pub mod i18n;
pub mod installs;
pub mod intel;
pub mod ipc;
pub mod launcher;
pub mod log_file_sink;
pub mod logger;
pub mod main_process;
pub mod media;
pub mod media_protocol;
pub mod memory_log;
pub mod metadata_cloud;
pub mod metadata_edits;
pub mod native_host;
pub mod open_dialogs;
pub mod overlay;
pub mod pc_saves;
pub mod peerparty;
pub mod performance;
pub mod providers;
pub mod recomp;
pub mod rtss;
pub mod save_copy;
pub mod scrapers;
pub mod services;
pub mod sleep;
pub mod steam_dlc;
pub mod store;
pub mod streaming;
pub mod system;
pub mod touch_swipe;
pub mod tray;
pub mod uninstall;
pub mod updates;
pub mod upgrades;
pub mod util;
pub mod vr_mods;
pub mod web_viewer;
pub mod window;
pub mod window_park;
#[cfg(test)]
mod diag_log_tests;
#[cfg(test)]
mod events_tests;
#[cfg(test)]
mod installer_keep_tests;
#[cfg(test)]
mod log_file_sink_tests;
#[cfg(test)]
mod media_protocol_tests;
#[cfg(test)]
mod memory_log_tests;
#[cfg(test)]
mod tray_tests;
#[cfg(test)]
mod window_park_tests;
#[cfg(test)]
mod window_tests;
// </generated-mods>

// The seam to the window system, the web view and the app's life cycle (what Electron was): see host.rs.
pub mod host;
