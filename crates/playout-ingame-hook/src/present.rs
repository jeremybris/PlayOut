//! The Present / Present1 / ResizeBuffers hooks, the choice of the swap chain to draw on and the hold loop
//! (PROTOCOL.md, sections 5 and 7). Port of C++ `hook/present.cpp`.
//!
//! NOT-PORTED: the C++ wraps every hook body in `__try/__except` (SEH) so a structured exception (an access
//! violation inside the game's device) is turned into a `FAULT` and disables the DLL. Stable Rust has no SEH; the
//! fault plumbing ([`state::report_fault`]) and the `g_faulted` guards are kept, but a hardware exception inside a
//! hook is not caught. See `notes/not-ported/ingame_hook.md`.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};

use windows::core::{BOOL, Interface};
use windows::Win32::Foundation::{DXGI_STATUS_OCCLUDED, S_OK};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGISwapChain, DXGI_PRESENT_PARAMETERS, DXGI_PRESENT_TEST, DXGI_SWAP_CHAIN_DESC,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, PostQuitMessage, MSG, PM_REMOVE, WM_INPUT, WM_KEYFIRST, WM_KEYLAST, WM_MOUSEFIRST,
    WM_MOUSELAST, WM_QUIT,
};

use crate::renderer::Renderer;
use crate::state;
use crate::vtable::{patch_pointer, SwapChainVtables};
use playout_ingame_common::protocol as proto;

type PresentFn = unsafe extern "system" fn(*mut c_void, u32, u32) -> windows::core::HRESULT;
type Present1Fn =
    unsafe extern "system" fn(*mut c_void, u32, u32, *const DXGI_PRESENT_PARAMETERS) -> windows::core::HRESULT;
type ResizeBuffersFn =
    unsafe extern "system" fn(*mut c_void, u32, u32, u32, DXGI_FORMAT, u32) -> windows::core::HRESULT;

const PRESENT_INDEX: usize = 8;
const RESIZE_BUFFERS_INDEX: usize = 13;
const PRESENT1_INDEX: usize = 22;

static G_PRESENT_ORIGINAL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static G_PRESENT1_ORIGINAL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static G_RESIZE_ORIGINAL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

thread_local! {
    /// Nesting of the hooks on this thread: a Present called from inside one (DXGI's own, the hold loop) passes through.
    static T_DEPTH: Cell<i32> = const { Cell::new(0) };
}

/// Bumped by every ResizeBuffers: the hold loop ends when the back buffer it snapshotted was replaced.
static G_RESIZE_COUNT: AtomicU32 = AtomicU32::new(0);

/// The renderer and the drawing bookkeeping, used on the game's render thread only. A second thread presenting at the
/// same time cannot take the lock and just passes through (C++ `TryAcquireSRWLockExclusive`).
struct RenderState {
    renderer: Renderer,
    target: *mut c_void, // compared only, never dereferenced outside a Present of it
    target_tick: u64,
    presenting_gen: u32,
    unsupported_gen: u32,
}
// SAFETY: guarded by the mutex below and only ever touched on the render thread; the COM objects never cross threads.
unsafe impl Send for RenderState {}

static G_RENDER: LazyLock<Mutex<RenderState>> = LazyLock::new(|| {
    Mutex::new(RenderState {
        renderer: Renderer::default(),
        target: std::ptr::null_mut(),
        target_tick: 0,
        presenting_gen: 0,
        unsupported_gen: 0,
    })
});

struct DepthGuard;
impl DepthGuard {
    fn enter() -> Self {
        T_DEPTH.with(|d| d.set(d.get() + 1));
        DepthGuard
    }
}
impl Drop for DepthGuard {
    fn drop(&mut self) {
        T_DEPTH.with(|d| d.set(d.get() - 1));
    }
}

