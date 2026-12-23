//! The state the DLL's threads share (the pipe worker, the pipe reader and the game's render thread). Port of C++
//! `hook/state.cpp` / `hook/state.h`: shared flags, the outgoing message queue, FRAME handling and the small JSON
//! helpers.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::PCSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringA;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

use playout_ingame_common::protocol as proto;

// ---- session ----------------------------------------------------------------------------------------------------

/// Connected to PlayOut and HELLO sent: the hooks may draw and block input.
pub static G_SESSION: AtomicBool = AtomicBool::new(false);
/// A hook faulted: every hook only calls the original from now on, for good.
pub static G_FAULTED: AtomicBool = AtomicBool::new(false);
/// SHOW is on: draw the overlay on the target swap chain.
pub static G_SHOW: AtomicBool = AtomicBool::new(false);
/// The last SHOW asked for the hold loop (Pause the game).
pub static G_HOLD_WANTED: AtomicBool = AtomicBool::new(false);
/// Test-only SHOW field: draw on swap chains that are not in exclusive full screen too.
pub static G_ANY_MODE: AtomicBool = AtomicBool::new(false);
/// The game's controller reads return "nothing pressed" (SHOW until INPUT_RELEASE).
pub static G_INPUT_BLOCKED: AtomicBool = AtomicBool::new(false);
/// The render thread is inside the hold loop.
pub static G_IN_HOLD: AtomicBool = AtomicBool::new(false);
/// Counts SHOW messages; the render thread answers each one once (PRESENTING or UNSUPPORTED).
pub static G_SHOW_GEN: AtomicU32 = AtomicU32::new(0);
/// The SHOW generation already answered with PRESENTING or UNSUPPORTED.
pub static G_ANSWERED_GEN: AtomicU32 = AtomicU32::new(0);
/// GetTickCount64 of the last SHOW and of the last Present of any swap chain.
pub static G_SHOW_TICK: AtomicU64 = AtomicU64::new(0);
pub static G_LAST_PRESENT_TICK: AtomicU64 = AtomicU64::new(0);

/// Whether the hooks may act (a session is up and nothing faulted).
pub fn active() -> bool {
    G_SESSION.load(Ordering::SeqCst) && !G_FAULTED.load(Ordering::SeqCst)
}

/// Whether the game's controller reads are blocked right now.
pub fn input_blocked() -> bool {
    active() && (G_INPUT_BLOCKED.load(Ordering::SeqCst) || G_IN_HOLD.load(Ordering::SeqCst))
}

/// Ends showing, holding and input blocking (going dormant).
pub fn reset_show_state() {
    G_SHOW.store(false, Ordering::SeqCst);
    G_HOLD_WANTED.store(false, Ordering::SeqCst);
    G_ANY_MODE.store(false, Ordering::SeqCst);
    G_INPUT_BLOCKED.store(false, Ordering::SeqCst);
}

// ---- the swap chain being drawn on --------------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct TargetInfo {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub exclusive: bool,
    pub hwnd: u64,
}

static G_TARGET: Mutex<TargetInfo> = Mutex::new(TargetInfo {
    width: 0,
    height: 0,
    format: 0,
    exclusive: false,
    hwnd: 0,
});

/// The back buffer of the swap chain last presented (for HELLO and RESIZE).
pub fn get_target() -> TargetInfo {
    *G_TARGET.lock().unwrap()
}

/// Stores `info`; true when it differs from what was stored.
pub fn set_target(info: TargetInfo) -> bool {
    let mut target = G_TARGET.lock().unwrap();
    let changed = *target != info;
    *target = info;
    changed
}

// ---- the overlay image (FRAME) ------------------------------------------------------------------------------------

#[derive(Default)]
pub struct OverlayImage {
    pub pixels: Vec<u8>, // width * height * 4, BGRA premultiplied
    pub width: u32,
    pub height: u32,
    // The rectangle changed since the GPU copy was last updated (right/bottom exclusive); empty when none.
    pub dirty_left: u32,
    pub dirty_top: u32,
    pub dirty_right: u32,
    pub dirty_bottom: u32,
    // Bumped when the size changes: the GPU texture is made again from the whole image.
    pub size_version: u64,
}

