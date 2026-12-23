//! The in-game overlay's pipe protocol (ingame-helper/PROTOCOL.md): message types, framing, and the codecs PlayOut's
//! main process uses on its side of the pipe. ingame-helper/hook/protocol.h holds the same constants for the DLL;
//! protocol_tests.rs keeps both in sync.

use serde_json::{Map, Value};

pub const PROTOCOL_VERSION: i64 = 1;
/// Every message starts with an 8-byte header: u32 type, u32 payload length (little-endian).
pub const HEADER_BYTES: usize = 8;
/// A payload longer than this is a protocol error.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// FRAME's fixed fields before the pixels: x, y, w, h, fullWidth, fullHeight (u32 each).
pub const FRAME_HEADER_BYTES: usize = 24;
/// The config mapping's magic, 'POIC'.
pub const CONFIG_MAGIC: u32 = 0x4349_4f50;
/// Prefix of the config mapping's name; the game's pid follows.
pub const CONFIG_MAPPING_PREFIX: &str = "Local\\PlayOutIngame-";
/// Prefix of the pipe's name; 32 random hex characters follow.
pub const PIPE_PREFIX: &str = "\\\\.\\pipe\\PlayOut-ingame-";

/// DLL -> PlayOut.
pub struct FromDll;

impl FromDll {
    pub const HELLO: u32 = 1;
    pub const RESIZE: u32 = 2;
    pub const PRESENTING: u32 = 3;
    pub const FAULT: u32 = 4;
    pub const LOG: u32 = 5;
    pub const PONG: u32 = 6;
    pub const UNSUPPORTED: u32 = 7;
    pub const HIDDEN: u32 = 8;

    /// Every message type with its name (`Object.entries(FromDll)`).
    pub const ALL: &'static [(&'static str, u32)] = &[
        ("HELLO", Self::HELLO),
        ("RESIZE", Self::RESIZE),
        ("PRESENTING", Self::PRESENTING),
        ("FAULT", Self::FAULT),
        ("LOG", Self::LOG),
        ("PONG", Self::PONG),
        ("UNSUPPORTED", Self::UNSUPPORTED),
        ("HIDDEN", Self::HIDDEN),
    ];
}

/// PlayOut -> DLL.
pub struct ToDll;

impl ToDll {
    pub const SHOW: u32 = 101;
    pub const HIDE: u32 = 102;
    pub const FRAME: u32 = 103;
    pub const PING: u32 = 104;
    pub const INPUT_RELEASE: u32 = 105;
    pub const DETACH: u32 = 106;

    /// Every message type with its name (`Object.entries(ToDll)`).
    pub const ALL: &'static [(&'static str, u32)] = &[
        ("SHOW", Self::SHOW),
        ("HIDE", Self::HIDE),
        ("FRAME", Self::FRAME),
        ("PING", Self::PING),
        ("INPUT_RELEASE", Self::INPUT_RELEASE),
        ("DETACH", Self::DETACH),
    ];
}

