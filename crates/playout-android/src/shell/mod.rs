// The parts of the Java shell (android/app/src/main/java/com/playout/app) that are plain logic and need no class of
// the Android framework, in Rust:
//
//   files.rs       PlayOutBridge.java's file methods (fs.stat ... fs.utimes): java.io.File work, std::fs here
//   http.rs        PlayOutBridge.java's httpFetch (HttpURLConnection): reqwest here
//   local.rs       a bridge that answers those methods itself and hands every other one to the shell
//   pad_reader.rs  PadReader.java's mapping of controller keys and axes to the W3C standard gamepad layout
//
// What stays Java (the Activity and its WebView, PackageManager, intents, pickers, AudioManager, the system status,
// DocumentsContract and the FileProvider, the delivery of input events) is listed in notes/not-ported/android.md.

pub mod files;
pub mod http;
pub mod local;
pub mod pad_reader;