/// Guards [`state::G_IN_HOLD`] and releases the snapshot on the way out (C++ `HoldFlag`). Holds a raw pointer so the
/// caller can keep using `st.renderer` through the loop; the pointer is only dereferenced on drop.
struct HoldFlag {
    renderer: *mut Renderer,
}
impl HoldFlag {
    fn enter(renderer: *mut Renderer) -> Self {
        state::G_IN_HOLD.store(true, Ordering::SeqCst);
        HoldFlag { renderer }
    }
}
impl Drop for HoldFlag {
    fn drop(&mut self) {
        state::G_IN_HOLD.store(false, Ordering::SeqCst);
        // SAFETY: the renderer outlives the hold loop (it lives in the mutex-guarded render state).
        unsafe { (*self.renderer).release_snapshot() };
    }
}

fn drawable(format: DXGI_FORMAT) -> bool {
    format == DXGI_FORMAT_R8G8B8A8_UNORM
        || format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        || format == DXGI_FORMAT_B8G8R8A8_UNORM
        || format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
}

fn answer_unsupported(st: &mut RenderState, gen: u32, reason: &str) {
    if st.unsupported_gen == gen {
        return;
    }
    st.unsupported_gen = gen;
    state::G_ANSWERED_GEN.store(gen, Ordering::SeqCst);
    state::send(proto::MSG_UNSUPPORTED, format!("{{\"reason\":\"{reason}\"}}").into_bytes());
    state::log("warn", &format!("cannot draw on this swap chain: {reason}"));
}

fn answer_presenting(st: &mut RenderState, gen: u32, held: bool) {
    if st.presenting_gen == gen {
        return;
    }
    st.presenting_gen = gen;
    state::G_ANSWERED_GEN.store(gen, Ordering::SeqCst);
    state::send(
        proto::MSG_PRESENTING,
        if held { b"{\"held\":true}".to_vec() } else { b"{\"held\":false}".to_vec() },
    );
}

/// Whether `swap_chain` is the one to draw on: the one presenting, unless another presented within the last 500 ms.
fn is_target(st: &mut RenderState, raw: *mut c_void, now: u64) -> bool {
    if raw != st.target {
        if !st.target.is_null() && now - st.target_tick < 500 {
            return false;
        }
        if !st.target.is_null() {
            state::log("info", "the game presents on another swap chain now");
        }
        st.target = raw;
    }
    st.target_tick = now;
    true
}

/// Reports the target's back buffer (RESIZE when it changed); fills `desc` and `exclusive`.
unsafe fn read_target(swap_chain: &IDXGISwapChain, desc: &mut DXGI_SWAP_CHAIN_DESC, exclusive: &mut bool) -> bool {
    match swap_chain.GetDesc() {
        Ok(d) => *desc = d,
        Err(_) => return false,
    }
    let mut fullscreen = BOOL(0);
    if swap_chain.GetFullscreenState(Some(&mut fullscreen), None).is_err() {
        fullscreen = BOOL(0);
    }
    *exclusive = fullscreen.as_bool();
    let info = state::TargetInfo {
        width: desc.BufferDesc.Width,
        height: desc.BufferDesc.Height,
        format: desc.BufferDesc.Format.0 as u32,
        exclusive: *exclusive,
        hwnd: desc.OutputWindow.0 as u64,
    };
    if state::set_target(info) {
        let text = format!(
            "{{\"width\":{},\"height\":{},\"format\":{},\"exclusive\":{}}}",
            info.width, info.height, info.format, *exclusive
        );
        state::send(proto::MSG_RESIZE, text.into_bytes());
    }
    true
}

/// Handles messages while the game is held: keyboard, mouse and raw input are dropped, everything else is dispatched
/// so Windows never sees the game as hung. False when the game was asked to quit (WM_QUIT is posted again).
unsafe fn pump_messages() -> bool {
    let mut msg = MSG::default();
    let mut i = 0;
    while i < 200 && PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
        i += 1;
        if msg.message == WM_QUIT {
            PostQuitMessage(msg.wParam.0 as i32);
            return false;
        }
        if (msg.message >= WM_KEYFIRST && msg.message <= WM_KEYLAST)
            || (msg.message >= WM_MOUSEFIRST && msg.message <= WM_MOUSELAST)
            || msg.message == WM_INPUT
        {
            continue;
        }
        DispatchMessageW(&msg);
    }
    true
}

