// Makes PlayOut's API for the UI, where the Windows build has the main process (android/web/install.ts put it on
// `window.playout`, where the renderer looked for it).

use std::sync::Arc;

use serde_json::Value;

use crate::backend::native::{NativeBridge, Unsubscribe};
use crate::backend::shared::SharedBackend;
use crate::backend::{create_android_api, AndroidApi};

/// A key press to hand to the UI as if a keyboard had made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPress {
    pub key: &'static str,
    pub code: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPhase {
    /// 'keydown'.
    Down,
    /// 'keyup'.
    Up,
}

/// Android's Back button and a controller's B are the UI's Back (Escape); the shell asks before it leaves.
pub const BACK_KEY: KeyPress = KeyPress {
    key: "Escape",
    code: "Escape",
};

/// Sends a key event to the UI's focused element (`target.dispatchEvent(new KeyboardEvent(...))`, bubbling and
/// cancelable). The UI crate gives it; this crate knows no DOM.
pub type DispatchKey = Arc<dyn Fn(KeyPhase, KeyPress) + Send + Sync>;

pub struct Installed {
    /// `window.playout`.
    pub api: Arc<AndroidApi>,
    /// `window.__PLAYOUT_ANDROID__`: this is the Android build.
    pub is_android: bool,
    _back: Unsubscribe,
}

/// Start the backend (on the current Tokio runtime) and wire the shell's Back button to the UI.
pub fn install(
    native: Arc<dyn NativeBridge>,
    shared: Arc<dyn SharedBackend>,
    dispatch_key: DispatchKey,
) -> Installed {
    let api = create_android_api(Arc::clone(&native), shared);
    let back = native.on(
        "back",
        Arc::new(move |_: &Value| {
            dispatch_key(KeyPhase::Down, BACK_KEY);
            dispatch_key(KeyPhase::Up, BACK_KEY);
        }),
    );
    Installed {
        api,
        is_android: true,
        _back: back,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_fake::create_fake_native;
    use crate::backend::test_support::TestShared;
    use parking_lot::Mutex;
    use playout_shared::api::PlayOutApi;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn the_api_is_android_s_and_back_is_escape() {
        let native = create_fake_native();
        let keys = Arc::new(Mutex::new(Vec::new()));
        let installed = install(native.clone(), TestShared::new(vec![], vec![]), {
            let keys = keys.clone();
            Arc::new(move |phase, key| keys.lock().push((phase, key.key, key.code)))
        });
        assert!(installed.is_android);
        assert_eq!(
            installed.api.get_app_info().await.unwrap().platform,
            "android"
        );
        native.emit("back", json!({}));
        assert_eq!(
            *keys.lock(),
            [
                (KeyPhase::Down, "Escape", "Escape"),
                (KeyPhase::Up, "Escape", "Escape")
            ]
        );
    }
}
