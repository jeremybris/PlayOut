//! PlayOut for Android: the JNI side of the native bridge.
//!
//! In the TypeScript build the page reached the shell through `window.PlayOutNative` (the WebView's
//! `addJavascriptInterface(bridge, "PlayOutNative")`), and the shell answered by running JavaScript in the page
//! (`window.__playoutNativeResult(id, answer)`, `window.__playoutNativeEvent(event, payload)`). The Rust backend is
//! not a page: it calls the same two Java methods through JNI ([`JniBridge`], which is the
//! `playout_android::backend::native::AndroidInterface` the real bridge is made over), and the shell answers by
//! calling the native methods exported below.
//!
//! What PlayOutBridge.java needs for that (it is otherwise used as it is; see notes/not-ported/android.md):
//!
//! ```java
//! static { System.loadLibrary("playout_android_jni"); }
//! private native void nativeAttach();                       // in the constructor
//! private native void nativeDetach();                       // in shutdown()
//! private native void nativeResult(int id, String answerJson);       // in deliver(), instead of evaluateJavascript
//! private native void nativeEvent(String event, String payloadJson); // in emit(), instead of evaluateJavascript
//! native boolean nativeKey(int keyCode, int action, int source, int deviceId,
//!         boolean hasDevice, String deviceName, int deviceSources, boolean deviceVirtual);
//! native boolean nativeMotion(int source, int action, int deviceId, boolean hasDevice, String deviceName,
//!         float[] values, float[] flats, boolean hasZ, boolean hasRx);
//! native void nativePadsStart();                            // PadReader.start()
//! native void nativePadsStop();                             // PadReader.stop()
//! native void nativePadRemoved(int deviceId);               // onInputDeviceRemoved
//! ```
//!
//! `values` are `getAxisValue` of [`MOTION_AXES`], in that order; `flats` are `getMotionRange(axis, source).getFlat()`
//! of [`FLAT_AXES`], NaN where the device has no such range.
//!
//! The exports were written against the `jni` crate's API and build for the host; they have not run on a device.

use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jni::objects::{GlobalRef, JFloatArray, JObject, JString, JValue};
use jni::sys::{jboolean, jint, JNI_FALSE, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use parking_lot::Mutex;
use playout_android::backend::native::{
    create_real_native, AndroidInterface, NativeAnswer, NativeError, RealNative,
};
use playout_android::shell::pad_reader::{
    motion_event, KeyInput, MotionInput, PadDevice, PadReader,
};
use serde_json::Value;
use tracing::{error, warn};

/// The shell's side of the bridge, called through JNI: PlayOutBridge.java's `invoke` and `invokeSync`.
pub struct JniBridge {
    vm: JavaVM,
    bridge: GlobalRef,
}

fn failed(method: &str, err: impl std::fmt::Display) -> NativeError {
    NativeError::new(
        "EFAIL",
        format!("{method}: the Android shell could not be called ({err})"),
    )
}

impl JniBridge {
    /// `bridge` is the activity's PlayOutBridge.
    pub fn new(env: &mut JNIEnv<'_>, bridge: &JObject<'_>) -> jni::errors::Result<Self> {
        Ok(Self {
            vm: env.get_java_vm()?,
            bridge: env.new_global_ref(bridge)?,
        })
    }

    fn with_env<T>(
        &self,
        method: &str,
        run: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> jni::errors::Result<T>,
    ) -> Result<T, NativeError> {
        // The backend's worker threads live as long as the process: they stay attached.
        let mut env = self
            .vm
            .attach_current_thread_permanently()
            .map_err(|err| failed(method, err))?;
        let bridge = self.bridge.as_obj();
        let result = env.with_local_frame(16, |env| run(env, bridge));
        result.map_err(|err| {
            // A Java exception left pending would fail every later JNI call of this thread.
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            failed(method, err)
        })
    }
}

impl AndroidInterface for JniBridge {
    fn invoke(&self, id: i64, method: &str, args_json: &str) -> Result<(), NativeError> {
        // The shell's ids are Java ints, as the page's were JavaScript numbers below 2^31.
        let id = jint::try_from(id).map_err(|err| failed(method, err))?;
        self.with_env(method, |env, bridge| {
            let name = env.new_string(method)?;
            let args = env.new_string(args_json)?;
            env.call_method(
                bridge,
                "invoke",
                "(ILjava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Int(id),
                    JValue::Object(&name),
                    JValue::Object(&args),
                ],
            )?;
            Ok(())
        })
    }

    fn invoke_sync(&self, method: &str, args_json: &str) -> Result<String, NativeError> {
        self.with_env(method, |env, bridge| {
            let name = env.new_string(method)?;
            let args = env.new_string(args_json)?;
            let answer = env
                .call_method(
                    bridge,
                    "invokeSync",
                    "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                    &[JValue::Object(&name), JValue::Object(&args)],
                )?
                .l()?;
            let answer = JString::from(answer);
            let text: String = env.get_string(&answer)?.into();
            Ok(text)
        })
    }
}

