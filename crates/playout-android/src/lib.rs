//! PlayOut for Android: the port of `upstream/android`.
//!
//! The Android build of the TypeScript app was a Java shell (one Activity with a WebView) that loaded PlayOut's UI
//! and ran PlayOut's backend inside the same page, on Node shims, over a JSON bridge to the shell. Here:
//!
//! | original                                    | Rust                                                              |
//! | ------------------------------------------- | ----------------------------------------------------------------- |
//! | `android/web/backend/native.ts`             | [`backend::native`]: the `NativeBridge` trait and the real bridge |
//! | `android/web/backend/native-fake.ts`        | [`backend::native_fake`]: the in-memory stand-in                  |
//! | `android/web/backend/index.ts`              | [`backend`] (`backend/mod.rs`): `create_android_api`, the overrides |
//! | `android/web/backend/apps.ts`               | [`backend::apps`]                                                 |
//! | `android/web/backend/box-art.ts`            | [`backend::box_art`]                                              |
//! | `android/web/backend/emulation.ts`          | [`backend::emulation`]                                            |
//! | `android/web/backend/launcher.ts`           | [`backend::launcher`]                                             |
//! | `android/web/backend/libretro-art.ts`       | [`backend::libretro_art`]                                         |
//! | `android/web/backend/system.ts`             | [`backend::system`]                                               |
//! | `android/web/backend/unsupported.ts`        | [`backend::unsupported`]                                          |
//! | `android/web/install.ts`                    | [`install`]                                                       |
//! | `android/web/pads.ts`                       | [`pads`]                                                          |
//! | `android/web/boot.ts`                       | [`boot`]                                                          |
//! | `android/web/shims/**`                      | none: see below                                                   |
//! | `android/smoke-test.sh`                     | [`smoke_test`] and the `playout-android-smoke-test` program       |
//! | `PlayOutBridge.java` (files, HTTP)          | [`shell::files`], [`shell::http`], [`shell::local`]               |
//! | `PadReader.java` (the mapping)              | [`shell::pad_reader`]                                             |
//! | `PlayOutBridge.java` (the two entry points) | the `playout-android-jni` crate                                   |
//!
//! [`backend::AndroidApi`] implements `playout_shared::api::PlayOutApi`: the UI holds it as it holds the desktop
//! build's API.
//!
//! The Node shims (`android/web/shims`: `fs`, `path`, `os`, `crypto`, `child_process`, `url`, `util`, `electron`,
//! the globals and the logger) have no port. They existed because PlayOut's main-process TypeScript ran inside a
//! WebView page that has no Node; Rust code in the app's process uses `std::fs`, `reqwest` and `tracing` directly.
//! What `shims/electron.ts` answered in Electron's place is [`backend::core_host::AndroidHost`], playout-core's host
//! on Android.
//!
//! PlayOut's shared services (stores, library, scan, scrapers, the shared handlers) are `playout-core`'s. What the
//! Android backend uses of them is named by the traits of [`backend::shared`]; [`backend::core_backend::CoreShared`]
//! is playout-core behind them, and [`boot_with_core`] starts the two together.
//!
//! What stays Java or has no Rust form (the Activity and its WebView, the framework-bound bridge methods, the
//! Gradle project) is listed in `notes/not-ported/android.md`; those files are kept under `assets/`.

pub mod backend;
pub mod install;
pub mod js;
pub mod pads;
pub mod shell;
pub mod smoke_test;

use std::sync::Arc;

use backend::core_backend::CoreShared;
use backend::core_host::AndroidHost;
use backend::native::{NativeBridge, NativeError};
use backend::shared::SharedBackend;
use install::{DispatchKey, Installed};
use pads::NativePads;

/// What [`boot`] made.
pub struct Booted {
    pub installed: Installed,
    pub pads: Arc<NativePads>,
}

/// The entry of PlayOut for Android (`android/web/boot.ts`). The order of the original was: Node's globals (no
/// port), `window.playout` ([`install::install`]), the controllers ([`pads::create_native_pads`]), android.css and
/// the renderer itself (the UI crate's, with `assets/web/android.css` beside its own style sheets). The caller then
/// starts the UI with `booted.installed.api` and, on a device, `booted.pads.source()` as its gamepad source.
///
/// Must be called on the Tokio runtime the backend is to run on.
pub fn boot(
    native: Arc<dyn NativeBridge>,
    shared: Arc<dyn SharedBackend>,
    dispatch_key: DispatchKey,
) -> Booted {
    let installed = install::install(Arc::clone(&native), shared, dispatch_key);
    let pads = pads::create_native_pads(&native);
    Booted { installed, pads }
}

/// PlayOut on a device: [`boot`] over playout-core. `native` is the shell with the file and network calls answered in
/// this process, `create_local_native(playout_android_jni::native())`: playout-core uses `std::fs`, and the two must
/// see the same files. The [`CoreShared`] is returned for its `media_handler()`, which serves the UI its covers.
///
/// Once per process, before anything else of playout-core is used: it sets the program's host and log. Must be called
/// on the Tokio runtime the backend is to run on. An error: the shell did not answer `sys.info`.
pub fn boot_with_core(
    native: Arc<dyn NativeBridge>,
    dispatch_key: DispatchKey,
) -> Result<(Booted, Arc<CoreShared>), NativeError> {
    // The host first: the log file is in the folder it names.
    playout_core::host::set_host(AndroidHost::new(Arc::clone(&native))?);
    playout_core::logger::init_logger();
    // Warnings and errors also go to logcat, where the TypeScript build's logger wrote.
    playout_core::logger::mirror_log_to({
        let native = Arc::clone(&native);
        move |line| {
            let _ = native.call_sync("sys.log", vec![serde_json::json!(line)]);
        }
    });
    let shared = CoreShared::new();
    let booted = boot(native, shared.clone(), dispatch_key);
    Ok((booted, shared))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_fake::create_fake_native;
    use crate::backend::test_support::TestShared;
    use crate::pads::GamepadSource;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn boot_makes_the_api_and_listens_to_the_controllers() {
        let native = create_fake_native();
        let booted = boot(
            native.clone(),
            TestShared::new(vec![], vec![]),
            Arc::new(|_, _| {}),
        );
        booted.installed.api.backend().await.unwrap();
        native.emit(
            "pads",
            json!({ "pads": [{ "id": "pad:1", "name": "Pad", "buttons": 1, "axes": [0, 0, 0, 0], "triggers": [0, 0] }] }),
        );
        assert_eq!(booted.pads.get_gamepads().len(), 1);
    }
}
