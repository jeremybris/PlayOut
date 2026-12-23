// The bridge between PlayOut's Android backend and the Android shell (android/app, PlayOutBridge.java).
//
// Every native feature is one method name with JSON arguments and a JSON answer:
//   native.call("fs.readdir", vec![json!(path)]).await   -> runs on a native worker thread
//   native.call_sync("fs.stat", vec![json!(path)])       -> the answer at once
// A failure is a NativeError carrying Node's `code` (ENOENT, EEXIST, EACCES...), as the shell reports it. Off a
// device the bridge is the in-memory one of native_fake.rs, so the whole Android backend can be developed and tested
// without one.
//
// PORT-NOTE: TypeScript exported one module-level `native`; here every service takes its `Arc<dyn NativeBridge>`
// (PORTING.md: singletons become fields passed as Arc), and `create_native` makes the one the app uses.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    SystemStatusBattery, SystemStatusBluetooth, SystemStatusNetwork, SystemStatusVolume,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;
use tracing::error;

use super::native_fake::create_fake_native;

/// A listener of the shell's own events; it gets the event's payload.
pub type NativeListener = Arc<dyn Fn(&Value) + Send + Sync>;
/// Stops a subscription made with [`NativeBridge::on`].
pub type Unsubscribe = Box<dyn FnOnce() + Send + Sync>;

/// The TypeScript `NativeApi` interface.
#[async_trait]
pub trait NativeBridge: Send + Sync {
    async fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError>;
    fn call_sync(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError>;
    /// Events the shell sends on its own: 'resume', 'pause', 'packages', 'status', 'back', 'key', 'pads', 'storage'.
    fn on(&self, event: &str, listener: NativeListener) -> Unsubscribe;
    /// True on a device, false with the in-memory stand-in.
    fn real(&self) -> bool;
}

/// The name the interface has in TypeScript.
pub use self::NativeBridge as NativeApi;

/// `native.call<T>(method, ...args)`: the answer read as `T`.
pub async fn call_as<T: DeserializeOwned>(
    native: &dyn NativeBridge,
    method: &str,
    args: Vec<Value>,
) -> Result<T, NativeError> {
    decode(method, native.call(method, args).await?)
}

/// `native.callSync<T>(method, ...args)`: the answer read as `T`.
pub fn call_sync_as<T: DeserializeOwned>(
    native: &dyn NativeBridge,
    method: &str,
    args: Vec<Value>,
) -> Result<T, NativeError> {
    decode(method, native.call_sync(method, args)?)
}

// PORT-NOTE: TypeScript cast the answer (`as T`) and failed later, wherever the wrong shape was first used; here an
// answer of the wrong shape fails at the call, with the method's name.
fn decode<T: DeserializeOwned>(method: &str, value: Value) -> Result<T, NativeError> {
    serde_json::from_value(value).map_err(|err| {
        NativeError::new(
            "EFAIL",
            format!("{method}: unexpected answer from the Android shell ({err})"),
        )
    })
}

/// The shell's side of the bridge, as the WebView exposed it to the page (`window.PlayOutNative`): PlayOutBridge.java's
/// two `@JavascriptInterface` entry points. `playout-android-jni` implements it over JNI.
pub trait AndroidInterface: Send + Sync {
    /// Start `method` on a worker thread; the answer arrives through [`RealNative::native_result`] with `id`.
    fn invoke(&self, id: i64, method: &str, args_json: &str) -> Result<(), NativeError>;
    /// Run `method` now and return its answer (a JSON [`NativeAnswer`]).
    fn invoke_sync(&self, method: &str, args_json: &str) -> Result<String, NativeError>;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NativeAnswer {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A failed native call: the shell's message and Node's error code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct NativeError {
    pub code: String,
    pub message: String,
    pub errno: i32,
}

impl NativeError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            errno: -1,
        }
    }
}

/// The value of an answer, or the error it reports (`unwrap` in TypeScript).
pub fn unwrap_answer(answer: NativeAnswer) -> Result<Value, NativeError> {
    if answer.ok {
        return Ok(answer.value.unwrap_or(Value::Null));
    }
    Err(NativeError::new(
        answer
            .code
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "EFAIL".to_string()),
        answer
            .message
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "The Android shell reported an error".to_string()),
    ))
}

/// The listeners of the shell's events, by event name (shared by the real bridge and the stand-in).
#[derive(Default)]
pub(crate) struct NativeListeners {
    next_id: AtomicU64,
    by_event: Arc<Mutex<IndexMap<String, Vec<(u64, NativeListener)>>>>,
}