// --- the shell's answers and events -----------------------------------------------------------------------------

/// `handler.postDelayed`: one thread that runs what is posted, in order, when it is due.
struct Poster {
    jobs: Sender<(Instant, Box<dyn FnOnce() + Send>)>,
}

impl Poster {
    fn new() -> Self {
        let (jobs, posted) = channel::<(Instant, Box<dyn FnOnce() + Send>)>();
        std::thread::Builder::new()
            .name("playout-pads".to_string())
            .spawn(move || {
                while let Ok((due, run)) = posted.recv() {
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    run();
                }
            })
            .expect("a thread for the controllers' send delay");
        Self { jobs }
    }

    fn post_delayed(&self, delay: Duration, run: Box<dyn FnOnce() + Send>) {
        let _ = self.jobs.send((Instant::now() + delay, run));
    }
}

struct Attached {
    native: Arc<RealNative>,
    pads: Arc<PadReader>,
}

static ATTACHED: Mutex<Option<Attached>> = Mutex::new(None);

/// The bridge to the shell, once the activity made its PlayOutBridge (`None` before, and after it was destroyed).
/// The app hands it to `playout_android::boot_with_core`, wrapped in `shell::local::create_local_native` (which keeps
/// file and network calls in Rust).
pub fn native() -> Option<Arc<RealNative>> {
    ATTACHED.lock().as_ref().map(|a| Arc::clone(&a.native))
}

fn attach(env: &mut JNIEnv<'_>, bridge: &JObject<'_>) -> jni::errors::Result<()> {
    let native = create_real_native(Arc::new(JniBridge::new(env, bridge)?));
    let poster = Poster::new();
    let pads = PadReader::new(
        {
            // The controllers' state goes straight to the backend's listeners: no trip through Java.
            let native = Arc::clone(&native);
            Arc::new(move |payload: Value| native.native_event("pads", &payload))
        },
        Arc::new(move |delay, run| poster.post_delayed(delay, run)),
    );
    *ATTACHED.lock() = Some(Attached { native, pads });
    Ok(())
}

fn text(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Option<String> {
    if value.is_null() {
        return None;
    }
    env.get_string(value).ok().map(Into::into)
}

/// `PlayOutBridge.nativeAttach()`: the activity made its bridge.
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativeAttach<'local>(
    mut env: JNIEnv<'local>,
    this: JObject<'local>,
) {
    if let Err(err) = attach(&mut env, &this) {
        error!("android: the bridge could not be attached: {err}");
    }
}

/// `PlayOutBridge.nativeDetach()`: the activity is destroyed; calls still waiting end with "the shell is gone".
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativeDetach<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    *ATTACHED.lock() = None;
}

/// `PlayOutBridge.nativeResult(id, answerJson)`: the answer of an asynchronous call
/// (`window.__playoutNativeResult`).
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativeResult<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    id: jint,
    answer_json: JString<'local>,
) {
    let Some(native) = native() else { return };
    let answer = text(&mut env, &answer_json)
        .and_then(|json| serde_json::from_str::<NativeAnswer>(&json).ok())
        .unwrap_or_else(|| NativeAnswer {
            ok: false,
            value: None,
            code: Some("EFAIL".to_string()),
            message: Some("the Android shell's answer is not JSON".to_string()),
        });
    native.native_result(i64::from(id), answer);
}

