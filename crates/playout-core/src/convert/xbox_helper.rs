//! PlayOut's Xbox / Xbox 360 image helper (resources\xbox\PlayOutXbox.exe, built from xbox-helper/ on the MIT
//! XISOSharp and CHDSharp libraries, the engine of XISO Studio). It prints one JSON object per line on stdout:
//! progress, then `done` or `error`; it exits 0 only once its output is verified (or nothing needed doing). Outputs are
//! written under a `.playout-partial` name and renamed last, so a killed run leaves only names with that marker.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use playout_shared::convert::XboxCommand;

use crate::i18n::t_main;
use crate::util::fs::list_dir;
use crate::util::real_fs::{rm, RmOptions};

/// The marker in the names of the helper's unfinished outputs (`Game.playout-partial.iso`, `Game.playout-partial`).
pub const PARTIAL_MARKER: &str = ".playout-partial";

/// One line the helper prints on stdout.
///
/// PORT-NOTE: the original cast any JSON object whose `type` is one of the three to this type without looking at its
/// other fields; here a missing or mistyped `phase` / `message` reads as empty text and a missing `percent` as 0.
#[derive(Debug, Clone, PartialEq)]
pub enum HelperLine {
    Progress {
        phase: String,
        percent: f64,
        /// This phase's place among the command's phases (helper 1.2.0+).
        stage: Option<f64>,
        stages: Option<f64>,
        /// 0-100 across every phase of the command, never going back (helper 1.2.0+).
        overall: Option<f64>,
    },
    /// The whole object (`{ type: 'done' } & Record<string, unknown>`), `type` included.
    Done(Map<String, Value>),
    Error {
        message: String,
        /// The input itself was refused (not an Xbox image, damaged): asking again gives the same answer (1.2.1+).
        refused: Option<bool>,
    },
}

impl HelperLine {
    /// The line's `type`: `progress`, `done` or `error`.
    pub fn type_name(&self) -> &'static str {
        match self {
            HelperLine::Progress { .. } => "progress",
            HelperLine::Done(_) => "done",
            HelperLine::Error { .. } => "error",
        }
    }
}

/// `text.trim()`: JavaScript also counts the byte order mark as white space, and not U+0085.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// `String(value ?? fallback)`.
fn js_string(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// One stdout line of the helper, or `None` for anything else (stderr's free-form diagnostics).
pub fn parse_helper_line(line: &str) -> Option<HelperLine> {
    let text = js_trim(line);
    if !text.starts_with('{') {
        return None;
    }
    // Not one of the helper's lines when it does not parse.
    let value: Value = serde_json::from_str(text).ok()?;
    let Value::Object(object) = value else {
        return None;
    };
    let text_of = |key: &str| -> String {
        object
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let number = |key: &str| object.get(key).and_then(Value::as_f64);
    match object.get("type").and_then(Value::as_str) {
        Some("progress") => Some(HelperLine::Progress {
            phase: text_of("phase"),
            percent: number("percent").unwrap_or(0.0),
            stage: number("stage"),
            stages: number("stages"),
            overall: number("overall"),
        }),
        Some("done") => Some(HelperLine::Done(object)),
        Some("error") => Some(HelperLine::Error {
            message: text_of("message"),
            refused: object.get("refused").and_then(Value::as_bool),
        }),
        _ => None,
    }
}

/// What `info` tells about an image.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct XboxImageInfo {
    /// `redump`, `xiso`, `cso`, `cci`, `chd`, `zar`, or whatever else the helper names.
    pub format: String,
    /// The image is already an optimized XISO (trimming it would change nothing).
    pub optimized: bool,
    /// `xbox` or `xbox360`.
    #[serde(default)]
    pub platform: Option<String>,
    /// 1, 2 or 3 for a full disc dump; `None` for a bare XISO.
    #[serde(default)]
    pub xgd: Option<i64>,
}

/// The helper ran and refused the image (not an Xbox image, damaged): why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct XboxImageRejected {
    pub rejected: String,
}

