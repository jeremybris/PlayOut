// PadReader.java's logic: controller keys and axes mapped to the W3C standard gamepad layout and sent as "pads"
// events, which is what the UI's gamepad loop already understands (pads.rs reads them).
//
// NOT-PORTED: the intake stays Java. The key and motion events reach an app only through its Activity
// (dispatchKeyEvent / dispatchGenericMotionEvent), which also decides whether the event was consumed, and the
// device list is InputManager's. The Activity hands each event over as the plain values below (`KeyInput`,
// `MotionInput`, `PadDevice`); everything PadReader.java did with them is here. See notes/not-ported/android.md.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::js::json_number;

/// Standard-mapping button indices (bit i of the button mask is button i).
pub mod button {
    pub const A: u32 = 0;
    pub const B: u32 = 1;
    pub const X: u32 = 2;
    pub const Y: u32 = 3;
    pub const LB: u32 = 4;
    pub const RB: u32 = 5;
    pub const LT: u32 = 6;
    pub const RT: u32 = 7;
    pub const SELECT: u32 = 8;
    pub const START: u32 = 9;
    pub const LS: u32 = 10;
    pub const RS: u32 = 11;
    pub const UP: u32 = 12;
    pub const DOWN: u32 = 13;
    pub const LEFT: u32 = 14;
    pub const RIGHT: u32 = 15;
    pub const GUIDE: u32 = 16;
}

/// `android.view.KeyEvent` constants.
pub mod key_event {
    pub const ACTION_DOWN: i32 = 0;
    pub const ACTION_UP: i32 = 1;
    pub const KEYCODE_DPAD_UP: i32 = 19;
    pub const KEYCODE_DPAD_DOWN: i32 = 20;
    pub const KEYCODE_DPAD_LEFT: i32 = 21;
    pub const KEYCODE_DPAD_RIGHT: i32 = 22;
    pub const KEYCODE_BUTTON_A: i32 = 96;
    pub const KEYCODE_BUTTON_B: i32 = 97;
    pub const KEYCODE_BUTTON_X: i32 = 99;
    pub const KEYCODE_BUTTON_Y: i32 = 100;
    pub const KEYCODE_BUTTON_L1: i32 = 102;
    pub const KEYCODE_BUTTON_R1: i32 = 103;
    pub const KEYCODE_BUTTON_L2: i32 = 104;
    pub const KEYCODE_BUTTON_R2: i32 = 105;
    pub const KEYCODE_BUTTON_THUMBL: i32 = 106;
    pub const KEYCODE_BUTTON_THUMBR: i32 = 107;
    pub const KEYCODE_BUTTON_START: i32 = 108;
    pub const KEYCODE_BUTTON_SELECT: i32 = 109;
    pub const KEYCODE_BUTTON_MODE: i32 = 110;
}

/// `android.view.MotionEvent` constants.
pub mod motion_event {
    pub const ACTION_MOVE: i32 = 2;
    pub const AXIS_X: i32 = 0;
    pub const AXIS_Y: i32 = 1;
    pub const AXIS_Z: i32 = 11;
    pub const AXIS_RX: i32 = 12;
    pub const AXIS_RY: i32 = 13;
    pub const AXIS_RZ: i32 = 14;
    pub const AXIS_HAT_X: i32 = 15;
    pub const AXIS_HAT_Y: i32 = 16;
    pub const AXIS_LTRIGGER: i32 = 17;
    pub const AXIS_RTRIGGER: i32 = 18;
    pub const AXIS_GAS: i32 = 22;
    pub const AXIS_BRAKE: i32 = 23;
}

/// `android.view.InputDevice` constants.
pub mod input_device {
    pub const SOURCE_GAMEPAD: i32 = 0x0000_0401;
    pub const SOURCE_JOYSTICK: i32 = 0x0100_0010;
}

pub const SEND_INTERVAL_MS: u64 = 8;

