// Running programs for the emulator setup: waited-for (captured output, timeout), elevated through PowerShell's
// Start-Process -Verb RunAs, and hidden in the background.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

use super::presets::types::HiddenProcess;
use super::types::{Runner, RunnerOptions, RunnerResult};
use crate::system::powershell::ps_quote;
use crate::util::fs::error_code;

// PORT-NOTE: `startHidden(file, args, { cwd })` has one options type, declared by the PCSX2 game list step.
pub use super::pcsx2_game_list::StartHiddenOptions;

/// The `{ cwd, timeoutMs }` options of [`run_process`] (the Runner's own options type).
pub type RunOptions = RunnerOptions;

/// Each of stdout and stderr keeps at most this much (the start of the output), in UTF-16 units as in JavaScript.
const OUTPUT_CAP: usize = 64 * 1024;
/// How long an elevated install may take (the UAC prompt included).
const ELEVATED_TIMEOUT_MS: u64 = 30 * 60 * 1000;
/// The Win32 error for a declined UAC prompt (ERROR_CANCELLED).
pub const ERROR_CANCELLED: i32 = 1223;

/// CREATE_NO_WINDOW (`windowsHide: true`).
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The bytes kept of one stream: enough for OUTPUT_CAP UTF-16 units whatever the text (3 bytes a unit at most).
const OUTPUT_CAP_BYTES: usize = OUTPUT_CAP * 3;

/// What one stream wrote so far.
type Captured = Arc<Mutex<Vec<u8>>>;

fn append_capped(current: &Mutex<Vec<u8>>, chunk: &[u8]) {
    let mut current = current.lock();
    if current.len() >= OUTPUT_CAP_BYTES {
        return;
    }
    let room = OUTPUT_CAP_BYTES - current.len();
    current.extend_from_slice(&chunk[..chunk.len().min(room)]);
}

/// The captured text: UTF-8 (bad bytes become U+FFFD), cut at OUTPUT_CAP UTF-16 units.
///
/// PORT-NOTE: Node decoded chunk by chunk, so a character split between two chunks became U+FFFD; here the bytes
/// are decoded together. A cut never leaves half a surrogate pair (JavaScript's `slice` could).
fn captured_text(bytes: &Mutex<Vec<u8>>) -> String {
    let bytes = bytes.lock();
    let text = String::from_utf8_lossy(&bytes);
    let mut units = 0usize;
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        if units + ch.len_utf16() > OUTPUT_CAP {
            end = index;
            break;
        }
        units += ch.len_utf16();
    }
    text[..end].to_string()
}

/// Read a pipe to its end, keeping the start (the rest is read and dropped, so the program never blocks on it).
fn capture<R>(stream: Option<R>, into: Captured) -> Option<JoinHandle<()>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut stream = stream?;
    Some(tokio::spawn(async move {
        let mut buffer = vec![0u8; 16 * 1024];
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => append_capped(&into, &buffer[..n]),
            }
        }
    }))
}

/// Kill a process and its children (taskkill /T /F on Windows: installers and emulators spawn helpers).
fn kill_tree(pid: Option<u32>, kill: impl FnOnce()) {
    if cfg!(windows) {
        if let Some(pid) = pid.filter(|pid| *pid != 0) {
            let mut killer = std::process::Command::new("taskkill");
            killer
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                killer.creation_flags(CREATE_NO_WINDOW);
            }
            // PORT-NOTE: Node reported a taskkill that cannot start through an 'error' event; here spawn() says so.
            // The taskkill process is not waited for (as in Node): Windows reaps it.
            if killer.spawn().is_ok() {
                return;
            }
        }
    }
    kill()
}

/// Node's message for a program that cannot be started: `spawn <file> ENOENT` for the errors it reports through the
/// child's 'error' event, `spawn EPERM` for those spawn() throws.
///
/// PORT-NOTE: Windows' own texts for a missing program vary ("program not found", "The system cannot find the path
/// specified"); callers and logs saw Node's form, which is kept. An error libuv has no name for was `spawn UNKNOWN`;
/// Windows' text is added to it.
fn spawn_error_message(file: &str, err: &std::io::Error) -> String {
    match error_code(err) {
        "" | "UNKNOWN" => format!("spawn UNKNOWN: {err}"),
        code @ ("EACCES" | "EAGAIN" | "EMFILE" | "ENFILE" | "ENOENT") => {
            format!("spawn {file} {code}")
        }
        code => format!("spawn {code}"),
    }
}

