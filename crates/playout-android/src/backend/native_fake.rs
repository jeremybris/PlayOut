// An in-memory stand-in for the Android shell, used when there is no device (the desktop dev run and the tests):
// a small file system with a ROM folder, a few installed "apps" and emulators, and network requests through this
// machine's own HTTP client.
//
// PORT-NOTE: what the browser gave the TypeScript harness is an option here: `localStorage` is `store_file` (none:
// nothing survives a restart), `navigator.language` is `locale`, `navigator.onLine` is `online`. Three things are
// added for tests, none of which changes an answer: `emit` (the shell's events), `calls` (what the harness printed
// to the console: which apps and intents were started) and `answer_with` (a method answering something else, e.g.
// no storage access).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{TimeZone, Utc};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tracing::info;

use super::native::{
    NativeApp, NativeBridge, NativeDirEntry, NativeError, NativeFileType, NativeHttpRequest,
    NativeHttpResponse, NativeInfo, NativeListener, NativeListeners, NativeStat, NativeStatus,
    Unsubscribe,
};
use crate::js::{encode_uri_component, now_ms};
use crate::shell::http::fetch;
use playout_shared::types::{
    SystemStatusBattery, SystemStatusBluetooth, SystemStatusNetwork, SystemStatusNetworkKind,
    SystemStatusVolume,
};

#[derive(Debug, Clone)]
struct Node {
    type_: NativeFileType,
    // PORT-NOTE: kept as bytes; TypeScript kept files as base64 text, which only its `localStorage` copy needed.
    data: Vec<u8>,
    mtime_ms: i64,
}

pub const EXTERNAL: &str = "/storage/emulated/0";
pub const FILES: &str = "/data/user/0/com.playout.app/files";
const STORE_KEY: &str = "playout.android.fakefs";

fn fail(code: &str, message: impl AsRef<str>) -> NativeError {
    NativeError::new(code, format!("{code}: {}", message.as_ref()))
}

const APP_ROWS: [(&str, &str, bool); 9] = [
    ("com.supercell.brawlstars", "Brawl Stars", true),
    ("com.mojang.minecraftpe", "Minecraft", true),
    ("com.innersloth.spacemafia", "Among Us", true),
    ("com.chucklefish.stardewvalley", "Stardew Valley", true),
    ("com.retroarch.aarch64", "RetroArch", false),
    ("org.dolphinemu.dolphinemu", "Dolphin Emulator", false),
    ("com.github.stenzek.duckstation", "DuckStation", false),
    ("org.ppsspp.ppsspp", "PPSSPP", false),
    ("com.android.chrome", "Chrome", false),
];

fn utc_ms(year: i32, month: u32, day: u32) -> i64 {
    Utc.with_ymd_and_hms(year, month, day, 0, 0, 0)
        .single()
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn apps() -> Vec<NativeApp> {
    APP_ROWS
        .iter()
        .enumerate()
        .map(|(i, (package_name, label, is_game))| NativeApp {
            package_name: package_name.to_string(),
            label: label.to_string(),
            is_game: *is_game,
            system: *package_name == "com.android.chrome",
            version_name: "1.0".to_string(),
            first_install_time: utc_ms(2026, 1, 1 + i as u32),
            last_update_time: utc_ms(2026, 6, 1 + i as u32),
            activity: format!("{package_name}/.MainActivity"),
            banner: false,
        })
        .collect()
}

const ROMS: [(&str, &[&str]); 5] = [
    (
        "snes",
        &[
            "Super Mario World (USA).sfc",
            "The Legend of Zelda - A Link to the Past (USA).sfc",
        ],
    ),
    (
        "psx",
        &[
            "Final Fantasy VII (USA) (Disc 1).chd",
            "Crash Bandicoot (USA).chd",
        ],
    ),
    (
        "gba",
        &["Metroid Fusion (USA).gba", "Advance Wars (USA).gba"],
    ),
    ("n64", &["Super Mario 64 (USA).z64"]),
    ("psp", &["Lumines (USA).iso"]),
];

/// What the browser provided to the TypeScript harness.
#[derive(Debug, Clone)]
pub struct FakeNativeOptions {
    /// Where the app's private files are kept between runs (the harness's `localStorage` entry); none: in memory only.
    pub store_file: Option<PathBuf>,
    /// `navigator.language`.
    pub locale: String,
    /// `navigator.onLine`.
    pub online: bool,
}

impl Default for FakeNativeOptions {
    fn default() -> Self {
        Self {
            store_file: None,
            locale: "en-US".to_string(),
            online: true,
        }
    }
}

struct FakeState {
    nodes: IndexMap<String, Node>,
    volume: SystemStatusVolume,
    brightness: f64,
}

type Answer = Arc<dyn Fn(&[Value]) -> Result<Value, NativeError> + Send + Sync>;

pub struct FakeNative {
    state: Arc<Mutex<FakeState>>,
    listeners: NativeListeners,
    options: FakeNativeOptions,
    calls: Mutex<Vec<(String, Vec<Value>)>>,
    answers: Mutex<HashMap<String, Answer>>,
    save_generation: Arc<AtomicU64>,
    http: reqwest::Client,
}

fn norm(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            out.pop();
        } else {
            out.push(part);
        }
    }
    format!("/{}", out.join("/"))
}