/// What PadReader.java asked of an `InputDevice`.
pub trait PadDevice {
    /// `getName()`.
    fn name(&self) -> Option<String>;
    /// `getSources()`.
    fn sources(&self) -> i32;
    /// `isVirtual()`.
    fn is_virtual(&self) -> bool;
    /// `getMotionRange(axis, source)?.getFlat()`: the axis' dead zone; `None` when the device has no such range.
    fn flat(&self, axis: i32, source: i32) -> Option<f32>;
    /// `getMotionRange(axis) != null`.
    fn has_axis(&self, axis: i32) -> bool;
}

/// A `KeyEvent`, as far as PadReader.java read it.
pub struct KeyInput<'a> {
    pub key_code: i32,
    pub action: i32,
    pub source: i32,
    pub device_id: i32,
    pub device: Option<&'a dyn PadDevice>,
}

/// A `MotionEvent`, as far as PadReader.java read it.
pub struct MotionInput<'a> {
    pub source: i32,
    pub action: i32,
    pub device_id: i32,
    pub device: Option<&'a dyn PadDevice>,
    /// `getAxisValue(axis)`.
    pub axis_value: &'a dyn Fn(i32) -> f32,
}

struct Pad {
    name: String,
    /// Buttons held, from key events.
    keys: u32,
    /// D-pad directions held, from the hat axes.
    hat: u32,
    axes: [f32; 4],
    triggers: [f32; 2],
}

#[derive(Default)]
struct State {
    pads: IndexMap<i32, Pad>,
    send_pending: bool,
    listening: bool,
}

/// `bridge.emit("pads", payload)`.
pub type EmitPads = Arc<dyn Fn(Value) + Send + Sync>;
/// `handler.postDelayed(run, delay)`: run `run` once, after `delay`.
pub type PostDelayed = Arc<dyn Fn(Duration, Box<dyn FnOnce() + Send>) + Send + Sync>;

/// Reads the controllers and sends their state ("pads" events) in the W3C standard gamepad layout. The events are
/// consumed (the `true` answers of `on_key` and `on_motion`): the system would otherwise turn a D-pad press into an
/// arrow key as well, and every press would count twice.
pub struct PadReader {
    emit: EmitPads,
    post_delayed: PostDelayed,
    state: Mutex<State>,
}

fn is_pad_source(source: i32) -> bool {
    (source & input_device::SOURCE_GAMEPAD) == input_device::SOURCE_GAMEPAD
        || (source & input_device::SOURCE_JOYSTICK) == input_device::SOURCE_JOYSTICK
}

fn button_of(key_code: i32) -> Option<u32> {
    use key_event::*;
    Some(match key_code {
        KEYCODE_BUTTON_A => button::A,
        KEYCODE_BUTTON_B => button::B,
        KEYCODE_BUTTON_X => button::X,
        KEYCODE_BUTTON_Y => button::Y,
        KEYCODE_BUTTON_L1 => button::LB,
        KEYCODE_BUTTON_R1 => button::RB,
        KEYCODE_BUTTON_L2 => button::LT,
        KEYCODE_BUTTON_R2 => button::RT,
        KEYCODE_BUTTON_SELECT => button::SELECT,
        KEYCODE_BUTTON_START => button::START,
        KEYCODE_BUTTON_THUMBL => button::LS,
        KEYCODE_BUTTON_THUMBR => button::RS,
        KEYCODE_DPAD_UP => button::UP,
        KEYCODE_DPAD_DOWN => button::DOWN,
        KEYCODE_DPAD_LEFT => button::LEFT,
        KEYCODE_DPAD_RIGHT => button::RIGHT,
        KEYCODE_BUTTON_MODE => button::GUIDE,
        _ => return None,
    })
}

fn pad_of<'a>(
    pads: &'a mut IndexMap<i32, Pad>,
    device: Option<&dyn PadDevice>,
    device_id: i32,
) -> &'a mut Pad {
    pads.entry(device_id).or_insert_with(|| Pad {
        name: device
            .and_then(|d| d.name())
            .unwrap_or_else(|| "Controller".to_string()),
        keys: 0,
        hat: 0,
        axes: [0.0; 4],
        triggers: [0.0; 2],
    })
}

