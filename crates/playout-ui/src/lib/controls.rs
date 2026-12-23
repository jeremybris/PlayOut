//! How a game is played: the controls badge and Filters > Controls. The port of lib/controls.ts.

use std::borrow::Borrow;
use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use playout_shared::types::{
    Game, LaunchSpec, SourceId, SteamControlsController, SteamControlsKeyboard,
    SteamControlsLightgun, SteamControlsTouch, SteamControlsVr,
};
use serde::{Deserialize, Serialize};

use crate::i18n::t;

/// How a game is played, for the controls badge on its page (left of the players badge): Steam's controller and VR
/// support (GameMetadata.steamTags.controls, read with the Steam tags, or set by the Edit sheet's Controls rows); a
/// console game (a ROM) plays with a controller; anything else, keyboard and mouse. 'touch' = touch screen only,
/// 'lightgun' = light gun only, 'both' = full controller and full mouse and keyboard support, 'all' = those and VR.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlsKind {
    #[serde(rename = "controller")]
    Controller,
    #[serde(rename = "partial")]
    Partial,
    #[serde(rename = "vr-only")]
    VrOnly,
    #[serde(rename = "vr")]
    Vr,
    #[serde(rename = "keyboard")]
    Keyboard,
    #[serde(rename = "touch")]
    Touch,
    #[serde(rename = "lightgun")]
    Lightgun,
    #[serde(rename = "both")]
    Both,
    #[serde(rename = "all")]
    All,
}

impl ControlsKind {
    /// Every kind, in the original union's order.
    pub const ALL: &'static [ControlsKind] = &[
        ControlsKind::Controller,
        ControlsKind::Partial,
        ControlsKind::VrOnly,
        ControlsKind::Vr,
        ControlsKind::Keyboard,
        ControlsKind::Touch,
        ControlsKind::Lightgun,
        ControlsKind::Both,
        ControlsKind::All,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            ControlsKind::Controller => "controller",
            ControlsKind::Partial => "partial",
            ControlsKind::VrOnly => "vr-only",
            ControlsKind::Vr => "vr",
            ControlsKind::Keyboard => "keyboard",
            ControlsKind::Touch => "touch",
            ControlsKind::Lightgun => "lightgun",
            ControlsKind::Both => "both",
            ControlsKind::All => "all",
        }
    }
}

impl fmt::Display for ControlsKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ControlsKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        ControlsKind::ALL
            .iter()
            .find(|kind| kind.as_str() == value)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("unknown ControlsKind: {value}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Controls {
    pub kind: ControlsKind,
    /// The word on the badge.
    pub label: String,
    /// Its full description (tooltip and screen readers).
    pub text: String,
}

/// One choice of Filters > Controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlsFilter {
    pub id: &'static str,
    label_key: &'static str,
}

impl ControlsFilter {
    /// Its name, read in the language shown.
    pub fn label(&self) -> String {
        t(self.label_key)
    }
}

/// Filters > Controls: its choices, in the menu's order (labels read in the language shown).
pub const CONTROLS_FILTERS: &[ControlsFilter] = &[
    ControlsFilter {
        id: "vr",
        label_key: "lib.controls.filters.vr",
    },
    ControlsFilter {
        id: "controller",
        label_key: "lib.controls.filters.controller",
    },
    ControlsFilter {
        id: "keyboard",
        label_key: "lib.controls.filters.keyboard",
    },
    ControlsFilter {
        id: "touch",
        label_key: "lib.controls.filters.touch",
    },
    ControlsFilter {
        id: "lightgun",
        label_key: "lib.controls.filters.lightgun",
    },
];

pub fn controls_filter_label(id: &str) -> String {
    CONTROLS_FILTERS
        .iter()
        .find(|c| c.id == id)
        .map(|c| c.label())
        .unwrap_or_else(|| id.to_string())
}

/// The Controls filter choices a game falls under, from its controls badge: VR = VR only or VR supported; Controller
/// = full or partial controller support (and every console game); Mouse and Keyboard = keyboard and mouse games, plus
/// those with only partial controller support, full mouse and keyboard support beside the controller or VR as an
/// option, which are played with them too; Touch = games with touch screen support
/// (GameMetadata.steamTags.controls.touch), as well as their other choices (a touch-only game is under Touch alone);
/// Lightgun = games played with a light gun (controls.lightgun), the same way. VR, Touch and Lightgun add to a game's
/// other choices whatever its badge shows (a Full Controller + VR game is under Controller and VR; a console game,
/// whose badge is always Pad, under Controller plus the Lightgun / Touch / VR its Edit sheet rows pick).
pub fn controls_filter_ids(game: &Game) -> Vec<String> {
    filter_ids(game).into_iter().map(str::to_string).collect()
}