/// A started program.
enum Program {
    Std(Child),
    /// Started with its windows hidden, which the standard library cannot ask for.
    #[cfg(windows)]
    Hidden(hidden_spawn::HiddenProgram),
}

impl Program {
    /// The process id while it runs (as far as it was waited for).
    fn id(&self) -> Option<u32> {
        match self {
            Program::Std(child) => child.id(),
            #[cfg(windows)]
            Program::Hidden(program) => program.id(),
        }
    }

    /// Resolves with the exit code (None when a signal ended it). May be called again, also after it was dropped
    /// half-way.
    async fn wait(&mut self) -> std::io::Result<Option<i32>> {
        match self {
            Program::Std(child) => child.wait().await.map(|status| status.code()),
            #[cfg(windows)]
            Program::Hidden(program) => program.wait().await,
        }
    }

    /// `child.kill('SIGKILL')`: this process only.
    fn kill(&mut self) {
        match self {
            Program::Std(child) => {
                let _ = child.start_kill();
            }
            #[cfg(windows)]
            Program::Hidden(program) => program.kill(),
        }
    }
}

/// `windowsHide: true` for a program with windows of its own: libuv sets CREATE_NO_WINDOW (the console) and
/// `STARTUPINFO.wShowWindow = SW_HIDE` (the first window the program shows: PCSX2, Ryujinx, a 7-Zip self-extractor).
/// The standard library sets only the first on stable Rust, so CreateProcessW is called here.
#[cfg(windows)]
mod hidden_spawn {
    use std::ffi::{c_void, OsStr};
    use std::fs::File;
    use std::io::{self, Read as _, Seek as _, SeekFrom};
    use std::mem::{size_of, size_of_val};
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;

    use tokio::sync::watch;

