// <generated-mods> (keep this block; module list is generated)
pub mod active_players;
pub mod art_bench;
pub mod art_ids;
pub mod art_progress;
pub mod candidate_match;
pub mod cover_lane;
pub mod credential_check;
pub mod direct_art;
pub mod epic_sizes;
pub mod gmr;
pub mod gog_api;
pub mod hltb;
pub mod hltb_times;
pub mod http;
pub mod igdb;
pub mod igdb_login;
pub mod image_cache;
pub mod image_sniff;
pub mod launchbox_players;
pub mod local_art;
pub mod media_batch;
pub mod metadata_service;
pub mod missing_art;
pub mod platform_ids;
pub mod review_scores;
pub mod screenscraper;
pub mod screenshot_mirror;
pub mod steam_screenshots;
pub mod steam_store;
pub mod steam_tags;
pub mod steamcharts;
pub mod steamgriddb;
pub mod store_sizes;
pub mod test_helpers;
pub mod thegamesdb;
pub mod types;
#[cfg(test)]
mod active_players_tests;
#[cfg(test)]
mod art_ids_tests;
#[cfg(test)]
mod art_progress_tests;
#[cfg(test)]
mod candidate_match_tests;
#[cfg(test)]
mod credential_check_tests;
#[cfg(test)]
mod epic_sizes_tests;
#[cfg(test)]
mod gmr_tests;
#[cfg(test)]
mod gog_api_live_tests;
#[cfg(test)]
mod gog_api_tests;
#[cfg(test)]
mod hltb_tests;
#[cfg(test)]
mod hltb_times_tests;
#[cfg(test)]
mod http_tests;
#[cfg(test)]
mod igdb_login_tests;
#[cfg(test)]
mod igdb_tests;
#[cfg(test)]
mod image_cache_tests;
#[cfg(test)]
mod image_sniff_tests;
#[cfg(test)]
mod launchbox_players_tests;
#[cfg(test)]
mod media_batch_tests;
#[cfg(test)]
mod metadata_service_bench_tests;
#[cfg(test)]
mod metadata_service_game_database_tests;
#[cfg(test)]
mod metadata_service_missing_art_tests;
#[cfg(test)]
mod metadata_service_tests;
#[cfg(test)]
mod platform_ids_tests;
#[cfg(test)]
mod review_scores_tests;
#[cfg(test)]
mod screenscraper_tests;
#[cfg(test)]
mod screenshot_mirror_tests;
#[cfg(test)]
mod steam_screenshots_tests;
#[cfg(test)]
mod steam_storage_tests;
#[cfg(test)]
mod steam_store_live_tests;
#[cfg(test)]
mod steam_store_tests;
#[cfg(test)]
mod steam_tags_tests;
#[cfg(test)]
mod steamcharts_tests;
#[cfg(test)]
mod steamgriddb_tests;
#[cfg(test)]
mod store_sizes_tests;
#[cfg(test)]
mod thegamesdb_tests;
// </generated-mods>

// Scrapers module entry point (docs/ARCHITECTURE.md §4.6): the metadata service, the image cache shared with the
// media:// protocol handler, and the keyless store/completion-time helpers.
pub use gog_api::{gog_product_id_of, GOG_SCRAPER};
pub use hltb::{hltb_lookup, HltbTimes};
pub use image_cache::{
    create_image_cache, safe_game_id, CreateImageCacheDeps, ImageCache, MEDIA_SCHEME,
    MEDIA_URL_PREFIX,
};
pub use metadata_service::{create_metadata_service, MetadataServiceOptions};
pub use steam_store::{
    steam_achievements, steam_app_id_of, steam_current_players, STEAM_STORE_SCRAPER,
};
pub use types::{MediaPolicy, MetadataDeps, MetadataService, ScrapedMedia, ScrapedResult, Scraper};