/// What [`xbox_image_info`] answers when the helper answered (TS `XboxImageInfo | XboxImageRejected`).
#[derive(Debug, Clone, PartialEq)]
pub enum XboxImageAnswer {
    Info(XboxImageInfo),
    Rejected(XboxImageRejected),
}

impl From<XboxImageInfo> for XboxImageAnswer {
    fn from(info: XboxImageInfo) -> Self {
        XboxImageAnswer::Info(info)
    }
}

impl From<XboxImageRejected> for XboxImageAnswer {
    fn from(rejected: XboxImageRejected) -> Self {
        XboxImageAnswer::Rejected(rejected)
    }
}

// Trim Games' look takes the helper's answer as it is (auto_trim.rs: `info.into()`).
impl From<XboxImageAnswer> for super::auto_trim::XboxInfoAnswer {
    fn from(answer: XboxImageAnswer) -> Self {
        match answer {
            XboxImageAnswer::Info(info) => info.into(),
            XboxImageAnswer::Rejected(rejected) => rejected.into(),
        }
    }
}

/// The helper's file name inside its folder.
pub const HELPER_EXE: &str = "PlayOutXbox.exe";

/// Node's `extname` of a file name: from its last dot, empty when it has none or only a leading one.
fn extname(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at..],
        _ => "",
    }
}

/// `Game.xiso.iso` → `Game`: a file's name without its extension and a trailing `.xiso` (a folder's: itself).
fn stem_of(path: &Path, folder: bool) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if folder {
        return name;
    }
    let ext = extname(&name);
    let stem = &name[..name.len() - ext.len()];
    // `stem.replace(/\.xiso$/i, '') || stem`
    let cut = stem.len().saturating_sub(5);
    if stem.is_char_boundary(cut) && stem[cut..].eq_ignore_ascii_case(".xiso") && cut > 0 {
        return stem[..cut].to_string();
    }
    stem.to_string()
}

/// Where a command's result goes: next to its input (a file, or a folder), named after it.
pub fn helper_output(
    command: XboxCommand,
    input: impl AsRef<Path>,
    folder: Option<bool>,
) -> PathBuf {
    let input = input.as_ref();
    let dir = input.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = stem_of(
        input,
        folder.unwrap_or(false) || command == XboxCommand::Pack,
    );
    match command {
        XboxCommand::Trim => {
            let out = dir.join(format!("{stem}.xiso.iso"));
            // An unoptimized image already named .xiso.iso cannot be rewritten onto itself.
            if out.to_string_lossy().to_lowercase() == input.to_string_lossy().to_lowercase() {
                dir.join(format!("{stem} (trimmed).xiso.iso"))
            } else {
                out
            }
        }
        XboxCommand::Extract => dir.join(&stem),
        XboxCommand::Pack => dir.join(format!("{stem}.iso")),
        XboxCommand::Zar => dir.join(format!("{stem}.zar")),
        XboxCommand::Chd => dir.join(format!("{stem}.chd")),
        XboxCommand::Toiso => dir.join(format!("{stem}.iso")),
    }
}

/// Told each line the helper prints.
pub type HelperOnLine = Arc<dyn Fn(&str) + Send + Sync>;

/// Run the helper; each line it prints is told (stdout and stderr). Resolves to its exit code.
pub type HelperRun = Arc<
    dyn Fn(
            PathBuf,
            Vec<String>,
            HelperOnLine,
            CancellationToken,
        ) -> BoxFuture<'static, anyhow::Result<i32>>
        + Send
        + Sync,
>;

/// `info` reads an image's headers and file tree, seconds at most; a helper still running after this is stuck.
const XBOX_INFO_TIMEOUT_MS: u64 = 60_000;

/// What `on_failed` is told when the helper's `info` was killed for taking too long.
pub fn xbox_info_timed_out() -> String {
    t_main("mainConvert.xboxTimeout", None)
}