    use super::{quote_windows_arg, CREATE_NO_WINDOW};

    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;
    const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
    const SW_HIDE: u16 = 0;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        cb_reserved2: u16,
        reserved2: *mut u8,
        std_input: *mut c_void,
        std_output: *mut c_void,
        std_error: *mut c_void,
    }

    #[repr(C)]
    struct StartupInfoExW {
        info: StartupInfoW,
        attributes: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        process: *mut c_void,
        thread: *mut c_void,
        process_id: u32,
        thread_id: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateProcessW(
            application_name: *const u16,
            command_line: *mut u16,
            process_attributes: *mut c_void,
            thread_attributes: *mut c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *mut c_void,
            current_directory: *const u16,
            startup_info: *mut StartupInfoW,
            process_information: *mut ProcessInformation,
        ) -> i32;
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *mut c_void,
            size: usize,
            previous_value: *mut c_void,
            return_size: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn TerminateProcess(process: *mut c_void, exit_code: u32) -> i32;
    }

    /// Whether `file` (an absolute path) is a program for the Windows GUI subsystem: only those show windows of
    /// their own (a console program has nothing but its console, which CREATE_NO_WINDOW leaves out).
    pub(super) fn is_gui_program(file: &Path) -> bool {
        fn subsystem(file: &Path) -> io::Result<Option<u16>> {
            let mut file = File::open(file)?;
            let mut dos = [0u8; 64];
            file.read_exact(&mut dos)?;
            if !dos.starts_with(b"MZ") {
                return Ok(None);
            }
            let at = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
            file.seek(SeekFrom::Start(u64::from(at)))?;
            // The signature (4 bytes), the file header (20), and the optional header up to its Subsystem (at 68).
            let mut pe = [0u8; 94];
            file.read_exact(&mut pe)?;
            if !pe.starts_with(b"PE\0\0") {
                return Ok(None);
            }
            Ok(Some(u16::from_le_bytes([pe[92], pe[93]])))
        }
        file.is_absolute() && matches!(subsystem(file), Ok(Some(IMAGE_SUBSYSTEM_WINDOWS_GUI)))
    }

    /// A program started by [`spawn`].
    pub(super) struct HiddenProgram {
        process: Arc<OwnedHandle>,
        pid: u32,
        /// `None` while it runs; then `Some(exit code)`.
        exited: watch::Receiver<Option<Option<i32>>>,
    }

    impl HiddenProgram {
        pub(super) fn id(&self) -> Option<u32> {
            if self.exited.borrow().is_some() {
                None
            } else {
                Some(self.pid)
            }
        }

        pub(super) async fn wait(&mut self) -> io::Result<Option<i32>> {
            let seen = self
                .exited
                .wait_for(Option::is_some)
                .await
                .map(|code| *code);
            match seen {
                Ok(code) => Ok(code.flatten()),
                Err(_) => Err(io::Error::other("the program can no longer be waited for")),
            }
        }

        pub(super) fn kill(&self) {
            // SAFETY: the handle is open as long as `self` holds it.
            unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
        }
    }

    /// The reading ends of the program's stdout and stderr.
    pub(super) struct Pipes {
        pub(super) stdout: File,
        pub(super) stderr: File,
    }

    /// The program's own ends of its three streams, and the list that hands it those handles and no others.
    struct ChildStreams {
        /// stdin (NUL), stdout, stderr. Closed with this value: the pipes end when the program closes its copies.
        _ends: [OwnedHandle; 3],
        /// The same three as numbers; the attribute list points at them.
        handles: Box<[*mut c_void; 3]>,
        /// The attribute list's memory (pointer-aligned).
        list: Vec<usize>,
    }

    impl ChildStreams {
        fn new() -> io::Result<(ChildStreams, Pipes)> {
            let (out_read, out_write) = io::pipe()?;
            let (err_read, err_write) = io::pipe()?;
            let ends: [OwnedHandle; 3] = [
                File::open("NUL")?.into(),
                out_write.into(),
                err_write.into(),
            ];
            let handles = Box::new([
                ends[0].as_raw_handle(),
                ends[1].as_raw_handle(),
                ends[2].as_raw_handle(),
            ]);
            for handle in handles.iter() {
                // SAFETY: the handle is open (`ends` holds it).
                if unsafe {
                    SetHandleInformation(*handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            let mut size = 0usize;
            // SAFETY: without a list the call only writes the size it needs (and reports a too small buffer).
            unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
            let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
            // SAFETY: the buffer has the size asked for.
            if unsafe {
                InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), 1, 0, &mut size)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            // From here on dropping it deletes the initialized list.
            let mut streams = ChildStreams {
                _ends: ends,
                handles,
                list,
            };
            // SAFETY: the list is initialized for one attribute, and the boxed handles it will point at live as long
            // as it does.
            if unsafe {
                UpdateProcThreadAttribute(
                    streams.list.as_mut_ptr().cast(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                    streams.handles.as_mut_ptr().cast(),
                    size_of_val(&*streams.handles),
                    null_mut(),
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let pipes = Pipes {
                stdout: File::from(OwnedHandle::from(out_read)),
                stderr: File::from(OwnedHandle::from(err_read)),
            };
            Ok((streams, pipes))
        }
    }

    impl Drop for ChildStreams {
        fn drop(&mut self) {
            // SAFETY: the list was initialized before this value was made.
            unsafe { DeleteProcThreadAttributeList(self.list.as_mut_ptr().cast()) };
        }
    }

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Start a program without a shell, a console or a visible window. With `capture` its stdin is empty and its
    /// stdout and stderr are pipes; without it no handle of PlayOut's is passed on (`stdio: 'ignore'`).
    pub(super) fn spawn(
        file: &str,
        args: &[String],
        cwd: Option<&Path>,
        capture: bool,
    ) -> io::Result<(HiddenProgram, Option<Pipes>)> {
        if file.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nul byte found in provided data",
            ));
        }
        let mut line = quote_windows_arg(file);
        for arg in args {
            line.push(' ');
            line.push_str(&quote_windows_arg(arg));
        }
        let mut line = wide(OsStr::new(&line));
        let cwd = cwd.map(|cwd| wide(cwd.as_os_str()));
        // SAFETY: plain data for which all-zero is the documented empty value.
        let mut startup: StartupInfoExW = unsafe { std::mem::zeroed() };
        startup.info.cb = size_of::<StartupInfoW>() as u32;
        startup.info.flags = STARTF_USESHOWWINDOW;
        startup.info.show_window = SW_HIDE;
        let mut flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
        let (mut streams, pipes) = if capture {
            let (streams, pipes) = ChildStreams::new()?;
            (Some(streams), Some(pipes))
        } else {
            (None, None)
        };
        if let Some(streams) = streams.as_mut() {
            startup.info.cb = size_of::<StartupInfoExW>() as u32;
            startup.info.flags |= STARTF_USESTDHANDLES;
            startup.info.std_input = streams.handles[0];
            startup.info.std_output = streams.handles[1];
            startup.info.std_error = streams.handles[2];
            startup.attributes = streams.list.as_mut_ptr().cast();
            flags |= EXTENDED_STARTUPINFO_PRESENT;
        }
        // SAFETY: as above.
        let mut info: ProcessInformation = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is to a live, NUL-terminated buffer or structure of this frame, or is null where the
        // call takes null (the environment is inherited from PlayOut). `startup` is the extended structure exactly
        // when `flags` says so.
        let created = unsafe {
            CreateProcessW(
                null(),
                line.as_mut_ptr(),
                null_mut(),
                null_mut(),
                i32::from(capture),
                flags,
                null_mut(),
                cwd.as_ref().map_or(null(), |cwd| cwd.as_ptr()),
                (&mut startup as *mut StartupInfoExW).cast(),
                &mut info,
            )
        };
        if created == 0 {
            return Err(io::Error::last_os_error());
        }
        // The program has its own copies now: its pipes end when it does.
        drop(streams);
        // SAFETY: CreateProcessW gave both handles to this frame; the thread's is not needed and closes here.
        let process = unsafe {
            drop(OwnedHandle::from_raw_handle(info.thread));
            Arc::new(OwnedHandle::from_raw_handle(info.process))
        };
        crate::util::child_job::process_ends_with_playout(&process);
        let (tx, exited) = watch::channel::<Option<Option<i32>>>(None);
        let waited = process.clone();
        let waiter = std::thread::Builder::new()
            .name("playout-hidden-exit".to_string())
            .spawn(move || {
                let mut code: u32 = 0;
                // SAFETY: this thread's clone keeps the handle open.
                let known = unsafe {
                    WaitForSingleObject(waited.as_raw_handle(), INFINITE);
                    GetExitCodeProcess(waited.as_raw_handle(), &mut code) != 0
                };
                tx.send_replace(Some(known.then_some(code as i32)));
            });
        let program = HiddenProgram {
            process,
            pid: info.process_id,
            exited,
        };
        if let Err(err) = waiter {
            // Nothing could tell when it ends: as a program that cannot start.
            program.kill();
            return Err(err);
        }
        Ok((program, pipes))
    }
}

/// Start `file` hidden with its stdout and stderr read into the two buffers.
fn spawn_captured(
    file: &str,
    args: &[String],
    cwd: Option<&Path>,
    stdout: &Captured,
    stderr: &Captured,
) -> std::io::Result<(Program, Vec<JoinHandle<()>>)> {
    let mut readers: Vec<JoinHandle<()>> = Vec::new();
    // PORT-NOTE: only programs with windows of their own go through hidden_spawn. While it starts one, its pipe ends
    // are inheritable, and a program the standard library starts at that moment gets a copy too (it cannot be told
    // not to); keeping everything else on the standard library makes that as good as impossible.
    #[cfg(windows)]
    if hidden_spawn::is_gui_program(Path::new(file)) {
        let (program, pipes) = hidden_spawn::spawn(file, args, cwd, true)?;
        if let Some(pipes) = pipes {
            let out = tokio::fs::File::from_std(pipes.stdout);
            let err = tokio::fs::File::from_std(pipes.stderr);
            readers.extend(capture(Some(out), stdout.clone()));
            readers.extend(capture(Some(err), stderr.clone()));
        }
        return Ok((Program::Hidden(program), readers));
    }
    let mut command = Command::new(file);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command.spawn()?;
    crate::util::child_job::end_with_playout(&child);
    readers.extend(capture(child.stdout.take(), stdout.clone()));
    readers.extend(capture(child.stderr.take(), stderr.clone()));
    Ok((Program::Std(child), readers))
}

/// Node's 'close': the program exited and both pipes ended. May be called again after it was dropped half-way.
async fn closed(
    program: &mut Program,
    readers: &mut Vec<JoinHandle<()>>,
) -> std::io::Result<Option<i32>> {
    let code = program.wait().await;
    while let Some(reader) = readers.last_mut() {
        let _ = reader.await;
        readers.pop();
    }
    code
}

/// [`run_process`] with its options given and its result plain (it never fails).
pub async fn run_program(file: &str, args: &[String], options: RunnerOptions) -> RunnerResult {
    // An empty cwd is none, as in Node.
    let cwd: Option<PathBuf> = options.cwd.filter(|cwd| !cwd.as_os_str().is_empty());
    let timeout_ms: Option<u64> = options.timeout_ms;
    let stdout: Captured = Arc::new(Mutex::new(Vec::new()));
    let stderr: Captured = Arc::new(Mutex::new(Vec::new()));

    let (mut program, mut readers) =
        match spawn_captured(file, args, cwd.as_deref(), &stdout, &stderr) {
            Ok(started) => started,
            Err(err) => {
                return RunnerResult {
                    code: None,
                    stdout: String::new(),
                    stderr: spawn_error_message(file, &err),
                }
            }
        };

    let mut error: Option<String> = None;
    let mut exit_code = |ended: std::io::Result<Option<i32>>| match ended {
        Ok(code) => code,
        Err(err) => {
            error = Some(err.to_string());
            None
        }
    };
    let code = match timeout_ms.filter(|ms| *ms > 0) {
        None => {
            let status = closed(&mut program, &mut readers).await;
            exit_code(status)
        }
        Some(ms) => {
            let waited = tokio::time::timeout(
                Duration::from_millis(ms),
                closed(&mut program, &mut readers),
            )
            .await;
            match waited {
                Ok(status) => exit_code(status),
                Err(_) => {
                    let pid = program.id();
                    kill_tree(pid, || program.kill());
                    // 'close' normally follows the kill; never hang when it does not.
                    let _ = tokio::time::timeout(
                        Duration::from_millis(5000),
                        closed(&mut program, &mut readers),
                    )
                    .await;
                    None
                }
            }
        }
    };
    RunnerResult {
        code,
        stdout: captured_text(&stdout),
        stderr: error.unwrap_or_else(|| captured_text(&stderr)),
    }
}

/// Run a program without a shell and wait for it. stdout and stderr are captured (64 KB each at most). On timeout
/// the process tree is killed and `code` is None; a program that cannot be started resolves with code None and the
/// error message as stderr. Never fails: the `Result` is only the Runner's shape (`Arc::new(run_process)` is a
/// [`Runner`], as `runProcess: Runner` was). [`run_program`] is the same without the wrapping.
///
/// Once polled it goes on by itself, as the promise did: a caller that stops waiting (a race it lost) neither ends
/// the program nor loses its timeout.
pub fn run_process(
    file: &str,
    args: &[String],
    options: Option<RunnerOptions>,
) -> BoxFuture<'static, anyhow::Result<RunnerResult>> {
    let file = file.to_string();
    let args = args.to_vec();
    let options = options.unwrap_or(RunnerOptions {
        cwd: None,
        timeout_ms: None,
    });
    async move {
        let run =
            crate::main_process::spawn_awaited(
                async move { run_program(&file, &args, options).await },
            );
        Ok(run.await?)
    }
    .boxed()
}