pub static G_IMAGE: Mutex<OverlayImage> = Mutex::new(OverlayImage {
    pixels: Vec::new(),
    width: 0,
    height: 0,
    dirty_left: 0,
    dirty_top: 0,
    dirty_right: 0,
    dirty_bottom: 0,
    size_version: 0,
});

/// Applies one FRAME payload to `G_IMAGE`; false when it is malformed. Mirrors C++ `ApplyFrame`.
pub fn apply_frame(payload: &[u8]) -> bool {
    let header_bytes = proto::FRAME_HEADER_BYTES as usize;
    if payload.len() < header_bytes {
        return false;
    }
    let h = read_frame_header(payload);
    if h.full_width == 0 || h.full_height == 0 || h.full_width > 16384 || h.full_height > 16384 {
        return false;
    }
    if h.w > h.full_width
        || h.h > h.full_height
        || h.x > h.full_width - h.w
        || h.y > h.full_height - h.h
    {
        return false;
    }
    if payload.len() != header_bytes + (h.w as usize) * (h.h as usize) * 4 {
        return false;
    }
    let mut image = G_IMAGE.lock().unwrap();
    if h.full_width != image.width || h.full_height != image.height {
        // A new size: transparent at the new size first; the texture is made again from the whole image.
        image.width = h.full_width;
        image.height = h.full_height;
        image.pixels = vec![0u8; (h.full_width as usize) * (h.full_height as usize) * 4];
        image.size_version += 1;
        image.dirty_left = 0;
        image.dirty_top = 0;
        image.dirty_right = 0;
        image.dirty_bottom = 0;
    }
    let src = &payload[header_bytes..];
    let row_bytes = (h.w as usize) * 4;
    let full_width = image.width as usize;
    for row in 0..h.h {
        let dst = ((h.y + row) as usize * full_width + h.x as usize) * 4;
        let src_off = row as usize * row_bytes;
        image.pixels[dst..dst + row_bytes].copy_from_slice(&src[src_off..src_off + row_bytes]);
    }
    if h.w != 0 && h.h != 0 {
        if image.dirty_right <= image.dirty_left || image.dirty_bottom <= image.dirty_top {
            image.dirty_left = h.x;
            image.dirty_top = h.y;
            image.dirty_right = h.x + h.w;
            image.dirty_bottom = h.y + h.h;
        } else {
            image.dirty_left = image.dirty_left.min(h.x);
            image.dirty_top = image.dirty_top.min(h.y);
            image.dirty_right = image.dirty_right.max(h.x + h.w);
            image.dirty_bottom = image.dirty_bottom.max(h.y + h.h);
        }
    }
    true
}

fn read_frame_header(payload: &[u8]) -> proto::FrameHeader {
    let u = |o: usize| u32::from_le_bytes([payload[o], payload[o + 1], payload[o + 2], payload[o + 3]]);
    proto::FrameHeader {
        x: u(0),
        y: u(4),
        w: u(8),
        h: u(12),
        full_width: u(16),
        full_height: u(20),
    }
}

// ---- messages to PlayOut ------------------------------------------------------------------------------------------

/// Most messages that can wait to be written; beyond it LOG messages are dropped first.
const QUEUE_LIMIT: usize = 256;

static G_QUEUE: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::new(Vec::new());

/// A HANDLE that can cross threads. Win32 event/pipe handles are process-wide, so this is sound for the DLL's use.
#[derive(Clone, Copy)]
pub struct SendHandle(pub HANDLE);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

static G_QUEUE_EVENT: OnceLock<SendHandle> = OnceLock::new();

/// Signalled when a message is queued (an auto-reset event, created once).
pub fn queue_event() -> HANDLE {
    G_QUEUE_EVENT
        .get_or_init(|| {
            // SAFETY: a plain auto-reset, initially unsignalled event.
            let handle =
                unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }.unwrap_or_default();
            SendHandle(handle)
        })
        .0
}

