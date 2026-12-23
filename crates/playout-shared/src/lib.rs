#![allow(dead_code, unused_imports, unused_variables, unused_mut, clippy::all)]
// <generated-mods> (keep this block; module list is generated)
pub mod anticheat_names;
pub mod api;
pub mod art_sources;
pub mod controller_wake;
pub mod convert;
pub mod cover_scale;
pub mod custom_filters;
pub mod defaults;
pub mod difficulty;
pub mod emulation_move;
pub mod emulators;
pub mod friends;
pub mod game_database;
pub mod genres;
pub mod gmr;
pub mod hltb_time;
pub mod host_platform;
pub mod i18n;
pub mod launch_options;
pub mod library_game;
pub mod memory;
pub mod metadata_cloud;
pub mod metadata_edit;
pub mod online_multiplayer;
pub mod overlay;
pub mod overlay_extras;
pub mod parked_notices;
pub mod pc_saves;
pub mod peerparty;
pub mod platform_icons;
pub mod platforms;
pub mod ra_consoles;
pub mod recomp;
pub mod recomp_play;
pub mod steam_achievements;
pub mod store_achievements;
pub mod types;
pub mod upgrades;
pub mod vr_mods;
pub mod web_viewer;
#[cfg(test)]
mod convert_game_tests;
#[cfg(test)]
mod convert_tests;
#[cfg(test)]
mod cover_scale_tests;
#[cfg(test)]
mod custom_filters_tests;
#[cfg(test)]
mod difficulty_tests;
#[cfg(test)]
mod emulators_tests;
#[cfg(test)]
mod game_database_relay_parity_tests;
#[cfg(test)]
mod game_database_tests;
#[cfg(test)]
mod genres_tests;
#[cfg(test)]
mod launch_options_tests;
#[cfg(test)]
mod library_game_tests;
#[cfg(test)]
mod metadata_cloud_tests;
#[cfg(test)]
mod metadata_edit_tests;
#[cfg(test)]
mod overlay_extras_tests;
#[cfg(test)]
mod parked_notices_tests;
#[cfg(test)]
mod peerparty_tests;
#[cfg(test)]
mod ra_consoles_tests;
#[cfg(test)]
mod recomp_play_tests;
#[cfg(test)]
mod unknown_fields_tests;
#[cfg(test)]
mod web_viewer_tests;
// </generated-mods>

pub mod collation;
#[cfg(test)]
mod collation_tests;
pub mod js_date;
#[cfg(test)]
mod js_date_tests;

// `try / catch` around code that may panic, and what the panic hook asks about it: used by every crate with a window.
pub mod panics;
