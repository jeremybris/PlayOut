//! Filters > Platform's choices above the line: the emulated systems.

use std::collections::HashSet;

use playout_shared::types::{Game, Platform, PlatformKind};

use super::store_filters::{game_family, GameFamily, PlatformKindOf};
use crate::i18n::t;

/// One choice of Filters > Platform: an emulated system (stores and other PC games are its choices below the line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformFilter {
    pub id: String,
    pub label: String,
}

/// Filters > Platform's choices: the emulated systems that have games in `games`, in the platforms' own order, each
/// labelled as its tab was ("SNES"). Stores and plain PC games are below the line (store_filters.rs).
pub fn library_platform_filters(
    games: &[Game],
    platforms: &[Platform],
    label: impl Fn(&str) -> String,
) -> Vec<PlatformFilter> {
    let present: HashSet<&str> = games.iter().map(|g| g.platform_id.as_str()).collect();
    platforms
        .iter()
        .filter(|p| p.kind == PlatformKind::System && present.contains(p.id.as_str()))
        .map(|p| PlatformFilter {
            id: p.id.clone(),
            label: label(&p.id),
        })
        .collect()
}

/// Filters > Platform's "All Platforms": every emulation game (ROMs, whatever their system), that is every game that is
/// neither a store's nor another PC game. Kept in the tab's `platforms` like a platform id; the "*" keeps it apart from
/// every real platform id.
pub const ALL_ROM_PLATFORMS: &str = "*roms";

/// The label of a Filters > Platform choice ("All Platforms" for ALL_ROM_PLATFORMS), in the language shown.
// PORT-NOTE: `ALL_ROM_PLATFORMS_LABEL`, an exported `let` that a language subscription reassigned, is this function: it
// reads the language when it is called, so its answer is never an old one.
pub fn all_rom_platforms_label() -> String {
    t("lib.platforms.all")
}

/// What importing this module did in the renderer (it subscribed the label above to the language).
pub fn init() {
    // Nothing is left to start: all_rom_platforms_label reads the language itself. Kept for `app`'s list of modules.
}

/// Whether a game passes Filters > Platform: any game when nothing is picked, an emulation game for "All Platforms",
/// else a game on one of the picked platforms.
pub fn matches_platform_filter(
    game: &Game,
    picked: &HashSet<String>,
    kind_of: &PlatformKindOf,
) -> bool {
    if picked.is_empty() {
        return true;
    }
    if picked.contains(ALL_ROM_PLATFORMS) && game_family(game, kind_of) == GameFamily::Emulation {
        return true;
    }
    picked.contains(&game.platform_id)
}

/// Filters > Platform after pressing `value`: "All Platforms" is on alone (pressed again: off), and a platform pressed
/// while it is on replaces it; otherwise a platform toggles as every choice does.
pub fn pick_platform(picked: &[String], value: &str) -> Vec<String> {
    let on = picked.iter().any(|id| id == value);
    if value == ALL_ROM_PLATFORMS {
        return if on {
            Vec::new()
        } else {
            vec![value.to_string()]
        };
    }
    let mut platforms: Vec<String> = picked
        .iter()
        .filter(|id| *id != ALL_ROM_PLATFORMS && *id != value)
        .cloned()
        .collect();
    if !on {
        platforms.push(value.to_string());
    }
    platforms
}