/// Queues a message for the pipe worker to write (dropped while no session is up). Mirrors C++ `Send`.
pub fn send(msg_type: u32, payload: Vec<u8>) {
    if !G_SESSION.load(Ordering::SeqCst) {
        return;
    }
    {
        let mut queue = G_QUEUE.lock().unwrap();
        if queue.len() >= QUEUE_LIMIT {
            match queue.iter().position(|m| m.0 == proto::MSG_LOG) {
                Some(index) => {
                    queue.remove(index);
                }
                None => return,
            }
        }
        queue.push((msg_type, payload));
    }
    // SAFETY: the event handle lives for the process lifetime.
    unsafe {
        let _ = SetEvent(queue_event());
    }
}

/// Queues an empty-payload message.
pub fn send_empty(msg_type: u32) {
    send(msg_type, Vec::new());
}

/// Queues a LOG message (and writes it to the debugger output). Mirrors C++ `Log`.
pub fn log(level: &str, message: &str) {
    let debug = format!("[PlayOutOverlay] {message}\n");
    output_debug(&debug);
    let json = format!(
        "{{\"level\":{},\"message\":{}}}",
        json_string(level),
        json_string(message)
    );
    send(proto::MSG_LOG, json.into_bytes());
}

/// Marks the DLL faulted, ends showing and queues FAULT; called from the hooks' exception handling. Mirrors
/// C++ `ReportFault`.
pub fn report_fault(where_: &str, code: u32) {
    if G_FAULTED.swap(true, Ordering::SeqCst) {
        return;
    }
    reset_show_state();
    let text = format!("{{\"where\":\"{where_}\",\"code\":{code}}}");
    output_debug("[PlayOutOverlay] a hook faulted; the overlay is off until the game restarts\n");
    send(proto::MSG_FAULT, text.into_bytes());
}

/// Takes the queued messages (the worker writes them).
pub fn take_queue() -> Vec<(u32, Vec<u8>)> {
    std::mem::take(&mut *G_QUEUE.lock().unwrap())
}

/// Drops the queued messages (a session ended).
pub fn clear_queue() {
    G_QUEUE.lock().unwrap().clear();
}

/// Writes a line to the debugger output (no pipe message). Used by the worker's own trace.
pub fn log_debug(text: &str) {
    output_debug(text);
}

fn output_debug(text: &str) {
    let mut bytes: Vec<u8> = text.bytes().collect();
    bytes.push(0);
    // SAFETY: a NUL-terminated ASCII string.
    unsafe { OutputDebugStringA(PCSTR(bytes.as_ptr())) };
}

// ---- small JSON helpers -------------------------------------------------------------------------------------------

/// JSON-encodes `text` as a quoted string. Mirrors C++ `JsonString`.
pub fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for b in text.bytes() {
        if b == b'"' || b == b'\\' {
            out.push('\\');
            out.push(b as char);
        } else if b < 0x20 {
            out.push_str(&format!("\\u{:04x}", b));
        } else {
            out.push(b as char);
        }
    }
    out.push('"');
    out
}

/// The boolean `key` of a flat JSON object `json`, or `fallback` when it is missing. Mirrors C++ `JsonBool`.
pub fn json_bool(json: &str, key: &str, fallback: bool) -> bool {
    let quoted = format!("\"{key}\"");
    let Some(mut at) = json.find(&quoted) else {
        return fallback;
    };
    at += quoted.len();
    let Some(colon) = json[at..].find(':') else {
        return fallback;
    };
    at += colon + 1;
    let rest = json[at..].trim_start_matches([' ', '\t', '\r', '\n']);
    if rest.starts_with("true") {
        return true;
    }
    if rest.starts_with("false") {
        return false;
    }
    fallback
}

/// Close a handle, ignoring errors (used in cleanup paths).
pub fn close_handle(handle: HANDLE) {
    if !handle.is_invalid() {
        // SAFETY: closing a handle owned by the caller.
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}
