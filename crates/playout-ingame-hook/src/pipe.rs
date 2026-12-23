//! The worker thread: reads the config mapping, installs the hooks, then runs sessions with PlayOut over the named
//! pipe (PROTOCOL.md, sections 2-4): HELLO, a reader thread for PlayOut's messages, the PING watchdog, and
//! dormancy / reconnects. Port of C++ `hook/pipe.cpp`.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE,
};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, ResetEvent, SetEvent, Sleep, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::state::{self, SendHandle};
use crate::{input, present};
use playout_ingame_common::protocol as proto;
use playout_ingame_common::PLAYOUT_INGAME_VERSION;

const HEARTBEAT_MS: u64 = 2000;
const RECONNECT_POLL_MS: u32 = 500;
const NO_SWAP_CHAIN_MS: u64 = 1000;
const WRITE_TIMEOUT_MS: u32 = 3000;
const INPUT_RESCAN_MS: u64 = 5000;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

struct Config {
    playout_pid: u32,
    pipe: String,
    token: String,
}

/// Why a session ended.
#[derive(Clone, Copy)]
enum End {
    PipeLost,
    Detach,
    Heartbeat,
    Fault,
    Refused,
}

static G_LAST_PING: AtomicU64 = AtomicU64::new(0);
static G_DETACH: AtomicBool = AtomicBool::new(false);

/// Reads the config mapping when it holds a token other than `last_token`; marks it consumed. `None` when there is no
/// mapping, it is not valid, or it is the one already used. C++ `ReadConfig`.
fn read_config(last_token: &str) -> Option<Config> {
    let name = format!("{}{}", proto::CONFIG_MAPPING_PREFIX, unsafe { GetCurrentProcessId() });
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: opening and mapping a named section; the view is unmapped before return.
    unsafe {
        let mapping = OpenFileMappingW(FILE_MAP_READ.0 | FILE_MAP_WRITE.0, false, PCWSTR(wide.as_ptr())).ok()?;
        let view = MapViewOfFile(
            mapping,
            FILE_MAP_READ | FILE_MAP_WRITE,
            0,
            0,
            std::mem::size_of::<proto::ConfigMapping>(),
        );
        let mut result = None;
        if !view.Value.is_null() {
            let config = view.Value as *mut proto::ConfigMapping;
            let cfg = std::ptr::read_unaligned(config);
            if cfg.magic == proto::CONFIG_MAGIC && cfg.version == proto::CONFIG_VERSION {
                std::sync::atomic::fence(Ordering::SeqCst);
                let token = c_bytes_to_string(&cfg.token);
                let pipe = c_wide_to_string(&cfg.pipe);
                if last_token != token && token.len() == 64 {
                    // Mark consumed (InterlockedExchange in C++); the field is 4-aligned in the page-aligned view.
                    let consumed = std::ptr::addr_of_mut!((*config).consumed) as *const AtomicI32;
                    (*consumed).store(1, Ordering::SeqCst);
                    result = Some(Config {
                        playout_pid: cfg.playout_pid,
                        pipe,
                        token,
                    });
                }
            }
            let _ = UnmapViewOfFile(view);
        }
        let _ = CloseHandle(mapping);
        result
    }
}