/// `AbortSignal.timeout(ms)`: a token cancelled after `ms`, and the timer to drop once the work is over.
fn timeout_signal(ms: u64) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let signal = CancellationToken::new();
    let timer = tokio::spawn({
        let signal = signal.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            signal.cancel();
        }
    });
    (signal, timer)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[derive(Default)]
struct InfoLines {
    done: Option<Map<String, Value>>,
    refusal: Option<String>,
    failure: Option<String>,
}

/// The helper's `info` on an image. `Rejected` only when the helper ran and refused the image itself (exit 1 with
/// an error line marked `refused`: not an Xbox image, damaged); `None` when the helper is missing, could not start,
/// failed for another reason (an I/O error, the file locked: it may pass), answered nothing usable or did not finish
/// in `timeout_ms` (it is killed). Such a failure with an error line, and a helper killed for taking too long, are
/// also told to `on_failed`.
pub async fn xbox_image_info(
    exe: impl AsRef<Path>,
    image: impl AsRef<Path>,
    run: Option<HelperRun>,
    on_failed: Option<&(dyn Fn(&str) + Send + Sync)>,
    timeout_ms: Option<u64>,
) -> Option<XboxImageAnswer> {
    let exe = exe.as_ref().to_path_buf();
    let image = text(image.as_ref());
    let run: HelperRun = run.unwrap_or_else(|| Arc::new(spawn_helper) as HelperRun);
    let lines: Arc<Mutex<InfoLines>> = Arc::new(Mutex::new(InfoLines::default()));
    // A helper stuck on a damaged or locked file is killed, so whoever asked (Trim Games' plan) is not held forever.
    let (signal, timer) = timeout_signal(timeout_ms.unwrap_or(XBOX_INFO_TIMEOUT_MS));
    let on_line: HelperOnLine = {
        let lines = lines.clone();
        Arc::new(move |line: &str| match parse_helper_line(line) {
            Some(HelperLine::Done(done)) => lines.lock().done = Some(done),
            Some(HelperLine::Error { message, refused }) => {
                let mut lines = lines.lock();
                lines.refusal = if refused == Some(true) {
                    Some(message.clone())
                } else {
                    None
                };
                lines.failure = Some(message);
            }
            _ => {}
        })
    };
    let ran = run(
        exe,
        vec!["info".to_string(), image],
        on_line,
        signal.clone(),
    )
    .await;
    timer.abort();
    // A helper that could not start is no answer.
    let code = ran.ok()?;
    let InfoLines {
        done: info,
        refusal,
        failure,
    } = std::mem::take(&mut *lines.lock());
    // Killed for taking too long: what it printed while dying says nothing about the image. A failure that may
    // pass, so the image is looked at again later instead of being handed to a conversion that would hang as well.
    if signal.is_cancelled() && code != 0 {
        if let Some(on_failed) = on_failed {
            on_failed(&xbox_info_timed_out());
        }
        return None;
    }
    if code == 1 {
        if let Some(rejected) = refusal.filter(|r| !r.is_empty()) {
            return Some(XboxImageAnswer::Rejected(XboxImageRejected { rejected }));
        }
        if let (Some(failure), Some(on_failed)) = (failure.filter(|f| !f.is_empty()), on_failed) {
            on_failed(&failure);
        }
    }
    if code != 0 {
        return None;
    }
    let info = info?;
    Some(XboxImageAnswer::Info(XboxImageInfo {
        format: js_string(info.get("format"), ""),
        optimized: info.get("optimized") == Some(&Value::Bool(true)),
        platform: match info.get("platform").and_then(Value::as_str) {
            Some(platform @ ("xbox" | "xbox360")) => Some(platform.to_string()),
            _ => None,
        },
        xgd: info
            .get("xgd")
            .and_then(Value::as_f64)
            .map(|xgd| xgd as i64),
    }))
}

