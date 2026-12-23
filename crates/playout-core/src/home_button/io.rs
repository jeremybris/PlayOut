// Everything the home button's overrides touch outside the process, behind one interface so tests use fakes. The
// real version runs plain Windows tools (reg.exe, tasklist.exe): every value it needs lives in HKCU, so nothing
// needs admin rights, and a short-lived tool is cheaper than another PowerShell.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use regex::Regex;
use tokio::io::AsyncReadExt;

/// What a command run through [`RunCommand`] gave back.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandResult {
    /// Exit code; None when the command could not start or timed out.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// The options of [`RunCommand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunCommandOptions {
    /// Default (None): 15 seconds. 0 = no timeout.
    pub timeout_ms: Option<u64>,
}

/// Run `file` with `args` and wait for it. Never fails: a command that could not start has `code: None`.
pub type RunCommand = Arc<
    dyn Fn(&str, &[String], Option<RunCommandOptions>) -> BoxFuture<'static, CommandResult>
        + Send
        + Sync,
>;

// PORT-NOTE: TypeScript's HomeButtonIo is an object of functions; here it is a trait (the seam the tests fake).
// `run` and `env` were fields: `run()` returns the runner (it is passed on to reg_query() and the others), and
// `env(name)` reads one variable of the `env` record.
#[async_trait]
pub trait HomeButtonIo: Send + Sync {
    /// The command runner.
    fn run(&self) -> RunCommand;
    /// The file's bytes, or None when it does not exist.
    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>>;
    async fn write_file(&self, path: &Path, data: &[u8]) -> anyhow::Result<()>;
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()>;
    async fn copy_file(&self, from: &Path, to: &Path) -> anyhow::Result<()>;
    async fn mkdir(&self, path: &Path) -> anyhow::Result<()>;
    async fn exists(&self, path: &Path) -> bool;
    /// Start a program that outlives PlayOut (Steam).
    fn spawn_detached(&self, file: &str, args: &[String]);
    async fn sleep(&self, ms: u64);
    /// One environment variable; None when it is not set.
    fn env(&self, name: &str) -> Option<String>;
}

async fn read_to_end_lossy<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>) -> String {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        // What was read before an error is kept, as the original keeps the output of a command that failed.
        let _ = pipe.read_to_end(&mut bytes).await;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// PORT-NOTE: Node's execFile also stops a command whose output passes 1 MiB (maxBuffer); no command run here
// comes near it, so the output is read whole.
async fn run_command(
    file: String,
    args: Vec<String>,
    options: Option<RunCommandOptions>,
) -> CommandResult {
    let timeout_ms = options.and_then(|o| o.timeout_ms).unwrap_or(15_000);
    let mut command = tokio::process::Command::new(&file);
    command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // windowsHide: true
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        // A failed start ('ENOENT'): no exit code.
        Err(_) => return CommandResult::default(),
    };
    crate::util::child_job::end_with_playout(&child);
    let stdout = tokio::spawn(read_to_end_lossy(child.stdout.take()));
    let stderr = tokio::spawn(read_to_end_lossy(child.stderr.take()));
    let status = if timeout_ms == 0 {
        child.wait().await.ok()
    } else {
        match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await {
            Ok(status) => status.ok(),
            Err(_) => {
                // Timed out: the command is killed and has no exit code; what it printed so far is kept.
                let _ = child.kill().await;
                None
            }
        }
    };
    CommandResult {
        // A command a signal ended has no exit code either.
        code: status.and_then(|s| s.code()),
        stdout: stdout.await.unwrap_or_default(),
        stderr: stderr.await.unwrap_or_default(),
    }
}

/// The real command runner: the program run hidden, its output read as UTF-8.
fn real_run_command() -> RunCommand {
    Arc::new(|file, args, options| Box::pin(run_command(file.to_string(), args.to_vec(), options)))
}

/// The real [`HomeButtonIo`]: the file system, the processes and the environment of this machine.
pub struct RealIo {
    run: RunCommand,
}

#[async_trait]
impl HomeButtonIo for RealIo {
    fn run(&self) -> RunCommand {
        self.run.clone()
    }

    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        match tokio::fs::read(path).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if crate::util::fs::is_missing(&err) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> anyhow::Result<()> {
        tokio::fs::write(path, data).await?;
        Ok(())
    }

    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        tokio::fs::rename(from, to).await?;
        Ok(())
    }

    async fn copy_file(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        tokio::fs::copy(from, to).await?;
        Ok(())
    }

    async fn mkdir(&self, path: &Path) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(path).await?;
        Ok(())
    }

    async fn exists(&self, path: &Path) -> bool {
        tokio::fs::metadata(path).await.is_ok()
    }

    fn spawn_detached(&self, file: &str, args: &[String]) {
        let mut command = std::process::Command::new(file);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // What Node's `detached: true` asks of Windows; the window is not hidden (windowsHide: false).
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        // A program that does not start is ignored, and the child is never waited for (unref).
        let _ = command.spawn();
    }

    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