fn c_bytes_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn c_wide_to_string(wide: &[u16]) -> String {
    let end = wide.iter().position(|&w| w == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

// ---- pipe I/O (overlapped: the reader and the writer use the handle at the same time) -----------------------------

/// Reads exactly `data.len()` bytes; false on pipe loss or when `stop` is signalled. C++ `ReadExact`.
unsafe fn read_exact(pipe: HANDLE, stop: HANDLE, event: HANDLE, data: &mut [u8]) -> bool {
    let mut offset = 0;
    while offset < data.len() {
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = event;
        let _ = ResetEvent(event);
        let chunk = (data.len() - offset).min(1 << 20);
        let buf = std::slice::from_raw_parts_mut(data.as_mut_ptr().add(offset), chunk);
        if let Err(e) = ReadFile(pipe, Some(buf), None, Some(&mut ov)) {
            if e.code() != HRESULT::from_win32(ERROR_IO_PENDING.0) {
                return false;
            }
        }
        let waits = [event, stop];
        if WaitForMultipleObjects(&waits, false, u32::MAX).0 != 0 {
            let _ = CancelIoEx(pipe, Some(&ov));
            let mut ignored = 0u32;
            let _ = GetOverlappedResult(pipe, &ov, &mut ignored, true);
            return false;
        }
        let mut got = 0u32;
        if GetOverlappedResult(pipe, &ov, &mut got, false).is_err() || got == 0 {
            return false;
        }
        offset += got as usize;
    }
    true
}

/// Writes all of `data`; false on pipe loss or write timeout. C++ `WriteAll`.
unsafe fn write_all(pipe: HANDLE, event: HANDLE, data: &[u8]) -> bool {
    let mut offset = 0;
    while offset < data.len() {
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = event;
        let _ = ResetEvent(event);
        let chunk = (data.len() - offset).min(1 << 20);
        let buf = std::slice::from_raw_parts(data.as_ptr().add(offset), chunk);
        if let Err(e) = WriteFile(pipe, Some(buf), None, Some(&mut ov)) {
            if e.code() != HRESULT::from_win32(ERROR_IO_PENDING.0) {
                return false;
            }
        }
        if WaitForSingleObject(event, WRITE_TIMEOUT_MS).0 != 0 {
            let _ = CancelIoEx(pipe, Some(&ov));
            let mut ignored = 0u32;
            let _ = GetOverlappedResult(pipe, &ov, &mut ignored, true);
            return false; // PlayOut stopped reading
        }
        let mut put = 0u32;
        if GetOverlappedResult(pipe, &ov, &mut put, false).is_err() || put == 0 {
            return false;
        }
        offset += put as usize;
    }
    true
}

unsafe fn write_message(pipe: HANDLE, event: HANDLE, msg_type: u32, payload: &[u8]) -> bool {
    let mut bytes = Vec::with_capacity(proto::HEADER_BYTES as usize + payload.len());
    bytes.extend_from_slice(&msg_type.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    write_all(pipe, event, &bytes)
}

unsafe fn connect(name: &str) -> Option<HANDLE> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let until = GetTickCount64() + 5000;
    loop {
        // SECURITY_IDENTIFICATION: the server may identify the game's user but never act as it.
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
        match CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        ) {
            Ok(pipe) => return Some(pipe),
            Err(e) => {
                if GetTickCount64() >= until {
                    return None;
                }
                let code = HRESULT::from_win32(ERROR_PIPE_BUSY.0);
                let not_found = HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0);
                if e.code() == code {
                    let _ = WaitNamedPipeW(PCWSTR(wide.as_ptr()), 500);
                } else if e.code() == not_found {
                    Sleep(200);
                } else {
                    return None;
                }
            }
        }
    }
}

fn hello_json(config: &Config) -> String {
    let t = state::get_target();
    format!(
        "{{\"proto\":{},\"dll\":\"{}\",\"pid\":{},\"token\":\"{}\",\"api\":\"d3d11\",\"width\":{},\"height\":{},\"format\":{},\"exclusive\":{},\"hwnd\":\"{}\"}}",
        proto::PROTOCOL_VERSION,
        PLAYOUT_INGAME_VERSION,
        unsafe { GetCurrentProcessId() },
        config.token,
        t.width,
        t.height,
        t.format,
        t.exclusive,
        t.hwnd
    )
}

// ---- reading PlayOut's messages -----------------------------------------------------------------------------------

