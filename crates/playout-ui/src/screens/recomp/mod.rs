// <generated-mods> (keep this block; module list is generated)
pub mod browse_view;
pub mod exe_list;
pub mod markdown;
pub mod original_image_delete;
pub mod parse_markdown;
pub mod recomp_add_dialog;
pub mod recomp_browser;
pub mod recomp_exe_chooser;
pub mod recomp_held_dialog;
pub mod recomp_image_dialog;
pub mod recomp_page;
pub mod recomp_versions;
pub mod recomp_view;
pub mod release_row;
pub mod version_manager;
pub mod version_view;
#[cfg(test)]
mod browse_view_tests;
#[cfg(test)]
mod parse_markdown_tests;
#[cfg(test)]
mod recomp_view_tests;
#[cfg(test)]
mod version_view_tests;
// </generated-mods>

// The Recompilation page (screens/Recomp): App renders `RecompPage { game_id, focus, on_close }` from the modal stack.

pub use recomp_browser::RecompBrowser;
pub use recomp_held_dialog::RecompHeldDialog;
pub use recomp_image_dialog::RecompImageDialog;
pub use recomp_page::{RecompPage, RecompPageProps};
