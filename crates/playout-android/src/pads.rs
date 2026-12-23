// Controllers: the shell reads them (shell/pad_reader.rs, PadReader.java) and sends their state; the UI's gamepad
// loop reads it from here instead of the web view's own gamepads, which a WebView feeds unreliably.
// (android/web/pads.ts)

use std::sync::Arc;
use std::time::Instant;

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::native::{NativeBridge, Unsubscribe};

/// A pad as the shell sends it (the payload of a "pads" event is `{ pads: NativePad[] }`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NativePad {
    pub id: String,
    pub name: String,
    /// W3C standard-mapping button bits.
    pub buttons: i64,
    pub axes: Vec<f64>,
    /// Left and right trigger, 0..1.
    pub triggers: Vec<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PadsPayload {
    pads: Vec<NativePad>,
}

/// A `GamepadButton`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct GamepadButton {
    pub pressed: bool,
    pub touched: bool,
    pub value: f64,
}

/// A `Gamepad` in the standard mapping, as `navigator.getGamepads()` shows one.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Gamepad {
    pub index: usize,
    pub id: String,
    /// Always 'standard'.
    pub mapping: String,
    pub connected: bool,
    /// Milliseconds since the pads were first listened to (`performance.now()`).
    pub timestamp: f64,
    pub axes: Vec<f64>,
    /// The 17 buttons of the standard mapping.
    pub buttons: Vec<GamepadButton>,
}

/// Where the UI's gamepad loop reads the pads from (`GamepadSource` of renderer/input/gamepad.ts).
pub trait GamepadSource: Send + Sync {
    /// The pads right now, at their index (gaps are `None`).
    fn get_gamepads(&self) -> Vec<Option<Gamepad>>;
    /// Changes whenever every pad's state must be forgotten. Never, here.
    fn epoch(&self) -> u64;
}

#[derive(Default)]
struct State {
    /// The index each pad keeps for as long as PlayOut runs, by the shell's id.
    pad_index: IndexMap<String, usize>,
    pad_list: Vec<Option<Gamepad>>,
}

pub struct NativePads {
    state: Arc<Mutex<State>>,
    real: bool,
    _pads: Unsubscribe,
}

fn read(state: &Mutex<State>, payload: &Value, timestamp: f64) {
    let payload: PadsPayload = serde_json::from_value(payload.clone()).unwrap_or_default();
    let mut state = state.lock();
    let mut next: Vec<Option<Gamepad>> = Vec::new();
    for pad in payload.pads {
        let known = state.pad_index.len();
        let index = *state.pad_index.entry(pad.id.clone()).or_insert(known);
        if next.len() <= index {
            next.resize(index + 1, None);
        }
        let buttons = (0..17)
            .map(|i| {
                let held = (pad.buttons & (1 << i)) != 0;
                let trigger = match i {
                    6 => pad.triggers.first().copied(),
                    7 => pad.triggers.get(1).copied(),
                    _ => None,
                };
                // Math.max: a trigger that is not a number makes the value NaN, as it did.
                let value = trigger.unwrap_or(0.0).max(if held { 1.0 } else { 0.0 });
                let pressed = held || value > 0.5;
                GamepadButton {
                    pressed,
                    touched: pressed || value > 0.0,
                    value,
                }
            })
            .collect();
        next[index] = Some(Gamepad {
            index,
            id: pad.name,
            mapping: "standard".to_string(),
            connected: true,
            timestamp,
            axes: pad.axes,
            buttons,
        });
    }
    state.pad_list = next;
}

/// Listen to the shell's "pads" events.
pub fn create_native_pads(native: &Arc<dyn NativeBridge>) -> Arc<NativePads> {
    let state = Arc::new(Mutex::new(State::default()));
    let started = Instant::now();
    let pads = native.on("pads", {
        let state = Arc::clone(&state);
        Arc::new(move |payload: &Value| {
            read(&state, payload, started.elapsed().as_secs_f64() * 1000.0)
        })
    });
    Arc::new(NativePads {
        state,
        real: native.real(),
        _pads: pads,
    })
}

