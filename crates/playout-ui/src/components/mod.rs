// <generated-mods> (keep this block; module list is generated)
pub mod button;
pub mod button_hints;
pub mod chip;
pub mod confirm_dialog;
pub mod console_icon;
#[cfg(test)]
mod console_icon_tests;
pub mod controls_icon;
#[cfg(test)]
mod controls_icon_tests;
pub mod cover_menu;
#[cfg(test)]
mod cover_menu_tests;
pub mod difficulty_icon;
pub mod divider;
pub mod download_queue_list;
pub mod empty_state;
pub mod era_icon;
pub mod game_card;
#[cfg(test)]
mod game_card_tests;
pub mod genre_icon;
#[cfg(test)]
mod genre_icon_tests;
pub mod hltb_clock;
#[cfg(test)]
mod hltb_clock_tests;
pub mod icon_button;
pub mod launch_chooser;
#[cfg(test)]
mod launch_chooser_tests;
pub mod launch_error_dialog;
pub mod menu_item;
pub mod modal;
pub mod on_screen_keyboard;
pub mod option_menus;
pub mod pc_save_conflict_dialog;
pub mod pill;
pub mod platform_badge;
pub mod players_art;
pub mod review_star_icon;
#[cfg(test)]
mod review_star_icon_tests;
pub mod row;
pub mod row_track;
pub mod scan_bars;
pub mod select_field;
pub mod select_menu_placement;
pub mod settings_tab_icon;
pub mod similar_icon;
pub mod size_pie;
#[cfg(test)]
mod size_pie_tests;
pub mod slider;
pub mod sort_icon;
#[cfg(test)]
mod sort_icon_tests;
pub mod spinner;
pub mod star_rating;
pub mod stat;
pub mod store_icon;
#[cfg(test)]
mod store_icon_tests;
pub mod text_field;
pub mod toast;
pub mod toggle;
pub mod windowed_cards;
// </generated-mods>

// Not a port of a file: the guard for promises that outlive their component (see alive.rs).
mod alive;

// The UI foundation components. Screens may import from here or from the individual files.
// Focus key helpers live in lib/focus_keys.rs and badge resolution in lib/badge.rs.
//
// Beyond the original's list: a component's own prop enums, which were string unions written inline there.
pub use button::{Button, ButtonProps, ButtonSize, ButtonVariant};
pub use button_hints::{ButtonHints, ButtonHintsProps, Hint, HintButton};
pub use chip::{Chip, ChipProps};
pub use confirm_dialog::{ConfirmDialog, ConfirmDialogProps};
pub use divider::{Divider, DividerProps};
pub use empty_state::{EmptyState, EmptyStateProps};
pub use game_card::{AddGamesTile, AddGamesTileProps, GameCard, GameCardProps};
pub use icon_button::{
    IconButton, IconButtonProps, IconButtonShape, IconButtonSize, IconButtonVariant,
};
pub use launch_error_dialog::{LaunchErrorDialog, LaunchErrorDialogProps};
pub use menu_item::{Menu, MenuItem, MenuItemProps, MenuProps};
pub use modal::{Modal, ModalProps, ModalSize};
pub use on_screen_keyboard::{OnScreenKeyboard, OnScreenKeyboardProps};
pub use pill::{Pill, PillDivider, PillProps, PillSize, PillVariant};
pub use platform_badge::{PlatformBadge, PlatformBadgeProps, PlatformBadgeSize};
pub use row::{Row, RowProps};
pub use select_field::{
    SelectField, SelectFieldDirection, SelectFieldProps, SelectFieldVariant, SelectOption,
};
pub use slider::{Slider, SliderProps};
pub use spinner::{Spinner, SpinnerProps, SpinnerSize};
pub use stat::{Stat, StatProps};
pub use text_field::{TextField, TextFieldProps};
pub use toast::{Toast, ToastHost, ToastProps};
pub use toggle::{Toggle, ToggleProps};
