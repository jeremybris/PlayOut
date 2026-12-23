//! Controller glyph hints (components/button_hints.rs): the logical button of a hint and the physical one the user has
//! to press under the current A/B layout.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// 'dpad' = the D-pad's up / down pair, 'rs' = the right stick.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum HintButton {
    A,
    B,
    X,
    Y,
    Lb,
    Rb,
    Lt,
    Rt,
    Start,
    Select,
    Dpad,
    Rs,
}

impl HintButton {
    /// Every value, in the order of the original union.
    pub const ALL: &'static [HintButton] = &[
        HintButton::A,
        HintButton::B,
        HintButton::X,
        HintButton::Y,
        HintButton::Lb,
        HintButton::Rb,
        HintButton::Lt,
        HintButton::Rt,
        HintButton::Start,
        HintButton::Select,
        HintButton::Dpad,
        HintButton::Rs,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            HintButton::A => "a",
            HintButton::B => "b",
            HintButton::X => "x",
            HintButton::Y => "y",
            HintButton::Lb => "lb",
            HintButton::Rb => "rb",
            HintButton::Lt => "lt",
            HintButton::Rt => "rt",
            HintButton::Start => "start",
            HintButton::Select => "select",
            HintButton::Dpad => "dpad",
            HintButton::Rs => "rs",
        }
    }
}

impl fmt::Display for HintButton {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HintButton {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        HintButton::ALL
            .iter()
            .find(|button| button.as_str() == s)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("unknown hint button: {s}"))
    }
}

/// The physical button for a logical hint button. Hints name the standard-layout button ('a' = accept, 'b' = back);
/// with settings.input.swapAB on (Nintendo layout, see input/gamepad.rs) A and B trade places.
pub fn display_button(button: HintButton, swap_ab: bool) -> HintButton {
    match button {
        HintButton::A if swap_ab => HintButton::B,
        HintButton::B if swap_ab => HintButton::A,
        _ => button,
    }
}
