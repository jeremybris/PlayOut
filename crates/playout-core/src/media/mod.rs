// <generated-mods> (keep this block; module list is generated)
pub mod media_service;
pub mod music_library;
pub mod music_protocol;
pub mod playlist;
#[cfg(test)]
mod media_service_tests;
#[cfg(test)]
mod music_library_tests;
#[cfg(test)]
mod music_protocol_tests;
#[cfg(test)]
mod playlist_tests;
// </generated-mods>
// The overlay's media and music (docs/home-overlay.md, Media).
pub use media_service::{create_media_service, MediaNative, MediaService, MediaServiceDeps};
pub use music_library::{clear_music_cache, list_music, scan_music, MUSIC_EXTENSIONS};
pub use music_protocol::{
    create_music_handler, music_track_url, register_music_protocol, MusicProtocolDeps,
    MUSIC_SCHEME, MUSIC_SCHEME_NAME,
};
pub use playlist::*;
