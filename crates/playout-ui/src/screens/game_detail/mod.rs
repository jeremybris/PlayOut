// <generated-mods> (keep this block; module list is generated)
pub mod achievements_list;
pub mod achievements_stat;
pub mod action_bar;
pub mod creator_button;
pub mod feature_grid;
pub mod features;
pub mod game_detail;
pub mod game_edit_sheet;
pub mod genres_tags_field;
pub mod launch_options_section;
pub mod pc_save_folder_row;
pub mod play_menu;
pub mod players_stat;
pub mod screenshot_viewer;
pub mod similar_menu;
pub mod steam_links;
pub mod steam_links_grid;
pub mod steam_screenshots;
pub mod upgrade_menu;
pub mod use_tab_choice_active;
pub mod web_viewer;
#[cfg(test)]
mod achievements_stat_tests;
#[cfg(test)]
mod feature_grid_tests;
#[cfg(test)]
mod game_edit_sheet_tests;
#[cfg(test)]
mod launch_options_section_tests;
#[cfg(test)]
mod pc_save_folder_row_tests;
#[cfg(test)]
mod steam_links_grid_tests;
// </generated-mods>

/// Game detail modal (ui-detail). App renders `GameDetailModal { game_id, on_close }` from the modal stack.
pub use game_detail::{GameDetailModal, GameDetailModalProps};