/// One `read` of a CHD slice takes well under a second; a helper still running after this is stuck.
const CHD_READ_TIMEOUT_MS: u64 = 15_000;

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// What [`chd_read`] answers.
#[derive(Debug, Clone, PartialEq)]
pub struct ChdReadResult {
    pub classification: String,
    pub image_bytes: u64,
    pub data: Vec<u8>,
}

/// `Buffer.from(text, 'base64')`: never fails; characters outside the alphabet are skipped, the URL-safe alphabet is
/// read too, and the text ends at its padding.
fn decode_base64(text: &str) -> Vec<u8> {
    let mut clean: Vec<u8> = Vec::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'=' => break,
            b'-' => clean.push(b'+'),
            b'_' => clean.push(b'/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => clean.push(b),
            _ => {}
        }
    }
    // A lone last character holds no whole byte.
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    engine.decode(&clean).unwrap_or_default()
}

/// `Number(value ?? 0)` as a count of bytes.
fn js_bytes(value: Option<&Value>) -> u64 {
    let number = match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => js_trim(s).parse::<f64>().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    };
    if number.is_finite() && number > 0.0 {
        number as u64
    } else {
        0
    }
}

/// A slice of any CHD's decompressed image through the helper's `read` command (1.3.0+): a CD's frames of 2448 bytes
/// (sector and subcode), a DVD's 2048-byte sectors. At most 1 MiB per call; fewer bytes at the end of the image.
/// `None` when the helper is missing or older, the file is not a readable CHD, or the helper did not finish in
/// `timeout_ms` (it is killed).
pub async fn chd_read(
    exe: impl AsRef<Path>,
    chd: impl AsRef<Path>,
    offset: u64,
    length: u64,
    run: Option<HelperRun>,
    timeout_ms: Option<u64>,
) -> Option<ChdReadResult> {
    if offset > MAX_SAFE_INTEGER || length > MAX_SAFE_INTEGER || length < 1 {
        return None;
    }
    let exe = exe.as_ref().to_path_buf();
    let chd = text(chd.as_ref());
    let run: HelperRun = run.unwrap_or_else(|| Arc::new(spawn_helper) as HelperRun);
    let done: Arc<Mutex<Option<Map<String, Value>>>> = Arc::new(Mutex::new(None));
    let on_line: HelperOnLine = {
        let done = done.clone();
        Arc::new(move |line: &str| {
            if let Some(HelperLine::Done(parsed)) = parse_helper_line(line) {
                *done.lock() = Some(parsed);
            }
        })
    };
    // A helper stuck on a damaged or locked file is killed, so the game falls back to its name.
    let (signal, timer) = timeout_signal(timeout_ms.unwrap_or(CHD_READ_TIMEOUT_MS));
    let ran = run(
        exe,
        vec![
            "read".to_string(),
            chd,
            offset.to_string(),
            length.min(1 << 20).to_string(),
        ],
        on_line,
        signal,
    )
    .await;
    timer.abort();
    let code = ran.ok()?;
    let result = done.lock().take();
    if code != 0 {
        return None;
    }
    let result = result?;
    let data = result.get("data").and_then(Value::as_str)?;
    Some(ChdReadResult {
        classification: js_string(result.get("classification"), "unknown"),
        image_bytes: js_bytes(result.get("imageBytes")),
        data: decode_base64(data),
    })
}

fn sweep_walk<'a>(dir: &'a Path, left: u32, removed: &'a mut Vec<PathBuf>) -> BoxFuture<'a, ()> {
    async move {
        // A folder that cannot be listed has nothing to sweep.
        for e in list_dir(dir).await {
            let path = dir.join(&e.name);
            if e.is_symbolic_link() {
                continue;
            }
            if e.name.to_lowercase().contains(PARTIAL_MARKER) {
                let options = RmOptions {
                    recursive: true,
                    force: true,
                    ..RmOptions::default()
                };
                // In use: the next start tries again.
                if rm(&path, options).await.is_ok() {
                    removed.push(path);
                }
            } else if e.is_directory() && left > 0 {
                sweep_walk(&path, left - 1, removed).await;
            }
        }
    }
    .boxed()
}