/// `PlayOutBridge.nativeEvent(event, payloadJson)`: an event of the shell's own (`window.__playoutNativeEvent`).
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativeEvent<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    event: JString<'local>,
    payload_json: JString<'local>,
) {
    let Some(native) = native() else { return };
    let Some(event) = text(&mut env, &event) else {
        return;
    };
    let payload = text(&mut env, &payload_json)
        .and_then(|json| serde_json::from_str::<Value>(&json).ok())
        .unwrap_or(Value::Null);
    native.native_event(&event, &payload);
}

// --- controllers (shell/pad_reader.rs) --------------------------------------------------------------------------

/// The axes whose values `nativeMotion` is given, in this order.
pub const MOTION_AXES: [i32; 12] = [
    motion_event::AXIS_X,
    motion_event::AXIS_Y,
    motion_event::AXIS_Z,
    motion_event::AXIS_RX,
    motion_event::AXIS_RY,
    motion_event::AXIS_RZ,
    motion_event::AXIS_HAT_X,
    motion_event::AXIS_HAT_Y,
    motion_event::AXIS_LTRIGGER,
    motion_event::AXIS_RTRIGGER,
    motion_event::AXIS_GAS,
    motion_event::AXIS_BRAKE,
];
/// The axes whose dead zones `nativeMotion` is given, in this order (NaN: the device has no such range).
pub const FLAT_AXES: [i32; 6] = [
    motion_event::AXIS_X,
    motion_event::AXIS_Y,
    motion_event::AXIS_Z,
    motion_event::AXIS_RX,
    motion_event::AXIS_RY,
    motion_event::AXIS_RZ,
];

/// An `InputDevice`, as the shell described it with the event.
struct Device {
    name: Option<String>,
    sources: i32,
    is_virtual: bool,
    flats: [f32; 6],
    has_z: bool,
    has_rx: bool,
}

impl PadDevice for Device {
    fn name(&self) -> Option<String> {
        self.name.clone()
    }

    fn sources(&self) -> i32 {
        self.sources
    }

    fn is_virtual(&self) -> bool {
        self.is_virtual
    }

    fn flat(&self, axis: i32, _source: i32) -> Option<f32> {
        let index = FLAT_AXES.iter().position(|a| *a == axis)?;
        Some(self.flats[index]).filter(|flat| !flat.is_nan())
    }

    fn has_axis(&self, axis: i32) -> bool {
        match axis {
            motion_event::AXIS_Z => self.has_z,
            motion_event::AXIS_RX => self.has_rx,
            _ => false,
        }
    }
}

fn pads() -> Option<Arc<PadReader>> {
    ATTACHED.lock().as_ref().map(|a| Arc::clone(&a.pads))
}

