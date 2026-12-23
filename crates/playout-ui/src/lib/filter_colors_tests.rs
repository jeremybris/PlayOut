//! The port of filterColors.test.ts.

use std::collections::HashSet;

use playout_shared::custom_filters::CUSTOM_FILTER_ICONS;

use super::controls::CONTROLS_FILTERS;
use super::filter_colors::{
    all_filter_colors, CONTROLS_COLORS, CUSTOM_FILTER_COLORS, GENRE_COLORS, LOCAL_COLORS,
    MIN_CUSTOM_COLOR_DISTANCE, ONLINE_COLORS,
};
use super::local_multiplayer::{LAN_PARTY, LOCAL_LENGTH_CHOICES, PLAYER_BANDS, SPLIT_SCREEN};
use crate::assets;
use crate::components::genre_icon::GENRE_LINE_ICONS;

/// The red, green and blue of `#rrggbb`, 0 to 1.
fn channels(hex: &str) -> [f64; 3] {
    [1, 3, 5].map(|i| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).expect("hex")) / 255.0)
}

/// A colour in CIELAB (sRGB, D65).
fn lab(hex: &str) -> [f64; 3] {
    let [r, g, b] = channels(hex).map(|c| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    let f = |t: f64| {
        if t > 0.008856 {
            t.cbrt()
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let x = f((0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047);
    let y = f(0.2126 * r + 0.7152 * g + 0.0722 * b);
    let z = f((0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883);
    [116.0 * y - 16.0, 500.0 * (x - y), 200.0 * (y - z)]
}

/// CIE76 Delta E: how far apart two colours look.
fn delta_e(a: &str, b: &str) -> f64 {
    let [l1, a1, b1] = lab(a);
    let [l2, a2, b2] = lab(b);
    ((l1 - l2).powi(2) + (a1 - a2).powi(2) + (b1 - b2).powi(2)).sqrt()
}

#[test]
fn never_uses_one_colour_twice_nor_the_colours_filters_already_has() {
    let colors: Vec<String> = all_filter_colors()
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    assert_eq!(colors.iter().collect::<HashSet<_>>().len(), colors.len());
    // Favorites' red and Recompilations' blue (tokens.css)
    for taken in ["#ff4d5e", "#3a96ff"] {
        assert!(!colors.iter().any(|c| c == taken), "{taken}");
    }
    for c in &colors {
        let digits = c.strip_prefix('#').expect("#rrggbb");
        assert!(
            digits.len() == 6
                && digits
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{c}"
        );
    }
}

#[test]
fn is_light_enough_to_read_on_the_dark_menu() {
    for c in all_filter_colors() {
        let [r, g, b] = channels(c);
        assert!(0.2126 * r + 0.7152 * g + 0.0722 * b > 0.3, "{c}");
    }
}

/// PORT-NOTE: the TypeScript read the genre ids out of GenreIcon.tsx's source; here the table itself is at hand.
#[test]
fn gives_every_genre_drawn_in_the_text_colour_a_colour_line_icons_and_black_pictures() {
    assert!(GENRE_LINE_ICONS.len() > 50);
    for id in GENRE_LINE_ICONS.keys() {
        assert!(GENRE_COLORS.contains_key(id), "{id}");
    }
    let not_slug = regex::Regex::new("[^a-z0-9]+").expect("a regex");
    let slugs: HashSet<String> = GENRE_COLORS
        .keys()
        .map(|id| not_slug.replace_all(id, "-").into_owned())
        .collect();
    let masks: Vec<String> = assets::glob("genre-icons", "mask.png")
        .into_iter()
        .map(|file| file.stem)
        .collect();
    assert!(!masks.is_empty());
    for slug in masks {
        assert!(slugs.contains(&slug), "{slug}");
    }
}

#[test]
fn colours_every_local_multiplayer_online_multiplayer_and_controls_choice() {
    let mut local: Vec<&str> = vec![LAN_PARTY.id, SPLIT_SCREEN.id];
    local.extend(LOCAL_LENGTH_CHOICES.iter().map(|c| c.id));
    local.extend(PLAYER_BANDS.iter().map(|b| b.id));
    for id in local {
        assert!(LOCAL_COLORS.contains_key(id), "{id}");
    }
    for c in CONTROLS_FILTERS {
        assert!(CONTROLS_COLORS.contains_key(c.id), "{}", c.id);
    }
    let mut online: Vec<&str> = ONLINE_COLORS.keys().copied().collect();
    online.sort();
    assert_eq!(online, ["coop", "esports", "mmo", "pvp", "team", "versus"]);
}

#[test]
fn colours_every_custom_filter_icon_each_its_own_none_of_the_other_filters_colours() {
    let mut colored: Vec<&str> = CUSTOM_FILTER_COLORS.keys().copied().collect();
    let mut icons = CUSTOM_FILTER_ICONS.to_vec();
    colored.sort();
    icons.sort();
    assert_eq!(colored, icons);
    let custom: HashSet<&str> = CUSTOM_FILTER_COLORS.values().copied().collect();
    assert_eq!(custom.len(), CUSTOM_FILTER_ICONS.len());
    // The other tables' colours alone (the TypeScript filtered the custom ones out of the whole list first).
    for table in [
        &GENRE_COLORS,
        &ONLINE_COLORS,
        &LOCAL_COLORS,
        &CONTROLS_COLORS,
    ] {
        for color in table.values() {
            assert!(!custom.contains(color), "{color}");
        }
    }
    assert!(!custom.contains(super::filter_colors::HIDDEN_COLOR));
}

#[test]
fn keeps_the_custom_filter_icons_colours_far_enough_apart_that_no_two_look_alike() {
    let entries: Vec<(&str, &str)> = CUSTOM_FILTER_COLORS.iter().map(|(k, v)| (*k, *v)).collect();
    let mut close: Vec<String> = Vec::new();
    for (i, (a, color_a)) in entries.iter().enumerate() {
        for (b, color_b) in &entries[i + 1..] {
            if delta_e(color_a, color_b) < MIN_CUSTOM_COLOR_DISTANCE {
                close.push(format!("{a}/{b}"));
            }
        }
    }
    assert_eq!(close, Vec::<String>::new());
}