fn parent_of(p: &str) -> String {
    norm(&format!("{p}/.."))
}

impl FakeState {
    fn mkdirp(&mut self, p: &str) {
        let path = norm(p);
        if path != "/" {
            self.mkdirp(&parent_of(&path));
        }
        if !self.nodes.contains_key(&path) {
            self.nodes.insert(
                path,
                Node {
                    type_: NativeFileType::Dir,
                    data: Vec::new(),
                    mtime_ms: now_ms(),
                },
            );
        }
    }

    fn put(&mut self, p: &str, data: Vec<u8>) {
        self.mkdirp(&parent_of(p));
        self.nodes.insert(
            norm(p),
            Node {
                type_: NativeFileType::File,
                data,
                mtime_ms: now_ms(),
            },
        );
    }

    fn get(&self, p: &str) -> Result<&Node, NativeError> {
        self.nodes
            .get(&norm(p))
            .ok_or_else(|| fail("ENOENT", format!("no such file or directory, '{p}'")))
    }

    /// The app's private files small enough to keep, as the harness saved them (path -> base64).
    fn saved(&self) -> IndexMap<String, String> {
        let mut out = IndexMap::new();
        for (p, n) in &self.nodes {
            if n.type_ != NativeFileType::File || !p.starts_with(FILES) {
                continue;
            }
            let data = STANDARD.encode(&n.data);
            if data.len() < 400_000 {
                out.insert(p.clone(), data);
            }
        }
        out
    }
}

fn arg_str(args: &[Value], index: usize) -> Result<String, NativeError> {
    match args.get(index) {
        Some(Value::String(s)) => Ok(s.clone()),
        // `String(p)` of a number or a boolean is its text.
        Some(Value::Number(n)) => Ok(n.to_string()),
        Some(Value::Bool(b)) => Ok(b.to_string()),
        // PORT-NOTE: a missing path became the folder "/undefined" in the harness; it is a plain error here.
        _ => Err(fail("EINVAL", format!("argument {index} is missing"))),
    }
}

fn arg_opt_i64(args: &[Value], index: usize) -> Option<i64> {
    args.get(index).and_then(|v| v.as_f64()).map(|v| v as i64)
}

fn arg_f64(args: &[Value], index: usize) -> f64 {
    args.get(index).and_then(Value::as_f64).unwrap_or(0.0)
}

fn decode_base64(data: &str) -> Result<Vec<u8>, NativeError> {
    STANDARD
        .decode(data.trim())
        .map_err(|_| fail("EFAIL", "the string to be decoded is not correctly encoded"))
}

impl FakeNative {
    fn info(&self) -> NativeInfo {
        NativeInfo {
            version: "0.0.0-browser".to_string(),
            sdk_int: 35,
            model: "Browser".to_string(),
            manufacturer: "PlayOut".to_string(),
            files_dir: FILES.to_string(),
            cache_dir: "/data/user/0/com.playout.app/cache".to_string(),
            external_dir: EXTERNAL.to_string(),
            tv: false,
            locale: self.options.locale.clone(),
        }
    }