fn axis(event: &MotionInput<'_>, axis: i32) -> f32 {
    let value = (event.axis_value)(axis);
    if let Some(flat) = event.device.and_then(|d| d.flat(axis, event.source)) {
        if value.abs() <= flat {
            return 0.0;
        }
    }
    value
}

fn has_axis(device: Option<&dyn PadDevice>, axis: i32) -> bool {
    device.is_some_and(|d| d.has_axis(axis))
}

/// `Math.round(value * 1000f) / 1000d`, 0 for NaN and the infinities.
fn clean(value: f32) -> Value {
    if value.is_nan() || value.is_infinite() {
        return json!(0);
    }
    // Math.round(float) is floor(x + 0.5) as an int.
    let rounded = (value * 1000.0f32 + 0.5).floor() as i32;
    json_number(f64::from(rounded) / 1000.0)
}

impl PadReader {
    pub fn new(emit: EmitPads, post_delayed: PostDelayed) -> Arc<Self> {
        Arc::new(Self {
            emit,
            post_delayed,
            state: Mutex::new(State::default()),
        })
    }

    /// A reader whose 8 ms send delay runs on `runtime`.
    pub fn on_tokio(emit: EmitPads, runtime: tokio::runtime::Handle) -> Arc<Self> {
        Self::new(
            emit,
            Arc::new(move |delay, run| {
                runtime.spawn(async move {
                    tokio::time::sleep(delay).await;
                    run();
                });
            }),
        )
    }

    /// PlayOut is in front. `true`: it was not listening before (the shell registers its InputDeviceListener then).
    pub fn start(&self) -> bool {
        let mut state = self.state.lock();
        if state.listening {
            return false;
        }
        state.listening = true;
        true
    }

    /// PlayOut left the front: nothing is held any more (the releases will never arrive here). `true`: it was
    /// listening (the shell unregisters its InputDeviceListener then).
    pub fn stop(&self) -> bool {
        let was_listening = {
            let mut state = self.state.lock();
            let was = state.listening;
            state.listening = false;
            state.pads.clear();
            was
        };
        self.send();
        was_listening
    }

    /// A controller's button: recorded and consumed. Anything else (a keyboard, a TV remote) is left to the UI.
    pub fn on_key(self: &Arc<Self>, event: &KeyInput<'_>) -> bool {
        let Some(button) = button_of(event.key_code) else {
            return false;
        };
        let from_pad = is_pad_source(event.source)
            || event
                .device
                .is_some_and(|d| is_pad_source(d.sources()) && !d.is_virtual());
        if !from_pad {
            return false;
        }
        {
            let mut state = self.state.lock();
            let pad = pad_of(&mut state.pads, event.device, event.device_id);
            let bit = 1u32 << button;
            if event.action == key_event::ACTION_DOWN {
                pad.keys |= bit;
            } else if event.action == key_event::ACTION_UP {
                pad.keys &= !bit;
            }
        }
        self.schedule_send();
        true
    }

    /// Sticks, triggers and the hat (the D-pad of most controllers).
    pub fn on_motion(self: &Arc<Self>, event: &MotionInput<'_>) -> bool {
        use motion_event::*;
        if (event.source & input_device::SOURCE_JOYSTICK) != input_device::SOURCE_JOYSTICK
            || event.action != ACTION_MOVE
        {
            return false;
        }
        {
            let mut state = self.state.lock();
            let pad = pad_of(&mut state.pads, event.device, event.device_id);
            pad.axes[0] = axis(event, AXIS_X);
            pad.axes[1] = axis(event, AXIS_Y);
            // The right stick is Z / RZ on most controllers, RX / RY on some.
            let z_axes = has_axis(event.device, AXIS_Z) || !has_axis(event.device, AXIS_RX);
            pad.axes[2] = axis(event, if z_axes { AXIS_Z } else { AXIS_RX });
            pad.axes[3] = axis(event, if z_axes { AXIS_RZ } else { AXIS_RY });
            let value = event.axis_value;
            pad.triggers[0] = value(AXIS_LTRIGGER).max(value(AXIS_BRAKE));
            pad.triggers[1] = value(AXIS_RTRIGGER).max(value(AXIS_GAS));
            let (hat_x, hat_y) = (value(AXIS_HAT_X), value(AXIS_HAT_Y));
            let mut hat = 0u32;
            if hat_y < -0.5 {
                hat |= 1 << button::UP;
            }
            if hat_y > 0.5 {
                hat |= 1 << button::DOWN;
            }
            if hat_x < -0.5 {
                hat |= 1 << button::LEFT;
            }
            if hat_x > 0.5 {
                hat |= 1 << button::RIGHT;
            }
            pad.hat = hat;
        }
        self.schedule_send();
        true
    }

