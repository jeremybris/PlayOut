//! What the window was doing when it stopped answering.
//!
//! A thread of its own asks the UI thread for a sign of life. When none comes, it notes where that thread is (its call
//! stack, a few times over some seconds) in `logs\freeze.log`: addresses in PlayOut.exe, which the PDB of the same
//! build turns into names. Nothing leaves the PC, and the UI thread is held for a moment only, while it hangs anyway.

use std::ffi::c_void;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HMODULE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::Debug::{
    GetThreadContext, ReadProcessMemory, RtlLookupFunctionEntry, RtlVirtualUnwind, CONTEXT,
    CONTEXT_FLAGS, UNW_FLAG_NHANDLER,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetThreadTimes, OpenThread, ResumeThread, SuspendThread,
    THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use playout_core::logger::log;

/// "Are you there?", posted to the hidden window; its procedure calls [`answered`].
pub const WM_ALIVE: u32 = WM_APP + 0x51;

const ASK_EVERY: Duration = Duration::from_secs(1);
/// No answer for this long is a freeze (Windows says "not responding" at the same age).
const FROZEN_AFTER: Duration = Duration::from_secs(5);
/// The stack is taken this many times: one that differs each time is a loop, one that does not is a wait.
const SAMPLES: u32 = 5;
const SAMPLE_EVERY: Duration = Duration::from_millis(700);
const MAX_FRAMES: usize = 160;
/// The whole stack of the program's first thread (build.rs).
const MAX_STACK_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// The newest question that was answered.
static ANSWERED: AtomicU64 = AtomicU64::new(0);
static UI_THREAD: AtomicU32 = AtomicU32::new(0);

/// The UI thread handles [`WM_ALIVE`]: it is there.
pub fn answered(question: WPARAM) {
    ANSWERED.store(question.0 as u64, Ordering::SeqCst);
}

/// Watch the calling thread, which owns `control`.
pub fn watch(control: HWND) {
    // SAFETY: no arguments.
    UI_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    let control = control.0 as isize;
    let started = std::thread::Builder::new()
        .name("freeze-watch".into())
        .spawn(move || run(control));
    if let Err(err) = started {
        log::warn!("freezes of the window will not be noted: {err}");
    }
}

fn run(control: isize) {
    let mut question = 0_u64;
    let mut since = Instant::now();
    let mut waiting = false;
    let mut noted = false;
    loop {
        if !waiting {
            question += 1;
            since = Instant::now();
            // SAFETY: posting to a window of this process; a dead handle is an error, not a fault.
            let asked = unsafe {
                PostMessageW(
                    Some(HWND(control as _)),
                    WM_ALIVE,
                    WPARAM(question as usize),
                    LPARAM(0),
                )
            };
            // The window is gone (PlayOut ends), or the thread's message queue is full: asked again next time.
            waiting = asked.is_ok();
        }
        let before = Instant::now();
        std::thread::sleep(ASK_EVERY);
        // The PC slept, or nothing got to run: that wait says nothing about the UI thread.
        if before.elapsed() > ASK_EVERY * 3 {
            since = Instant::now();
        }
        if ANSWERED.load(Ordering::SeqCst) >= question {
            if noted {
                let seconds = since.elapsed().as_secs();
                log::warn!("the window answers again after about {seconds} s");
                append(&format!("answers again after about {seconds} s\n"));
            }
            (waiting, noted) = (false, false);
        } else if waiting && !noted && since.elapsed() >= FROZEN_AFTER {
            noted = true;
            log::error!("the window does not answer; what it is doing is noted in freeze.log");
            append(&report());
        }
    }
}

/// Where the UI thread is, several times over.
fn report() -> String {
    let mut text = format!(
        "\n{} PlayOut {} stopped answering\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        env!("CARGO_PKG_VERSION"),
    );
    let thread = UI_THREAD.load(Ordering::SeqCst);
    let first = cpu_time(thread);
    let began = Instant::now();
    for sample in 1..=SAMPLES {
        let _ = writeln!(text, "stack {sample}:");
        match stack_of(thread) {
            Some(frames) => {
                for address in frames {
                    let _ = writeln!(text, "  {}", place(address));
                }
            }
            None => text.push_str("  (could not be read)\n"),
        }
        if sample < SAMPLES {
            std::thread::sleep(SAMPLE_EVERY);
        }
    }
    if let (Some(first), Some(last)) = (first, cpu_time(thread)) {
        // Close to 100 %: it works without end. Close to 0 %: it waits for something.
        let busy = last.saturating_sub(first).as_secs_f64() / began.elapsed().as_secs_f64();
        let _ = writeln!(
            text,
            "processor time of the thread meanwhile: {:.0} %",
            busy * 100.0
        );
    }
    text
}

struct Thread(HANDLE);
impl Drop for Thread {
    fn drop(&mut self) {
        // SAFETY: opened by `open`, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn open(thread: u32) -> Option<Thread> {
    let access = THREAD_GET_CONTEXT | THREAD_SUSPEND_RESUME | THREAD_QUERY_INFORMATION;
    // SAFETY: plain call.
    unsafe { OpenThread(access, false, thread) }
        .ok()
        .map(Thread)
}

fn cpu_time(thread: u32) -> Option<Duration> {
    let thread = open(thread)?;
    let [mut created, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: plain out parameters.
    unsafe { GetThreadTimes(thread.0, &mut created, &mut ended, &mut kernel, &mut user) }.ok()?;
    let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Some(Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
}

/// A thread's registers and its stack, copied while it was held.
struct Snapshot {
    context: Box<Aligned>,
    /// [`LEAD`] zeros, the stack from `low` on, then as much room again: a function's frame is read from inside the copy
    /// at most that far.
    stack: Vec<u64>,
    low: u64,
    bytes: u64,
}

/// Words before the copy: a frame register may point up to 240 bytes above where the frame begins.
const LEAD: usize = 32;

/// CONTEXT has to lie on a 16-byte boundary.
#[repr(align(16))]
struct Aligned(CONTEXT);

/// Hold `thread` for as long as copying takes. The held thread may have any lock, the heap's for one, and it would never
/// run again if this one waited for it: between the two calls there are only system calls, and no memory is asked for.
#[cfg(target_arch = "x86_64")]
fn snapshot(thread: HANDLE) -> Option<Snapshot> {
    /// CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER
    const WANTED: CONTEXT_FLAGS = CONTEXT_FLAGS(0x0010_0003);
    let mut context = Box::new(Aligned(CONTEXT {
        ContextFlags: WANTED,
        ..Default::default()
    }));
    // The PC may be out of memory, which freezes programs too: then there is no stack in the report, and no crash.
    let words = LEAD + MAX_STACK_BYTES / 8 * 2;
    let mut stack: Vec<u64> = Vec::new();
    stack.try_reserve_exact(words).ok()?;
    stack.resize(words, 0);
    let mut region = MEMORY_BASIC_INFORMATION::default();
    let mut copied = 0;
    // SAFETY: a thread of this process, not this one, resumed in every case. `ReadProcessMemory` fails where a read of
    // its own would fault, and `stack` has room for what is asked.
    unsafe {
        if SuspendThread(thread) == u32::MAX {
            return None;
        }
        if GetThreadContext(thread, &mut context.0).is_ok() {
            let from = context.0.Rsp as *const c_void;
            if VirtualQuery(
                Some(from),
                &mut region,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            ) != 0
            {
                let left = (region.BaseAddress as usize + region.RegionSize)
                    .saturating_sub(from as usize)
                    .min(MAX_STACK_BYTES);
                let _ = ReadProcessMemory(
                    GetCurrentProcess(),
                    from,
                    stack.as_mut_ptr().add(LEAD).cast(),
                    left,
                    Some(&mut copied),
                );
            }
        }
        ResumeThread(thread);
    }
    let low = context.0.Rsp;
    (copied > 0 && low % 8 == 0).then_some(Snapshot {
        context,
        stack,
        low,
        bytes: copied as u64,
    })
}

/// The return addresses on `thread`'s stack, the innermost first.
#[cfg(target_arch = "x86_64")]
fn stack_of(thread: u32) -> Option<Vec<usize>> {
    let thread = open(thread)?;
    let mut held = snapshot(thread.0)?;
    let copy = held.stack[LEAD..].as_ptr() as u64;
    let inside = |address: u64| address >= copy && address < copy + held.bytes;
    let context = &mut held.context.0;
    let mut frames = Vec::new();
    while context.Rip != 0 && frames.len() < MAX_FRAMES {
        frames.push(context.Rip as usize);
        // Every register that points into the stack points into the copy instead.
        for register in [
            &mut context.Rsp,
            &mut context.Rbp,
            &mut context.Rbx,
            &mut context.Rsi,
            &mut context.Rdi,
            &mut context.R12,
            &mut context.R13,
            &mut context.R14,
            &mut context.R15,
        ] {
            if *register >= held.low && *register < held.low + held.bytes {
                *register = *register - held.low + copy;
            }
        }
        let before = context.Rsp;
        if !inside(before) || before % 8 != 0 {
            break;
        }
        let mut base = 0;
        // SAFETY: looks an address up, which may be any.
        let entry = unsafe { RtlLookupFunctionEntry(context.Rip, &mut base, None) };
        if entry.is_null() {
            // Only the innermost function may have no entry: it calls nothing, and its return address is on top.
            if frames.len() > 1 {
                break;
            }
            // SAFETY: inside the copy, and aligned.
            context.Rip = unsafe { *(before as *const u64) };
            context.Rsp += 8;
            continue;
        }
        // SAFETY: the entry of a loaded module; its unwind data lies in the same module.
        let frame_register = unsafe {
            let data = (*entry).Anonymous.UnwindData;
            if data & 1 != 0 {
                break;
            }
            // UNWIND_INFO: the fourth byte's low half names the register the frame is found by, if any.
            *((base + u64::from(data) + 3) as *const u8) & 0xf
        };
        // It does not point into the stack in the first and last instructions of a function, where it is not used either.
        // Then it points into the copy for the step, so that nothing else is ever read.
        let mut none = before;
        let register = match frame_register {
            3 => &mut context.Rbx,
            5 => &mut context.Rbp,
            6 => &mut context.Rsi,
            7 => &mut context.Rdi,
            12 => &mut context.R12,
            13 => &mut context.R13,
            14 => &mut context.R14,
            15 => &mut context.R15,
            0 => &mut none,
            _ => break,
        };
        let register: *mut u64 = register;
        // SAFETY: a field of `context`, or `none`; both live on.
        let own = unsafe { *register };
        if !inside(own) {
            // SAFETY: as above.
            unsafe { *register = before };
        }
        let mut handler: *mut c_void = std::ptr::null_mut();
        let mut establisher = 0;
        // SAFETY: the frame begins inside the copy, which has room for the largest frame a stack can hold after it.
        unsafe {
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                base,
                context.Rip,
                entry,
                context,
                &mut handler,
                &mut establisher,
                None,
            )
        };
        // SAFETY: as above. The step left it alone: it has the caller's value.
        unsafe {
            if !inside(own) && *register == before {
                *register = own;
            }
        }
        // Up the stack each time, or it is not a stack any more.
        if context.Rsp <= before {
            break;
        }
    }
    Some(frames)
}

#[cfg(not(target_arch = "x86_64"))]
fn stack_of(_thread: u32) -> Option<Vec<usize>> {
    None
}

/// An address as "module+offset".
fn place(address: usize) -> String {
    let flags =
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let mut module = HMODULE::default();
    // SAFETY: with these flags the "name" is an address, which may be any.
    if unsafe { GetModuleHandleExW(flags, PCWSTR(address as *const u16), &mut module) }.is_err() {
        return format!("{address:#x}");
    }
    let mut name = [0_u16; 520];
    // SAFETY: a module of this process and a buffer that says its size.
    let length = unsafe { GetModuleFileNameW(Some(module), &mut name) } as usize;
    let path = PathBuf::from(String::from_utf16_lossy(&name[..length]));
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    format!("{file}+{:#x}", address - module.0 as usize)
}

fn append(text: &str) {
    let Some(file) =
        playout_core::logger::log_file_path().map(|log| log.with_file_name("freeze.log"))
    else {
        return;
    };
    if let Err(err) = append_to(&file, text) {
        log::warn!("freeze.log could not be written: {err}");
    }
}

fn append_to(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    if std::fs::metadata(file).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        std::fs::rename(file, file.with_file_name("freeze.old.log"))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?
        .write_all(text.as_bytes())
}

#[cfg(test)]
#[path = "freeze_tests.rs"]
mod tests;