fn filter_ids(game: &Game) -> Vec<&'static str> {
    let mut ids = play_ids(kind_of(game)).to_vec();
    if let Some(c) = game
        .metadata
        .steam_tags
        .as_ref()
        .and_then(|tags| tags.controls.as_ref())
    {
        // VR as an option, touch and light gun, on top of how else the game plays.
        if c.vr == Some(SteamControlsVr::Supported) && !ids.contains(&"vr") {
            ids.push("vr");
        }
        if c.touch == Some(SteamControlsTouch::Supported) && !ids.contains(&"touch") {
            ids.push("touch");
        }
        if c.lightgun == Some(SteamControlsLightgun::Supported) && !ids.contains(&"lightgun") {
            ids.push("lightgun");
        }
    }
    ids
}

/// Filters > Controls: the choices (CONTROLS_FILTERS ids, in the menu's order) at least one of these games falls under;
/// the others are not offered.
pub fn library_controls_filters<G: Borrow<Game>>(games: &[G]) -> Vec<String> {
    let mut found: HashSet<&'static str> = HashSet::new();
    for game in games {
        found.extend(filter_ids(game.borrow()));
        if found.len() == CONTROLS_FILTERS.len() {
            break;
        }
    }
    CONTROLS_FILTERS
        .iter()
        .filter(|c| found.contains(c.id))
        .map(|c| c.id.to_string())
        .collect()
}

fn play_ids(kind: ControlsKind) -> &'static [&'static str] {
    match kind {
        ControlsKind::VrOnly => &["vr"],
        ControlsKind::Vr => &["vr", "keyboard"],
        ControlsKind::Controller => &["controller"],
        ControlsKind::Partial => &["controller", "keyboard"],
        ControlsKind::Keyboard => &["keyboard"],
        ControlsKind::Touch => &["touch"],
        ControlsKind::Lightgun => &["lightgun"],
        ControlsKind::Both => &["controller", "keyboard"],
        ControlsKind::All => &["vr", "controller", "keyboard"],
    }
}

/// The badge's kind and the i18n keys of its word and its description.
///
/// PORT-NOTE: game_controls' decision, apart from its translated texts: the filters ask for every game's kind and
/// never show the texts.
fn badge_of(game: &Game) -> (ControlsKind, &'static str, &'static str) {
    const PAD: &str = "lib.controls.badge.pad";
    const VR: &str = "lib.controls.badge.vr";
    if game.source == SourceId::Rom || matches!(game.launch, LaunchSpec::Emulator { .. }) {
        return (ControlsKind::Controller, PAD, "lib.controls.console");
    }
    let c = game
        .metadata
        .steam_tags
        .as_ref()
        .and_then(|tags| tags.controls.clone())
        .unwrap_or_default();
    let vr = c.vr == Some(SteamControlsVr::Supported);
    let keyboard = c.keyboard == Some(SteamControlsKeyboard::Full);
    // VR only (a headset is needed) wins over anything else the entry says.
    if c.vr == Some(SteamControlsVr::Only) {
        return (ControlsKind::VrOnly, VR, "lib.controls.vrOnly");
    }
    if c.controller == Some(SteamControlsController::Full) {
        // Full controller and full mouse and keyboard (the Edit sheet's Full Controller Support + Mouse & Keyboard
        // picks, with VR too: All).
        if keyboard {
            return if vr {
                (
                    ControlsKind::All,
                    "lib.controls.badge.all",
                    "lib.controls.all",
                )
            } else {
                (
                    ControlsKind::Both,
                    "lib.controls.badge.both",
                    "lib.controls.both",
                )
            };
        }
        let text = if vr {
            "lib.controls.fullVr"
        } else {
            "lib.controls.full"
        };
        return (ControlsKind::Controller, PAD, text);
    }
    if c.controller == Some(SteamControlsController::Partial) {
        let text = if vr {
            "lib.controls.partialVr"
        } else {
            "lib.controls.partial"
        };
        return (ControlsKind::Partial, "lib.controls.badge.partial", text);
    }
    if vr {
        return (ControlsKind::Vr, VR, "lib.controls.vrSupported");
    }
    // Touch screen / light gun only (no controller, no VR, no mouse and keyboard picked beside them): with any of
    // those, touch and light gun only add to Filters > Controls. Touch and Lightgun picked together (and nothing else)
    // show Touch, the older of the two badges; the game is still under both filters.
    if c.touch == Some(SteamControlsTouch::Supported) && !keyboard {
        return (
            ControlsKind::Touch,
            "lib.controls.badge.touch",
            "lib.controls.touch",
        );
    }
    if c.lightgun == Some(SteamControlsLightgun::Supported) && !keyboard {
        return (
            ControlsKind::Lightgun,
            "lib.controls.badge.lightgun",
            "lib.controls.lightgun",
        );
    }
    (
        ControlsKind::Keyboard,
        "lib.controls.badge.keyboard",
        "lib.controls.keyboard",
    )
}

fn kind_of(game: &Game) -> ControlsKind {
    badge_of(game).0
}

/// The controls badge of a game.
pub fn game_controls(game: &Game) -> Controls {
    let (kind, label, text) = badge_of(game);
    Controls {
        kind,
        label: t(label),
        text: t(text),
    }
}
