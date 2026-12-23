//! The Add Games modal (ui-detail). App renders `AddGamesModal { on_close }` from the modal stack.

// <generated-mods> (keep this block; module list is generated)
pub mod add_games;
pub mod keys;
pub mod rom_folder_step;
pub mod source_card;
// </generated-mods>

// Not a port of a file: the guard for promises that outlive their component (see alive.rs).
mod alive;

pub use self::add_games::{AddGamesModal, AddGamesModalProps};
