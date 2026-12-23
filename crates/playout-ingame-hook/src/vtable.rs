//! Pointer patching and the dummy device that gives the swap chain vtables. Port of C++ `hook/vtable.cpp`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, Ordering};

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDeviceAndSwapChain, ID3D11Device, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_MODE_DESC, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGISwapChain, IDXGISwapChain1, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::Memory::{VirtualProtect, PAGE_PROTECTION_FLAGS, PAGE_READWRITE};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassExW, UnregisterClassW, HWND_MESSAGE, WNDCLASSEXW,
    WS_OVERLAPPED, WS_POPUP,
};

/// Replaces the function pointer at `slot` with `hook`: VirtualProtect to writable, an interlocked write, the old
/// protection back. Returns the pointer it replaced, or null when the page could not be made writable. Mirrors C++
/// `PatchPointer`.
///
/// # Safety
/// `slot` must point at a valid, pointer-aligned function-pointer slot (a vtable or IAT entry) that stays mapped.
pub unsafe fn patch_pointer(slot: *mut *mut c_void, hook: *mut c_void) -> *mut c_void {
    let mut old = PAGE_PROTECTION_FLAGS(0);
    if VirtualProtect(slot as *const c_void, std::mem::size_of::<*mut c_void>(), PAGE_READWRITE, &mut old).is_err() {
        return std::ptr::null_mut();
    }
    let atomic = &*(slot as *const AtomicPtr<c_void>);
    let previous = atomic.swap(hook, Ordering::SeqCst);
    let mut unused = PAGE_PROTECTION_FLAGS(0);
    let _ = VirtualProtect(slot as *const c_void, std::mem::size_of::<*mut c_void>(), old, &mut unused);
    let _ = FlushInstructionCache(GetCurrentProcess(), Some(slot as *const c_void), std::mem::size_of::<*mut c_void>());
    previous
}

/// The base of a COM object's vtable (`void**` in C++): the array of function pointers every instance of the class
/// shares.
///
/// # Safety
/// `iface` must be a live COM interface pointer.
pub unsafe fn interface_vtable<I: Interface>(iface: &I) -> *mut *mut c_void {
    let object: *mut c_void = std::mem::transmute_copy(iface);
    *(object as *const *mut *mut c_void)
}

/// The vtables of the DXGI swap chain implementation, read from a dummy device and swap chain.
#[derive(Clone, Copy, Default)]
pub struct SwapChainVtables {
    pub swap_chain: *mut *mut c_void,  // IDXGISwapChain
    pub swap_chain1: *mut *mut c_void, // IDXGISwapChain1 (null before DXGI 1.2)
}

const WINDOW_CLASS: PCWSTR = w!("PlayOutOverlayDummy");

unsafe extern "system" fn dummy_wndproc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    DefWindowProcW(window, message, wparam, lparam)
}

/// A window of the DLL's own for the dummy swap chain: message-only first, a hidden 8x8 popup if DXGI refuses it.
unsafe fn make_window(message_only: bool) -> HWND {
    let style = if message_only { WS_OVERLAPPED } else { WS_POPUP };
    let parent = if message_only { Some(HWND_MESSAGE) } else { None };
    CreateWindowExW(
        Default::default(),
        WINDOW_CLASS,
        w!("PlayOut overlay"),
        style,
        0,
        0,
        8,
        8,
        parent,
        None,
        Some(crate::self_hinstance()),
        None,
    )
    .unwrap_or_default()
}

unsafe fn create_dummy(window: HWND) -> windows::core::Result<IDXGISwapChain> {
    let mut desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 8,
            Height: 8,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: window,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        ..Default::default()
    };
    let mut swap_chain: Option<IDXGISwapChain> = None;
    let mut device: Option<ID3D11Device> = None;
    let mut last = windows::core::Error::from(windows::Win32::Foundation::E_FAIL);
    for driver_type in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let result = D3D11CreateDeviceAndSwapChain(
            None,
            driver_type,
            Default::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut desc),
            Some(&mut swap_chain),
            Some(&mut device),
            None,
            None,
        );
        match result {
            Ok(()) => {
                if let Some(sc) = swap_chain {
                    return Ok(sc);
                }
            }
            Err(e) => last = e,
        }
        swap_chain = None;
        device = None;
    }
    Err(last)
}

/// Creates the dummy device and swap chain on a message-only window of its own; `error` says why it failed. Mirrors
/// C++ `FindSwapChainVtables`.
pub fn find_swap_chain_vtables() -> Result<SwapChainVtables, String> {
    // SAFETY: Win32 window + DXGI calls with valid arguments; the dummy objects are dropped before return.
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(dummy_wndproc),
            hInstance: crate::self_hinstance(),
            lpszClassName: WINDOW_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let mut out = SwapChainVtables::default();
        let mut last_error: windows::core::HRESULT = windows::Win32::Foundation::E_FAIL;
        for message_only in [true, false] {
            let window = make_window(message_only);
            if window.is_invalid() {
                continue;
            }
            let created = create_dummy(window);
            match &created {
                Ok(swap_chain) => {
                    out.swap_chain = interface_vtable(swap_chain);
                    if let Ok(swap_chain1) = swap_chain.cast::<IDXGISwapChain1>() {
                        out.swap_chain1 = interface_vtable(&swap_chain1);
                    }
                }
                Err(e) => last_error = e.code(),
            }
            let _ = DestroyWindow(window);
            if created.is_ok() {
                break;
            }
        }
        let _ = UnregisterClassW(WINDOW_CLASS, Some(crate::self_hinstance()));
        if out.swap_chain.is_null() {
            return Err(format!(
                "the dummy Direct3D 11 swap chain could not be created (0x{:08X})",
                last_error.0 as u32
            ));
        }
        Ok(out)
    }
}