/// JavaScript's `\s`.
pub(crate) fn is_js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Quote one argument for a Windows command line (the CommandLineToArgvW rules): arguments with spaces, tabs or
/// quotes are wrapped in double quotes, with embedded quotes and the backslashes before them escaped.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|ch| is_js_space(ch) || ch == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            out.push_str(&"\\".repeat(slashes * 2 + 1));
            out.push('"');
        } else {
            out.push_str(&"\\".repeat(slashes));
            out.push(ch);
        }
        slashes = 0;
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

/// The `{ hidden }` options of [`elevated_script`] and [`run_elevated`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ElevatedScriptOptions {
    /// Run the elevated program without a window (installers keep their progress window).
    pub hidden: Option<bool>,
}

/// The `{ hidden }` options of [`run_elevated`] (the same as [`elevated_script`]'s).
pub type RunElevatedOptions = ElevatedScriptOptions;

/// The PowerShell script that runs `file` elevated (UAC), waits and exits with its exit code; 1223 when the user
/// declines the prompt. The arguments are passed as one Windows command line: PowerShell 5.1's Start-Process joins
/// an -ArgumentList array with spaces without quoting, which would split a path with spaces.
pub fn elevated_script(file: &str, args: &[String], options: ElevatedScriptOptions) -> String {
    let command_line = args
        .iter()
        .map(|arg| quote_windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let argument_list = if command_line.is_empty() {
        String::new()
    } else {
        format!(" -ArgumentList {}", ps_quote(&command_line))
    };
    let window_style = if options.hidden.unwrap_or(false) {
        " -WindowStyle Hidden"
    } else {
        ""
    };
    [
        "$ErrorActionPreference = 'Stop'".to_string(),
        "try {".to_string(),
        format!(
            "  $p = Start-Process -FilePath {}{argument_list} -Verb RunAs{window_style} -Wait -PassThru",
            ps_quote(file)
        ),
        "  exit $p.ExitCode".to_string(),
        "} catch {".to_string(),
        "  $e = $_.Exception".to_string(),
        format!(
            "  while ($e) {{ if ($e.NativeErrorCode -eq {ERROR_CANCELLED} -or $e.Message -match 'cancel+ed by the user') {{ exit {ERROR_CANCELLED} }}; $e = $e.InnerException }}"
        ),
        "  [Console]::Error.WriteLine($_.Exception.Message)".to_string(),
        "  exit 1".to_string(),
        "}".to_string(),
    ]
    .join("\n")
}

/// The powershell.exe arguments that run `script` as an -EncodedCommand (UTF-16LE base64).
pub fn encoded_power_shell_args(script: &str) -> Vec<String> {
    let utf16le: Vec<u8> = script
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-EncodedCommand".to_string(),
        base64::engine::general_purpose::STANDARD.encode(utf16le),
    ]
}