    fn status(&self) -> NativeStatus {
        let state = self.state.lock();
        NativeStatus {
            battery: Some(SystemStatusBattery {
                present: true,
                percent: 76.0,
                charging: false,
            }),
            network: SystemStatusNetwork {
                connected: self.options.online,
                kind: SystemStatusNetworkKind::Wifi,
                ssid: Some("Browser".to_string()),
                signal: Some(80.0),
            },
            bluetooth: SystemStatusBluetooth {
                available: true,
                on: true,
            },
            volume: Some(state.volume.clone()),
            brightness: Some(state.brightness),
            memory_used_mb: Some(3200.0),
            memory_total_mb: Some(8000.0),
        }
    }

    /// Save the app's private files a little later (settings and the library survive a restart); the last change
    /// within 300 ms is the one written.
    fn persist(&self) {
        let Some(file) = self.options.store_file.clone() else {
            return;
        };
        let generation = self.save_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let state = Arc::clone(&self.state);
        let write = move || {
            let saved = state.lock().saved();
            // Over quota (here: the file cannot be written): the harness just forgets.
            if let Ok(text) = serde_json::to_string(&json!({ STORE_KEY: saved })) {
                let _ = std::fs::write(&file, text);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let latest = Arc::clone(&self.save_generation);
                handle.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    if latest.load(Ordering::SeqCst) == generation {
                        write();
                    }
                });
            }
            // No timer to wait on: written now.
            Err(_) => write(),
        }
    }

    async fn http(&self, req: NativeHttpRequest) -> Result<NativeHttpResponse, NativeError> {
        let fetched = fetch(&self.http, &req).await?;
        let body = STANDARD.encode(&fetched.body);
        let save_to = req.save_to.as_deref().filter(|p| !p.is_empty());
        if let Some(path) = save_to {
            self.state.lock().put(path, fetched.body);
        }
        Ok(NativeHttpResponse {
            status: fetched.status,
            status_text: fetched.status_text,
            url: fetched.url,
            headers: fetched.headers,
            body: if save_to.is_some() {
                String::new()
            } else {
                body
            },
        })
    }

    fn run(&self, method: &str, args: &[Value]) -> Result<Value, NativeError> {
        self.calls.lock().push((method.to_string(), args.to_vec()));
        let custom = self.answers.lock().get(method).cloned();
        if let Some(answer) = custom {
            return answer(args);
        }
        let to_value = |value: serde_json::Result<Value>| -> Result<Value, NativeError> {
            value.map_err(|err| fail("EFAIL", err.to_string()))
        };
        match method {
            "sys.info" => to_value(serde_json::to_value(self.info())),
            "sys.status" => to_value(serde_json::to_value(self.status())),
            "sys.setVolume" => {
                self.state.lock().volume.level = arg_f64(args, 0);
                Ok(Value::Null)
            }
            "sys.setMuted" => {
                self.state.lock().volume.muted =
                    args.first().and_then(Value::as_bool).unwrap_or(false);
                Ok(Value::Null)
            }
            "sys.setBrightness" => {
                self.state.lock().brightness = arg_f64(args, 0);
                Ok(Value::Null)
            }
            "sys.openSettings" => {
                info!(
                    "[fake] open settings {}",
                    arg_str(args, 0).unwrap_or_default()
                );
                Ok(Value::Null)
            }
            // The harness opened a browser tab; there is no page here to open one from.
            "sys.openUrl" => {
                info!("[fake] open {}", arg_str(args, 0).unwrap_or_default());
                Ok(Value::Null)
            }
            "sys.hasStorageAccess" => Ok(json!(true)),
            "sys.requestStorageAccess" => Ok(json!(true)),
            "sys.setFullscreen" => Ok(Value::Null),
            "sys.showKeyboard" => Ok(Value::Null),
            "sys.exit" => {
                info!("[fake] exit");
                Ok(Value::Null)
            }
            "sys.minimize" => {
                info!("[fake] minimize");
                Ok(Value::Null)
            }
            "sys.volumes" => Ok(json!([{
                "path": EXTERNAL,
                "label": "Internal storage",
                "totalBytes": 128_000_000_000i64,
                "freeBytes": 51_000_000_000i64,
                "removable": false
            }])),
            "sys.clipboard" => Ok(json!("")),
            "sys.log" => Ok(Value::Null),
            "apps.list" => to_value(serde_json::to_value(apps())),
            "apps.art" => Ok(json!({})),
            "dialog.pickApp" => Ok(json!("android-app://com.android.chrome")),
            "sys.openPath" => {
                info!("[fake] open {}", arg_str(args, 0).unwrap_or_default());
                Ok(Value::Null)
            }
            "apps.launch" => {
                info!("[fake] launch app {}", arg_str(args, 0).unwrap_or_default());
                Ok(Value::Null)
            }
            "apps.details" => {
                info!(
                    "[fake] app details {}",
                    arg_str(args, 0).unwrap_or_default()
                );
                Ok(Value::Null)
            }
            "apps.uninstall" => {
                info!("[fake] uninstall {}", arg_str(args, 0).unwrap_or_default());
                Ok(Value::Null)
            }
            "apps.size" => Ok(json!(0)),
            "intent.start" => {
                // (Named outside the macro: inside it `Value` is tracing's own trait.)
                let intent = args.first().cloned().unwrap_or(Value::Null);
                info!("[fake] start intent {intent}");
                Ok(Value::Null)
            }
            "intent.resolve" => {
                let installed = apps();
                let found = args
                    .first()
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .find(|c| {
                        let package = c.split('/').next().unwrap_or("");
                        installed.iter().any(|a| a.package_name == package)
                    });
                Ok(found.map(|c| json!(c)).unwrap_or(Value::Null))
            }
            "dialog.pickFolder" => Ok(json!(format!("{EXTERNAL}/ROMs"))),
            "dialog.pickFile" => Ok(Value::Null),
            "fs.stat" => {
                let p = arg_str(args, 0)?;
                let state = self.state.lock();
                let n = state.get(&p)?;
                to_value(serde_json::to_value(NativeStat {
                    type_: n.type_,
                    size: if n.type_ == NativeFileType::File {
                        n.data.len() as i64
                    } else {
                        0
                    },
                    mtime_ms: n.mtime_ms,
                }))
            }
            "fs.readdir" => {
                let p = arg_str(args, 0)?;
                let dir = norm(&p);
                let state = self.state.lock();
                if state.get(&dir)?.type_ != NativeFileType::Dir {
                    return Err(fail("ENOTDIR", format!("not a directory, '{p}'")));
                }
                let prefix = if dir == "/" {
                    "/".to_string()
                } else {
                    format!("{dir}/")
                };
                let mut out: Vec<NativeDirEntry> = Vec::new();
                for (path, n) in &state.nodes {
                    if *path == dir || !path.starts_with(&prefix) {
                        continue;
                    }
                    let rest = &path[prefix.len()..];
                    if !rest.is_empty() && !rest.contains('/') {
                        out.push(NativeDirEntry {
                            name: rest.to_string(),
                            type_: n.type_,
                        });
                    }
                }
                to_value(serde_json::to_value(out))
            }
            "fs.readFile" => {
                let p = arg_str(args, 0)?;
                let encoding = args.get(1).and_then(Value::as_str).unwrap_or("");
                let offset = arg_opt_i64(args, 2);
                let length = arg_opt_i64(args, 3);
                let state = self.state.lock();
                let n = state.get(&p)?;
                if n.type_ != NativeFileType::File {
                    return Err(fail(
                        "EISDIR",
                        format!("illegal operation on a directory, '{p}'"),
                    ));
                }
                if offset.is_some() || length.is_some() {
                    let size = n.data.len();
                    let from = (offset.unwrap_or(0).max(0) as usize).min(size);
                    let to = match length {
                        Some(length) => from.saturating_add(length.max(0) as usize).min(size),
                        None => size,
                    };
                    return Ok(json!(STANDARD.encode(&n.data[from..to])));
                }
                if encoding == "utf8" {
                    let text = String::from_utf8(n.data.clone())
                        .map_err(|_| fail("EFAIL", "URI malformed"))?;
                    Ok(json!(text))
                } else {
                    Ok(json!(STANDARD.encode(&n.data)))
                }
            }
            "fs.writeFile" => {
                let p = arg_str(args, 0)?;
                let data = arg_str(args, 1)?;
                let encoding = args.get(2).and_then(Value::as_str).unwrap_or("");
                let append = args.get(3).and_then(Value::as_bool).unwrap_or(false);
                let next = if encoding == "utf8" {
                    data.into_bytes()
                } else {
                    decode_base64(&data)?
                };
                {
                    let mut state = self.state.lock();
                    let old = if append {
                        state.nodes.get(&norm(&p)).map(|n| n.data.clone())
                    } else {
                        None
                    };
                    let bytes = match old {
                        Some(mut old) => {
                            old.extend_from_slice(&next);
                            old
                        }
                        None => next,
                    };
                    state.put(&p, bytes);
                }
                self.persist();
                Ok(Value::Null)
            }
            "fs.mkdir" => {
                let p = arg_str(args, 0)?;
                self.state.lock().mkdirp(&p);
                Ok(Value::Null)
            }
            "fs.rm" => {
                let path = norm(&arg_str(args, 0)?);
                let below = format!("{path}/");
                self.state
                    .lock()
                    .nodes
                    .retain(|key, _| !(*key == path || key.starts_with(&below)));
                self.persist();
                Ok(Value::Null)
            }
            "fs.rename" => {
                let a = norm(&arg_str(args, 0)?);
                let b = norm(&arg_str(args, 1)?);
                {
                    let mut state = self.state.lock();
                    state.get(&a)?;
                    state.mkdirp(&parent_of(&b));
                    let below = format!("{a}/");
                    let moving: Vec<String> = state
                        .nodes
                        .keys()
                        .filter(|key| **key == a || key.starts_with(&below))
                        .cloned()
                        .collect();
                    for key in moving {
                        if let Some(n) = state.nodes.shift_remove(&key) {
                            state.nodes.insert(format!("{b}{}", &key[a.len()..]), n);
                        }
                    }
                }
                self.persist();
                Ok(Value::Null)
            }
            "fs.copyFile" => {
                let from = arg_str(args, 0)?;
                let to = arg_str(args, 1)?;
                {
                    let mut state = self.state.lock();
                    let data = state.get(&from)?.data.clone();
                    state.put(&to, data);
                }
                self.persist();
                Ok(Value::Null)
            }
            "fs.utimes" => {
                let p = norm(&arg_str(args, 0)?);
                let mtime_ms = arg_opt_i64(args, 1).unwrap_or(0);
                let mut state = self.state.lock();
                match state.nodes.get_mut(&p) {
                    Some(n) => {
                        n.mtime_ms = mtime_ms;
                        Ok(Value::Null)
                    }
                    None => Err(fail("ENOENT", format!("no such file or directory, '{p}'"))),
                }
            }
            "fs.documentUri" => {
                let p = arg_str(args, 0)?;
                Ok(json!(format!(
                    "content://fake/document/{}",
                    encode_uri_component(&p)
                )))
            }
            "fs.providerUri" => {
                let p = arg_str(args, 0)?;
                Ok(json!(format!("content://com.playout.app.files/root{p}")))
            }
            _ => Err(fail(
                "ENOSYS",
                format!("the browser harness has no {method}"),
            )),
        }
    }

    // --- for tests (see the PORT-NOTE at the top) ----------------------------------------------------------------

    /// An event of the shell's own ('resume', 'pause', 'packages', 'status', 'storage', 'back', 'pads').
    pub fn emit(&self, event: &str, payload: Value) {
        self.listeners.emit(event, &payload);
    }

    /// Every call made so far: the method and its arguments, in order.
    pub fn calls(&self) -> Vec<(String, Vec<Value>)> {
        self.calls.lock().clone()
    }

    /// The arguments of every call of `method` so far.
    pub fn calls_of(&self, method: &str) -> Vec<Vec<Value>> {
        self.calls
            .lock()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, args)| args.clone())
            .collect()
    }

    /// Make `method` answer through `answer` from now on (a device in another state: no storage access, an app
    /// that is gone).
    pub fn answer_with(
        &self,
        method: &str,
        answer: impl Fn(&[Value]) -> Result<Value, NativeError> + Send + Sync + 'static,
    ) {
        self.answers
            .lock()
            .insert(method.to_string(), Arc::new(answer));
    }
}