/// The hold loop (section 5): the snapshot plus the overlay, presented until HIDE. Returns the last Present result.
unsafe fn hold_loop(
    st: &mut RenderState,
    raw: *mut c_void,
    swap_chain: &IDXGISwapChain,
    gen: u32,
) -> windows::core::HRESULT {
    let _hold = HoldFlag::enter(&mut st.renderer as *mut Renderer);
    let resizes = G_RESIZE_COUNT.load(Ordering::SeqCst);
    let mut last = S_OK;
    let mut first = true;
    state::log("info", "holding the game");
    let present: PresentFn = std::mem::transmute(G_PRESENT_ORIGINAL.load(Ordering::SeqCst));
    while state::active() && state::G_SHOW.load(Ordering::SeqCst) && state::G_HOLD_WANTED.load(Ordering::SeqCst) {
        if G_RESIZE_COUNT.load(Ordering::SeqCst) != resizes || !st.renderer.restore_snapshot(swap_chain) {
            break;
        }
        st.renderer.draw(swap_chain);
        last = present(raw, 1, 0);
        if first {
            answer_presenting(&mut *st, gen, true);
            first = false;
        }
        if last != S_OK && last != DXGI_STATUS_OCCLUDED {
            state::log(
                "warn",
                &format!("the hold ended: Present returned 0x{:08X}", last.0 as u32),
            );
            break;
        }
        if last == DXGI_STATUS_OCCLUDED {
            windows::Win32::System::Threading::Sleep(50);
        }
        if !pump_messages() {
            break;
        }
    }
    state::log("info", "the game runs again");
    last
}

/// Before the game's Present: draws the overlay, or runs the hold loop. Returns `Some(result)` when the hold loop ran
/// (the caller then returns it without presenting again).
unsafe fn before_present(raw: *mut c_void, swap_chain: &IDXGISwapChain, flags: u32) -> Option<windows::core::HRESULT> {
    let now = GetTickCount64();
    state::G_LAST_PRESENT_TICK.store(now, Ordering::SeqCst);
    if flags & DXGI_PRESENT_TEST.0 != 0 {
        return None;
    }
    let Ok(mut st) = G_RENDER.try_lock() else {
        return None;
    };

    if !state::active() {
        // Dormant: drop everything held on the game's device, on its own render thread.
        if st.renderer.has_resources() {
            st.renderer.release_all();
        }
        st.target = std::ptr::null_mut();
        return None;
    }
    if !is_target(&mut st, raw, now) {
        return None;
    }
    let mut desc = DXGI_SWAP_CHAIN_DESC::default();
    let mut exclusive = false;
    if !read_target(swap_chain, &mut desc, &mut exclusive) {
        return None;
    }
    if !state::G_SHOW.load(Ordering::SeqCst) {
        return None;
    }

    let gen = state::G_SHOW_GEN.load(Ordering::SeqCst);
    if !drawable(desc.BufferDesc.Format) {
        answer_unsupported(&mut st, gen, "format");
        return None;
    }
    if !exclusive && !state::G_ANY_MODE.load(Ordering::SeqCst) {
        answer_unsupported(&mut st, gen, "not-exclusive");
        return None;
    }
    if !st.renderer.prepare(swap_chain) {
        answer_unsupported(&mut st, gen, "device");
        return None;
    }
    if state::G_HOLD_WANTED.load(Ordering::SeqCst) && st.renderer.take_snapshot(swap_chain) {
        let result = hold_loop(&mut st, raw, swap_chain, gen);
        return Some(result);
    }
    if st.renderer.draw(swap_chain) {
        answer_presenting(&mut st, gen, false);
    }
    None
}