/// Like [`encoded_power_shell_args`], for a long script: the script travels gzip-compressed inside a short
/// bootstrap, so a script run elevated (encoded twice: here and by [`run_elevated`]) stays far below Windows'
/// 32767-character command line. The script's `exit N` is the process's exit code; a script that cannot run, or
/// ends without `exit`, exits 1 unless a program it ran last set the exit code.
pub fn compressed_power_shell_args(script: &str) -> Vec<String> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(9));
    // Writing into a Vec cannot fail.
    let _ = encoder.write_all(script.as_bytes());
    let gzipped = encoder.finish().unwrap_or_default();
    let packed = base64::engine::general_purpose::STANDARD.encode(gzipped);
    encoded_power_shell_args(
        &[
            // It may run as administrator: no command of it comes from a module folder the user can write to.
            crate::performance::helper::script::PS_MODULE_PATH_RESET.to_string(),
            format!(
                "$z = New-Object IO.Compression.GZipStream((New-Object IO.MemoryStream(,[Convert]::FromBase64String('{packed}'))), [IO.Compression.CompressionMode]::Decompress)"
            ),
            "$t = (New-Object IO.StreamReader($z, [Text.Encoding]::UTF8)).ReadToEnd()".to_string(),
            // A script that cannot run (does not parse, or is blocked) is a failure, never exit 0.
            "try { & ([scriptblock]::Create($t)) } catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }"
                .to_string(),
            "exit $(if ($LASTEXITCODE -is [int]) { $LASTEXITCODE } else { 1 })".to_string(),
        ]
        .join("\n"),
    )
}

