//! The icons of the user's own filters: the port of lib/customFilterIcons.tsx.

use std::sync::LazyLock;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::custom_filters::custom_filter_icon;

use super::filter_colors::CUSTOM_FILTER_COLORS;
use crate::icons::{
    Baby, Bomb, Book, Bookmark, Brain, Calendar, Car, Cat, Clock, Coffee, Crown, Dices, Flag,
    Flame, Gamepad2, Gem, Ghost, Globe, Heart, Joystick, Leaf, LucideIcon, Map as MapIcon, Moon,
    Mountain, Music, Plane, Puzzle, Rocket, Shield, Skull, Snowflake, Sparkles, Star, Sun, Sword,
    Tag, Target, Trophy, Users, Zap,
};

/// The lucide icon of each shared custom_filters CUSTOM_FILTER_ICONS id.
pub static CUSTOM_FILTER_ICON_COMPONENTS: LazyLock<IndexMap<&'static str, LucideIcon>> =
    LazyLock::new(|| {
        IndexMap::from([
            ("star", Star as LucideIcon),
            ("heart", Heart as LucideIcon),
            ("bookmark", Bookmark as LucideIcon),
            ("flame", Flame as LucideIcon),
            ("trophy", Trophy as LucideIcon),
            ("crown", Crown as LucideIcon),
            ("gem", Gem as LucideIcon),
            ("rocket", Rocket as LucideIcon),
            ("sword", Sword as LucideIcon),
            ("shield", Shield as LucideIcon),
            ("skull", Skull as LucideIcon),
            ("ghost", Ghost as LucideIcon),
            ("puzzle", Puzzle as LucideIcon),
            ("gamepad", Gamepad2 as LucideIcon),
            ("joystick", Joystick as LucideIcon),
            ("car", Car as LucideIcon),
            ("plane", Plane as LucideIcon),
            ("music", Music as LucideIcon),
            ("book", Book as LucideIcon),
            ("coffee", Coffee as LucideIcon),
            ("moon", Moon as LucideIcon),
            ("sun", Sun as LucideIcon),
            ("leaf", Leaf as LucideIcon),
            ("zap", Zap as LucideIcon),
            ("target", Target as LucideIcon),
            ("flag", Flag as LucideIcon),
            ("map", MapIcon as LucideIcon),
            ("globe", Globe as LucideIcon),
            ("users", Users as LucideIcon),
            ("baby", Baby as LucideIcon),
            ("clock", Clock as LucideIcon),
            ("calendar", Calendar as LucideIcon),
            ("tag", Tag as LucideIcon),
            ("sparkles", Sparkles as LucideIcon),
            ("snowflake", Snowflake as LucideIcon),
            ("mountain", Mountain as LucideIcon),
            ("dices", Dices as LucideIcon),
            ("brain", Brain as LucideIcon),
            ("bomb", Bomb as LucideIcon),
            ("cat", Cat as LucideIcon),
        ])
    });

/// A custom filter's icon, drawn in its own colour (an unknown icon id draws the default icon).
#[component]
pub fn CustomFilterIconView(
    #[props(into)] icon: String,
    #[props(default, into)] class: Option<String>,
) -> Element {
    let id = custom_filter_icon(&icon).as_str();
    let Icon = CUSTOM_FILTER_ICON_COMPONENTS[id];
    let color = CUSTOM_FILTER_COLORS[id];
    rsx! {
        Icon { class, style: "color: {color};", aria_hidden: "true" }
    }
}
