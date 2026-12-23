//! Platform badge resolution: maps a Platform.icon slug (simple-icons slug or lucide name) to a drawable glyph and a
//! background colour. `PlatformBadge` renders the result. The port of lib/badge.ts.

use crate::icons::simple::{
    SimpleIcon, SI_ANDROID, SI_ATARI, SI_BATTLEDOTNET, SI_COMMODORE, SI_DOLPHIN, SI_EA,
    SI_EPICGAMES, SI_GAMEJOLT, SI_GOGDOTCOM, SI_HUMBLEBUNDLE, SI_ITCHDOTIO, SI_LEGACYGAMES, SI_NEC,
    SI_NVIDIA, SI_ORIGIN, SI_PLAYSTATION, SI_PLAYSTATION2, SI_PLAYSTATION3, SI_PLAYSTATION4,
    SI_PLAYSTATION5, SI_PLAYSTATIONPORTABLE, SI_PLAYSTATIONVITA, SI_RETROACHIEVEMENTS,
    SI_RETROARCH, SI_ROCKSTARGAMES, SI_SEGA, SI_STEAM, SI_UBISOFT,
};
use crate::icons::{
    Box as BoxIcon, Cpu, Disc, Gamepad, Gamepad2, HardDrive, Joystick, Laptop, LucideIcon, Monitor,
    Tv,
};

/// simple-icons slugs that exist in the installed package (16.x); every entry was verified.
const SIMPLE_ICONS: &[(&str, SimpleIcon)] = &[
    ("steam", SI_STEAM),
    ("epicgames", SI_EPICGAMES),
    ("gogdotcom", SI_GOGDOTCOM),
    ("android", SI_ANDROID),
    ("ea", SI_EA),
    ("battledotnet", SI_BATTLEDOTNET),
    ("ubisoft", SI_UBISOFT),
    ("playstation", SI_PLAYSTATION),
    ("playstation2", SI_PLAYSTATION2),
    ("playstation3", SI_PLAYSTATION3),
    ("playstation4", SI_PLAYSTATION4),
    ("playstation5", SI_PLAYSTATION5),
    ("playstationvita", SI_PLAYSTATIONVITA),
    ("playstationportable", SI_PLAYSTATIONPORTABLE),
    ("sega", SI_SEGA),
    ("atari", SI_ATARI),
    ("commodore", SI_COMMODORE),
    ("retroarch", SI_RETROARCH),
    ("nec", SI_NEC),
    ("dolphin", SI_DOLPHIN),
    ("retroachievements", SI_RETROACHIEVEMENTS),
    ("itchdotio", SI_ITCHDOTIO),
    ("humblebundle", SI_HUMBLEBUNDLE),
    ("rockstargames", SI_ROCKSTARGAMES),
    ("origin", SI_ORIGIN),
    ("legacygames", SI_LEGACYGAMES),
    ("gamejolt", SI_GAMEJOLT),
    ("nvidia", SI_NVIDIA),
];

/// lucide names accepted as Platform.icon (kebab-case, as lucide documents them).
const LUCIDE_ICONS: &[(&str, LucideIcon)] = &[
    ("gamepad-2", Gamepad2),
    ("gamepad", Gamepad),
    ("monitor", Monitor),
    ("disc", Disc),
    ("joystick", Joystick),
    ("tv", Tv),
    ("cpu", Cpu),
    ("hard-drive", HardDrive),
    ("laptop", Laptop),
    ("box", BoxIcon),
];

/// Slugs that stand for brands with no simple-icons glyph; drawn with our own generic marks.
const XBOX_SLUGS: &[&str] = &[
    "xbox",
    "microsoft",
    "microsoftstore",
    "windows",
    "windows11",
];
const NINTENDO_PREFIXES: &[&str] = &[
    "nintendo", "nes", "snes", "n64", "gc", "gamecube", "wii", "switch", "gb", "gba", "gbc", "ds",
    "3ds", "nds",
];

/// What a badge draws.
#[derive(Debug, Clone)]
pub enum BadgeGlyph {
    Simple {
        path: &'static str,
        /// The brand colour, without the `#`.
        hex: &'static str,
        title: &'static str,
    },
    Lucide {
        icon: LucideIcon,
    },
    Xbox,
    Nintendo,
    Letter {
        letter: String,
    },
}

fn slug_of(icon: Option<&str>) -> String {
    icon.unwrap_or("").trim().to_lowercase()
}

/// Resolve a Platform.icon slug (or lucide name) to something drawable; `name` feeds the letter fallback.
pub fn badge_glyph(icon: Option<&str>, name: Option<&str>) -> BadgeGlyph {
    let slug = slug_of(icon);
    if !slug.is_empty() {
        let simple = SIMPLE_ICONS.iter().find(|(key, _)| *key == slug);
        if let Some((_, simple)) = simple {
            return BadgeGlyph::Simple {
                path: simple.path,
                hex: simple.hex,
                title: simple.title,
            };
        }
        if XBOX_SLUGS.contains(&slug.as_str()) {
            return BadgeGlyph::Xbox;
        }
        if NINTENDO_PREFIXES.contains(&slug.as_str()) || slug.starts_with("nintendo") {
            return BadgeGlyph::Nintendo;
        }
        let lucide = LUCIDE_ICONS.iter().find(|(key, _)| *key == slug);
        if let Some((_, icon)) = lucide {
            return BadgeGlyph::Lucide { icon: *icon };
        }
    }
    // PORT-NOTE: the first character; `charAt(0)` gave half of one outside the basic plane (an emoji).
    let first = name.unwrap_or(&slug).trim().chars().next();
    match first {
        Some(first) => BadgeGlyph::Letter {
            letter: first.to_uppercase().collect(),
        },
        None => BadgeGlyph::Lucide { icon: Gamepad2 },
    }
}

/// CSS background for a badge: the --badge-<slug> token when defined, else the brand hex, else the control colour.
pub fn badge_color(icon: Option<&str>, glyph: &BadgeGlyph) -> String {
    let fallback = match glyph {
        BadgeGlyph::Xbox => return "var(--badge-xbox)".to_string(),
        BadgeGlyph::Nintendo => return "var(--badge-nintendo)".to_string(),
        BadgeGlyph::Simple { hex, .. } => format!("#{hex}"),
        BadgeGlyph::Lucide { .. } | BadgeGlyph::Letter { .. } => "var(--badge-manual)".to_string(),
    };
    let slug = slug_of(icon);
    if slug.is_empty() {
        return fallback;
    }
    let token: String = slug
        .chars()
        .filter(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
        .collect();
    format!("var(--badge-{token}, {fallback})")
}