pub type FromDllType = u32;
pub type ToDllType = u32;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloPayload {
    pub proto: i64,
    pub dll: String,
    pub pid: i64,
    pub token: String,
    pub api: String,
    pub width: i64,
    pub height: i64,
    /// DXGI_FORMAT of the back buffer (0: none presented yet).
    pub format: i64,
    pub exclusive: bool,
    pub hwnd: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResizePayload {
    pub width: i64,
    pub height: i64,
    pub format: i64,
    pub exclusive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresentingPayload {
    pub held: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultPayload {
    pub r#where: String,
    pub code: i64,
}

/// `LogPayload.level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum LogLevel {
    #[serde(rename = "debug")]
    Debug,
    #[serde(rename = "info")]
    Info,
    #[serde(rename = "warn")]
    Warn,
    #[serde(rename = "error")]
    Error,
}

impl LogLevel {
    pub const fn as_str(&self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }
}

impl std::str::FromStr for LogLevel {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "debug" => Ok(LogLevel::Debug),
            "info" => Ok(LogLevel::Info),
            "warn" => Ok(LogLevel::Warn),
            "error" => Ok(LogLevel::Error),
            _ => Err(anyhow::anyhow!("unknown log level '{s}'")),
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogPayload {
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum UnsupportedReason {
    #[serde(rename = "format")]
    Format,
    #[serde(rename = "not-exclusive")]
    NotExclusive,
    #[serde(rename = "no-swapchain")]
    NoSwapchain,
    #[serde(rename = "device")]
    Device,
}

impl UnsupportedReason {
    pub const fn as_str(&self) -> &'static str {
        match self {
            UnsupportedReason::Format => "format",
            UnsupportedReason::NotExclusive => "not-exclusive",
            UnsupportedReason::NoSwapchain => "no-swapchain",
            UnsupportedReason::Device => "device",
        }
    }
}

impl std::str::FromStr for UnsupportedReason {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "format" => Ok(UnsupportedReason::Format),
            "not-exclusive" => Ok(UnsupportedReason::NotExclusive),
            "no-swapchain" => Ok(UnsupportedReason::NoSwapchain),
            "device" => Ok(UnsupportedReason::Device),
            _ => Err(anyhow::anyhow!("unknown reason '{s}'")),
        }
    }
}

impl std::fmt::Display for UnsupportedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnsupportedPayload {
    /// An [`UnsupportedReason`], or whatever else a newer DLL says.
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShowPayload {
    pub hold: bool,
}

/// A message read from the DLL, its JSON payload parsed (`None` when it was not a JSON object).
#[derive(Debug, Clone, PartialEq)]
pub struct DllMessage {
    pub r#type: u32,
    pub json: Option<Map<String, Value>>,
}

/// A message as the pipe carries it: its type and its payload's bytes (what `MessageReader.push` gives).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMessage {
    pub r#type: u32,
    pub payload: Vec<u8>,
}

/// One message: the header and the payload.
pub fn encode_message(r#type: u32, payload: Option<&[u8]>) -> anyhow::Result<Vec<u8>> {
    let payload = payload.unwrap_or(&[]);
    if payload.len() > MAX_PAYLOAD_BYTES {
        anyhow::bail!("payload too large ({} bytes)", payload.len());
    }
    let mut message = Vec::with_capacity(HEADER_BYTES + payload.len());
    message.extend_from_slice(&r#type.to_le_bytes());
    message.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    message.extend_from_slice(payload);
    Ok(message)
}

/// A control message with a JSON payload ({} encodes as an empty payload).
pub fn encode_json(r#type: u32, value: Option<&Value>) -> anyhow::Result<Vec<u8>> {
    // `Object.keys(value).length`: an object or an array with something in it.
    let filled = match value {
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        _ => false,
    };
    let text = match value {
        Some(value) if filled => value.to_string(),
        _ => String::new(),
    };
    encode_message(r#type, Some(text.as_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FrameRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// A FRAME carrying the rectangle `rect` of a `full_width` x `full_height` BGRA image `bitmap` (rows of
/// full_width * 4 bytes, as `Bitmap::to_bitmap` gives). Only the rectangle's rows are copied, tightly packed. The
/// rectangle is clamped to the image; an empty one gives `None`.
pub fn encode_frame(
    bitmap: &[u8],
    full_width: u32,
    full_height: u32,
    rect: &FrameRect,
) -> anyhow::Result<Option<Vec<u8>>> {
    let x = rect.x.floor().max(0.0);
    let y = rect.y.floor().max(0.0);
    let right = (rect.x + rect.w).ceil().min(f64::from(full_width));
    let bottom = (rect.y + rect.h).ceil().min(f64::from(full_height));
    let w = right - x;
    let h = bottom - y;
    // PORT-NOTE: a rectangle with a NaN in it gives `None` too (JS let it through to a frame of no rows).
    if w.is_nan() || h.is_nan() || w <= 0.0 || h <= 0.0 {
        return Ok(None);
    }
    let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
    let (full_w, full_h) = (full_width as usize, full_height as usize);
    if bitmap.len() < full_w * full_h * 4 {
        anyhow::bail!("bitmap smaller than its size");
    }
    let row_bytes = w * 4;
    let payload_len = FRAME_HEADER_BYTES + row_bytes * h;
    if payload_len > MAX_PAYLOAD_BYTES {
        anyhow::bail!("payload too large ({payload_len} bytes)");
    }
    // Written straight into the message (header, FRAME's fields, the rows): one allocation and one copy a frame.
    let mut message = Vec::with_capacity(HEADER_BYTES + payload_len);
    message.extend_from_slice(&ToDll::FRAME.to_le_bytes());
    message.extend_from_slice(&(payload_len as u32).to_le_bytes());
    for field in [x, y, w, h, full_w, full_h] {
        message.extend_from_slice(&(field as u32).to_le_bytes());
    }
    for row in 0..h {
        let from = ((y + row) * full_w + x) * 4;
        message.extend_from_slice(&bitmap[from..from + row_bytes]);
    }
    Ok(Some(message))
}

/// Reads messages from a byte stream (the pipe) as they complete. Fails on a protocol error (a payload over the
/// limit); the caller then drops the connection.
#[derive(Debug, Default)]
pub struct MessageReader {
    buffer: Vec<u8>,
}

impl MessageReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns the messages they completed, in order.
    pub fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<RawMessage>> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut at = 0usize;
        loop {
            let rest = &self.buffer[at..];
            if rest.len() < HEADER_BYTES {
                break;
            }
            let r#type = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
            let length = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
            if length > MAX_PAYLOAD_BYTES {
                // The messages before it are lost with the connection, as in TS (the throw left `out` behind).
                self.buffer.drain(..at);
                anyhow::bail!("payload too large ({length} bytes)");
            }
            if rest.len() < HEADER_BYTES + length {
                break;
            }
            out.push(RawMessage {
                r#type,
                payload: rest[HEADER_BYTES..HEADER_BYTES + length].to_vec(),
            });
            at += HEADER_BYTES + length;
        }
        self.buffer.drain(..at);
        Ok(out)
    }
}

/// A message's JSON object payload, or `None` (empty payload = {}).
pub fn parse_json_payload(payload: &[u8]) -> Option<Map<String, Value>> {
    if payload.is_empty() {
        return Some(Map::new());
    }
    // `payload.toString('utf8')` replaced bad sequences instead of failing.
    let text = String::from_utf8_lossy(payload);
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// A HELLO payload when it has every field with the right type, else `None`.
///
/// PORT-NOTE: TS handed the JSON object on as it was. Here the numbers become integers (a size or a format with a
/// fraction is cut to its whole part); a `proto` or `pid` that is not a whole number (TS's pipe server then dropped
/// the client for "protocol 1.5" / "pid 1.5, not N") is refused here already, so the client is dropped all the same.
pub fn parse_hello(json: Option<&Map<String, Value>>) -> Option<HelloPayload> {
    let json = json?;
    let number = |k: &str| json.get(k)?.as_f64().filter(|n| n.is_finite());
    let whole = |k: &str| number(k).filter(|n| n.fract() == 0.0);
    let s = |k: &str| json.get(k).and_then(Value::as_str).map(str::to_string);
    let proto = whole("proto")? as i64;
    let dll = s("dll")?;
    let pid = whole("pid")?;
    let token = s("token")?;
    let api = s("api")?;
    let width = number("width")? as i64;
    let height = number("height")? as i64;
    let format = number("format")? as i64;
    let exclusive = json.get("exclusive")?.as_bool()?;
    let hwnd = s("hwnd")?;
    Some(HelloPayload {
        proto,
        dll,
        pid: pid as i64,
        token,
        api,
        width,
        height,
        format,
        exclusive,
        hwnd,
    })
}

/// DXGI formats the DLL draws on (8-bit RGBA / BGRA, UNORM or SRGB).
pub const DRAWABLE_FORMATS: &[i64] = &[
    28, // R8G8B8A8_UNORM
    29, // R8G8B8A8_UNORM_SRGB
    87, // B8G8R8A8_UNORM
    91, // B8G8R8A8_UNORM_SRGB
];
