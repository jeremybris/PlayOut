//! `PlayOutIngameTest.exe`: a tiny Direct3D 11 "game" for the harness (never shipped). Port of C++
//! `ingame-helper/testapp/main.cpp`. It clears its window to an animated colour, reads `XInputGetState` (imported
//! from `xinput9_1_0.dll`) every frame, and prints one JSON line per second on stdout.
//!
//! Arguments: `--windowed` (default) | `--exclusive`, `--seconds <n>` (default 30), `--readback`, `--width/--height <px>`.

#![cfg(windows)]
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_MODE_DESC, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGISwapChain, DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH,
    DXGI_SWAP_EFFECT_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GetModuleHandleW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::Input::XboxController::XINPUT_STATE;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CreateWindowExW, DefWindowProcW, DispatchMessageW, LoadCursorW, PeekMessageW, PostMessageW,
    PostQuitMessage, RegisterClassExW, ShowWindow, TranslateMessage, CW_USEDEFAULT, IDC_ARROW, MSG, PM_REMOVE,
    SW_SHOW, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};

// The `XInputGetState` import address table slot the overlay patches (C++ `extern "C" void* __imp_XInputGetState`).
#[link(name = "xinput9_1_0")]
extern "system" {
    fn XInputGetState(dwUserIndex: u32, pState: *mut XINPUT_STATE) -> u32;
}
extern "C" {
    #[link_name = "__imp_XInputGetState"]
    static IMP_XINPUT_GET_STATE: *const c_void;
}

const ERROR_SUCCESS: u32 = 0;

#[derive(Default)]
struct Stats {
    frames: AtomicU64,
    loop_ticks: AtomicU64,
    fullscreen: AtomicBool,
    buttons: AtomicU32,
    pixel: AtomicU32,
    quit: AtomicBool,
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(window, message, wparam, lparam)
}

/// Whether the `XInputGetState` import slot points outside `xinput9_1_0.dll` (the overlay hooked it). C++ `XInputHooked`.
unsafe fn xinput_hooked() -> bool {
    let mut owner = HMODULE::default();
    let _ = GetModuleHandleExW(
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        PCWSTR(IMP_XINPUT_GET_STATE as *const u16),
        &mut owner,
    );
    owner != GetModuleHandleW(w!("xinput9_1_0.dll")).unwrap_or_default()
}

unsafe fn read_centre(device: &ID3D11Device, context: &ID3D11DeviceContext, swap_chain: &IDXGISwapChain) -> u32 {
    let back_buffer: ID3D11Texture2D = match swap_chain.GetBuffer(0) {
        Ok(b) => b,
        Err(_) => return 0,
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    back_buffer.GetDesc(&mut desc);
    let mut staging = desc;
    staging.Width = 1;
    staging.Height = 1;
    staging.Usage = D3D11_USAGE_STAGING;
    staging.BindFlags = 0;
    staging.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging.MiscFlags = 0;
    let mut texture: Option<ID3D11Texture2D> = None;
    if device.CreateTexture2D(&staging, None, Some(&mut texture)).is_err() {
        return 0;
    }
    let texture = texture.unwrap();
    let box_ = D3D11_BOX {
        left: desc.Width / 2,
        top: desc.Height / 2,
        front: 0,
        right: desc.Width / 2 + 1,
        bottom: desc.Height / 2 + 1,
        back: 1,
    };
    context.CopySubresourceRegion(&texture, 0, 0, 0, 0, &back_buffer, 0, Some(&box_));
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    if context.Map(&texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).is_err() {
        return 0;
    }
    let p = mapped.pData as *const u8;
    let rgba = ((*p as u32) << 24) | ((*p.add(1) as u32) << 16) | ((*p.add(2) as u32) << 8) | *p.add(3) as u32; // R8G8B8A8
    context.Unmap(&texture, 0);
    rgba
}

/// A pointer moved into the reporter thread. The test app shares the swap chain and window the way the C++ does.
struct SendPtr<T>(T);
unsafe impl<T> Send for SendPtr<T> {}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut exclusive = false;
    let mut seconds = 30i32;
    let mut width = 1280u32;
    let mut height = 720u32;
    let mut readback = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--exclusive" => exclusive = true,
            "--windowed" => exclusive = false,
            "--readback" => readback = true,
            "--seconds" if i + 1 < args.len() => {
                seconds = args[i + 1].parse().unwrap_or(30);
                i += 1;
            }
            "--width" if i + 1 < args.len() => {
                width = args[i + 1].parse().unwrap_or(1280);
                i += 1;
            }
            "--height" if i + 1 < args.len() => {
                height = args[i + 1].parse().unwrap_or(720);
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }

    // SAFETY: a straightforward Win32 + Direct3D 11 message-loop application.
    unsafe {
        run(exclusive, seconds, width, height, readback);
    }
}

