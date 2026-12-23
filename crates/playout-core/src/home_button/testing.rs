//! An in-memory Windows for the home button's tests: files, HKCU values (through a fake reg.exe), running programs
//! (through a fake tasklist.exe) and Steam's reaction to `-shutdown` / `-silent`.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;

use super::io::{CommandResult, HomeButtonIo, RegData, RegValue, RunCommand};
use crate::logger::Logger;

/// One program started through `spawn_detached`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawned {
    pub file: String,
    pub args: Vec<String>,
}

/// Called when the fake Steam exits.
pub type OnSteamExit = Arc<dyn Fn() + Send + Sync>;

/// The fake Windows. Every part is shared with `io` (a clone of a FakeWindows is the same Windows), so a test
/// changes it while the code under test holds `io`.
// PORT-NOTE: the TypeScript object's plain fields are shared cells here (`w.processes.lock().insert(..)` for
// `w.processes.add(..)`), since `io` reads and writes them too. `env` was `io.env`: it is a field of its own, as
// the trait only has the `env(name)` reader.
#[derive(Clone)]
pub struct FakeWindows {
    pub io: Arc<dyn HomeButtonIo>,
    /// By path as [`norm`] gives it: back slashes, lower case.
    pub files: Arc<Mutex<IndexMap<String, Vec<u8>>>>,
    /// By `<key>|<value name>`, lower case; the key's default value is named `(default)`.
    pub registry: Arc<Mutex<IndexMap<String, RegValue>>>,
    pub processes: Arc<Mutex<IndexSet<String>>>,
    pub spawned: Arc<Mutex<Vec<Spawned>>>,
    pub commands: Arc<Mutex<Vec<Vec<String>>>>,
    /// Sleeps Steam takes to exit after -shutdown (`f64::INFINITY`: never).
    pub steam_exit_after: Arc<Mutex<f64>>,
    /// Called when the fake Steam exits (it writes its files then).
    pub on_steam_exit: Arc<Mutex<Option<OnSteamExit>>>,
    pub sleeps: Arc<Mutex<usize>>,
    /// The environment `io.env(name)` reads.
    pub env: Arc<Mutex<IndexMap<String, String>>>,
}

impl FakeWindows {
    pub fn set_text(&self, path: &str, text: &str) {
        self.files
            .lock()
            .insert(norm(path), text.as_bytes().to_vec());
    }

    pub fn text(&self, path: &str) -> Option<String> {
        self.files
            .lock()
            .get(&norm(path))
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    /// `w.steamExitAfter = sleeps`.
    pub fn set_steam_exit_after(&self, sleeps: f64) {
        *self.steam_exit_after.lock() = sleeps;
    }

    /// `w.onSteamExit = callback`.
    pub fn set_on_steam_exit(&self, callback: impl Fn() + Send + Sync + 'static) {
        *self.on_steam_exit.lock() = Some(Arc::new(callback));
    }

    /// `w.sleeps`.
    pub fn sleep_count(&self) -> usize {
        *self.sleeps.lock()
    }
}

/// A path as the fake file system keys it: back slashes, lower case.
pub fn norm(p: &str) -> String {
    p.replace('/', "\\").to_lowercase()
}

fn norm_path(p: &Path) -> String {
    norm(&p.to_string_lossy())
}

fn reg_key(key: &str, name: &str) -> String {
    format!("{}|{}", key.to_lowercase(), name.to_lowercase())
}

fn ok(stdout: impl Into<String>) -> CommandResult {
    CommandResult {
        code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

fn not_found() -> CommandResult {
    CommandResult {
        code: Some(1),
        stdout: String::new(),
        stderr: "ERROR: The system was unable to find the specified registry key or value."
            .to_string(),
    }
}

/// The argument after `flag`, when `flag` is there.
fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let at = args.iter().position(|a| a == flag)?;
    // PORT-NOTE: a flag that ends the arguments gave `undefined` (and a throw further on); here it is empty text.
    Some(args.get(at + 1).map_or("", String::as_str))
}

/// JavaScript's `Number(raw)` for the data of `reg add /t REG_DWORD /d <raw>`.
// PORT-NOTE: RegData holds a whole number, so text that is no number (NaN in JavaScript) and a fraction's decimals
// are not kept: 0, and the whole part. reg_set_dword() only ever sends decimal digits.
fn js_number_to_i64(raw: &str) -> i64 {
    let t = raw.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
    if t.is_empty() {
        return 0;
    }
    let radix = |digits: &str, radix: u32| -> i64 {
        if digits.is_empty() {
            return 0;
        }
        i64::from_str_radix(digits, radix).unwrap_or(0)
    };
    if let Some(rest) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return radix(rest, 16);
    }
    if let Some(rest) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return radix(rest, 8);
    }
    if let Some(rest) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return radix(rest, 2);
    }
    if let Ok(n) = t.parse::<i64>() {
        return n;
    }
    // A decimal or an exponent; Rust's parser also takes "inf" and "nan", which Number() does not.
    let numeric = t
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'));
    match t.parse::<f64>() {
        Ok(n) if numeric && n.is_finite() => n as i64,
        _ => 0,
    }
}