fn on_message(msg_type: u32, payload: &[u8]) {
    let json = String::from_utf8_lossy(payload);
    match msg_type {
        proto::MSG_SHOW => {
            state::G_HOLD_WANTED.store(state::json_bool(&json, "hold", false), Ordering::SeqCst);
            state::G_ANY_MODE.store(state::json_bool(&json, "anyMode", false), Ordering::SeqCst);
            state::G_INPUT_BLOCKED.store(true, Ordering::SeqCst);
            state::G_SHOW_TICK.store(unsafe { GetTickCount64() }, Ordering::SeqCst);
            state::G_SHOW_GEN.fetch_add(1, Ordering::SeqCst);
            state::G_SHOW.store(true, Ordering::SeqCst);
            input::install_input_hooks(); // modules loaded since the last scan
        }
        proto::MSG_HIDE => {
            state::G_SHOW.store(false, Ordering::SeqCst);
            state::G_HOLD_WANTED.store(false, Ordering::SeqCst);
            // The hold loop sees the flags at its next frame; answer once it has left (or after a second regardless).
            let until = unsafe { GetTickCount64() } + 1000;
            while state::G_IN_HOLD.load(Ordering::SeqCst) && unsafe { GetTickCount64() } < until {
                unsafe { Sleep(5) };
            }
            state::send_empty(proto::MSG_HIDDEN);
        }
        proto::MSG_FRAME => {
            if !state::apply_frame(payload) {
                state::log("warn", "a malformed FRAME was ignored");
            }
        }
        proto::MSG_PING => {
            G_LAST_PING.store(unsafe { GetTickCount64() }, Ordering::SeqCst);
            state::send_empty(proto::MSG_PONG);
        }
        proto::MSG_INPUT_RELEASE => {
            state::G_INPUT_BLOCKED.store(false, Ordering::SeqCst);
        }
        proto::MSG_DETACH => {
            G_DETACH.store(true, Ordering::SeqCst);
        }
        other => {
            state::log("warn", &format!("unknown message type {other}"));
        }
    }
}

/// The reader thread: messages until the pipe fails, `stop` is signalled, DETACH or a protocol error. C++ `ReaderMain`.
fn reader_main(pipe: SendHandle, stop: SendHandle, done: SendHandle) {
    // SAFETY: the handles stay valid until the session joins this thread.
    unsafe {
        let event = CreateEventW(None, true, false, PCWSTR::null()).unwrap_or_default();
        let mut payload: Vec<u8> = Vec::new();
        while !event.is_invalid() && !G_DETACH.load(Ordering::SeqCst) {
            let mut header = [0u8; proto::HEADER_BYTES as usize];
            if !read_exact(pipe.0, stop.0, event, &mut header) {
                break;
            }
            let msg_type = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
            let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
            if length > proto::MAX_PAYLOAD_BYTES {
                state::log("error", "a message over the size limit: disconnecting");
                break;
            }
            payload.resize(length as usize, 0);
            if length != 0 && !read_exact(pipe.0, stop.0, event, &mut payload) {
                break;
            }
            on_message(msg_type, &payload);
        }
        if !event.is_invalid() {
            let _ = CloseHandle(event);
        }
        let _ = SetEvent(done.0);
    }
}

// ---- one session ------------------------------------------------------------------------------------------------

