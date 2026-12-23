use std::fmt;

use dioxus::prelude::*;
use playout_shared::types::{Platform, PlatformKind};

use crate::cx;
use crate::i18n::use_t;
use crate::icons::ArrowBigUp;
use crate::lib::badge::{badge_color, badge_glyph, BadgeGlyph};
use crate::lib::system_logos::system_logo;

/// `PlatformBadgeProps.size`: sm = 24u (row headers), md = 36u (cards, default), lg = 48u, or any CSS length
/// (`size: "2.4rem"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum PlatformBadgeSize {
    Sm,
    #[default]
    Md,
    Lg,
    Css(String),
}

impl PlatformBadgeSize {
    pub fn as_str(&self) -> &str {
        match self {
            PlatformBadgeSize::Sm => "sm",
            PlatformBadgeSize::Md => "md",
            PlatformBadgeSize::Lg => "lg",
            PlatformBadgeSize::Css(length) => length,
        }
    }

    /// The class of a preset that is not the default size.
    fn preset_class(&self) -> Option<&'static str> {
        match self {
            PlatformBadgeSize::Sm => Some("badge--sm"),
            PlatformBadgeSize::Lg => Some("badge--lg"),
            PlatformBadgeSize::Md | PlatformBadgeSize::Css(_) => None,
        }
    }

    /// The inline `width` and `height` of a size that is no preset.
    fn css_box(&self) -> Option<String> {
        match self {
            PlatformBadgeSize::Css(length) => Some(format!("width: {length}; height: {length};")),
            _ => None,
        }
    }
}

impl From<&str> for PlatformBadgeSize {
    fn from(size: &str) -> Self {
        match size {
            "sm" => PlatformBadgeSize::Sm,
            "md" => PlatformBadgeSize::Md,
            "lg" => PlatformBadgeSize::Lg,
            length => PlatformBadgeSize::Css(length.to_string()),
        }
    }
}

impl From<String> for PlatformBadgeSize {
    fn from(size: String) -> Self {
        size.as_str().into()
    }
}

impl fmt::Display for PlatformBadgeSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct PlatformBadgeProps {
    /// The platform row (icon slug + name).
    #[props(default)]
    pub platform: Option<Platform>,
    /// Explicit slug when no Platform row is at hand.
    #[props(default)]
    pub icon: Option<String>,
    /// An emulation system's id when no Platform row is at hand: its logo is shown when it has one.
    #[props(default)]
    pub system_id: Option<String>,
    /// Name for the letter fallback and the tooltip.
    #[props(default)]
    pub name: Option<String>,
    #[props(default, into)]
    pub size: PlatformBadgeSize,
    #[props(default)]
    pub class: Option<String>,
    /// The inline style (`style?: CSSProperties`), as CSS text: it comes last, so it wins.
    #[props(default)]
    pub style: Option<String>,
}

/// Round platform / store badge: a brand glyph (simple-icons path), our own original Xbox / Nintendo marks,
/// a lucide icon, or the platform's initial letter (resolution in lib/badge.rs). Memoised (as every Dioxus component
/// is): every GameCard carries one and the glyph lookup must not re-run for cards whose props did not change.
#[component]
pub fn PlatformBadge(props: PlatformBadgeProps) -> Element {
    let PlatformBadgeProps {
        platform,
        icon,
        system_id,
        name,
        size,
        class,
        style,
    } = props;
    let platform = platform.as_ref();
    let slug = icon.or_else(|| platform.map(|p| p.icon.clone()));
    let label = name
        .or_else(|| platform.map(|p| p.name.clone()))
        .or_else(|| slug.clone())
        .unwrap_or_default();
    let style = style.unwrap_or_default();
    // An emulation system with a logo: the logo on a light plate (the logos are made for a light background).
    let logo_system = match platform {
        Some(platform) if platform.kind == PlatformKind::System => Some(platform.id.as_str()),
        Some(_) => None,
        None => system_id.as_deref(),
    };
    if let Some(logo) = system_logo(logo_system) {
        let height = match &size {
            PlatformBadgeSize::Sm => "var(--icon-md)",
            PlatformBadgeSize::Lg => "4.8rem",
            PlatformBadgeSize::Md => "var(--badge-size)",
            PlatformBadgeSize::Css(length) => length.as_str(),
        };
        let class = cx!("badge", "badge--logo", class);
        return rsx! {
            span {
                class: "{class}",
                style: "--plate-h: {height}; {style}",
                role: "img",
                aria_label: "{label}",
                title: "{label}",
                img { class: "badge__logo", src: "{logo}", alt: "", draggable: "false" }
            }
        };
    }
    let glyph = badge_glyph(slug.as_deref(), Some(&label));
    let background = badge_color(slug.as_deref(), &glyph);
    let css_box = size.css_box().unwrap_or_default();
    let class = cx!("badge", size.preset_class(), class);
    rsx! {
        span {
            class: "{class}",
            style: "background: {background}; {css_box} {style}",
            role: "img",
            aria_label: "{label}",
            title: "{label}",
            {render_glyph(glyph)}
        }
    }
}

fn render_glyph(glyph: BadgeGlyph) -> Element {
    match glyph {
        BadgeGlyph::Simple { path, .. } => rsx! {
            svg { class: "badge__glyph", "viewBox": "0 0 24 24", "aria-hidden": "true",
                path { "d": "{path}" }
            }
        },
        BadgeGlyph::Lucide { icon: Icon } => rsx! {
            Icon {
                class: "badge__glyph",
                style: "fill: none;",
                stroke_width: 2.25,
                aria_hidden: "true",
            }
        },
        // Original mark: two rounded strokes crossing inside a ring (not the trademarked sphere logo).
        BadgeGlyph::Xbox => rsx! {
            svg {
                class: "badge__glyph",
                "viewBox": "0 0 24 24",
                "aria-hidden": "true",
                style: "fill: none;",
                circle {
                    "cx": "12",
                    "cy": "12",
                    "r": "9.5",
                    "stroke": "currentColor",
                    "stroke-width": "1.6",
                    "opacity": "0.55",
                }
                path {
                    "d": "M7.5 7.5 16.5 16.5M16.5 7.5 7.5 16.5",
                    "stroke": "currentColor",
                    "stroke-width": "2.6",
                    "stroke-linecap": "round",
                }
            }
        },
        // Original mark: a bold N on the disc, the same chrome as every other badge (no Nintendo logo).
        BadgeGlyph::Nintendo => rsx! {
            svg { class: "badge__glyph", "viewBox": "0 0 24 24", "aria-hidden": "true",
                path { "d": "M6 19V5h3l6 9V5h3v14h-3L9 10v9Z", "fill": "currentColor" }
            }
        },
        BadgeGlyph::Letter { letter } => rsx! {
            span { class: "badge__letter", "{letter}" }
        },
    }
}

/// The Recomp badge: stands in for the platform's badge on a game played from its recompilation (shared recomp_play
/// recomp_to_play): the UP mark recompilations have on the game page, on the accent colour, in the same round chrome.
#[component]
pub fn RecompBadge(
    #[props(default, into)] size: PlatformBadgeSize,
    #[props(default)] class: Option<String>,
) -> Element {
    let t = use_t();
    let class = cx!("badge", "badge--recomp", size.preset_class(), class);
    rsx! {
        span {
            class: "{class}",
            style: size.css_box(),
            role: "img",
            aria_label: t.t("components.recompBadge.label"),
            title: t.t("components.recompBadge.title"),
            ArrowBigUp {
                class: "badge__glyph",
                style: "fill: none;",
                stroke_width: 2.25,
                aria_hidden: "true",
            }
        }
    }
}
