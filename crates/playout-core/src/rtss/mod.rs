// <generated-mods> (keep this block; module list is generated)
pub mod ini;
pub mod memory;
pub mod osd_text;
pub mod service;
#[cfg(test)]
mod ini_tests;
#[cfg(test)]
mod memory_tests;
#[cfg(test)]
mod osd_text_tests;
#[cfg(test)]
mod service_tests;
// </generated-mods>

pub use ini::{get_ini_value, ini_is_empty, set_ini_value};
pub use memory::{
    app_fps, exe_base_name, is_profile_exe, parse_rtss_snapshot, pick_game_entry, RtssAppEntry,
    RtssSnapshot, APPFLAG_PROFILE_UPDATE_REQUESTED, RTSS_SIGNATURE,
};
pub use osd_text::{osd_text, OsdStats};
pub use service::{
    create_rtss_service, no_helper_message, no_rtss_message, GameFps, RtssHelper, RtssService,
    RtssServiceDeps, RTSS_OSD_OWNER,
};