impl NativeListeners {
    pub(crate) fn on(&self, event: &str, listener: NativeListener) -> Unsubscribe {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.by_event
            .lock()
            .entry(event.to_string())
            .or_default()
            .push((id, listener));
        let by_event = Arc::downgrade(&self.by_event);
        let event = event.to_string();
        Box::new(move || {
            if let Some(by_event) = by_event.upgrade() {
                if let Some(list) = by_event.lock().get_mut(&event) {
                    list.retain(|(other, _)| *other != id);
                }
            }
        })
    }

    /// Call every listener of `event`; one that fails is logged and does not stop the others.
    pub(crate) fn emit(&self, event: &str, payload: &Value) {
        let listeners: Vec<NativeListener> = self
            .by_event
            .lock()
            .get(event)
            .map(|list| list.iter().map(|(_, l)| Arc::clone(l)).collect())
            .unwrap_or_default();
        for listener in listeners {
            if catch_unwind(AssertUnwindSafe(|| listener(payload))).is_err() {
                error!("native event {event}: a listener failed");
            }
        }
    }
}

/// The bridge on a device: calls go to the shell, answers and events come back through `native_result` and
/// `native_event` (the page's `window.__playoutNativeResult` / `window.__playoutNativeEvent`).
pub struct RealNative {
    bridge: Arc<dyn AndroidInterface>,
    next_id: AtomicI64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, NativeError>>>>,
    listeners: NativeListeners,
}

impl RealNative {
    /// Called by the shell with the answer of an asynchronous call.
    pub fn native_result(&self, id: i64, answer: NativeAnswer) {
        let Some(waiting) = self.pending.lock().remove(&id) else {
            return;
        };
        // The caller may have stopped waiting (its future was dropped): nothing to tell then.
        let _ = waiting.send(unwrap_answer(answer));
    }

    /// Called by the shell with an event of its own.
    pub fn native_event(&self, event: &str, payload: &Value) {
        self.listeners.emit(event, payload);
    }
}

#[async_trait]
impl NativeBridge for RealNative {
    async fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resolve, answer) = oneshot::channel();
        self.pending.lock().insert(id, resolve);
        if let Err(err) = self
            .bridge
            .invoke(id, method, &Value::Array(args).to_string())
        {
            self.pending.lock().remove(&id);
            return Err(err);
        }
        match answer.await {
            Ok(result) => result,
            // PORT-NOTE: a promise the shell never answered stayed pending for ever; a bridge that is gone (dropped
            // with the call still waiting) ends the call instead.
            Err(_) => Err(NativeError::new(
                "EFAIL",
                format!("{method}: the Android shell is gone"),
            )),
        }
    }

    fn call_sync(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
        let raw = self
            .bridge
            .invoke_sync(method, &Value::Array(args).to_string())?;
        let answer: NativeAnswer = serde_json::from_str(&raw).map_err(|err| {
            NativeError::new(
                "EFAIL",
                format!("{method}: the Android shell's answer is not JSON ({err})"),
            )
        })?;
        unwrap_answer(answer)
    }

    fn on(&self, event: &str, listener: NativeListener) -> Unsubscribe {
        self.listeners.on(event, listener)
    }

    fn real(&self) -> bool {
        true
    }
}

pub fn create_real_native(bridge: Arc<dyn AndroidInterface>) -> Arc<RealNative> {
    Arc::new(RealNative {
        bridge,
        next_id: AtomicI64::new(1),
        pending: Mutex::new(HashMap::new()),
        listeners: NativeListeners::default(),
    })
}

/// The bridge the app uses (`export const native`): the shell's when there is one, else the in-memory stand-in.
pub fn create_native(bridge: Option<Arc<dyn AndroidInterface>>) -> Arc<dyn NativeBridge> {
    match bridge {
        Some(bridge) => create_real_native(bridge),
        None => create_fake_native(),
    }
}

// --- typed answers of the shell ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeInfo {
    /// versionName of the APK.
    pub version: String,
    pub sdk_int: i64,
    pub model: String,
    pub manufacturer: String,
    /// App-private data (settings, library, media cache).
    pub files_dir: String,
    pub cache_dir: String,
    /// The shared storage root, usually /storage/emulated/0.
    pub external_dir: String,
    /// True on Android TV / Google TV.
    pub tv: bool,
    pub locale: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeApp {
    pub package_name: String,
    pub label: String,
    /// ApplicationInfo.category is CATEGORY_GAME, or the old FLAG_IS_GAME is set.
    pub is_game: bool,
    pub system: bool,
    pub version_name: String,
    pub first_install_time: i64,
    pub last_update_time: i64,
    /// The launcher activity, 'package/activity'.
    pub activity: String,
    /// Has a leanback (TV) banner.
    pub banner: bool,
}

