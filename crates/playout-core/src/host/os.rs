//! What Electron asked the operating system for and Rust can ask for itself: the folders, opening addresses and
//! files, the Recycle Bin, the clipboard, the single-instance lock, the login item, the idle state, the online
//! check, the display languages, PlayOut's own memory figures, a message box. These are the default
//! implementations of [`super::AppHost`] and [`super::ShellHost`]; a host calls them, the backend goes through the
//! host.
//!
//! Windows calls are declared here by hand (a dozen functions of shell32, user32, kernel32 and ole32) rather than
//! through a bindings crate, so this file adds no dependency.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use tracing::warn;

use super::{
    IdleState, LoginItemSettings, PathName, ProcessMemoryInfo, ProcessMetric, APP_DIR_NAME,
    USER_DATA_DIR_SWITCH,
};

/// `windowsHide` for the helper processes started here.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Run something that may block (a shell call, a registry tool) off the async threads when there is a runtime,
/// directly otherwise.
pub async fn run_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle
            .spawn_blocking(crate::main_process::forward_blocking_panic(f))
            .await
            .map_err(|err| anyhow!("a host call did not finish: {err}")),
        Err(_) => Ok(f()),
    }
}

fn quiet(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

// ---------------------------------------------------------------------------------------------------------------
// Folders
// ---------------------------------------------------------------------------------------------------------------

/// `--user-data-dir=<folder>` among the arguments, if any (Chromium's switch; Electron moved `userData` for it).
pub fn user_data_dir_switch<I, S>(args: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().find_map(|arg| {
        let value = arg.as_ref().strip_prefix(USER_DATA_DIR_SWITCH)?;
        let value = value.trim_matches('"');
        (!value.is_empty()).then(|| PathBuf::from(value))
    })
}

/// `app.getPath(name)` as the system has it. Electron threw for a folder it could not find; here a folder under the
/// home folder stands in, so a path is always returned.
pub fn default_path(name: PathName) -> PathBuf {
    // Not `util::paths::home_dir` (Node's os.homedir()): Chromium asked Windows for the profile folder too, whatever
    // USERPROFILE says.
    let home = || dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    match name {
        PathName::Home => home(),
        PathName::AppData => dirs::config_dir().unwrap_or_else(|| home().join(".config")),
        PathName::UserData => user_data_dir_switch(std::env::args().skip(1))
            .unwrap_or_else(|| default_path(PathName::AppData).join(APP_DIR_NAME)),
        PathName::Temp => std::env::temp_dir(),
        PathName::Exe => std::env::current_exe().unwrap_or_else(|_| PathBuf::from("PlayOut")),
        PathName::Desktop => dirs::desktop_dir().unwrap_or_else(|| home().join("Desktop")),
        PathName::Documents => dirs::document_dir().unwrap_or_else(|| home().join("Documents")),
        PathName::Downloads => dirs::download_dir().unwrap_or_else(|| home().join("Downloads")),
        PathName::Music => dirs::audio_dir().unwrap_or_else(|| home().join("Music")),
        PathName::Pictures => dirs::picture_dir().unwrap_or_else(|| home().join("Pictures")),
        PathName::Videos => dirs::video_dir().unwrap_or_else(|| home().join("Videos")),
        PathName::Logs => default_path(PathName::UserData).join("logs"),
    }
}

/// `app.getAppPath()`: the folder that holds `resources/`. Beside the executable in an installed PlayOut; a
/// development build (`target/debug/playout.exe`) finds the workspace's a few folders up.
pub fn default_app_path() -> PathBuf {
    let exe = default_path(PathName::Exe);
    let exe_dir = exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    exe_dir
        .ancestors()
        .take(5)
        .find(|dir| dir.join("resources").is_dir())
        .map(Path::to_path_buf)
        .unwrap_or(exe_dir)
}

// ---------------------------------------------------------------------------------------------------------------
// Opening things
// ---------------------------------------------------------------------------------------------------------------

/// `shell.openExternal(url)`.
pub fn open_external(url: &str) -> anyhow::Result<()> {
    if url.trim().is_empty() {
        bail!("no address to open");
    }
    open_target(url).with_context(|| "Failed to open the address".to_string())
}

/// `shell.openPath(path)`. The error is the text Electron resolved.
pub fn open_path(path: &Path) -> anyhow::Result<()> {
    if !path.exists() {
        bail!("Failed to open path");
    }
    open_target(&path.to_string_lossy()).map_err(|_| anyhow!("Failed to open path"))
}

#[cfg(windows)]
fn open_target(target: &str) -> anyhow::Result<()> {
    win::shell_execute("open", target, None)
}

#[cfg(not(windows))]
fn open_target(target: &str) -> anyhow::Result<()> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = quiet(program).arg(target).spawn()?;
    // Reaped in the background: xdg-open ends once it handed the address on.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// `shell.showItemInFolder(path)`.
pub fn show_item_in_folder(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer reads its own command line: the path is quoted here, not by the argument rules of Command.
        let result = quiet("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
        if let Err(err) = result {
            warn!("could not show {} in its folder: {err}", path.display());
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = quiet("open").arg("-R").arg(path).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        // The file managers' own interface selects the item; without it the folder is opened.
        let shown = url::Url::from_file_path(path).ok().and_then(|uri| {
            quiet("dbus-send")
                .args([
                    "--session",
                    "--print-reply",
                    "--dest=org.freedesktop.FileManager1",
                    "--type=method_call",
                    "/org/freedesktop/FileManager1",
                    "org.freedesktop.FileManager1.ShowItems",
                ])
                .arg(format!("array:string:{uri}"))
                .arg("string:")
                .status()
                .ok()
                .filter(|status| status.success())
        });
        if shown.is_none() {
            if let Some(parent) = path.parent() {
                let _ = open_target(&parent.to_string_lossy());
            }
        }
    }
}

/// `shell.trashItem(path)`: to the Recycle Bin (the trash).
///
/// PORT-NOTE: Electron failed when Windows could not recycle the item (a drive without a Recycle Bin). Here Windows
/// asks the user before it deletes such an item for good (FOF_WANTNUKEWARNING), and a "no" is the failure.
pub fn trash_item(path: &Path) -> anyhow::Result<()> {
    if !path.is_absolute() {
        bail!("{} is not an absolute path", path.display());
    }
    if std::fs::symlink_metadata(path).is_err() {
        bail!("{} does not exist", path.display());
    }
    trash_impl(path)
}

#[cfg(windows)]
fn trash_impl(path: &Path) -> anyhow::Result<()> {
    win::recycle(path)
}

#[cfg(target_os = "macos")]
fn trash_impl(path: &Path) -> anyhow::Result<()> {
    let script = "on run argv\ntell application \"Finder\" to delete (POSIX file (item 1 of argv) as alias)\nend run";
    let status = quiet("osascript").args(["-e", script]).arg(path).status()?;
    if !status.success() {
        bail!("{} could not be moved to the Trash", path.display());
    }
    Ok(())
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn trash_impl(path: &Path) -> anyhow::Result<()> {
    let attempts: [(&str, &[&str]); 3] = [
        ("gio", &["trash", "--"]),
        ("trash-put", &["--"]),
        ("kioclient5", &["move"]),
    ];
    for (program, args) in attempts {
        let mut command = quiet(program);
        command.args(args).arg(path);
        if program == "kioclient5" {
            command.arg("trash:/");
        }
        if let Ok(status) = command.status() {
            if status.success() {
                return Ok(());
            }
        }
    }
    bail!("{} could not be moved to the trash", path.display())
}

// ---------------------------------------------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------------------------------------------

/// `clipboard.readText()`: `''` when the clipboard has no text or cannot be read.
pub fn clipboard_read_text() -> String {
    #[cfg(windows)]
    {
        win::clipboard_read().unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        let attempts: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
            &[("pbpaste", &[])]
        } else {
            &[
                ("wl-paste", &["--no-newline"]),
                ("xclip", &["-selection", "clipboard", "-o"]),
                ("xsel", &["--clipboard", "--output"]),
            ]
        };
        for (program, args) in attempts {
            let output = Command::new(program)
                .args(*args)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            if let Ok(output) = output {
                if output.status.success() {
                    return String::from_utf8_lossy(&output.stdout).into_owned();
                }
            }
        }
        String::new()
    }
}

/// `clipboard.writeText(text)`. A clipboard that cannot be written is logged, never an error (as in Electron).
pub fn clipboard_write_text(text: &str) {
    #[cfg(windows)]
    {
        if let Err(err) = win::clipboard_write(text) {
            warn!("the clipboard could not be written: {err}");
        }
    }
    #[cfg(not(windows))]
    {
        let attempts: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
            &[("pbcopy", &[])]
        } else {
            &[
                ("wl-copy", &[]),
                ("xclip", &["-selection", "clipboard"]),
                ("xsel", &["--clipboard", "--input"]),
            ]
        };
        for (program, args) in attempts {
            let child = Command::new(program)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                if child.wait().map(|s| s.success()).unwrap_or(false) {
                    return;
                }
            }
        }
        warn!("the clipboard could not be written: no clipboard tool found");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Online
// ---------------------------------------------------------------------------------------------------------------

/// `net.isOnline()`.
///
/// PORT-NOTE: Chromium listened to the system's network change notifications. Here the system is asked for a route
/// to a public address: connecting a UDP socket sends nothing, it only picks the local address the route would use.
/// Like Electron's, a `true` does not promise that the internet answers.
pub fn is_online() -> bool {
    let probes: [(&str, &str); 2] = [
        ("0.0.0.0:0", "1.1.1.1:53"),
        ("[::]:0", "[2606:4700:4700::1111]:53"),
    ];
    probes.iter().any(|(local, remote)| {
        let Ok(socket) = UdpSocket::bind(local) else {
            return false;
        };
        if socket.connect(remote).is_err() {
            return false;
        }
        match socket.local_addr() {
            Ok(addr) => !addr.ip().is_loopback() && !addr.ip().is_unspecified(),
            Err(_) => false,
        }
    })
}

// ---------------------------------------------------------------------------------------------------------------
// Message box
// ---------------------------------------------------------------------------------------------------------------

/// `dialog.showErrorBox(title, content)`: blocks until the user closes it. Without a desktop (or off Windows) the
/// text goes to stderr.
pub fn show_error_box(title: &str, content: &str) {
    #[cfg(windows)]
    {
        win::message_box(title, content);
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}\n{content}");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Identity, languages, memory, idle
// ---------------------------------------------------------------------------------------------------------------

/// `app.setAppUserModelId(id)`.
pub fn set_app_user_model_id(id: &str) {
    #[cfg(windows)]
    {
        win::set_app_user_model_id(id);
    }
    #[cfg(not(windows))]
    {
        let _ = id;
    }
}

/// `app.getPreferredSystemLanguages()`: `en-US` style tags, most wanted first.
pub fn preferred_system_languages() -> Vec<String> {
    #[cfg(windows)]
    {
        win::preferred_ui_languages()
    }
    #[cfg(not(windows))]
    {
        let mut out: Vec<String> = Vec::new();
        let mut add = |value: &str| {
            // "fr_FR.UTF-8@euro" -> "fr-FR"
            let tag = value
                .split(['.', '@'])
                .next()
                .unwrap_or("")
                .replace('_', "-");
            if !tag.is_empty() && tag != "C" && tag != "POSIX" && !out.contains(&tag) {
                out.push(tag);
            }
        };
        if let Ok(list) = std::env::var("LANGUAGE") {
            list.split(':').for_each(&mut add);
        }
        for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(value) = std::env::var(name) {
                add(&value);
            }
        }
        out
    }
}

/// The working set and the private bytes of this process, in bytes.
pub fn own_process_memory() -> Option<(u64, Option<u64>)> {
    #[cfg(windows)]
    {
        win::process_memory()
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let kb = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?;
        Some((kb * 1024, None))
    }
    #[cfg(all(not(windows), not(target_os = "linux")))]
    {
        None
    }
}

/// `os.hostname()`: this PC's name as the network knows it. On Windows the DNS host name (what Node reads), not the
/// upper-case NetBIOS name of %COMPUTERNAME%, and in Unicode (`hostname.exe` prints it in the console's code page).
pub fn host_name() -> String {
    #[cfg(windows)]
    let asked = win::host_name();
    #[cfg(unix)]
    let asked = {
        let mut buffer = [0u8; 256];
        // SAFETY: the buffer is as long as the call is told.
        let ok = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
        let end = buffer.iter().position(|&b| b == 0);
        (ok == 0)
            .then(|| String::from_utf8_lossy(&buffer[..end.unwrap_or(buffer.len())]).into_owned())
    };
    #[cfg(not(any(windows, unix)))]
    let asked: Option<String> = None;
    asked
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok().filter(|n| !n.is_empty()))
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|n| !n.is_empty()))
        .unwrap_or_else(|| "localhost".to_string())
}

