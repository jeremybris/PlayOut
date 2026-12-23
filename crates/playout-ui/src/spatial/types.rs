//! The data types of the focus engine's public API (the exported types of Norigin's `SpatialNavigation.ts` and
//! `useFocusable.ts`).

use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::dom::NodeRef;

/// The parent focus key of every focusable that is not inside a [`FocusContext`](super::FocusContext).
pub const ROOT_FOCUS_KEY: &str = "SN:ROOT";

/// The name of the activation key in the key map (the directions are the other four).
pub const KEY_ENTER: &str = "enter";

/// `'up' | 'down' | 'left' | 'right'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    #[serde(rename = "up")]
    Up,
    #[serde(rename = "down")]
    Down,
    #[serde(rename = "left")]
    Left,
    #[serde(rename = "right")]
    Right,
}

impl Direction {
    /// The four directions, in the order Norigin validates them.
    pub const ALL: [Direction; 4] = [Direction::Down, Direction::Up, Direction::Left, Direction::Right];

    /// The original string: `"up"`, `"down"`, `"left"`, `"right"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Up => "up",
            Direction::Down => "down",
            Direction::Left => "left",
            Direction::Right => "right",
        }
    }

    /// `direction === 'down' || direction === 'up'`.
    pub fn is_vertical(self) -> bool {
        matches!(self, Direction::Up | Direction::Down)
    }
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A string that is none of the four directions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseDirectionError(pub String);

impl fmt::Display for ParseDirectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Invalid direction. You passed: `{}`, but you can use only these: down, up, left, right",
            self.0
        )
    }
}

impl std::error::Error for ParseDirectionError {}

impl FromStr for Direction {
    type Err = ParseDirectionError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "up" => Ok(Direction::Up),
            "down" => Ok(Direction::Down),
            "left" => Ok(Direction::Left),
            "right" => Ok(Direction::Right),
            other => Err(ParseDirectionError(other.to_string())),
        }
    }
}

/// Extra details passed from outside and bounced back to `on_focus` / `on_blur` (`{ source: 'mouse' }`).
///
/// PORT-NOTE: Norigin's type is an open record (`{ event?, nativeEvent?, [key: string]: any }`). The renderer only
/// ever passes and reads `source`; the DOM `event` Norigin's own key listener put in it has no native counterpart.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FocusDetails {
    pub source: Option<String>,
}

impl FocusDetails {
    /// `{ source }`.
    pub fn source(source: impl Into<String>) -> Self {
        Self {
            source: Some(source.into()),
        }
    }
}

/// Where a focusable was when it was last measured. `left` / `top` are page coordinates (see
/// [`BaseWebAdapter`](super::BaseWebAdapter)); `x` / `y` are relative to the parent element.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FocusableComponentLayout {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
    pub x: f64,
    pub y: f64,
    /// The element (Norigin duplicates the node ref in the layout so `onFocus` gets it).
    pub node: Option<NodeRef>,
}

impl FocusableComponentLayout {
    /// `layout.right` (a getter in the original: `left + width`).
    pub fn right(&self) -> f64 {
        self.left + self.width
    }

    /// `layout.bottom` (`top + height`).
    pub fn bottom(&self) -> f64 {
        self.top + self.height
    }

    /// A layout from its page rectangle (`x` / `y` zero, no node): for tests and custom adapters.
    pub fn from_rect(left: f64, top: f64, width: f64, height: f64) -> Self {
        Self {
            left,
            top,
            width,
            height,
            ..Self::default()
        }
    }
}

/// Extra details about pressed keys passed on the key events: key name -> how many keydowns it had (auto-repeat).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyPressDetails {
    pub pressed_keys: HashMap<String, u32>,
}

