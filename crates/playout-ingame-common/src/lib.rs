//! Pieces shared by `PlayOutIngame64.exe` (the helper) and `PlayOutOverlay64.dll` (the hook), the port of the C++
//! `ingame-helper/common/` and `hook/protocol.h`. The pipe protocol constants, case-insensitive base-name matching
//! and the anti-cheat name lists are kept byte-compatible with the C++ version so the Rust PlayOut core
//! (`playout-core` overlay / native_host) can drive either build.

pub mod anticheat_names;
pub mod names;
pub mod protocol;

/// The in-game overlay version (`project(PlayOutIngame VERSION ...)` in the C++ `CMakeLists.txt`; the DLL's `HELLO`
/// `dll` field and the version resources used it too). The C++ build generated it from CMake into `playout_version.h`.
pub const PLAYOUT_INGAME_VERSION: &str = "0.1.0";