    fn schedule_send(self: &Arc<Self>) {
        {
            let mut state = self.state.lock();
            if state.send_pending {
                return;
            }
            state.send_pending = true;
        }
        let this = Arc::clone(self);
        (self.post_delayed)(
            Duration::from_millis(SEND_INTERVAL_MS),
            Box::new(move || {
                this.state.lock().send_pending = false;
                this.send();
            }),
        );
    }

    fn send(&self) {
        let list: Vec<Value> = self
            .state
            .lock()
            .pads
            .iter()
            .map(|(device_id, pad)| {
                json!({
                    "id": format!("pad:{device_id}"),
                    "name": pad.name,
                    "buttons": pad.keys | pad.hat,
                    "axes": pad.axes.iter().map(|v| clean(*v)).collect::<Vec<_>>(),
                    "triggers": pad.triggers.iter().map(|v| clean(v.clamp(0.0, 1.0))).collect::<Vec<_>>(),
                })
            })
            .collect();
        (self.emit)(json!({ "pads": list }));
    }

    /// `InputDeviceListener.onInputDeviceRemoved`.
    pub fn on_input_device_removed(&self, device_id: i32) {
        let removed = self.state.lock().pads.shift_remove(&device_id).is_some();
        if removed {
            self.send();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Device {
        name: Option<&'static str>,
        sources: i32,
        is_virtual: bool,
        flat: f32,
        axes: Vec<i32>,
    }

    impl PadDevice for Device {
        fn name(&self) -> Option<String> {
            self.name.map(str::to_string)
        }
        fn sources(&self) -> i32 {
            self.sources
        }
        fn is_virtual(&self) -> bool {
            self.is_virtual
        }
        fn flat(&self, axis: i32, _source: i32) -> Option<f32> {
            self.axes.contains(&axis).then_some(self.flat)
        }
        fn has_axis(&self, axis: i32) -> bool {
            self.axes.contains(&axis)
        }
    }

    type Posted = Arc<Mutex<Vec<(Duration, Box<dyn FnOnce() + Send>)>>>;

    fn reader() -> (Arc<PadReader>, Arc<Mutex<Vec<Value>>>, Posted) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let posted: Posted = Arc::new(Mutex::new(Vec::new()));
        let reader = PadReader::new(
            {
                let sent = sent.clone();
                Arc::new(move |payload| sent.lock().push(payload))
            },
            {
                let posted = posted.clone();
                Arc::new(move |delay, run| posted.lock().push((delay, run)))
            },
        );
        (reader, sent, posted)
    }

    fn run_posted(posted: &Posted) {
        let due: Vec<_> = posted.lock().drain(..).collect();
        for (_, run) in due {
            run();
        }
    }

    fn pad() -> Device {
        use motion_event::*;
        Device {
            name: Some("Xbox Wireless Controller"),
            sources: input_device::SOURCE_GAMEPAD | input_device::SOURCE_JOYSTICK,
            is_virtual: false,
            flat: 0.1,
            axes: vec![AXIS_X, AXIS_Y, AXIS_Z, AXIS_RZ],
        }
    }

    fn key(code: i32, action: i32, source: i32, device: Option<&dyn PadDevice>) -> KeyInput<'_> {
        KeyInput {
            key_code: code,
            action,
            source,
            device_id: 7,
            device,
        }
    }