/// `NativeStat.type` / `NativeDirEntry.type`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NativeFileType {
    #[serde(rename = "file")]
    File,
    #[serde(rename = "dir")]
    Dir,
}

impl NativeFileType {
    pub fn as_str(&self) -> &'static str {
        match self {
            NativeFileType::File => "file",
            NativeFileType::Dir => "dir",
        }
    }
}

impl std::str::FromStr for NativeFileType {
    type Err = NativeError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "file" => Ok(NativeFileType::File),
            "dir" => Ok(NativeFileType::Dir),
            other => Err(NativeError::new(
                "EINVAL",
                format!("unknown file type {other}"),
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeStat {
    #[serde(rename = "type")]
    pub type_: NativeFileType,
    pub size: i64,
    pub mtime_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeDirEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub type_: NativeFileType,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeHttpRequest {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<IndexMap<String, String>>,
    /// Request body, base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<i64>,
    /// 'follow' (default) or 'manual'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect: Option<String>,
    /// Save the body to this file instead of returning it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_to: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeHttpResponse {
    pub status: i64,
    pub status_text: String,
    pub url: String,
    pub headers: IndexMap<String, String>,
    /// Response body, base64 ('' with saveTo).
    pub body: String,
}

/// `NativeIntent.extras[].type`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NativeIntentExtraType {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "boolean")]
    Boolean,
    #[serde(rename = "int")]
    Int,
    #[serde(rename = "stringArray")]
    StringArray,
}

impl NativeIntentExtraType {
    pub fn as_str(&self) -> &'static str {
        match self {
            NativeIntentExtraType::String => "string",
            NativeIntentExtraType::Boolean => "boolean",
            NativeIntentExtraType::Int => "int",
            NativeIntentExtraType::StringArray => "stringArray",
        }
    }
}

impl std::str::FromStr for NativeIntentExtraType {
    type Err = NativeError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "string" => Ok(NativeIntentExtraType::String),
            "boolean" => Ok(NativeIntentExtraType::Boolean),
            "int" => Ok(NativeIntentExtraType::Int),
            "stringArray" => Ok(NativeIntentExtraType::StringArray),
            other => Err(NativeError::new(
                "EINVAL",
                format!("unknown extra type {other}"),
            )),
        }
    }
}

/// `NativeIntent.extras[]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeIntentExtra {
    pub name: String,
    #[serde(rename = "type")]
    pub type_: NativeIntentExtraType,
    pub value: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeIntent {
    /// 'package/activity' (the activity may start with '.'), or just 'package' for its launcher activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<String>>,
    /// Intent flag names: ACTIVITY_CLEAR_TASK, ACTIVITY_CLEAR_TOP, ACTIVITY_NO_HISTORY.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extras: Option<Vec<NativeIntentExtra>>,
    /// Grant the receiver read access to `data` (a content:// address of PlayOut's file provider).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_read: Option<bool>,
}

// PORT-NOTE: battery, network, bluetooth and volume have the shapes of SystemStatus (system.rs hands them over as
// they are), so they are those types.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeStatus {
    pub battery: Option<SystemStatusBattery>,
    pub network: SystemStatusNetwork,
    pub bluetooth: SystemStatusBluetooth,
    pub volume: Option<SystemStatusVolume>,
    pub brightness: Option<f64>,
    pub memory_used_mb: Option<f64>,
    pub memory_total_mb: Option<f64>,
}