#[async_trait]
impl NativeBridge for FakeNative {
    async fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
        if method == "http.fetch" && !self.answers.lock().contains_key(method) {
            self.calls.lock().push((method.to_string(), args.clone()));
            let req: NativeHttpRequest = args
                .into_iter()
                .next()
                .ok_or_else(|| fail("EINVAL", "argument 0 is missing"))
                .and_then(|v| {
                    serde_json::from_value(v).map_err(|err| fail("EINVAL", err.to_string()))
                })?;
            let res = self.http(req).await?;
            return serde_json::to_value(res).map_err(|err| fail("EFAIL", err.to_string()));
        }
        self.run(method, &args)
    }

    fn call_sync(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
        // PORT-NOTE: the harness's callSync('http.fetch') returned a Promise nothing could use; it is refused here.
        if method == "http.fetch" && !self.answers.lock().contains_key(method) {
            return Err(fail(
                "ENOSYS",
                "the browser harness has no synchronous http.fetch",
            ));
        }
        self.run(method, &args)
    }

    fn on(&self, event: &str, listener: NativeListener) -> Unsubscribe {
        self.listeners.on(event, listener)
    }

    fn real(&self) -> bool {
        false
    }
}

pub fn create_fake_native() -> Arc<FakeNative> {
    create_fake_native_with(FakeNativeOptions::default())
}