fn as_jboolean(value: bool) -> jboolean {
    if value {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// `PadReader.onKey(event)`: true when the key was a controller's (the activity consumes it then).
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativeKey<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    key_code: jint,
    action: jint,
    source: jint,
    device_id: jint,
    has_device: jboolean,
    device_name: JString<'local>,
    device_sources: jint,
    device_virtual: jboolean,
) -> jboolean {
    let Some(pads) = pads() else { return JNI_FALSE };
    let device = (has_device != JNI_FALSE).then(|| Device {
        name: text(&mut env, &device_name),
        sources: device_sources,
        is_virtual: device_virtual != JNI_FALSE,
        flats: [f32::NAN; 6],
        has_z: false,
        has_rx: false,
    });
    as_jboolean(pads.on_key(&KeyInput {
        key_code,
        action,
        source,
        device_id,
        device: device.as_ref().map(|d| d as &dyn PadDevice),
    }))
}

/// `PadReader.onMotion(event)`: true when the event was a joystick's move.
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativeMotion<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    source: jint,
    action: jint,
    device_id: jint,
    has_device: jboolean,
    device_name: JString<'local>,
    values: JFloatArray<'local>,
    flats: JFloatArray<'local>,
    has_z: jboolean,
    has_rx: jboolean,
) -> jboolean {
    let Some(pads) = pads() else { return JNI_FALSE };
    let mut axis_values = [0f32; 12];
    let mut axis_flats = [f32::NAN; 6];
    if env
        .get_float_array_region(&values, 0, &mut axis_values)
        .is_err()
        || env
            .get_float_array_region(&flats, 0, &mut axis_flats)
            .is_err()
    {
        warn!("android: a motion event came without its axis values");
        let _ = env.exception_clear();
        return JNI_FALSE;
    }
    let device = (has_device != JNI_FALSE).then(|| Device {
        name: text(&mut env, &device_name),
        // PadReader.java read a motion event's device for its name and its ranges only.
        sources: source,
        is_virtual: false,
        flats: axis_flats,
        has_z: has_z != JNI_FALSE,
        has_rx: has_rx != JNI_FALSE,
    });
    let axis_value = |axis: i32| {
        MOTION_AXES
            .iter()
            .position(|a| *a == axis)
            .map_or(0.0, |index| axis_values[index])
    };
    as_jboolean(pads.on_motion(&MotionInput {
        source,
        action,
        device_id,
        device: device.as_ref().map(|d| d as &dyn PadDevice),
        axis_value: &axis_value,
    }))
}

/// `PadReader.start()`: PlayOut is in front.
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativePadsStart<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    if let Some(pads) = pads() {
        pads.start();
    }
}

/// `PadReader.stop()`: PlayOut left the front; nothing is held any more.
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativePadsStop<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    if let Some(pads) = pads() {
        pads.stop();
    }
}

/// `PadReader.onInputDeviceRemoved(deviceId)`.
#[no_mangle]
pub extern "system" fn Java_com_playout_app_PlayOutBridge_nativePadRemoved<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    device_id: jint,
) {
    if let Some(pads) = pads() {
        pads.on_input_device_removed(device_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_axes_the_shell_sends_are_the_ones_the_reader_asks_for() {
        use motion_event::*;
        for axis in [
            AXIS_X,
            AXIS_Y,
            AXIS_Z,
            AXIS_RX,
            AXIS_RY,
            AXIS_RZ,
            AXIS_HAT_X,
            AXIS_HAT_Y,
            AXIS_LTRIGGER,
            AXIS_RTRIGGER,
            AXIS_GAS,
            AXIS_BRAKE,
        ] {
            assert!(MOTION_AXES.contains(&axis), "axis {axis}");
        }
        let device = Device {
            name: None,
            sources: 0,
            is_virtual: false,
            flats: [0.1, 0.1, f32::NAN, 0.2, 0.2, f32::NAN],
            has_z: false,
            has_rx: true,
        };
        assert_eq!(device.flat(AXIS_X, 0), Some(0.1));
        assert_eq!(device.flat(AXIS_Z, 0), None);
        assert_eq!(device.flat(AXIS_RY, 0), Some(0.2));
        assert_eq!(device.flat(AXIS_HAT_X, 0), None);
        assert!(device.has_axis(AXIS_RX) && !device.has_axis(AXIS_Z));
    }

    #[test]
    fn posted_work_runs_in_order_when_it_is_due() {
        let poster = Poster::new();
        let (done, seen) = channel();
        let started = Instant::now();
        for n in 0..3 {
            let done = done.clone();
            poster.post_delayed(
                Duration::from_millis(8),
                Box::new(move || done.send(n).unwrap()),
            );
        }
        let order: Vec<i32> = (0..3)
            .map(|_| seen.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(order, [0, 1, 2]);
        assert!(started.elapsed() >= Duration::from_millis(8));
    }

    #[test]
    fn nothing_is_attached_before_the_activity_makes_its_bridge() {
        assert!(native().is_none());
        assert!(pads().is_none());
    }
}