/// The options of `init()`. The default is Norigin's (everything off, no throttle).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitConfig {
    /// Log what the engine decides (`tracing::debug!`).
    pub debug: bool,
    /// NOT-PORTED: Norigin's canvas overlay; accepted and ignored (see `notes/not-ported/ui_spatial.md`).
    pub visual_debug: bool,
    /// An option of Norigin 1.x (React Native) that 3.x no longer has: accepted and ignored.
    pub native_mode: bool,
    /// Milliseconds between two handled keydowns of the engine's own key listener (0: no throttle).
    pub throttle: u32,
    /// Keep throttling across key releases.
    pub throttle_keypresses: bool,
    /// Measure with `getBoundingClientRect()` instead of the offset chain (deprecated in Norigin).
    pub use_get_bounding_client_rect: bool,
    /// Also move the DOM focus to the focused element.
    pub should_focus_dom_node: bool,
    /// Let key events the engine handles keep their default action.
    pub should_use_native_events: bool,
    /// Right-to-left layout.
    pub rtl: bool,
}

/// The key codes of the engine's own key listener, per key name. An entry is a `KeyboardEvent.code`
/// (`"ArrowLeft"`), a `KeyboardEvent.key`, or a legacy `keyCode` in decimal (`"37"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyMap {
    pub left: Vec<String>,
    pub right: Vec<String>,
    pub up: Vec<String>,
    pub down: Vec<String>,
    pub enter: Vec<String>,
}

impl Default for KeyMap {
    /// `DEFAULT_KEY_MAP`.
    fn default() -> Self {
        let codes = |code: &str, name: &str| vec![code.to_string(), name.to_string()];
        Self {
            left: codes("37", "ArrowLeft"),
            up: codes("38", "ArrowUp"),
            right: codes("39", "ArrowRight"),
            down: codes("40", "ArrowDown"),
            enter: codes("13", "Enter"),
        }
    }
}

impl KeyMap {
    /// The entries in the order of Norigin's default map (the order `findKey` searched them in).
    pub(crate) fn entries(&self) -> [(&'static str, &[String]); 5] {
        [
            ("left", &self.left),
            ("up", &self.up),
            ("right", &self.right),
            ("down", &self.down),
            (KEY_ENTER, &self.enter),
        ]
    }
}

/// `onEnterPress(details)`.
pub type EnterPressHandler = Rc<dyn Fn(KeyPressDetails)>;
/// `onEnterRelease()`.
pub type EnterReleaseHandler = Rc<dyn Fn()>;
/// `onArrowPress(direction, details)`: `false` consumes the press (the engine does not navigate).
pub type ArrowPressHandler = Rc<dyn Fn(Direction, KeyPressDetails) -> bool>;
/// `onArrowRelease(direction)`.
pub type ArrowReleaseHandler = Rc<dyn Fn(Direction)>;
/// `onFocus(layout, details)` and `onBlur(layout, details)`.
pub type FocusHandler = Rc<dyn Fn(FocusableComponentLayout, FocusDetails)>;
/// `onUpdateFocus(focused)` / `onUpdateHasFocusedChild(hasFocusedChild)`: how the engine tells a registration
/// that its state changed.
pub type UpdateFocusHandler = Rc<dyn Fn(bool)>;
/// `onUtterText(text)` of `init()`.
pub type UtterTextHandler = Rc<dyn Fn(String)>;

/// What a [`NextFocusResolver`] is told about each focusable sibling.
#[derive(Clone, Debug, PartialEq)]
pub struct FocusableSibling {
    pub focus_key: String,
    pub layout: FocusableComponentLayout,
}

/// `nextFocusResolver(direction, focusKey, siblings)`: a container's own choice of the next child. The answer is
/// the focus key of one of `siblings`, or `None` to let the search continue at the parent.
///
/// PORT-NOTE: the original handed over, and expected back, the engine's own component records; the records are
/// private here, so a resolver sees each sibling's focus key and layout and answers a focus key.
pub type NextFocusResolver = Rc<dyn Fn(Direction, &str, &[FocusableSibling]) -> Option<String>>;