/// One entry of 'sys.volumes' (inline in TypeScript).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NativeVolume {
    pub path: String,
    pub label: String,
    pub total_bytes: i64,
    pub free_bytes: i64,
    pub removable: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Shell {
        sent: Mutex<Vec<(i64, String, String)>>,
    }

    impl AndroidInterface for Shell {
        fn invoke(&self, id: i64, method: &str, args_json: &str) -> Result<(), NativeError> {
            if method == "boom" {
                return Err(NativeError::new("EFAIL", "the bridge is closed"));
            }
            self.sent
                .lock()
                .push((id, method.to_string(), args_json.to_string()));
            Ok(())
        }

        fn invoke_sync(&self, method: &str, _args_json: &str) -> Result<String, NativeError> {
            Ok(match method {
                "sys.clipboard" => r#"{"ok":true,"value":"copied"}"#.to_string(),
                "fs.stat" => r#"{"ok":false,"code":"ENOENT","message":"ENOENT: no such file or directory, '/x'"}"#
                    .to_string(),
                "bare" => r#"{"ok":false}"#.to_string(),
                _ => "not json".to_string(),
            })
        }
    }

    fn shell() -> (Arc<Shell>, Arc<RealNative>) {
        let shell = Arc::new(Shell {
            sent: Mutex::new(Vec::new()),
        });
        let native = create_real_native(shell.clone());
        (shell, native)
    }

    #[tokio::test]
    async fn an_asynchronous_call_resolves_with_the_answer_of_its_id() {
        let (shell, native) = shell();
        let first = tokio::spawn({
            let native = native.clone();
            async move { native.call("fs.readdir", vec![json!("/a")]).await }
        });
        let second = tokio::spawn({
            let native = native.clone();
            async move { native.call("fs.stat", vec![json!("/b")]).await }
        });
        while shell.sent.lock().len() < 2 {
            tokio::task::yield_now().await;
        }
        let sent = shell.sent.lock().clone();
        let id_of = |method: &str| sent.iter().find(|s| s.1 == method).unwrap().0;
        assert!(sent.iter().any(|s| s.2 == r#"["/a"]"#));
        // Answered out of order, each call gets its own answer.
        native.native_result(
            id_of("fs.stat"),
            NativeAnswer {
                ok: false,
                code: Some("ENOENT".into()),
                message: Some("ENOENT: gone".into()),
                value: None,
            },
        );
        native.native_result(
            id_of("fs.readdir"),
            NativeAnswer {
                ok: true,
                value: Some(json!([{"name": "x", "type": "file"}])),
                ..Default::default()
            },
        );
        // An answer nobody waits for is ignored.
        native.native_result(
            999,
            NativeAnswer {
                ok: true,
                ..Default::default()
            },
        );
        assert_eq!(
            first.await.unwrap().unwrap(),
            json!([{"name": "x", "type": "file"}])
        );
        let err = second.await.unwrap().unwrap_err();
        assert_eq!(err.code, "ENOENT");
        assert_eq!(err.to_string(), "ENOENT: gone");
        assert_eq!(err.errno, -1);
    }

    #[tokio::test]
    async fn a_call_the_shell_refuses_fails_at_once() {
        let (_shell, native) = shell();
        let err = native.call("boom", vec![]).await.unwrap_err();
        assert_eq!(err.message, "the bridge is closed");
        assert!(native.pending.lock().is_empty());
    }

    #[test]
    fn a_synchronous_call_unwraps_the_answer() {
        let (_shell, native) = shell();
        assert_eq!(
            native.call_sync("sys.clipboard", vec![]).unwrap(),
            json!("copied")
        );
        let err = native.call_sync("fs.stat", vec![json!("/x")]).unwrap_err();
        assert_eq!(err.code, "ENOENT");
        // No code and no message: the defaults.
        let bare = native.call_sync("bare", vec![]).unwrap_err();
        assert_eq!(bare.code, "EFAIL");
        assert_eq!(bare.message, "The Android shell reported an error");
        assert_eq!(
            native.call_sync("garbage", vec![]).unwrap_err().code,
            "EFAIL"
        );
        assert!(native.real());
    }

    #[test]
    fn events_reach_their_listeners_until_unsubscribed() {
        let (_shell, native) = shell();
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let off = native.on("packages", {
            let seen = seen.clone();
            Arc::new(move |payload: &Value| seen.lock().push(payload.clone()))
        });
        // A listener that fails does not keep the next one from running.
        let _failing = native.on("packages", Arc::new(|_: &Value| panic!("listener failed")));
        let also = Arc::new(Mutex::new(0));
        let _counting = native.on("packages", {
            let also = also.clone();
            Arc::new(move |_: &Value| *also.lock() += 1)
        });
        native.native_event("packages", &json!({"n": 1}));
        native.native_event("resume", &json!({}));
        off();
        native.native_event("packages", &json!({"n": 2}));
        assert_eq!(*seen.lock(), vec![json!({"n": 1})]);
        assert_eq!(*also.lock(), 2);
    }

    #[test]
    fn typed_answers_keep_the_shell_s_field_names() {
        let stat: NativeStat =
            serde_json::from_value(json!({"type": "dir", "size": 0, "mtimeMs": 5})).unwrap();
        assert_eq!(stat.type_, NativeFileType::Dir);
        let intent = NativeIntent {
            component: Some("org.ppsspp.ppsspp/.PpssppActivity".into()),
            mime_type: Some("application/octet-stream".into()),
            grant_read: Some(true),
            extras: Some(vec![NativeIntentExtra {
                name: "ROM".into(),
                type_: NativeIntentExtraType::String,
                value: json!("/x"),
            }]),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&intent).unwrap(),
            json!({
                "component": "org.ppsspp.ppsspp/.PpssppActivity",
                "mimeType": "application/octet-stream",
                "extras": [{"name": "ROM", "type": "string", "value": "/x"}],
                "grantRead": true
            })
        );
    }
}