unsafe extern "system" fn hook_present(this: *mut c_void, sync_interval: u32, flags: u32) -> windows::core::HRESULT {
    let present: PresentFn = std::mem::transmute(G_PRESENT_ORIGINAL.load(Ordering::SeqCst));
    if T_DEPTH.with(|d| d.get()) > 0 || state::G_FAULTED.load(Ordering::SeqCst) {
        return present(this, sync_interval, flags);
    }
    let _depth = DepthGuard::enter();
    // NOT-PORTED: the C++ `GuardedBeforePresent` wrapped this in `__try/__except`; stable Rust has no SEH, so a
    // hardware exception inside the draw is not turned into a FAULT. See notes/not-ported/ingame_hook.md.
    if let Some(sc) = IDXGISwapChain::from_raw_borrowed(&this) {
        if let Some(held) = before_present(this, sc, flags) {
            return held;
        }
    }
    present(this, sync_interval, flags)
}

unsafe extern "system" fn hook_present1(
    this: *mut c_void,
    sync_interval: u32,
    flags: u32,
    parameters: *const DXGI_PRESENT_PARAMETERS,
) -> windows::core::HRESULT {
    let present1: Present1Fn = std::mem::transmute(G_PRESENT1_ORIGINAL.load(Ordering::SeqCst));
    if T_DEPTH.with(|d| d.get()) > 0 || state::G_FAULTED.load(Ordering::SeqCst) {
        return present1(this, sync_interval, flags, parameters);
    }
    let _depth = DepthGuard::enter();
    if let Some(sc) = IDXGISwapChain::from_raw_borrowed(&this) {
        if let Some(held) = before_present(this, sc, flags) {
            return held;
        }
    }
    present1(this, sync_interval, flags, parameters)
}

unsafe extern "system" fn hook_resize_buffers(
    this: *mut c_void,
    count: u32,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: u32,
) -> windows::core::HRESULT {
    // No back buffer reference is ever kept between Presents, so there is nothing to release first.
    let resize: ResizeBuffersFn = std::mem::transmute(G_RESIZE_ORIGINAL.load(Ordering::SeqCst));
    let hr = resize(this, count, width, height, format, flags);
    if hr.is_ok() && !state::G_FAULTED.load(Ordering::SeqCst) {
        G_RESIZE_COUNT.fetch_add(1, Ordering::SeqCst);
        state::log("info", "the game resized its swap chain");
    }
    hr
}

/// Saves the original at `vtable[index]` in `original` and patches in `hook` (once).
unsafe fn patch_slot(vtable: *mut *mut c_void, index: usize, hook: *mut c_void, original: &AtomicPtr<c_void>) -> bool {
    let slot = vtable.add(index);
    if *slot == hook {
        return true;
    }
    original.store(*slot, Ordering::SeqCst);
    !patch_pointer(slot, hook).is_null()
}

/// Patches Present, ResizeBuffers and Present1. Port of C++ `InstallSwapChainHooks`.
pub fn install_swap_chain_hooks() -> Result<(), String> {
    let vtables: SwapChainVtables = crate::vtable::find_swap_chain_vtables()?;
    // SAFETY: the vtables come from a live dummy swap chain of the process's own DXGI implementation.
    unsafe {
        if !patch_slot(
            vtables.swap_chain,
            RESIZE_BUFFERS_INDEX,
            hook_resize_buffers as *const () as *mut c_void,
            &G_RESIZE_ORIGINAL,
        ) || !patch_slot(
            vtables.swap_chain,
            PRESENT_INDEX,
            hook_present as *const () as *mut c_void,
            &G_PRESENT_ORIGINAL,
        ) {
            return Err("the swap chain vtable could not be patched".to_string());
        }
        if !vtables.swap_chain1.is_null() {
            if vtables.swap_chain1 != vtables.swap_chain {
                state::log("warn", "IDXGISwapChain1 has a vtable of its own; only its Present1 is hooked");
            }
            if !patch_slot(
                vtables.swap_chain1,
                PRESENT1_INDEX,
                hook_present1 as *const () as *mut c_void,
                &G_PRESENT1_ORIGINAL,
            ) {
                state::log("warn", "Present1 could not be hooked");
            }
        }
    }
    Ok(())
}