    #[test]
    fn a_controller_s_buttons_are_recorded_consumed_and_sent_once_per_interval() {
        let (reader, sent, posted) = reader();
        let device = pad();
        assert!(reader.start());
        assert!(!reader.start());
        assert!(reader.on_key(&key(
            key_event::KEYCODE_BUTTON_A,
            key_event::ACTION_DOWN,
            input_device::SOURCE_GAMEPAD,
            Some(&device)
        )));
        assert!(reader.on_key(&key(
            key_event::KEYCODE_DPAD_LEFT,
            key_event::ACTION_DOWN,
            input_device::SOURCE_GAMEPAD,
            Some(&device)
        )));
        // Two events, one send, 8 ms later.
        assert_eq!(posted.lock().len(), 1);
        assert_eq!(posted.lock()[0].0, Duration::from_millis(8));
        assert!(sent.lock().is_empty());
        run_posted(&posted);
        assert_eq!(
            *sent.lock(),
            [json!({ "pads": [{
                "id": "pad:7",
                "name": "Xbox Wireless Controller",
                "buttons": (1 << button::A) | (1 << button::LEFT),
                "axes": [0, 0, 0, 0],
                "triggers": [0, 0]
            }] })]
        );
        assert!(reader.on_key(&key(
            key_event::KEYCODE_BUTTON_A,
            key_event::ACTION_UP,
            input_device::SOURCE_GAMEPAD,
            Some(&device)
        )));
        run_posted(&posted);
        assert_eq!(
            sent.lock()[1]["pads"][0]["buttons"],
            json!(1 << button::LEFT)
        );
    }

    #[test]
    fn keys_that_are_no_controller_s_are_left_to_the_ui() {
        let (reader, sent, posted) = reader();
        // Not a controller button.
        assert!(!reader.on_key(&key(
            66,
            key_event::ACTION_DOWN,
            input_device::SOURCE_GAMEPAD,
            None
        )));
        // A TV remote's D-pad: a keyboard source, no device or a device that is no pad.
        const SOURCE_KEYBOARD: i32 = 0x101;
        assert!(!reader.on_key(&key(
            key_event::KEYCODE_DPAD_UP,
            key_event::ACTION_DOWN,
            SOURCE_KEYBOARD,
            None
        )));
        let remote = Device {
            name: None,
            sources: SOURCE_KEYBOARD,
            is_virtual: false,
            flat: 0.0,
            axes: vec![],
        };
        assert!(!reader.on_key(&key(
            key_event::KEYCODE_DPAD_UP,
            key_event::ACTION_DOWN,
            SOURCE_KEYBOARD,
            Some(&remote)
        )));
        // A virtual device that claims to be a pad is not one; a real pad whose event says "keyboard" is.
        let virtual_pad = Device {
            is_virtual: true,
            ..pad()
        };
        assert!(!reader.on_key(&key(
            key_event::KEYCODE_DPAD_UP,
            key_event::ACTION_DOWN,
            SOURCE_KEYBOARD,
            Some(&virtual_pad)
        )));
        assert!(posted.lock().is_empty());
        let nameless = Device {
            name: None,
            ..pad()
        };
        assert!(reader.on_key(&key(
            key_event::KEYCODE_DPAD_UP,
            key_event::ACTION_DOWN,
            SOURCE_KEYBOARD,
            Some(&nameless)
        )));
        run_posted(&posted);
        assert_eq!(sent.lock()[0]["pads"][0]["name"], json!("Controller"));
        assert_eq!(sent.lock()[0]["pads"][0]["buttons"], json!(1 << button::UP));
    }