pub fn create_real_io() -> Arc<dyn HomeButtonIo> {
    Arc::new(RealIo {
        run: real_run_command(),
    })
}

/// Write a file through a temp file and a rename, so a crash never leaves it half written.
pub async fn write_file_atomic(
    io: &dyn HomeButtonIo,
    path: &Path,
    data: &[u8],
) -> anyhow::Result<()> {
    let mut temp: OsString = path.as_os_str().to_os_string();
    temp.push(".playout-tmp");
    let temp = PathBuf::from(temp);
    io.write_file(&temp, data).await?;
    io.rename(&temp, path).await
}

// --- reg.exe -----------------------------------------------------------------------------------------------------

/// The data of a [`RegValue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegData {
    Number(i64),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegValue {
    pub r#type: String,
    /// REG_DWORD as a number; REG_SZ / REG_EXPAND_SZ as text; other types as reg.exe prints them.
    pub data: RegData,
}

/// JavaScript's String.prototype.trim(): Unicode white space, line ends and the byte order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
}

/// JavaScript's parseInt(text, 16): white space, a sign, "0x", then the hex digits there are; None for NaN.
// PORT-NOTE: an integer, not a double: a value past i64 (which reg.exe never prints for a DWORD, and JavaScript
// could not hold exactly either) stops at the largest one.
fn parse_int_hex(text: &str) -> Option<i64> {
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    let mut value: i64 = 0;
    let mut digits = 0;
    for c in text.chars() {
        let Some(digit) = c.to_digit(16) else { break };
        value = value.saturating_mul(16).saturating_add(i64::from(digit));
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    Some(if negative { -value } else { value })
}

/// Parse `reg query <key> /v <name>` output: `    <name>    REG_DWORD    0x1`.
pub fn parse_reg_query(stdout: &str, value_name: &str) -> Option<RegValue> {
    // JavaScript's \s also has the byte order mark, and its `.` stops at every line end.
    let re = Regex::new(&format!(
        r"(?im)^[\s\x{{FEFF}}]+{}[\s\x{{FEFF}}]+((?-i:[Rr][Ee][Gg]_[A-Za-z_]+))(?:[ \t]+([^\n\r\x{{2028}}\x{{2029}}]*))?$",
        regex::escape(value_name)
    ))
    .ok()?;
    let text = stdout.replace('\r', "");
    let m = re.captures(&text)?;
    let r#type = m.get(1)?.as_str().to_uppercase();
    let raw = js_trim(m.get(2).map_or("", |g| g.as_str()));
    if r#type == "REG_DWORD" || r#type == "REG_QWORD" {
        let digits = raw
            .strip_prefix("0x")
            .or_else(|| raw.strip_prefix("0X"))
            .unwrap_or(raw);
        let data = match parse_int_hex(digits) {
            Some(n) => RegData::Number(n),
            None => RegData::Text(raw.to_string()),
        };
        return Some(RegValue { r#type, data });
    }
    Some(RegValue {
        r#type,
        data: RegData::Text(raw.to_string()),
    })
}

/// What a failed command said: its error output, else its output.
fn failure_text(r: &CommandResult) -> &str {
    js_trim(if r.stderr.is_empty() {
        &r.stdout
    } else {
        &r.stderr
    })
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// One registry value through reg.exe; None when the key or the value does not exist.
pub async fn reg_query(
    run: &RunCommand,
    key: &str,
    value_name: &str,
) -> anyhow::Result<Option<RegValue>> {
    let r = run("reg.exe", &strings(&["query", key, "/v", value_name]), None).await;
    // reg.exe exits 1 both for a missing key and a missing value.
    if r.code == Some(1) {
        return Ok(None);
    }
    if r.code != Some(0) {
        anyhow::bail!("reg query failed: {}", failure_text(&r));
    }
    Ok(parse_reg_query(&r.stdout, value_name))
}

/// `value` is written as an unsigned 32-bit number (JavaScript's `value >>> 0`).
pub async fn reg_set_dword(
    run: &RunCommand,
    key: &str,
    value_name: &str,
    value: i64,
) -> anyhow::Result<()> {
    let data = (value as u32).to_string();
    let r = run(
        "reg.exe",
        &strings(&[
            "add",
            key,
            "/v",
            value_name,
            "/t",
            "REG_DWORD",
            "/d",
            &data,
            "/f",
        ]),
        None,
    )
    .await;
    if r.code != Some(0) {
        anyhow::bail!("reg add failed: {}", failure_text(&r));
    }
    Ok(())
}

pub async fn reg_delete_value(run: &RunCommand, key: &str, value_name: &str) -> anyhow::Result<()> {
    let r = run(
        "reg.exe",
        &strings(&["delete", key, "/v", value_name, "/f"]),
        None,
    )
    .await;
    // Already gone is fine.
    if r.code != Some(0) && r.code != Some(1) {
        anyhow::bail!("reg delete failed: {}", failure_text(&r));
    }
    Ok(())
}

// --- tasklist.exe ------------------------------------------------------------------------------------------------

static TASKLIST_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^"([^"]+)""#).expect("a constant pattern"));

/// Image names (lower case) from `tasklist /FO CSV /NH`.
pub fn parse_tasklist(stdout: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for line in stdout.split('\n') {
        // split(/\r?\n/): the \r before a line end goes with it; trim() takes the rest.
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(m) = TASKLIST_NAME.captures(js_trim(line)) {
            names.insert(m[1].to_lowercase());
        }
    }
    names
}

/// The running programs among `names` (compared without case), as given.
pub async fn running_processes(run: &RunCommand, names: &[String]) -> anyhow::Result<Vec<String>> {
    let r = run("tasklist.exe", &strings(&["/FO", "CSV", "/NH"]), None).await;
    if r.code != Some(0) {
        anyhow::bail!("tasklist failed: {}", failure_text(&r));
    }
    let all = parse_tasklist(&r.stdout);
    Ok(names
        .iter()
        .filter(|n| all.contains(&n.to_lowercase()))
        .cloned()
        .collect())
}

// --- Windows paths -----------------------------------------------------------------------------------------------

// PORT-NOTE: added. The TypeScript used Node's `path.win32` so the paths it builds (and records in overrides.json)
// are Windows paths whatever the machine running the code (the tests run anywhere). std::path follows the host, so
// the two functions used are ported here.

fn is_win32_separator(c: char) -> bool {
    c == '\\' || c == '/'
}

/// Node's normalizeString: `.` and empty segments dropped, `..` resolved.
fn normalize_win32_segments(path: &str, allow_above_root: bool) -> String {
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split(is_win32_separator) {
        match segment {
            "" | "." => {}
            ".." => match out.last() {
                Some(last) if *last != ".." => {
                    out.pop();
                }
                _ => {
                    if allow_above_root {
                        out.push("..");
                    }
                }
            },
            other => out.push(other),
        }
    }
    out.join("\\")
}

/// Node's `path.win32.normalize`.
pub(crate) fn win32_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    let text = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
    let mut root_end = 0;
    let mut device: Option<String> = None;
    let mut is_absolute = false;

    if len == 1 {
        // A lone separator is the root; anything else is itself.
        return if is_win32_separator(chars[0]) {
            "\\".to_string()
        } else {
            path.to_string()
        };
    }
    if is_win32_separator(chars[0]) {
        // A rooted path, perhaps a UNC one (\\server\share\...).
        is_absolute = true;
        if is_win32_separator(chars[1]) {
            let mut j = 2;
            let mut last = j;
            while j < len && !is_win32_separator(chars[j]) {
                j += 1;
            }
            if j < len && j != last {
                let first_part = text(last, j);
                last = j;
                while j < len && is_win32_separator(chars[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_win32_separator(chars[j]) {
                        j += 1;
                    }
                    if j == len {
                        // Only a UNC root: nothing more to normalize.
                        return format!("\\\\{}\\{}\\", first_part, text(last, len));
                    }
                    if j != last {
                        device = Some(format!("\\\\{}\\{}", first_part, text(last, j)));
                        root_end = j;
                    }
                }
            }
        } else {
            root_end = 1;
        }
    } else if chars[0].is_ascii_alphabetic() && chars[1] == ':' {
        device = Some(text(0, 2));
        root_end = 2;
        if len > 2 && is_win32_separator(chars[2]) {
            is_absolute = true;
            root_end = 3;
        }
    }

    let mut tail = if root_end < len {
        normalize_win32_segments(&text(root_end, len), !is_absolute)
    } else {
        String::new()
    };
    if tail.is_empty() && !is_absolute {
        tail.push('.');
    }
    if !tail.is_empty() && is_win32_separator(chars[len - 1]) {
        tail.push('\\');
    }
    match (device, is_absolute) {
        (None, true) => format!("\\{tail}"),
        (None, false) => tail,
        (Some(device), true) => format!("{device}\\{tail}"),
        (Some(device), false) => format!("{device}{tail}"),
    }
}

/// Node's `path.win32.join`.
pub(crate) fn win32_join(parts: &[&str]) -> String {
    let parts: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    let Some(first) = parts.first() else {
        return ".".to_string();
    };
    let mut joined = parts.join("\\");
    // Leading separators are one root, unless the first part starts with exactly two (a UNC path).
    let first_chars: Vec<char> = first.chars().take(3).collect();
    let mut needs_replace = true;
    if first_chars.len() > 2
        && is_win32_separator(first_chars[0])
        && is_win32_separator(first_chars[1])
        && !is_win32_separator(first_chars[2])
    {
        needs_replace = false;
    }
    if needs_replace {
        let leading = joined
            .chars()
            .take_while(|c| is_win32_separator(*c))
            .count();
        if leading >= 2 {
            // Separators are one byte each.
            joined = format!("\\{}", &joined[leading..]);
        }
    }
    win32_normalize(&joined)
}