impl NativePads {
    /// The source to hand to the UI's gamepad loop (`if (native.real) setGamepadSource(...)`): `None` without a
    /// shell (the stand-in sends no pads; the loop keeps reading the web view's).
    pub fn source(self: &Arc<Self>) -> Option<Arc<dyn GamepadSource>> {
        self.real
            .then(|| Arc::clone(self) as Arc<dyn GamepadSource>)
    }
}

impl GamepadSource for NativePads {
    fn get_gamepads(&self) -> Vec<Option<Gamepad>> {
        self.state.lock().pad_list.clone()
    }

    fn epoch(&self) -> u64 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_fake::create_fake_native;
    use serde_json::json;

    #[test]
    fn pads_keep_their_index_and_triggers_carry_their_value() {
        let fake = create_fake_native();
        let native: Arc<dyn NativeBridge> = fake.clone();
        let pads = create_native_pads(&native);
        assert!(pads.get_gamepads().is_empty());
        assert_eq!(pads.epoch(), 0);
        // The stand-in is no shell: the UI keeps its own gamepads.
        assert!(pads.source().is_none());

        fake.emit(
            "pads",
            json!({ "pads": [
                { "id": "pad:7", "name": "Xbox Wireless Controller", "buttons": 0b1000001, "axes": [0.5, -1, 0, 0], "triggers": [0.25, 0.75] },
                { "id": "pad:9", "name": "DualSense", "buttons": 1 << 16, "axes": [0, 0, 0, 0], "triggers": [0, 0] }
            ] }),
        );
        let list = pads.get_gamepads();
        assert_eq!(list.len(), 2);
        let first = list[0].as_ref().unwrap();
        assert_eq!(
            (
                first.index,
                first.id.as_str(),
                first.mapping.as_str(),
                first.connected
            ),
            (0, "Xbox Wireless Controller", "standard", true)
        );
        assert_eq!(first.axes, [0.5, -1.0, 0.0, 0.0]);
        assert_eq!(first.buttons.len(), 17);
        assert_eq!(
            first.buttons[0],
            GamepadButton {
                pressed: true,
                touched: true,
                value: 1.0
            }
        );
        assert_eq!(
            first.buttons[1],
            GamepadButton {
                pressed: false,
                touched: false,
                value: 0.0
            }
        );
        // LT is held as a key: its value is 1 whatever the axis says. RT is pressed by its axis alone.
        assert_eq!(
            first.buttons[6],
            GamepadButton {
                pressed: true,
                touched: true,
                value: 1.0
            }
        );
        assert_eq!(
            first.buttons[7],
            GamepadButton {
                pressed: true,
                touched: true,
                value: 0.75
            }
        );
        assert!(list[1].as_ref().unwrap().buttons[16].pressed);

        // The first pad is gone: the second keeps index 1, with a gap before it. A light trigger is touched only.
        fake.emit(
            "pads",
            json!({ "pads": [{ "id": "pad:9", "name": "DualSense", "buttons": 0, "axes": [], "triggers": [0.2] }] }),
        );
        let list = pads.get_gamepads();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], None);
        let second = list[1].as_ref().unwrap();
        assert_eq!(second.index, 1);
        assert_eq!(
            second.buttons[6],
            GamepadButton {
                pressed: false,
                touched: true,
                value: 0.2
            }
        );
        assert_eq!(second.buttons[7], GamepadButton::default());
        assert!(second.timestamp >= 0.0);

        // Back, and listed after the other: each one at its own index.
        fake.emit(
            "pads",
            json!({ "pads": [
                { "id": "pad:9", "name": "DualSense", "buttons": 0, "axes": [], "triggers": [0, 0] },
                { "id": "pad:7", "name": "Xbox Wireless Controller", "buttons": 0, "axes": [], "triggers": [0, 0] }
            ] }),
        );
        let ids: Vec<String> = pads
            .get_gamepads()
            .into_iter()
            .map(|p| p.unwrap().id)
            .collect();
        assert_eq!(ids, ["Xbox Wireless Controller", "DualSense"]);

        // Nothing held any more (PlayOut left the front), or a payload without pads.
        fake.emit("pads", json!({ "pads": [] }));
        assert!(pads.get_gamepads().is_empty());
        fake.emit("pads", json!({}));
        assert!(pads.get_gamepads().is_empty());
    }
}