/// Removes the helper's unfinished outputs (names holding `.playout-partial`, nothing else) below these folders: what
/// a run killed with PlayOut left. Symbolic links are not followed; a few levels deep at most (4 when `depth` is left
/// out). Resolves to the paths removed.
pub async fn sweep_partials<P: AsRef<Path>>(roots: &[P], depth: Option<u32>) -> Vec<PathBuf> {
    let mut removed: Vec<PathBuf> = Vec::new();
    for root in roots {
        sweep_walk(root.as_ref(), depth.unwrap_or(4), &mut removed).await;
    }
    removed
}

/// The helper is where it should be.
pub async fn helper_present(exe: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(exe.as_ref())
        .await
        .map(|s| s.is_file())
        .unwrap_or(false)
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The whole lines of what a pipe has given so far (`split(/\r?\n/)`); the rest waits for its end.
fn take_lines(rest: &mut Vec<u8>, chunk: &[u8], on_line: &HelperOnLine) {
    rest.extend_from_slice(chunk);
    while let Some(at) = rest.iter().position(|b| *b == b'\n') {
        let whole: Vec<u8> = rest.drain(..=at).collect();
        let line = &whole[..whole.len() - 1];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let line = String::from_utf8_lossy(line);
        if !js_trim(&line).is_empty() {
            on_line(&line);
        }
    }
}

/// The next bytes of a pipe; `None` once it is closed (or broken).
async fn read_some<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> Option<usize> {
    match pipe {
        Some(pipe) => match pipe.read(buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => Some(n),
        },
        None => std::future::pending().await,
    }
}

/// Spawn the helper (no window); a stop kills it (its partial output is the caller's to remove).
///
/// PORT-NOTE: the original decoded each chunk of output on its own; here a line is decoded once it is whole, so a
/// character split between two chunks stays one character.
pub fn spawn_helper(
    exe: PathBuf,
    args: Vec<String>,
    on_line: HelperOnLine,
    signal: CancellationToken,
) -> BoxFuture<'static, anyhow::Result<i32>> {
    async move {
        if signal.is_cancelled() {
            return Ok(3);
        }
        let mut command = tokio::process::Command::new(&exe);
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = exe.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            command.current_dir(cwd);
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        crate::util::child_job::end_with_playout(&child);
        // Kept open until the helper ends, as Node's pipe was.
        let _stdin = child.stdin.take();
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut rest_out: Vec<u8> = Vec::new();
        let mut rest_err: Vec<u8> = Vec::new();
        let mut out_buf = vec![0u8; 16 * 1024];
        let mut err_buf = vec![0u8; 16 * 1024];
        let mut aborted = false;
        while stdout.is_some() || stderr.is_some() {
            tokio::select! {
                read = read_some(&mut stdout, &mut out_buf), if stdout.is_some() => match read {
                    Some(n) => take_lines(&mut rest_out, &out_buf[..n], &on_line),
                    None => stdout = None,
                },
                read = read_some(&mut stderr, &mut err_buf), if stderr.is_some() => match read {
                    Some(n) => take_lines(&mut rest_err, &err_buf[..n], &on_line),
                    None => stderr = None,
                },
                _ = signal.cancelled(), if !aborted => {
                    aborted = true;
                    let _ = child.start_kill();
                }
            }
        }
        let status = loop {
            tokio::select! {
                status = child.wait() => break status?,
                _ = signal.cancelled(), if !aborted => {
                    aborted = true;
                    let _ = child.start_kill();
                }
            }
        };
        for rest in [rest_out, rest_err] {
            let line = String::from_utf8_lossy(&rest);
            if !js_trim(&line).is_empty() {
                on_line(&line);
            }
        }
        Ok(status.code().unwrap_or(1))
    }
    .boxed()
}