unsafe fn run(exclusive: bool, seconds: i32, width: u32, height: u32, readback: bool) {
    let stats = Arc::new(Stats::default());
    let instance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        lpszClassName: w!("PlayOutIngameTest"),
        ..Default::default()
    };
    RegisterClassExW(&wc);
    let mut rect = windows::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    let _ = AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false);
    let window = CreateWindowExW(
        Default::default(),
        w!("PlayOutIngameTest"),
        w!("PlayOut in-game overlay test"),
        WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        rect.right - rect.left,
        rect.bottom - rect.top,
        None,
        None,
        Some(instance.into()),
        None,
    )
    .unwrap_or_default();
    let _ = ShowWindow(window, SW_SHOW);

    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: window,
        Windowed: true.into(),
        // Sequential (blt model): the back buffer keeps the presented frame, so --readback sees what was shown.
        SwapEffect: DXGI_SWAP_EFFECT_SEQUENTIAL,
        Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
        ..Default::default()
    };
    let mut swap_chain: Option<IDXGISwapChain> = None;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    if windows::Win32::Graphics::Direct3D11::D3D11CreateDeviceAndSwapChain(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        Default::default(),
        D3D11_CREATE_DEVICE_FLAG(0),
        None,
        D3D11_SDK_VERSION,
        Some(&desc),
        Some(&mut swap_chain),
        Some(&mut device),
        None,
        Some(&mut context),
    )
    .is_err()
    {
        eprintln!("no Direct3D 11 device");
        return;
    }
    let swap_chain = swap_chain.unwrap();
    let device = device.unwrap();
    let context = context.unwrap();

    if exclusive {
        if swap_chain.SetFullscreenState(true, None).is_err() {
            eprintln!("SetFullscreenState failed");
        }
        let _ = swap_chain.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH);
    }

    // One JSON line per second, from a thread of its own: it keeps reporting while the game loop is held.
    let reporter_stats = Arc::clone(&stats);
    let reporter_sc = SendPtr(swap_chain.clone());
    let reporter_win = SendPtr(window);
    let reporter = std::thread::spawn(move || {
        // Capture the whole `Send` wrappers (not their inner fields, which disjoint capture would grab as non-Send).
        let reporter_sc = reporter_sc;
        let reporter_win = reporter_win;
        let sc = reporter_sc.0;
        let win = reporter_win.0;
        for s in 0..seconds {
            if reporter_stats.quit.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1000));
            let presents = unsafe { sc.GetLastPresentCount().unwrap_or(0) };
            println!(
                "{{\"t\":{},\"frames\":{},\"presents\":{},\"fullscreen\":{},\"xinputButtons\":{},\"xinputHooked\":{},\"loopTicks\":{},\"pixel\":\"{:08x}\"}}",
                s + 1,
                reporter_stats.frames.load(Ordering::SeqCst),
                presents,
                reporter_stats.fullscreen.load(Ordering::SeqCst),
                reporter_stats.buttons.load(Ordering::SeqCst),
                unsafe { xinput_hooked() },
                reporter_stats.loop_ticks.load(Ordering::SeqCst),
                reporter_stats.pixel.load(Ordering::SeqCst),
            );
        }
        reporter_stats.quit.store(true, Ordering::SeqCst);
        unsafe {
            let _ = PostMessageW(Some(win), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    });

    let mut rtv: Option<ID3D11RenderTargetView> = None;
    let mut rtv_width = 0u32;
    let mut rtv_height = 0u32;
    let start = GetTickCount64();
    let mut last_readback = 0u64;
    let mut msg = MSG::default();
    while !stats.quit.load(Ordering::SeqCst) {
        stats.loop_ticks.fetch_add(1, Ordering::SeqCst);
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                stats.quit.store(true, Ordering::SeqCst);
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if stats.quit.load(Ordering::SeqCst) {
            break;
        }

        let mut state = XINPUT_STATE::default();
        stats.buttons.store(
            if XInputGetState(0, &mut state) == ERROR_SUCCESS {
                state.Gamepad.wButtons.0 as u32
            } else {
                0
            },
            Ordering::SeqCst,
        );
        let mut fullscreen = windows::core::BOOL(0);
        let _ = swap_chain.GetFullscreenState(Some(&mut fullscreen), None);
        stats.fullscreen.store(fullscreen.as_bool(), Ordering::SeqCst);

        if readback && GetTickCount64() - last_readback >= 250 {
            last_readback = GetTickCount64();
            stats.pixel.store(read_centre(&device, &context, &swap_chain), Ordering::SeqCst);
        }

        let current = swap_chain.GetDesc().unwrap_or_default();
        if rtv.is_none() || current.BufferDesc.Width != rtv_width || current.BufferDesc.Height != rtv_height {
            rtv = None;
            if let Ok(back_buffer) = swap_chain.GetBuffer::<ID3D11Texture2D>(0) {
                let mut made = None;
                let _ = device.CreateRenderTargetView(&back_buffer, None, Some(&mut made));
                rtv = made;
            }
            rtv_width = current.BufferDesc.Width;
            rtv_height = current.BufferDesc.Height;
        }
        let t = (GetTickCount64() - start) as f32 / 1000.0;
        let colour = [
            0.5 + 0.5 * t.sin(),
            0.5 + 0.5 * (t * 1.3 + 2.0).sin(),
            0.5 + 0.5 * (t * 0.7 + 4.0).sin(),
            1.0,
        ];
        if let Some(target) = &rtv {
            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None::<&ID3D11DepthStencilView>);
            context.ClearRenderTargetView(target, &colour);
        }
        let _ = swap_chain.Present(1, DXGI_PRESENT(0));
        stats.frames.fetch_add(1, Ordering::SeqCst);
    }
    let _ = reporter.join();
    if exclusive {
        let _ = swap_chain.SetFullscreenState(false, None);
    }
}