unsafe fn run_session(config: &Config, hook_status: &str) -> End {
    let pipe = match connect(&config.pipe) {
        Some(p) => p,
        None => return End::PipeLost,
    };
    let mut server = 0u32;
    if GetNamedPipeServerProcessId(pipe, &mut server).is_err() || server != config.playout_pid {
        // Not PlayOut's pipe: say nothing and stay dormant.
        let _ = CloseHandle(pipe);
        return End::Refused;
    }
    let write_event = CreateEventW(None, true, false, PCWSTR::null()).unwrap_or_default();
    let stop = CreateEventW(None, true, false, PCWSTR::null()).unwrap_or_default();
    let reader_done = CreateEventW(None, true, false, PCWSTR::null()).unwrap_or_default();
    if write_event.is_invalid()
        || stop.is_invalid()
        || reader_done.is_invalid()
        || !write_message(pipe, write_event, proto::MSG_HELLO, hello_json(config).as_bytes())
    {
        for h in [write_event, stop, reader_done] {
            state::close_handle(h);
        }
        let _ = CloseHandle(pipe);
        return End::PipeLost;
    }

    state::clear_queue();
    {
        // A new session starts transparent: nothing from an earlier PlayOut session is shown before its first FRAME.
        let mut image = state::G_IMAGE.lock().unwrap();
        image.pixels.clear();
        image.width = 0;
        image.height = 0;
        image.dirty_left = 0;
        image.dirty_top = 0;
        image.dirty_right = 0;
        image.dirty_bottom = 0;
        image.size_version += 1;
    }
    G_DETACH.store(false, Ordering::SeqCst);
    G_LAST_PING.store(GetTickCount64(), Ordering::SeqCst);
    state::G_SESSION.store(true, Ordering::SeqCst);
    state::log("info", &format!("connected; {hook_status}; {}", input::input_hook_summary()));

    let reader_handles = (SendHandle(pipe), SendHandle(stop), SendHandle(reader_done));
    let reader = std::thread::spawn(move || reader_main(reader_handles.0, reader_handles.1, reader_handles.2));

    let mut end = End::PipeLost;
    let mut last_rescan = GetTickCount64();
    loop {
        let waits = [state::queue_event(), reader_done];
        let woke = WaitForMultipleObjects(&waits, false, 100);
        let mut lost = false;
        for (msg_type, payload) in state::take_queue() {
            if !write_message(pipe, write_event, msg_type, &payload) {
                lost = true;
                break;
            }
        }
        let now = GetTickCount64();
        if state::G_FAULTED.load(Ordering::SeqCst) {
            end = End::Fault;
            break;
        }
        if lost {
            break;
        }
        if woke.0 == 1 {
            end = if G_DETACH.load(Ordering::SeqCst) { End::Detach } else { End::PipeLost };
            break;
        }
        if now - G_LAST_PING.load(Ordering::SeqCst) > HEARTBEAT_MS {
            end = End::Heartbeat;
            break;
        }
        // SHOW with no Present on any swap chain within a second: nothing to draw on.
        let gen = state::G_SHOW_GEN.load(Ordering::SeqCst);
        if state::G_SHOW.load(Ordering::SeqCst)
            && state::G_ANSWERED_GEN.load(Ordering::SeqCst) != gen
            && now - state::G_SHOW_TICK.load(Ordering::SeqCst) > NO_SWAP_CHAIN_MS
            && state::G_LAST_PRESENT_TICK.load(Ordering::SeqCst) < state::G_SHOW_TICK.load(Ordering::SeqCst)
        {
            state::G_ANSWERED_GEN.store(gen, Ordering::SeqCst);
            state::send(proto::MSG_UNSUPPORTED, b"{\"reason\":\"no-swapchain\"}".to_vec());
        }
        if now - last_rescan > INPUT_RESCAN_MS {
            last_rescan = now;
            input::install_input_hooks();
        }
    }

    // Dormant: stop drawing, end any hold, unblock input; the hooks only call the originals from here on.
    state::G_SESSION.store(false, Ordering::SeqCst);
    state::reset_show_state();
    let _ = SetEvent(stop);
    let _ = CancelIoEx(pipe, None);
    let _ = reader.join();
    state::clear_queue();
    let _ = CloseHandle(pipe);
    for h in [write_event, stop, reader_done] {
        state::close_handle(h);
    }
    end
}

fn end_name(end: End) -> &'static str {
    match end {
        End::PipeLost => "the pipe was lost",
        End::Detach => "PlayOut detached",
        End::Heartbeat => "no PING for 2 s",
        End::Fault => "a hook faulted",
        End::Refused => "the pipe is not PlayOut's",
    }
}

/// The worker thread's body: config mapping, hooks, sessions with PlayOut, reconnects. C++ `WorkerMain`.
pub fn worker_main() {
    let mut config: Option<Config> = None;
    // `inject` writes the mapping before loading the DLL; a few tries cover a slow start.
    for _ in 0..20 {
        if config.is_some() {
            break;
        }
        config = read_config("");
        if config.is_none() {
            unsafe { Sleep(100) };
        }
    }

    let hook_status = match present::install_swap_chain_hooks() {
        Ok(()) => "swap chain hooked".to_string(),
        Err(e) => format!("swap chain NOT hooked: {e}"),
    };
    state::log_debug(&format!("[PlayOutOverlay] {hook_status}\n"));
    input::install_input_hooks();

    let mut last_token = String::new();
    loop {
        if let Some(cfg) = &config {
            last_token = cfg.token.clone();
            let end = unsafe { run_session(cfg, &hook_status) };
            state::log_debug(&format!("[PlayOutOverlay] dormant: {}\n", end_name(end)));
            if matches!(end, End::Fault) {
                return; // faulted: dormant for good
            }
        }
        config = None;
        while config.is_none() {
            unsafe { Sleep(RECONNECT_POLL_MS) };
            if state::G_FAULTED.load(Ordering::SeqCst) {
                return;
            }
            config = read_config(&last_token);
        }
    }
}