/// `    <name>    <type>    <data>`, as reg.exe prints a value.
fn value_line(name: &str, value: &RegValue) -> String {
    let data = match &value.data {
        // `0x${n.toString(16)}`
        RegData::Number(n) if *n < 0 => format!("0x-{:x}", n.unsigned_abs()),
        RegData::Number(n) => format!("0x{n:x}"),
        RegData::Text(text) => text.clone(),
    };
    format!("    {}    {}    {}", name, value.r#type, data)
}

struct FakeState {
    files: Arc<Mutex<IndexMap<String, Vec<u8>>>>,
    registry: Arc<Mutex<IndexMap<String, RegValue>>>,
    /// Keys that exist (lower case), also without values of their own.
    keys: Mutex<IndexSet<String>>,
    processes: Arc<Mutex<IndexSet<String>>>,
    spawned: Arc<Mutex<Vec<Spawned>>>,
    commands: Arc<Mutex<Vec<Vec<String>>>>,
    steam_exit_after: Arc<Mutex<f64>>,
    on_steam_exit: Arc<Mutex<Option<OnSteamExit>>>,
    sleeps: Arc<Mutex<usize>>,
    env: Arc<Mutex<IndexMap<String, String>>>,
    exit_in: Mutex<Option<f64>>,
}

impl FakeState {
    fn run_command(&self, file: &str, args: &[String]) -> CommandResult {
        let mut command = vec![file.to_string()];
        command.extend(args.iter().cloned());
        self.commands.lock().push(command);
        if file == "tasklist.exe" {
            let lines: Vec<String> = self
                .processes
                .lock()
                .iter()
                .map(|p| format!("\"{p}\",\"1234\",\"Console\",\"1\",\"10,000 K\""))
                .collect();
            return ok(format!("{}\r\n", lines.join("\r\n")));
        }
        if file == "reg.exe" {
            if let Some(result) = self.reg(args) {
                return result;
            }
        }
        CommandResult {
            code: None,
            stdout: String::new(),
            stderr: format!("unknown command {file}"),
        }
    }

    /// The fake reg.exe; None for a verb it does not have.
    fn reg(&self, args: &[String]) -> Option<CommandResult> {
        // PORT-NOTE: a missing verb or key was `undefined` (and a throw at `key.toLowerCase()`); here it is empty
        // text, as a RunCommand never fails.
        let verb = args.first().map_or("", String::as_str);
        let key = args.get(1).map_or("", String::as_str);
        // A value (/v name), the key's default value (/ve), or the key itself (neither).
        let name: Option<&str> = if args.iter().any(|a| a == "/ve") {
            Some("(Default)")
        } else {
            arg_after(args, "/v")
        };
        let key_lower = key.to_lowercase();
        let sub_key = format!("{key_lower}\\");
        let own_value = format!("{key_lower}|");
        let under =
            |k: &str| k == key_lower || k.starts_with(&sub_key) || k.starts_with(&own_value);
        let mut keys = self.keys.lock();
        let mut registry = self.registry.lock();
        match verb {
            "query" => {
                let exists = keys.iter().any(|k| under(k))
                    || registry.keys().any(|k| under(&k.to_lowercase()));
                let Some(name) = name else {
                    if !exists {
                        return Some(not_found());
                    }
                    // Like reg.exe: the key's own values (an unset default is left out), not its subkeys'.
                    let own: String = registry
                        .iter()
                        .filter(|(k, _)| k.starts_with(&own_value))
                        .map(|(k, v)| {
                            let value_name = &k[own_value.len()..];
                            let shown = if value_name == "(default)" {
                                "(Default)"
                            } else {
                                value_name
                            };
                            format!("{}\r\n", value_line(shown, v))
                        })
                        .collect();
                    return Some(ok(format!("\r\n{key}\r\n{own}\r\n")));
                };
                let Some(value) = registry.get(&reg_key(key, name)) else {
                    // reg.exe answers an existing key's unset default with placeholder text, not an error.
                    if name == "(Default)" && exists {
                        return Some(ok(format!(
                            "\r\n{key}\r\n    (Default)    REG_SZ    (value not set)\r\n\r\n"
                        )));
                    }
                    return Some(not_found());
                };
                Some(ok(format!(
                    "\r\n{key}\r\n{}\r\n\r\n",
                    value_line(name, value)
                )))
            }
            "add" => {
                keys.insert(key_lower.clone());
                if let Some(name) = name {
                    let r#type = arg_after(args, "/t").unwrap_or("REG_SZ").to_string();
                    let raw = arg_after(args, "/d").unwrap_or("");
                    let data = if r#type == "REG_DWORD" {
                        RegData::Number(js_number_to_i64(raw))
                    } else {
                        RegData::Text(raw.to_string())
                    };
                    registry.insert(reg_key(key, name), RegValue { r#type, data });
                }
                Some(ok("The operation completed successfully.\r\n"))
            }
            "delete" => {
                if let Some(name) = name {
                    // shift_remove: the values left keep their order, as a Map's do.
                    if registry.shift_remove(&reg_key(key, name)).is_none() {
                        return Some(not_found());
                    }
                    return Some(ok("The operation completed successfully.\r\n"));
                }
                let had = keys.iter().any(|k| under(k))
                    || registry.keys().any(|k| under(&k.to_lowercase()));
                keys.retain(|k| !under(k));
                registry.retain(|k, _| !under(&k.to_lowercase()));
                Some(if had {
                    ok("The operation completed successfully.\r\n")
                } else {
                    not_found()
                })
            }
            _ => None,
        }
    }
}

struct FakeIo {
    state: Arc<FakeState>,
}

#[async_trait]
impl HomeButtonIo for FakeIo {
    fn run(&self) -> RunCommand {
        let state = self.state.clone();
        Arc::new(move |file, args, _options| {
            let result = state.run_command(file, args);
            Box::pin(async move { result })
        })
    }

    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.state.files.lock().get(&norm_path(path)).cloned())
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> anyhow::Result<()> {
        self.state
            .files
            .lock()
            .insert(norm_path(path), data.to_vec());
        Ok(())
    }

    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let mut files = self.state.files.lock();
        let Some(bytes) = files.shift_remove(&norm_path(from)) else {
            anyhow::bail!("ENOENT {}", from.to_string_lossy());
        };
        files.insert(norm_path(to), bytes);
        Ok(())
    }

    async fn copy_file(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let mut files = self.state.files.lock();
        let Some(bytes) = files.get(&norm_path(from)).cloned() else {
            anyhow::bail!("ENOENT {}", from.to_string_lossy());
        };
        files.insert(norm_path(to), bytes);
        Ok(())
    }

    async fn mkdir(&self, _path: &Path) -> anyhow::Result<()> {
        // Folders are implied by the paths in `files`.
        Ok(())
    }

    async fn exists(&self, path: &Path) -> bool {
        self.state.files.lock().contains_key(&norm_path(path))
    }

    fn spawn_detached(&self, file: &str, args: &[String]) {
        self.state.spawned.lock().push(Spawned {
            file: file.to_string(),
            args: args.to_vec(),
        });
        let mut processes = self.state.processes.lock();
        if args.iter().any(|a| a == "-shutdown") && processes.contains("steam.exe") {
            *self.state.exit_in.lock() = Some(*self.state.steam_exit_after.lock());
        }
        if args.iter().any(|a| a == "-silent") {
            processes.insert("steam.exe".to_string());
        }
    }

    async fn sleep(&self, _ms: u64) {
        *self.state.sleeps.lock() += 1;
        let exits = {
            let mut exit_in = self.state.exit_in.lock();
            match exit_in.as_mut() {
                Some(left) => {
                    *left -= 1.0;
                    if *left <= 0.0 {
                        *exit_in = None;
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        };
        if exits {
            // Called with nothing locked: it writes Steam's files.
            let callback = self.state.on_steam_exit.lock().clone();
            if let Some(callback) = callback {
                callback();
            }
            self.state.processes.lock().shift_remove("steam.exe");
        }
    }

    fn env(&self, name: &str) -> Option<String> {
        self.state.env.lock().get(name).cloned()
    }
}

pub fn create_fake_windows() -> FakeWindows {
    let mut env = IndexMap::new();
    env.insert(
        "LOCALAPPDATA".to_string(),
        "C:\\Users\\u\\AppData\\Local".to_string(),
    );
    let state = Arc::new(FakeState {
        files: Arc::new(Mutex::new(IndexMap::new())),
        registry: Arc::new(Mutex::new(IndexMap::new())),
        keys: Mutex::new(IndexSet::new()),
        processes: Arc::new(Mutex::new(IndexSet::new())),
        spawned: Arc::new(Mutex::new(Vec::new())),
        commands: Arc::new(Mutex::new(Vec::new())),
        steam_exit_after: Arc::new(Mutex::new(2.0)),
        on_steam_exit: Arc::new(Mutex::new(None)),
        sleeps: Arc::new(Mutex::new(0)),
        env: Arc::new(Mutex::new(env)),
        exit_in: Mutex::new(None),
    });
    FakeWindows {
        files: state.files.clone(),
        registry: state.registry.clone(),
        processes: state.processes.clone(),
        spawned: state.spawned.clone(),
        commands: state.commands.clone(),
        steam_exit_after: state.steam_exit_after.clone(),
        on_steam_exit: state.on_steam_exit.clone(),
        sleeps: state.sleeps.clone(),
        env: state.env.clone(),
        io: Arc::new(FakeIo { state }),
    }
}

/// A logger that writes nowhere.
// PORT-NOTE: `silentLog` was an object of four empty functions; the Rust code takes a Logger.
pub fn silent_log() -> Logger {
    Logger::silent()
}
