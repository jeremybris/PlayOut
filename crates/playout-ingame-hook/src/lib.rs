//! `PlayOutOverlay64.dll`: PlayOut's in-game overlay. Loaded into an x64 Direct3D 11 game by `PlayOutIngame64.exe`,
//! it hooks the game's DXGI `Present`, draws the frames PlayOut renders offscreen and sends over a named pipe, blocks
//! the game's controller input and can hold the game while PlayOut is paused (PROTOCOL.md).
//!
//! Port of the C++ `ingame-helper/hook/`. `DllMain` (C++ `dllmain.cpp`) only starts the worker thread; everything
//! else happens on that thread, outside the loader lock.
//!
//! Everything here is Windows-only (DXGI / Direct3D 11 / Win32); the crate builds as a `cdylib` on Windows.

#![cfg(windows)]
#![allow(non_snake_case)] // the crate (and so the DLL) is named PlayOutOverlay64 to match the C++ output

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::core::BOOL;
use windows::Win32::Foundation::{HINSTANCE, HMODULE, TRUE};
use windows::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_PIN,
};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::System::Threading::CreateThread;

pub mod input;
pub mod pipe;
pub mod present;
pub mod renderer;
pub mod state;
pub mod vtable;

/// This DLL's module handle (set in `DllMain`). C++ `g_self`.
static G_SELF: AtomicUsize = AtomicUsize::new(0);

/// This DLL's module as an `HINSTANCE` (for the dummy window and DirectInput create calls).
pub fn self_hinstance() -> HINSTANCE {
    HINSTANCE(G_SELF.load(Ordering::SeqCst) as *mut c_void)
}

/// This DLL's module as an `HMODULE` (to skip it when patching import tables).
pub fn self_hmodule() -> HMODULE {
    HMODULE(G_SELF.load(Ordering::SeqCst) as *mut c_void)
}

/// The worker thread (C++ `WorkerThread` + `GuardedWorker`). Pins the DLL so nothing can unload it while the game
/// runs, then runs the pipe worker. A Rust panic is caught and turned into a `FAULT` (the C++ `__try/__except` caught
/// structured exceptions here; stable Rust cannot, see `notes/not-ported/ingame_hook.md`).
unsafe extern "system" fn worker_thread(_param: *mut c_void) -> u32 {
    // The hooks point into this DLL: pin it so nothing can unload it while the game runs.
    let mut pinned = HMODULE::default();
    let _ = GetModuleHandleExW(
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
        windows::core::PCWSTR(worker_thread as *const () as *const u16),
        &mut pinned,
    );
    if std::panic::catch_unwind(pipe::worker_main).is_err() {
        state::report_fault("worker", 0);
    }
    0
}

/// The DLL entry point. `DLL_PROCESS_ATTACH` only starts the worker thread; `DLL_PROCESS_DETACH` does nothing
/// (PlayOut never unloads the DLL and at process exit there is nothing to do). C++ `DllMain`.
#[no_mangle]
#[allow(non_snake_case)]
pub extern "system" fn DllMain(module: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        // SAFETY: standard loader callback work; only non-blocking calls run under the loader lock.
        unsafe {
            let _ = DisableThreadLibraryCalls(HMODULE(module.0));
            G_SELF.store(module.0 as usize, Ordering::SeqCst);
            if let Ok(thread) = CreateThread(None, 0, Some(worker_thread), None, Default::default(), None) {
                let _ = windows::Win32::Foundation::CloseHandle(thread);
            }
        }
    }
    TRUE
}