/// Windows' longest command line (CreateProcess), in characters.
pub const MAX_COMMAND_LINE: usize = 32_767;

/// Run a program elevated (one UAC prompt) through PowerShell's Start-Process -Verb RunAs and wait up to 30
/// minutes. Returns its exit code: 1223 when the user declined the prompt, None when PowerShell could not run or
/// timed out. `run` defaults to [`run_process`].
///
/// PORT-NOTE: a Runner may fail in Rust (`anyhow::Result`); a failing one reads as "PowerShell could not run"
/// (None). run_process itself never fails.
pub async fn run_elevated(
    file: &str,
    args: &[String],
    run: Option<Runner>,
    options: RunElevatedOptions,
) -> Option<i32> {
    let ps_args = encoded_power_shell_args(&elevated_script(file, args, options));
    let runner_options = Some(RunnerOptions {
        cwd: None,
        timeout_ms: Some(ELEVATED_TIMEOUT_MS),
    });
    let result = match run {
        Some(run) => run("powershell.exe", &ps_args, runner_options).await,
        None => run_process("powershell.exe", &ps_args, runner_options).await,
    };
    result.ok().and_then(|r| r.code)
}

/// How long stop() waits for a killed program to exit before it gives up.
const STOP_WAIT_MS: u64 = 10_000;

