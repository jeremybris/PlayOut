# PlayOut for Android (upstream/android)

Ported to `crates/playout-android` (the backend, the shell's file / network / controller logic, the smoke test) and
`crates/playout-android-jni` (the Rust half of the bridge). The files below were not ported; they are kept, unchanged,
under `crates/playout-android/assets/` with their original relative paths.

## The Activity and its WebView
- Original: upstream/android/app/src/main/java/com/playout/app/MainActivity.java
- What it does: the app's one screen. It makes a full-screen WebView, loads PlayOut's page into it, serves the page's
  files and `media://` covers to it (`WebViewClient.shouldInterceptRequest`), keeps immersive mode, forwards the
  lifecycle (`resume`, `pause`, `back`, `storage` events), receives the pickers' results (`onActivityResult`) and
  hands key and motion events to the controller reader.
- Why it cannot be Rust: Android starts an app by instantiating the Activity class the manifest names, inside the
  Java runtime, and calls it through methods a subclass overrides (`onCreate`, `onResume`, `onActivityResult`,
  `dispatchKeyEvent`, `dispatchGenericMotionEvent`). `WebView`, `WebViewClient` and `WebChromeClient` are Java
  classes that are extended the same way and only live in an Activity's view tree. JNI lets Rust call Java methods;
  it cannot define a subclass of a framework class (ART loads classes from the APK's dex code only). The one
  Activity that needs no Java, `NativeActivity`, gives a bare surface and no WebView, and PlayOut's UI is drawn by
  a web view on every platform of the Rust port.
- What the Rust port does instead: kept as-is. A build of the Rust UI for Android would be hosted by the Kotlin
  activity the web view library generates (wry's), which is also JVM code; what MainActivity adds to such a host is
  the list above. The page's own entry (`boot.ts`: install, pads, the UI) is `playout_android::boot`, and
  `playout_android::boot_with_core` with playout-core behind it. The covers `shouldInterceptRequest` served are
  answered by `CoreShared::media_handler()`.

## Bridge methods that need a Java class of the app
- Original: upstream/android/app/src/main/java/com/playout/app/PlayOutBridge.java (`dialog.pickFolder`,
  `dialog.pickApp`, `dialog.pickFile` and the pickers' results; `fs.providerUri`; the `storage` event; the calls
  that run on the activity's UI thread, such as `sys.setFullscreen`, `sys.showKeyboard`, `sys.exit`, `sys.minimize`),
  upstream/android/app/src/main/java/com/playout/app/MainActivity.java (the two BroadcastReceivers behind the
  `packages` and `status` events), upstream/android/app/src/main/AndroidManifest.xml (the `FileProvider`),
  upstream/android/app/src/main/res/xml/file_paths.xml
- What it does: opens Android's folder, file and app pickers and returns what the user chose; gives an emulator a
  `content://` address of a ROM through PlayOut's FileProvider; tells the backend when a package was installed or
  removed and when the battery, the network or the volume changed; changes things that belong to the activity's
  window.
- Why it cannot be Rust: each of these is a callback or a component, not a call. A picker's answer arrives in the
  activity's `onActivityResult`; package and battery changes arrive in a `BroadcastReceiver` subclass; the
  FileProvider is a `ContentProvider` class the manifest declares and the system instantiates; window changes must
  run on the UI thread as a `Runnable`. Rust cannot supply those classes (see above).
- What the Rust port does instead: kept as-is. The Rust backend reaches them through the same two entry points the
  page used (`invoke`, `invokeSync`), called over JNI by `JniBridge` in crates/playout-android-jni; answers and
  events come back through the exported `nativeResult` / `nativeEvent`. PlayOutBridge.java needs the few lines the
  top of crates/playout-android-jni/src/lib.rs lists (load the library, call `nativeResult` and `nativeEvent` where
  it ran JavaScript in the page); that edit was not made here, the copy under `assets/` is the original.

## Bridge methods that are calls into the Android framework
- Original: upstream/android/app/src/main/java/com/playout/app/PlayOutBridge.java (`sys.info`, `sys.status`,
  `sys.setVolume`, `sys.setMuted`, `sys.setBrightness`, `sys.openSettings`, `sys.openUrl`, `sys.openPath`,
  `sys.hasStorageAccess`, `sys.requestStorageAccess`, `sys.volumes`, `sys.clipboard`, `sys.log`; `apps.list`,
  `apps.art`, `apps.launch`, `apps.details`, `apps.uninstall`, `apps.size`; `intent.start`, `intent.resolve`;
  `fs.documentUri`)
- What it does: answers the backend from Android's own services: installed packages and their icons
  (PackageManager, Canvas), starting apps and emulators (Intent), volume (AudioManager), battery and network
  (BatteryManager, ConnectivityManager), storage volumes (StorageManager), the clipboard, Storage Access Framework
  addresses (DocumentsContract).
- Why it cannot be Rust: these have no native (NDK) form; the only way to them is the Java API. From Rust that means
  JNI reflection: every call spelled as a method name and a signature string, which is the same Java code with the
  compiler's check against the SDK removed. It is possible in principle and it is not a port: there is no logic of
  PlayOut's in these methods to move (the parts that were logic, files, HTTP and the controller mapping, were
  moved). This machine also has no Android SDK, NDK or device, so not one such call could have been compiled against
  the SDK or run.
- What the Rust port does instead: kept as-is, behind the `NativeBridge` trait (crates/playout-android/src/backend/native.rs)
  whose typed answers (`NativeInfo`, `NativeApp`, `NativeStatus`, `NativeIntent`, `NativeVolume`) are the contract.
  The in-memory stand-in (`native_fake.rs`) answers every one of them for tests and for running without a device.
  The file methods (`fs.stat` ... `fs.utimes`) and `http.fetch` are no longer the shell's: `shell/files.rs`,
  `shell/http.rs` and `shell/local.rs` answer them in Rust.

## The controllers' input events
- Original: upstream/android/app/src/main/java/com/playout/app/PadReader.java (`onKey(KeyEvent)`,
  `onMotion(MotionEvent)`, the `InputManager.InputDeviceListener`)
- What it does: receives every key and joystick event before the WebView does, consumes the controllers' ones (so a
  D-pad press is not also an arrow key) and learns when a controller is unplugged.
- Why it cannot be Rust: the events are delivered to the Activity's `dispatchKeyEvent` /
  `dispatchGenericMotionEvent` overrides, and whether one was consumed is those methods' return value;
  `InputDeviceListener` is a Java interface registered with InputManager. (The NDK's own input queue exists only
  for a NativeActivity, which has no WebView.)
- What the Rust port does instead: the intake stays Java; everything PadReader.java did with an event is
  `crates/playout-android/src/shell/pad_reader.rs` (the key table, dead zones, the right stick's axis pair, the
  hat, the 8 ms send delay, the payload). The activity passes each event's plain values to the exported
  `nativeKey` / `nativeMotion` / `nativePadsStart` / `nativePadsStop` / `nativePadRemoved`
  (crates/playout-android-jni) and returns their answer as "consumed".

## The Android project: manifest, resources, Gradle
- Original: upstream/android/app/src/main/AndroidManifest.xml, upstream/android/app/src/main/res/**,
  upstream/android/app/build.gradle, upstream/android/build.gradle, upstream/android/settings.gradle,
  upstream/android/gradle.properties, upstream/android/gradlew, upstream/android/gradlew.bat,
  upstream/android/gradle/wrapper/**, upstream/android/.gitignore, upstream/android/README.md
- What it does: declares the app to Android (permissions, the launcher / TV / home activity, the FileProvider,
  icons, the theme) and builds and signs the APK.
- Why it cannot be Rust: none of it is program code. The manifest and the resources are data that the Android
  build tools compile into the APK, and an APK with Java classes is built by the Android Gradle plugin.
- What the Rust port does instead: kept as-is. For the Rust backend the build additionally has to compile
  `playout-android-jni` for the device's ABI (a `cdylib`: `libplayout_android_jni.so`) and put it in the APK's
  `jniLibs`; that Gradle step was not added (no Android toolchain here to try it with).

## The page: index.html and android.css
- Original: upstream/android/web/index.html, upstream/android/web/android.css
- What it does: the WebView's page (viewport, content security policy, the root element, the script) and the few
  style rules that differ from the Windows window (no overscroll, no text selection or tap highlight).
- Why it cannot be Rust: HTML and CSS, read by the web view.
- What the Rust port does instead: kept as-is under `assets/web/`. The UI crate loads its own page; android.css
  belongs beside its style sheets when the UI is built for Android.

## Not needed in Rust: the Node shims
- Original: upstream/android/web/shims/** (fs.ts, fs-promises.ts, path.ts, os.ts, crypto.ts, child_process.ts, url.ts,
  util.ts, electron.ts, globals.ts, logger.ts)
- What it does: gives PlayOut's main-process TypeScript the Node and Electron modules it imports (`fs`, `path`,
  `crypto`, `electron`...) while it runs inside a WebView page, on top of the native bridge.
- Why it cannot be Rust: nothing prevents it; there is nothing to port. The shims exist only because Node code ran
  in a page that has no Node. The Rust services use `std::fs`, `reqwest` and `tracing` directly.
- What the Rust port does instead: left out. What the Android backend itself took from them is where it is used:
  electron.ts (the `app`, `shell`, `clipboard`, `dialog` and `safeStorage` stand-ins) is playout-core's host
  on Android, `AndroidHost` and `PlainStorage` in `backend/core_host.rs`; the virtual files
  `mountVirtualFile` served (mame-assets.json, platform-ids.json) are written to `<filesDir>/resources/systems` at
  start, where the shared services read them.

## Still open: from here to an APK
- Original: upstream/android/web/boot.ts, upstream/android/web/backend/index.ts, upstream/android/app/build.gradle
- What it does: the TypeScript build bundled the page, the backend and the shell into one APK.
- Why it cannot be Rust: most of it can. The steps below need an Android SDK, NDK and device, which this machine does
  not have, or the UI crate.
- What the Rust port does instead: the backend is complete as a library. `backend/core_backend.rs` (`CoreShared`)
  constructs playout-core's stores, library, scan, metadata, image cache, metadata cloud, game database, review
  scores and shared handlers with the arguments index.ts gave them; `backend/core_services.rs` hands those handlers
  Android's services and the Windows-only refusals; `backend/core_host.rs` is their host. Its tests run the whole
  backend on this PC over the fake shell with real files. Nothing of it has run on Android. What is missing, in order:

1. **NDK build.** `playout-android-jni` (`cdylib`) has never been compiled for `aarch64-linux-android` (nor for
   `armv7-linux-androideabi` or `x86_64-linux-android`). It now brings in all of playout-core, so the NDK's clang must
   also build the C parts of its dependencies: `ring`, and the SQLite bundled with `rusqlite`. playout-core is built
   and tested on Windows; its `cfg(unix)` and `cfg(not(windows))` branches must compile against Android's libc
   (Bionic) too, and that is untried.
2. **A native start.** The library's exports make the bridge and the controllers (`nativeAttach`), but nothing starts
   the backend yet. The UI host must, once per process: build a multi-threaded Tokio runtime and keep it, and on it
   call `playout_android::boot_with_core(create_local_native(playout_android_jni::native()?), dispatch_key)`. That
   sets the host and the log (warnings and errors also go to logcat) and returns the API, the controllers and the
   `CoreShared`. `playout-android-jni` does not do this itself because `dispatch_key` and the API belong to the UI.
   When Android destroys and recreates the activity in the same process, `nativeAttach` makes a new bridge while the
   backend keeps the old one. The manifest's `configChanges` covers rotation and the like; for every other case the
   host has to end the process with the activity.
3. **The Java shell.** `PlayOutBridge.java`, `PadReader.java` and `MainActivity.java` under `assets/` are still the
   originals. They need: `System.loadLibrary("playout_android_jni")`; the native declarations listed at the top of
   crates/playout-android-jni/src/lib.rs; `nativeAttach()` in the bridge's constructor and `nativeDetach()` in
   `shutdown()`; `nativeResult` / `nativeEvent` in `deliver()` / `emit()` instead of `evaluateJavascript`; and
   PadReader's intake reduced to `nativeKey`, `nativeMotion`, `nativePadsStart`, `nativePadsStop` and
   `nativePadRemoved`.
4. **The UI host.** `playout-ui` is a Dioxus desktop program and has no Android entry point. It needs one that runs in
   an Android web view (wry generates a Kotlin activity for that; what MainActivity.java adds has to be merged into
   it), and that connects: `booted.installed.api` as the UI's API; `booted.pads.source()` as its gamepad source;
   `dispatch_key` to the page; the `media://` scheme to `CoreShared::media_handler()`; and
   `assets/web/android.css` after the UI's own style sheets.
5. **The Gradle step.** `app/build.gradle` has to run the NDK build and put `libplayout_android_jni.so` (or the UI
   host's library that contains it) in `jniLibs/<abi>`, and stop bundling the TypeScript page. The release signing in
   that file stays as it is; without the published app's keystore the APK does not install over the published one.
6. **A device.** `playout-android-smoke-test` drives an installed APK; it could not be run.

One behaviour to decide with it: "Add a game" asks for an `.exe`, which `AndroidHost` answers with the picker of
installed apps, as electron.ts did. The shared `choose_file` handler (crates/playout-core/src/ipc/handlers.rs) drops an
`.exe` filter on everything but Windows before the host sees it, so on a device the plain file picker opens. The
original did the same. The fix is one condition there: keep the filter when `cfg!(target_os = "android")`.