    #[test]
    fn sticks_triggers_and_the_hat_are_read_from_motion_events() {
        use motion_event::*;
        let (reader, sent, posted) = reader();
        let device = pad();
        let values: HashMap<i32, f32> = HashMap::from([
            (AXIS_X, 0.05),
            (AXIS_Y, -0.123_456),
            (AXIS_Z, 1.0),
            (AXIS_RZ, f32::NAN),
            (AXIS_RX, 0.9),
            (AXIS_LTRIGGER, 0.25),
            (AXIS_BRAKE, 0.75),
            (AXIS_RTRIGGER, 1.5),
            (AXIS_HAT_X, 1.0),
            (AXIS_HAT_Y, -1.0),
        ]);
        let axis_value = |axis: i32| values.get(&axis).copied().unwrap_or(0.0);
        let motion =
            |source: i32, action: i32, device: Option<&'static dyn PadDevice>| MotionInput {
                source,
                action,
                device_id: 3,
                device,
                axis_value: &axis_value,
            };
        // Not a joystick, or not a move: left alone.
        assert!(!reader.on_motion(&motion(0x1002, ACTION_MOVE, None)));
        assert!(!reader.on_motion(&motion(input_device::SOURCE_JOYSTICK, 0, None)));
        let event = MotionInput {
            source: input_device::SOURCE_JOYSTICK,
            action: ACTION_MOVE,
            device_id: 3,
            device: Some(&device),
            axis_value: &axis_value,
        };
        assert!(reader.on_motion(&event));
        run_posted(&posted);
        assert_eq!(
            sent.lock()[0],
            json!({ "pads": [{
                "id": "pad:3",
                "name": "Xbox Wireless Controller",
                "buttons": (1 << button::UP) | (1 << button::RIGHT),
                // X is inside the dead zone; Y is rounded to 3 decimals; RZ is not a number.
                "axes": [0, -0.123, 1, 0],
                // The larger of trigger and pedal, kept within 0..1.
                "triggers": [0.75, 1]
            }] })
        );

        // A controller whose right stick is RX / RY.
        let other = Device {
            axes: vec![AXIS_X, AXIS_Y, AXIS_RX, AXIS_RY],
            ..pad()
        };
        let event = MotionInput {
            device: Some(&other),
            device_id: 4,
            ..event
        };
        assert!(reader.on_motion(&event));
        run_posted(&posted);
        assert_eq!(
            sent.lock()[1]["pads"][1]["axes"],
            json!([0, -0.123, 0.9, 0])
        );
    }

    #[test]
    fn leaving_the_front_and_unplugging_let_go_of_what_was_held() {
        let (reader, sent, posted) = reader();
        let device = pad();
        reader.start();
        reader.on_key(&key(
            key_event::KEYCODE_BUTTON_B,
            key_event::ACTION_DOWN,
            input_device::SOURCE_GAMEPAD,
            Some(&device),
        ));
        run_posted(&posted);
        reader.on_input_device_removed(99);
        assert_eq!(sent.lock().len(), 1);
        reader.on_input_device_removed(7);
        assert_eq!(sent.lock().last(), Some(&json!({ "pads": [] })));
        reader.on_key(&key(
            key_event::KEYCODE_BUTTON_B,
            key_event::ACTION_DOWN,
            input_device::SOURCE_GAMEPAD,
            Some(&device),
        ));
        run_posted(&posted);
        assert!(reader.stop());
        assert!(!reader.stop());
        assert_eq!(sent.lock().last(), Some(&json!({ "pads": [] })));
        assert_eq!(sent.lock().len(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn the_send_delay_runs_on_tokio() {
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let reader = PadReader::on_tokio(
            {
                let sent = sent.clone();
                Arc::new(move |payload| sent.lock().push(payload))
            },
            tokio::runtime::Handle::current(),
        );
        let device = pad();
        reader.on_key(&key(
            key_event::KEYCODE_BUTTON_Y,
            key_event::ACTION_DOWN,
            input_device::SOURCE_GAMEPAD,
            Some(&device),
        ));
        assert!(sent.lock().is_empty());
        tokio::time::sleep(Duration::from_millis(SEND_INTERVAL_MS + 1)).await;
        assert_eq!(sent.lock()[0]["pads"][0]["buttons"], json!(1 << button::Y));
    }
}