/// What [`start_hidden`] returns.
struct HiddenChild {
    /// `None` while it runs; then `Some(exit code)`.
    exited: watch::Receiver<Option<Option<i32>>>,
    pid: Option<u32>,
    /// Asks the task that owns the child to kill it; `None` when the program could not start.
    kill: Option<Arc<Notify>>,
}

impl HiddenChild {
    fn done(&self) -> bool {
        self.exited.borrow().is_some()
    }

    async fn wait_exit(&self, ms: u64) -> bool {
        tokio::time::timeout(Duration::from_millis(ms), self.exited())
            .await
            .is_ok()
    }
}

#[async_trait]
impl HiddenProcess for HiddenChild {
    async fn exited(&self) -> Option<i32> {
        let mut exited = self.exited.clone();
        loop {
            let seen: Option<Option<i32>> = *exited.borrow_and_update();
            if let Some(code) = seen {
                return code;
            }
            if exited.changed().await.is_err() {
                // The task that watched the program is gone: nothing more will be known.
                let last: Option<Option<i32>> = *exited.borrow();
                return last.flatten();
            }
        }
    }

    fn pid(&self) -> Option<u32> {
        self.pid
    }

    async fn stop(&self) {
        let Some(kill) = &self.kill else {
            return;
        };
        if self.done() {
            return;
        }
        let kill = kill.clone();
        kill_tree(self.pid, move || kill.notify_one());
        self.wait_exit(STOP_WAIT_MS).await;
    }

    async fn close(&self) {
        if self.done() || self.kill.is_none() {
            return;
        }
        // taskkill without /F asks the program's windows (hidden ones too) to close, so it saves and exits cleanly.
        if cfg!(windows) {
            if let Some(pid) = self.pid.filter(|pid| *pid != 0) {
                let mut asker = std::process::Command::new("taskkill");
                asker
                    .args(["/PID", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt as _;
                    asker.creation_flags(CREATE_NO_WINDOW);
                }
                // Stopped below when it cannot start.
                let _ = asker.spawn();
                if self.wait_exit(STOP_WAIT_MS).await {
                    return;
                }
            }
        }
        self.stop().await
    }
}

/// Start `file` hidden with none of its streams connected.
fn spawn_ignored(file: &Path, args: &[String], cwd: Option<&Path>) -> std::io::Result<Program> {
    #[cfg(windows)]
    {
        let (program, _) = hidden_spawn::spawn(&file.to_string_lossy(), args, cwd, false)?;
        Ok(Program::Hidden(program))
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(file);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command.spawn().map(Program::Std)
    }
}

/// Start a program without a window, a shell or waiting for it (a preset lets Ryujinx write its default
/// Config.json, then stops it). `exited()` resolves with the exit code (None when the program could not start or
/// was ended by a signal); it never fails. `stop()` kills the process tree (taskkill /T /F) and resolves once the
/// program exited (or after 10 s). This is a `StartHidden`; call it inside the tokio runtime.
pub fn start_hidden(
    file: &Path,
    args: &[String],
    options: StartHiddenOptions,
) -> Box<dyn HiddenProcess> {
    let (tx, rx) = watch::channel::<Option<Option<i32>>>(None);
    let could_not_start = |tx: watch::Sender<Option<Option<i32>>>, rx| {
        tx.send_replace(Some(None));
        Box::new(HiddenChild {
            exited: rx,
            pid: None,
            kill: None,
        }) as Box<dyn HiddenProcess>
    };
    // Outside a runtime nothing could watch the program: as a program that cannot start.
    if tokio::runtime::Handle::try_current().is_err() {
        return could_not_start(tx, rx);
    }
    let cwd = Some(options.cwd.as_path()).filter(|cwd| !cwd.as_os_str().is_empty());
    let mut program = match spawn_ignored(file, args, cwd) {
        Ok(program) => program,
        Err(_) => return could_not_start(tx, rx),
    };
    let pid = program.id();
    let kill = Arc::new(Notify::new());
    let asked = kill.clone();
    tokio::spawn(async move {
        let code = loop {
            tokio::select! {
                ended = program.wait() => break ended.ok().flatten(),
                _ = asked.notified() => program.kill(),
            }
        };
        tx.send_replace(Some(code));
    });
    Box::new(HiddenChild {
        exited: rx,
        pid,
        kill: Some(kill),
    })
}