pub fn create_fake_native_with(options: FakeNativeOptions) -> Arc<FakeNative> {
    let mut state = FakeState {
        nodes: IndexMap::new(),
        volume: SystemStatusVolume {
            level: 60.0,
            muted: false,
        },
        brightness: 80.0,
    };
    // Seed, then lay the saved app data over it (settings and the library survive a restart).
    state.mkdirp(FILES);
    state.mkdirp(&format!("{EXTERNAL}/Documents"));
    for (system, files) in ROMS {
        for f in files {
            state.put(&format!("{EXTERNAL}/ROMs/{system}/{f}"), b"rom".to_vec());
        }
    }
    if let Some(file) = &options.store_file {
        // A broken save starts empty.
        let saved = std::fs::read_to_string(file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|all| all.get(STORE_KEY).cloned())
            .and_then(|saved| serde_json::from_value::<IndexMap<String, String>>(saved).ok())
            .unwrap_or_default();
        for (p, data) in saved {
            if let Ok(bytes) = STANDARD.decode(data) {
                state.put(&p, bytes);
            }
        }
    }
    Arc::new(FakeNative {
        state: Arc::new(Mutex::new(state)),
        listeners: NativeListeners::default(),
        options,
        calls: Mutex::new(Vec::new()),
        answers: Mutex::new(HashMap::new()),
        save_generation: Arc::new(AtomicU64::new(0)),
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native::{call_as, call_sync_as};

    #[test]
    fn the_seed_has_a_rom_folder_and_the_app_s_folders() {
        let native = create_fake_native();
        let systems: Vec<NativeDirEntry> = call_sync_as(
            &*native,
            "fs.readdir",
            vec![json!("/storage/emulated/0/ROMs")],
        )
        .unwrap();
        assert_eq!(
            systems.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["snes", "psx", "gba", "n64", "psp"]
        );
        assert!(systems.iter().all(|e| e.type_ == NativeFileType::Dir));
        let stat: NativeStat = call_sync_as(
            &*native,
            "fs.stat",
            vec![json!(
                "/storage/emulated/0/ROMs/snes/Super Mario World (USA).sfc"
            )],
        )
        .unwrap();
        assert_eq!((stat.type_, stat.size), (NativeFileType::File, 3));
        assert!(native.call_sync("fs.stat", vec![json!(FILES)]).is_ok());
        assert!(native
            .call_sync("fs.stat", vec![json!("/storage/emulated/0/Documents")])
            .is_ok());
        assert!(!native.real());
    }

    #[test]
    fn missing_files_and_unknown_methods_carry_node_s_codes() {
        let native = create_fake_native();
        let err = native
            .call_sync("fs.stat", vec![json!("/nope")])
            .unwrap_err();
        assert_eq!(err.code, "ENOENT");
        assert_eq!(err.message, "ENOENT: no such file or directory, '/nope'");
        let err = native
            .call_sync(
                "fs.readdir",
                vec![json!(
                    "/storage/emulated/0/ROMs/n64/Super Mario 64 (USA).z64"
                )],
            )
            .unwrap_err();
        assert_eq!(err.code, "ENOTDIR");
        let err = native
            .call_sync(
                "fs.readFile",
                vec![json!("/storage/emulated/0/ROMs"), json!("utf8")],
            )
            .unwrap_err();
        assert_eq!(err.code, "EISDIR");
        let err = native.call_sync("camera.shoot", vec![]).unwrap_err();
        assert_eq!(err.code, "ENOSYS");
        assert_eq!(
            err.message,
            "ENOSYS: the browser harness has no camera.shoot"
        );
    }

    #[test]
    fn files_are_written_read_appended_renamed_copied_and_removed() {
        let native = create_fake_native();
        let dir = format!("{FILES}/userdata");
        native
            .call_sync(
                "fs.writeFile",
                vec![json!(format!("{dir}/a.txt")), json!("héllo"), json!("utf8")],
            )
            .unwrap();
        native
            .call_sync(
                "fs.writeFile",
                vec![
                    json!(format!("{dir}/a.txt")),
                    json!(" wörld"),
                    json!("utf8"),
                    json!(true),
                ],
            )
            .unwrap();
        let text: String = call_sync_as(
            &*native,
            "fs.readFile",
            vec![json!(format!("{dir}/a.txt")), json!("utf8")],
        )
        .unwrap();
        assert_eq!(text, "héllo wörld");
        // base64 in, a positioned read out.
        native
            .call_sync(
                "fs.writeFile",
                vec![
                    json!(format!("{dir}/b.bin")),
                    json!(STANDARD.encode([1u8, 2, 3, 4, 5])),
                    json!("base64"),
                ],
            )
            .unwrap();
        let part: String = call_sync_as(
            &*native,
            "fs.readFile",
            vec![
                json!(format!("{dir}/b.bin")),
                json!("base64"),
                json!(1),
                json!(3),
            ],
        )
        .unwrap();
        assert_eq!(STANDARD.decode(part).unwrap(), [2, 3, 4]);
        native
            .call_sync(
                "fs.rename",
                vec![json!(dir.clone()), json!(format!("{FILES}/moved"))],
            )
            .unwrap();
        assert!(native
            .call_sync("fs.stat", vec![json!(format!("{dir}/a.txt"))])
            .is_err());
        native
            .call_sync(
                "fs.copyFile",
                vec![
                    json!(format!("{FILES}/moved/a.txt")),
                    json!(format!("{FILES}/copy/a.txt")),
                ],
            )
            .unwrap();
        native
            .call_sync(
                "fs.utimes",
                vec![json!(format!("{FILES}/copy/a.txt")), json!(1234)],
            )
            .unwrap();
        let stat: NativeStat = call_sync_as(
            &*native,
            "fs.stat",
            vec![json!(format!("{FILES}/copy/a.txt"))],
        )
        .unwrap();
        assert_eq!(
            (stat.size, stat.mtime_ms),
            ("héllo wörld".len() as i64, 1234)
        );
        native
            .call_sync("fs.rm", vec![json!(format!("{FILES}/moved"))])
            .unwrap();
        assert!(native
            .call_sync("fs.stat", vec![json!(format!("{FILES}/moved/b.bin"))])
            .is_err());
        let left: Vec<NativeDirEntry> =
            call_sync_as(&*native, "fs.readdir", vec![json!(FILES)]).unwrap();
        assert_eq!(
            left.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["copy"]
        );
    }

    #[tokio::test]
    async fn apps_intents_and_the_system_answer_like_a_device() {
        let native = create_fake_native();
        let apps: Vec<NativeApp> = call_as(&*native, "apps.list", vec![]).await.unwrap();
        assert_eq!(apps.len(), 9);
        assert_eq!(apps[0].package_name, "com.supercell.brawlstars");
        assert!(apps[0].is_game && !apps[0].system);
        assert_eq!(apps[0].first_install_time, 1_767_225_600_000);
        assert_eq!(apps[8].activity, "com.android.chrome/.MainActivity");
        assert!(apps[8].system);
        let found = native
            .call(
                "intent.resolve",
                vec![json!([
                    "com.missing/.Main",
                    "org.ppsspp.ppsspp/.PpssppActivity"
                ])],
            )
            .await
            .unwrap();
        assert_eq!(found, json!("org.ppsspp.ppsspp/.PpssppActivity"));
        assert_eq!(
            native
                .call("intent.resolve", vec![json!(["com.missing/.Main"])])
                .await
                .unwrap(),
            Value::Null
        );

        native.call("sys.setVolume", vec![json!(35)]).await.unwrap();
        native
            .call("sys.setMuted", vec![json!(true)])
            .await
            .unwrap();
        native
            .call("sys.setBrightness", vec![json!(10)])
            .await
            .unwrap();
        let status: NativeStatus = call_as(&*native, "sys.status", vec![]).await.unwrap();
        assert_eq!(
            status.volume,
            Some(SystemStatusVolume {
                level: 35.0,
                muted: true
            })
        );
        assert_eq!(status.brightness, Some(10.0));
        let info: NativeInfo = call_sync_as(&*native, "sys.info", vec![]).unwrap();
        assert_eq!(info.external_dir, EXTERNAL);
        assert_eq!(info.locale, "en-US");
        assert_eq!(
            native
                .call_sync(
                    "fs.documentUri",
                    vec![json!("/storage/emulated/0/ROMs/a b.sfc")]
                )
                .unwrap(),
            json!("content://fake/document/%2Fstorage%2Femulated%2F0%2FROMs%2Fa%20b.sfc")
        );
        native
            .call("apps.launch", vec![json!("com.mojang.minecraftpe")])
            .await
            .unwrap();
        assert_eq!(
            native.calls_of("apps.launch"),
            vec![vec![json!("com.mojang.minecraftpe")]]
        );
        native.answer_with("sys.hasStorageAccess", |_| Ok(json!(false)));
        assert_eq!(
            native.call("sys.hasStorageAccess", vec![]).await.unwrap(),
            json!(false)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_app_s_files_survive_a_restart_when_there_is_a_store_file() {
        let dir = tempfile::tempdir().unwrap();
        let store_file = dir.path().join("fakefs.json");
        let options = FakeNativeOptions {
            store_file: Some(store_file.clone()),
            ..Default::default()
        };
        let first = create_fake_native_with(options.clone());
        first
            .call(
                "fs.writeFile",
                vec![
                    json!(format!("{FILES}/userdata/settings.json")),
                    json!("{}"),
                    json!("utf8"),
                ],
            )
            .await
            .unwrap();
        // Shared storage is not the app's own: never saved.
        first
            .call(
                "fs.writeFile",
                vec![
                    json!(format!("{EXTERNAL}/ROMs/new.sfc")),
                    json!("x"),
                    json!("utf8"),
                ],
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        let second = create_fake_native_with(options);
        let text: String = call_as(
            &*second,
            "fs.readFile",
            vec![
                json!(format!("{FILES}/userdata/settings.json")),
                json!("utf8"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(text, "{}");
        assert!(second
            .call("fs.stat", vec![json!(format!("{EXTERNAL}/ROMs/new.sfc"))])
            .await
            .is_err());
    }
}