/// PlayOut's own process as an `app.getAppMetrics()` row (`Browser`, as Electron called its main process).
pub fn own_process_metric() -> Option<ProcessMetric> {
    let (working_set, private) = own_process_memory()?;
    Some(ProcessMetric {
        pid: std::process::id(),
        r#type: "Browser".to_string(),
        name: None,
        memory: ProcessMemoryInfo {
            working_set_size: (working_set / 1024) as i64,
            private_bytes: private.map(|bytes| (bytes / 1024) as i64),
        },
    })
}

/// `powerMonitor.getSystemIdleTime()`: seconds since the last key press or mouse move; `None` when the system does
/// not say.
pub fn system_idle_time() -> Option<u32> {
    #[cfg(windows)]
    {
        win::idle_seconds()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// `powerMonitor.getSystemIdleState(idleThreshold)`, as Chromium works it out: locked (the lock screen, or a screen
/// saver) wins over idle.
pub fn system_idle_state(idle_threshold_secs: u32) -> IdleState {
    #[cfg(windows)]
    {
        if win::workstation_locked() {
            return IdleState::Locked;
        }
        match system_idle_time() {
            Some(idle) if idle >= idle_threshold_secs => IdleState::Idle,
            Some(_) => IdleState::Active,
            None => IdleState::Unknown,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = idle_threshold_secs;
        IdleState::Unknown
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Login item
// ---------------------------------------------------------------------------------------------------------------

/// The command line a login item starts: the executable in quotes, then its arguments.
pub fn login_item_command(exe: &Path, args: &[String]) -> String {
    let mut command = format!("\"{}\"", exe.display());
    for arg in args {
        command.push(' ');
        command.push_str(arg);
    }
    command
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Task Manager's "Startup apps" switch is kept: Electron wrote "enabled" here with the entry.
#[cfg(windows)]
const STARTUP_APPROVED_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// `app.setLoginItemSettings(settings)`. `name` is the registry value's name (the AppUserModelID), `exe` the
/// executable used when `settings.path` is `None`.
pub fn set_login_item(name: &str, exe: &Path, settings: &LoginItemSettings) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let reg = |args: &[&str]| -> anyhow::Result<bool> {
            Ok(quiet("reg.exe").args(args).status()?.success())
        };
        if settings.open_at_login {
            let command =
                login_item_command(settings.path.as_deref().unwrap_or(exe), &settings.args);
            if !reg(&[
                "add", RUN_KEY, "/v", name, "/t", "REG_SZ", "/d", &command, "/f",
            ])? {
                bail!("the login item could not be written");
            }
            // Enabled in Task Manager's list as well (a user who switched it off there asked for it again).
            let _ = reg(&[
                "add",
                STARTUP_APPROVED_KEY,
                "/v",
                name,
                "/t",
                "REG_BINARY",
                "/d",
                "020000000000000000000000",
                "/f",
            ]);
        } else {
            // Not there is fine: both deletes fail then.
            let _ = reg(&["delete", RUN_KEY, "/v", name, "/f"]);
            let _ = reg(&["delete", STARTUP_APPROVED_KEY, "/v", name, "/f"]);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (name, exe, settings);
        Err(super::unsupported("a login item"))
    }
}

/// `app.getLoginItemSettings({ path, args }).openAtLogin`: the entry is there and starts exactly that command.
pub fn get_login_item(name: &str, exe: &Path, options: &LoginItemSettings) -> anyhow::Result<bool> {
    #[cfg(windows)]
    {
        // Not through reg.exe: it answers in the console's code page, which spoils a folder like C:\Users\José.
        let wanted = login_item_command(options.path.as_deref().unwrap_or(exe), &options.args);
        let key = RUN_KEY.trim_start_matches(r"HKCU\");
        Ok(win::user_registry_text(key, name)?
            .is_some_and(|value| value.to_lowercase() == wanted.to_lowercase()))
    }
    #[cfg(not(windows))]
    {
        let _ = (name, exe, options);
        Ok(false)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Relaunch
// ---------------------------------------------------------------------------------------------------------------

/// Start `exe` again with `args`, on its own (the process that calls this is about to end).
pub fn relaunch_now(exe: &Path, args: &[String]) {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: it outlives this process and its console.
        command.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    if let Err(err) = command.spawn() {
        warn!("PlayOut could not be started again: {err}");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Single instance
// ---------------------------------------------------------------------------------------------------------------

const SINGLE_INSTANCE_LOCK_FILE: &str = "single-instance.lock";
/// Chromium's lock file in Electron's data folder (chrome/browser/process_singleton_win.cc).
#[cfg(windows)]
const ELECTRON_LOCK_FILE: &str = "lockfile";
const SINGLE_INSTANCE_PORT_FILE: &str = "single-instance.port";
/// The longest a second PlayOut's message may be (its arguments and working folder as one JSON line).
const SECOND_INSTANCE_MAX_BYTES: u64 = 256 * 1024;

/// The single-instance lock of one data folder (`app.requestSingleInstanceLock()`; Electron keyed it on `userData`
/// too). Held while this value lives.
///
/// The lock is an exclusive file lock on `<userData>/single-instance.lock`, which the system drops when the process
/// ends however it ends. Beside it the holder listens on a loopback port (written with a random token to
/// `single-instance.port`) for the message of a PlayOut started later.
pub struct SingleInstanceLock {
    _file: Option<std::fs::File>,
    /// Electron's lock of the same folder ([`SingleInstanceLock::hold_electron_lock`]).
    electron: Option<std::fs::File>,
    port_file: PathBuf,
    port: Option<u16>,
    stop: Arc<AtomicBool>,
}

impl SingleInstanceLock {
    /// Hold the lock the Electron version takes too, so that never both work on one library: Chromium keeps
    /// `<userData>/lockfile` open for writing, shared for reading only, and deletes it when it ends. An Electron
    /// PlayOut started meanwhile finds it held and quits. `false`: one runs already. A folder that cannot hold the
    /// file never blocks the start.
    pub fn hold_electron_lock(&mut self, user_data: &Path) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const GENERIC_WRITE: u32 = 0x4000_0000;
            const FILE_SHARE_READ: u32 = 0x1;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            const ERROR_SHARING_VIOLATION: i32 = 32;
            // One that is just closing (an update from the Electron version) gets a moment.
            for attempt in 0..12 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(250));
                }
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .access_mode(GENERIC_WRITE)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                    .open(user_data.join(ELECTRON_LOCK_FILE))
                {
                    Ok(file) => {
                        self.electron = Some(file);
                        return true;
                    }
                    Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {}
                    Err(err) => {
                        warn!(
                            "the Electron version's lock is unavailable ({err}); starting anyway"
                        );
                        return true;
                    }
                }
            }
            false
        }
        #[cfg(not(windows))]
        {
            let _ = (user_data, &mut self.electron);
            true
        }
    }
}

impl Drop for SingleInstanceLock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.port_file);
        // Wake the listener so its thread ends.
        if let Some(port) = self.port {
            let _ = TcpStream::connect_timeout(
                &SocketAddr::from(([127, 0, 0, 1], port)),
                Duration::from_millis(200),
            );
        }
    }
}

/// Take the lock of `user_data`. `None`: another PlayOut holds it; it was sent `argv` and the working folder, and
/// its `on_second` ran with them. `Some`: this is the first; `on_second` runs for every PlayOut started later.
/// A data folder that cannot hold a lock (read-only, a file system without locks) never blocks the start: the lock
/// then counts as taken, without a listener.
pub fn acquire_single_instance(
    user_data: &Path,
    argv: &[String],
    on_second: impl Fn(Vec<String>, String) + Send + 'static,
) -> Option<SingleInstanceLock> {
    let _ = std::fs::create_dir_all(user_data);
    let port_file = user_data.join(SINGLE_INSTANCE_PORT_FILE);
    let stop = Arc::new(AtomicBool::new(false));
    let unlocked = |why: String| {
        warn!("single-instance lock unavailable ({why}); starting anyway");
        Some(SingleInstanceLock {
            _file: None,
            electron: None,
            port_file: PathBuf::new(),
            port: None,
            stop: Arc::new(AtomicBool::new(true)),
        })
    };

    let file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(user_data.join(SINGLE_INSTANCE_LOCK_FILE))
    {
        Ok(file) => file,
        Err(err) => return unlocked(err.to_string()),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            notify_first_instance(&port_file, argv);
            return None;
        }
        Err(std::fs::TryLockError::Error(err)) => return unlocked(err.to_string()),
    }

    // First instance: listen for the ones started later. Without a listener the lock still holds.
    let token = format!(
        "{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    );
    let mut port = None;
    if let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) {
        if let Ok(addr) = listener.local_addr() {
            if std::fs::write(&port_file, format!("{} {}", addr.port(), token)).is_ok() {
                port = Some(addr.port());
                let stop = stop.clone();
                let spawned = std::thread::Builder::new()
                    .name("single-instance".to_string())
                    .spawn(move || {
                        for stream in listener.incoming() {
                            if stop.load(Ordering::SeqCst) {
                                break;
                            }
                            let Ok(stream) = stream else { continue };
                            if let Some((argv, cwd)) = read_second_instance(stream, &token) {
                                on_second(argv, cwd);
                            }
                        }
                    });
                if spawned.is_err() {
                    port = None;
                }
            }
        }
    }
    Some(SingleInstanceLock {
        _file: Some(file),
        electron: None,
        port_file,
        port,
        stop,
    })
}

fn read_second_instance(stream: TcpStream, token: &str) -> Option<(Vec<String>, String)> {
    use std::io::Read;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut reader = BufReader::new(stream.take(SECOND_INSTANCE_MAX_BYTES));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    // Only a PlayOut that could read the port file of this data folder knows the token.
    if line.trim_end() != token {
        return None;
    }
    let mut body = String::new();
    reader.read_line(&mut body).ok()?;
    let message: serde_json::Value = serde_json::from_str(body.trim_end()).ok()?;
    let argv = message
        .get("argv")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let cwd = message
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some((argv, cwd))
}

fn notify_first_instance(port_file: &Path, argv: &[String]) {
    let Ok(text) = std::fs::read_to_string(port_file) else {
        return;
    };
    let mut parts = text.split_whitespace();
    let (Some(port), Some(token)) = (
        parts.next().and_then(|p| p.parse::<u16>().ok()),
        parts.next(),
    ) else {
        return;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(1),
    ) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let cwd = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let message = serde_json::json!({ "argv": argv, "cwd": cwd });
    let _ = stream.write_all(format!("{token}\n{message}\n").as_bytes());
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------------------------------

#[cfg(windows)]
pub(crate) mod win {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use anyhow::{anyhow, bail};

    type Handle = *mut c_void;

    #[cfg_attr(target_pointer_width = "64", repr(C))]
    #[cfg_attr(target_pointer_width = "32", repr(C, packed(1)))]
    struct ShFileOpStructW {
        hwnd: Handle,
        func: u32,
        from: *const u16,
        to: *const u16,
        flags: u16,
        any_operations_aborted: i32,
        name_mappings: *mut c_void,
        progress_title: *const u16,
    }

    #[repr(C)]
    struct LastInputInfo {
        size: u32,
        time: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: Handle,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
        fn SHFileOperationW(op: *mut ShFileOpStructW) -> i32;
        fn SetCurrentProcessExplicitAppUserModelID(id: *const u16) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            key: Handle,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
        fn CoUninitialize();
    }

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(owner: Handle) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(format: u32) -> Handle;
        fn SetClipboardData(format: u32, data: Handle) -> Handle;
        fn GetLastInputInfo(info: *mut LastInputInfo) -> i32;
        fn MessageBoxW(owner: Handle, text: *const u16, caption: *const u16, kind: u32) -> i32;
        fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> Handle;
        fn CloseDesktop(desktop: Handle) -> i32;
        fn GetUserObjectInformationW(
            object: Handle,
            index: i32,
            info: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn SystemParametersInfoW(action: u32, param: u32, value: *mut c_void, win_ini: u32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
        fn GlobalFree(memory: Handle) -> Handle;
        fn GlobalLock(memory: Handle) -> *mut c_void;
        fn GlobalUnlock(memory: Handle) -> i32;
        fn GlobalSize(memory: Handle) -> usize;
        fn GetTickCount() -> u32;
        fn GetCurrentProcess() -> Handle;
        fn GetComputerNameExW(kind: i32, buffer: *mut u16, size: *mut u32) -> i32;
        fn GetUserPreferredUILanguages(
            flags: u32,
            count: *mut u32,
            buffer: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn K32GetProcessMemoryInfo(
            process: Handle,
            counters: *mut ProcessMemoryCountersEx,
            size: u32,
        ) -> i32;
    }

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const SW_SHOWNORMAL: i32 = 1;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const FO_DELETE: u32 = 3;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;
    const FOF_NOERRORUI: u16 = 0x0400;
    const FOF_WANTNUKEWARNING: u16 = 0x4000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    const MB_SETFOREGROUND: u32 = 0x0001_0000;
    const MUI_LANGUAGE_NAME: u32 = 0x8;
    const COMPUTER_NAME_DNS_HOSTNAME: i32 = 1;
    const GENERIC_READ: u32 = 0x8000_0000;
    const UOI_NAME: i32 = 2;
    const SPI_GETSCREENSAVERRUNNING: u32 = 0x0072;

    /// A NUL-terminated UTF-16 string.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The text `name` under HKEY_CURRENT_USER\\`key`; `None` when there is none.
    pub fn user_registry_text(key: &str, name: &str) -> anyhow::Result<Option<String>> {
        const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
        const RRF_RT_REG_SZ: u32 = 0x2;
        const RRF_RT_REG_EXPAND_SZ: u32 = 0x4;
        const RRF_NOEXPAND: u32 = 0x1000_0000;
        const ERROR_FILE_NOT_FOUND: i32 = 2;
        const ERROR_MORE_DATA: i32 = 234;
        let (key, name) = (wide(key), wide(name));
        let mut buffer = vec![0_u16; 1024];
        loop {
            let mut size = (buffer.len() * 2) as u32;
            // SAFETY: the strings are NUL-terminated and `size` is the buffer's length in bytes.
            let code = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER as Handle,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                    std::ptr::null_mut(),
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match code {
                0 => {
                    let end = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
                    return Ok(Some(String::from_utf16_lossy(&buffer[..end])));
                }
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_MORE_DATA if buffer.len() < 1 << 20 => buffer.resize(buffer.len() * 4, 0),
                code => bail!("the registry answered error {code}"),
            }
        }
    }

    /// `ShellExecuteW(verb, file, parameters)` on a thread of its own with COM initialised, as the shell asks for
    /// (some handlers are COM objects). Blocks until the shell handed the item on.
    pub fn shell_execute(verb: &str, file: &str, parameters: Option<&str>) -> anyhow::Result<()> {
        let verb = wide(verb);
        let file = wide(file);
        let parameters = parameters.map(wide);
        let code = std::thread::spawn(crate::main_process::forward_blocking_panic(move || {
            // SAFETY: the pointers are NUL-terminated buffers that live until the call returns; COM is
            // initialised and uninitialised on this thread only.
            unsafe {
                let initialised = CoInitializeEx(
                    std::ptr::null_mut(),
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                );
                let result = ShellExecuteW(
                    std::ptr::null_mut(),
                    verb.as_ptr(),
                    file.as_ptr(),
                    parameters.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
                    std::ptr::null(),
                    SW_SHOWNORMAL,
                );
                if initialised >= 0 {
                    CoUninitialize();
                }
                result
            }
        }))
        .join()
        .map_err(|_| anyhow!("the shell call failed"))?;
        // ShellExecute's own convention: above 32 is success, anything else an error number.
        if code > 32 {
            Ok(())
        } else {
            bail!("the shell answered error {code}")
        }
    }

    /// Move a file or folder to the Recycle Bin.
    pub fn recycle(path: &Path) -> anyhow::Result<()> {
        // The list of paths ends with two NULs.
        let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
        if from.contains(&0) {
            bail!("{} is not a valid path", path.display());
        }
        from.extend_from_slice(&[0, 0]);
        let mut op = ShFileOpStructW {
            hwnd: std::ptr::null_mut(),
            func: FO_DELETE,
            from: from.as_ptr(),
            to: std::ptr::null(),
            flags: FOF_ALLOWUNDO
                | FOF_NOCONFIRMATION
                | FOF_SILENT
                | FOF_NOERRORUI
                | FOF_WANTNUKEWARNING,
            any_operations_aborted: 0,
            name_mappings: std::ptr::null_mut(),
            progress_title: std::ptr::null(),
        };
        // SAFETY: `op` and the path buffer it points to live until the call returns.
        let code = unsafe { SHFileOperationW(&mut op) };
        let aborted = op.any_operations_aborted;
        if code != 0 {
            bail!(
                "{} could not be moved to the Recycle Bin (error {code:#x})",
                path.display()
            );
        }
        if aborted != 0 {
            bail!("{} was not moved to the Recycle Bin", path.display());
        }
        Ok(())
    }

    /// Another program may hold the clipboard for a moment: a few tries.
    fn open_clipboard() -> bool {
        for _ in 0..10 {
            // SAFETY: no owner window; closed by the caller.
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    pub fn clipboard_read() -> Option<String> {
        if !open_clipboard() {
            return None;
        }
        // SAFETY: the clipboard is open; the handle stays the clipboard's, it is only locked while it is read, and
        // no more than its size is read.
        let text = unsafe {
            let handle = GetClipboardData(CF_UNICODETEXT);
            let mut text = None;
            if !handle.is_null() {
                let units = GlobalSize(handle) / 2;
                let data = GlobalLock(handle) as *const u16;
                if !data.is_null() {
                    let slice = std::slice::from_raw_parts(data, units);
                    let end = slice.iter().position(|&c| c == 0).unwrap_or(units);
                    text = Some(String::from_utf16_lossy(&slice[..end]));
                    GlobalUnlock(handle);
                }
            }
            CloseClipboard();
            text
        };
        text
    }

    pub fn clipboard_write(text: &str) -> anyhow::Result<()> {
        let units = wide(text);
        let bytes = units.len() * 2;
        // SAFETY: the block is `bytes` long and exactly `bytes` are copied into it; once SetClipboardData takes it
        // the system owns it, otherwise it is freed here.
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if memory.is_null() {
                bail!("out of memory");
            }
            let target = GlobalLock(memory) as *mut u16;
            if target.is_null() {
                GlobalFree(memory);
                bail!("the clipboard memory could not be locked");
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), target, units.len());
            GlobalUnlock(memory);
            if !open_clipboard() {
                GlobalFree(memory);
                bail!("the clipboard is in use");
            }
            EmptyClipboard();
            let taken = SetClipboardData(CF_UNICODETEXT, memory);
            CloseClipboard();
            if taken.is_null() {
                GlobalFree(memory);
                bail!("the clipboard refused the text");
            }
        }
        Ok(())
    }

    pub fn message_box(title: &str, content: &str) {
        let title = wide(title);
        let content = wide(content);
        // SAFETY: both strings are NUL-terminated and live until the call returns.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                content.as_ptr(),
                title.as_ptr(),
                MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }

    pub fn set_app_user_model_id(id: &str) {
        let id = wide(id);
        // SAFETY: a NUL-terminated string that lives until the call returns.
        unsafe {
            SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
        }
    }

    pub fn preferred_ui_languages() -> Vec<String> {
        let mut count: u32 = 0;
        let mut size: u32 = 0;
        // SAFETY: the first call only asks for the size; the second fills a buffer of exactly that size.
        let buffer = unsafe {
            if GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                std::ptr::null_mut(),
                &mut size,
            ) == 0
                || size == 0
            {
                return Vec::new();
            }
            let mut buffer = vec![0u16; size as usize];
            if GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                buffer.as_mut_ptr(),
                &mut size,
            ) == 0
            {
                return Vec::new();
            }
            buffer
        };
        // NUL-separated names, ended by an empty one.
        buffer
            .split(|&c| c == 0)
            .filter(|name| !name.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }

    pub fn host_name() -> Option<String> {
        let mut buffer = [0u16; 256];
        let mut size = buffer.len() as u32;
        // SAFETY: the buffer is as long as the call is told; `size` comes back as the characters written.
        let ok = unsafe {
            GetComputerNameExW(COMPUTER_NAME_DNS_HOSTNAME, buffer.as_mut_ptr(), &mut size)
        };
        (ok != 0).then(|| String::from_utf16_lossy(&buffer[..(size as usize).min(buffer.len())]))
    }

    pub fn process_memory() -> Option<(u64, Option<u64>)> {
        let mut counters = ProcessMemoryCountersEx::default();
        let size = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
        counters.cb = size;
        // SAFETY: the structure is the size it says it is; the pseudo handle of this process needs no closing.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
        (ok != 0).then(|| {
            (
                counters.working_set_size as u64,
                Some(counters.private_usage as u64),
            )
        })
    }

    pub fn idle_seconds() -> Option<u32> {
        let mut info = LastInputInfo {
            size: std::mem::size_of::<LastInputInfo>() as u32,
            time: 0,
        };
        // SAFETY: the structure is the size it says it is.
        let (ok, now) = unsafe { (GetLastInputInfo(&mut info), GetTickCount()) };
        // Both are milliseconds since the system started, wrapping together.
        (ok != 0).then(|| now.wrapping_sub(info.time) / 1000)
    }

    /// Chromium's check: the input desktop is not the user's "Default" one (the lock screen, a UAC prompt on the
    /// secure desktop), or a screen saver runs.
    pub fn workstation_locked() -> bool {
        // SAFETY: the desktop handle is closed again; the name buffer is as long as the call is told.
        unsafe {
            let mut locked = true;
            let desktop = OpenInputDesktop(0, 0, GENERIC_READ);
            if !desktop.is_null() {
                let mut name = [0u16; 256];
                let mut needed: u32 = 0;
                if GetUserObjectInformationW(
                    desktop,
                    UOI_NAME,
                    name.as_mut_ptr() as *mut c_void,
                    std::mem::size_of_val(&name) as u32,
                    &mut needed,
                ) != 0
                {
                    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
                    locked =
                        !String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("default");
                }
                CloseDesktop(desktop);
            }
            if locked {
                return true;
            }
            let mut running: i32 = 0;
            SystemParametersInfoW(
                SPI_GETSCREENSAVERRUNNING,
                0,
                &mut running as *mut i32 as *mut c_void,
                0,
            ) != 0
                && running != 0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_user_data_dir_switch() {
        assert_eq!(
            user_data_dir_switch(["--mock", "--user-data-dir=C:\\tmp\\x"]),
            Some(PathBuf::from("C:\\tmp\\x"))
        );
        assert_eq!(
            user_data_dir_switch(["--user-data-dir=\"C:\\a b\""]),
            Some(PathBuf::from("C:\\a b"))
        );
        assert_eq!(user_data_dir_switch(["--user-data-dir="]), None);
        assert_eq!(user_data_dir_switch(["--windowed"]), None);
    }

    #[test]
    fn formats_the_login_item_command() {
        assert_eq!(
            login_item_command(
                Path::new("C:\\Apps\\PlayOut.exe"),
                &["--autostart".to_string()]
            ),
            "\"C:\\Apps\\PlayOut.exe\" --autostart"
        );
        assert_eq!(
            login_item_command(Path::new("C:\\Apps\\PlayOut.exe"), &[]),
            "\"C:\\Apps\\PlayOut.exe\""
        );
    }

    #[test]
    fn the_second_instance_reaches_the_first() {
        let dir = super::super::testing::TempDir::new("single-instance");
        let (tx, rx) = std::sync::mpsc::channel();
        let first =
            acquire_single_instance(dir.path(), &["--first".to_string()], move |argv, cwd| {
                let _ = tx.send((argv, cwd));
            });
        assert!(first.is_some());

        let second = acquire_single_instance(dir.path(), &["--second".to_string()], |_, _| {});
        assert!(second.is_none());
        let (argv, _cwd) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first instance hears of the second");
        assert_eq!(argv, vec!["--second".to_string()]);

        // Released: the next one is the first again.
        drop(first);
        let third = acquire_single_instance(dir.path(), &[], |_, _| {});
        assert!(third.is_some());
    }

    #[cfg(windows)]
    #[test]
    fn the_electron_version_and_this_one_exclude_each_other() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = super::super::testing::TempDir::new("electron-lock");
        // As Chromium opens it.
        let electron = || {
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(1)
                .custom_flags(0x0400_0000)
                .open(dir.path().join(ELECTRON_LOCK_FILE))
        };
        let mut lock = acquire_single_instance(dir.path(), &[], |_, _| {}).expect("the first");
        let running = electron().expect("Electron's lock");
        assert!(!lock.hold_electron_lock(dir.path()));
        drop(running);
        assert!(lock.hold_electron_lock(dir.path()));
        assert!(electron().is_err());
        drop(lock);
        assert!(!dir.path().join(ELECTRON_LOCK_FILE).exists());
        assert!(electron().is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn reads_texts_of_the_registry() {
        // Every Windows account has it.
        let profile = win::user_registry_text("Volatile Environment", "USERPROFILE").unwrap();
        assert!(profile.is_none_or(|folder| folder.contains(":\\")));
        assert_eq!(
            win::user_registry_text("Software\\PlayOut no such key", "x").unwrap(),
            None
        );
    }

    /// Asks the real system (read-only). By hand: `cargo test -p playout-core --lib host::os -- --ignored`.
    #[test]
    #[ignore = "asks the real system"]
    fn live_reads_answer() {
        let languages = preferred_system_languages();
        println!("languages: {languages:?}");
        let memory = own_process_memory();
        println!("memory: {memory:?}");
        println!(
            "idle: {:?} ({:?} s)",
            system_idle_state(60),
            system_idle_time()
        );
        println!("online: {}", is_online());
        println!(
            "clipboard text: {} characters",
            clipboard_read_text().chars().count()
        );
        let exe = default_path(PathName::Exe);
        let item = LoginItemSettings {
            open_at_login: false,
            path: None,
            args: vec!["--autostart".to_string()],
        };
        println!(
            "login item: {:?}",
            get_login_item(super::super::APP_USER_MODEL_ID, &exe, &item)
        );
        println!("userData: {}", default_path(PathName::UserData).display());
        if cfg!(windows) {
            assert!(!languages.is_empty());
            assert!(memory.is_some_and(|(working_set, _)| working_set > 0));
            assert_ne!(system_idle_state(60), IdleState::Unknown);
        }
    }

    /// Sends one small temporary file to the real Recycle Bin.
    #[test]
    #[ignore = "puts a file in the real Recycle Bin"]
    fn live_recycles_a_file() {
        let dir = super::super::testing::TempDir::new("recycle");
        let file = dir.path().join("playout-recycle-test.txt");
        std::fs::write(&file, "PlayOut host test").expect("written");
        trash_item(&file).expect("recycled");
        assert!(!file.exists());
        assert!(trash_item(&file).is_err());
    }

    #[test]
    fn the_app_path_holds_resources() {
        // The test executable is under target/, the workspace's resources folder a few levels up.
        assert!(default_app_path().join("resources").is_dir());
    }
}
