//! The icons of Filters > Genre: the port of GenreIcon.tsx.

use std::sync::LazyLock;

use dioxus::prelude::*;
use indexmap::IndexMap;

use crate::assets::css_url;
use crate::icons::{
    Atom, Award, Bomb, BookOpen, Bot, Brain, Building2, Camera, Car, Castle, ChessKnight,
    CircleHelp, ClipboardList, Coffee, Cog, Compass, Crosshair, Dices, FingerprintPattern, Flag,
    Footprints, Gauge, Gift, Globe, Grid3x3, Hammer, Hourglass, IconProps, Joystick, Landmark,
    Laugh, Leaf, Lightbulb, LucideIcon, Map as MapIcon, MessagesSquare, Milestone, Mountain,
    MousePointerClick, Orbit, Pickaxe, Plane, Puzzle, RefreshCw, Repeat, Rocket, ScanSearch,
    Shield, Shovel, Shuffle, Skull, Smile, Split, Swords, Target, Tent, Users, VenetianMask,
    Volleyball, WandSparkles, Wrench, Zap,
};
use crate::lib::genre_pictures::{genre_picture, GenrePictureKind};

/// Roguelike: a tombstone circled by "try again" arrows, drawn like the lucide icons (the picture the user found is a
/// watermarked stock preview, so it is drawn here instead). It takes a class only, like the original.
#[allow(non_snake_case)]
fn Roguelike(props: IconProps) -> Element {
    rsx! {
        svg {
            class: props.class,
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            path { d: "M9 16.5V10a3 3 0 0 1 6 0v6.5" }
            path { d: "M7.5 16.5h9" }
            path { d: "M12 11v3M10.75 12.25h2.5" }
            path { d: "M4.2 9.5A8 8 0 0 1 17.5 5.2" }
            path { d: "M17.6 2.4v2.9h-2.9" }
            path { d: "M19.8 14.5A8 8 0 0 1 6.5 18.8" }
            path { d: "M6.4 21.6v-2.9h2.9" }
        }
    }
}

/// Filters > Genre's line icon per choice (lib/steam_tags.rs TAG_FILTERS ids). The genres no line icon fits use the
/// user's pictures instead (lib/genre_pictures.rs).
pub static GENRE_LINE_ICONS: LazyLock<IndexMap<&'static str, LucideIcon>> = LazyLock::new(|| {
    IndexMap::from([
        ("action", Zap as LucideIcon),
        ("action rpg", Swords as LucideIcon),
        ("adventure", Compass as LucideIcon),
        ("board game", Dices as LucideIcon),
        ("building", Hammer as LucideIcon),
        ("casual", Coffee as LucideIcon),
        ("choices matter", Split as LucideIcon),
        ("choose your own adventure", Milestone as LucideIcon),
        ("city builder", Building2 as LucideIcon),
        ("classic", Award as LucideIcon),
        ("destruction", Bomb as LucideIcon),
        ("detective", FingerprintPattern as LucideIcon),
        ("difficult", Mountain as LucideIcon),
        ("driving", Car as LucideIcon),
        ("exploration", MapIcon as LucideIcon),
        ("family friendly", Smile as LucideIcon),
        ("fantasy", WandSparkles as LucideIcon),
        ("fast-paced", Gauge as LucideIcon),
        ("flight", Plane as LucideIcon),
        ("fps", Crosshair as LucideIcon),
        ("free to play", Gift as LucideIcon),
        ("funny", Laugh as LucideIcon),
        ("futuristic", Bot as LucideIcon),
        ("hidden object", ScanSearch as LucideIcon),
        ("historical", Landmark as LucideIcon),
        ("horror", Skull as LucideIcon),
        ("logic", Lightbulb as LucideIcon),
        ("management", ClipboardList as LucideIcon),
        ("massively multiplayer", Users as LucideIcon),
        ("mystery", CircleHelp as LucideIcon),
        ("open world", Globe as LucideIcon),
        ("parkour", Footprints as LucideIcon),
        ("physics", Atom as LucideIcon),
        ("pixel graphics", Grid3x3 as LucideIcon),
        ("point & click", MousePointerClick as LucideIcon),
        ("procedural generation", Shuffle as LucideIcon),
        ("psychological horror", Brain as LucideIcon),
        ("puzzle", Puzzle as LucideIcon),
        ("racing", Flag as LucideIcon),
        ("realistic", Camera as LucideIcon),
        ("relaxing", Leaf as LucideIcon),
        ("remake", RefreshCw as LucideIcon),
        ("replay value", Repeat as LucideIcon),
        ("resource management", Pickaxe as LucideIcon),
        ("retro", Joystick as LucideIcon),
        ("roguelike", Roguelike as LucideIcon),
        ("rpg", Shield as LucideIcon),
        ("sandbox", Shovel as LucideIcon),
        ("science fiction", Rocket as LucideIcon),
        ("simulation", Cog as LucideIcon),
        ("space", Orbit as LucideIcon),
        ("sports", Volleyball as LucideIcon),
        ("stealth", VenetianMask as LucideIcon),
        ("story rich", BookOpen as LucideIcon),
        ("strategy", ChessKnight as LucideIcon),
        ("survival", Tent as LucideIcon),
        ("tactical", Target as LucideIcon),
        ("tower defense", Castle as LucideIcon),
        ("turn-based", Hourglass as LucideIcon),
        ("utilities", Wrench as LucideIcon),
        ("visual novel", MessagesSquare as LucideIcon),
    ])
});

/// A Filters > Genre choice's icon before its name, in the box Platform's console pictures use so the rows line up: a
/// line icon or a black picture drawn in the text colour like Favorites' heart, or a coloured picture as it is (an
/// empty box for a genre without any).
#[component]
pub fn GenreIcon(#[props(into)] genre_id: String) -> Element {
    let line_icon = GENRE_LINE_ICONS.get(genre_id.as_str()).copied();
    let icon = match line_icon {
        Some(Icon) => rsx! { Icon { class: "console-icon__generic genre-icon" } },
        None => match genre_picture(&genre_id) {
            Some(picture) if picture.kind == GenrePictureKind::Mask => rsx! {
                span {
                    class: "console-icon__generic genre-icon genre-icon--mask",
                    mask_image: css_url(&picture.url),
                }
            },
            Some(picture) => rsx! {
                img {
                    class: "genre-icon genre-icon--picture",
                    src: "{picture.url}",
                    alt: "",
                    draggable: "false",
                }
            },
            None => rsx! {},
        },
    };
    rsx! {
        span { class: "console-icon", aria_hidden: "true", {icon} }
    }
}
