//! The pipe protocol (PROTOCOL.md). Port of C++ `hook/protocol.h`. `src/main/overlay/ingame/protocol.ts` (ported to
//! `playout_core::overlay::ingame::protocol`) holds the same constants.

pub const PROTOCOL_VERSION: u32 = 1;
pub const HEADER_BYTES: u32 = 8;
pub const MAX_PAYLOAD_BYTES: u32 = 67108864; // 64 MiB
pub const FRAME_HEADER_BYTES: u32 = 24;
pub const CONFIG_MAGIC: u32 = 0x43494F50; // 'POIC'
pub const CONFIG_VERSION: u32 = 1;
/// The config mapping is named `Local\PlayOutIngame-<game pid>`.
pub const CONFIG_MAPPING_PREFIX: &str = "Local\\PlayOutIngame-";

// DLL -> PlayOut
pub const MSG_HELLO: u32 = 1;
pub const MSG_RESIZE: u32 = 2;
pub const MSG_PRESENTING: u32 = 3;
pub const MSG_FAULT: u32 = 4;
pub const MSG_LOG: u32 = 5;
pub const MSG_PONG: u32 = 6;
pub const MSG_UNSUPPORTED: u32 = 7;
pub const MSG_HIDDEN: u32 = 8;

// PlayOut -> DLL
pub const MSG_SHOW: u32 = 101;
pub const MSG_HIDE: u32 = 102;
pub const MSG_FRAME: u32 = 103;
pub const MSG_PING: u32 = 104;
pub const MSG_INPUT_RELEASE: u32 = 105;
pub const MSG_DETACH: u32 = 106;

/// `#pragma pack(push, 4)` message header: `{ type, length }`, little-endian.
#[repr(C, packed(4))]
#[derive(Clone, Copy, Debug, Default)]
pub struct MessageHeader {
    pub r#type: u32,
    pub length: u32,
}

/// The `FRAME` payload header (little-endian).
#[repr(C, packed(4))]
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameHeader {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub full_width: u32,
    pub full_height: u32,
}

/// The config mapping `Local\PlayOutIngame-<pid>` (`inject` writes it, the DLL reads it). `pack(4)`.
///
/// `consumed` is a `volatile long` written with `InterlockedExchange`; `pipe` and `token` are fixed `wchar_t`/`char`
/// arrays so the struct is byte-for-byte the C++ layout.
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
pub struct ConfigMapping {
    pub magic: u32,
    pub version: u32,
    pub playout_pid: u32,
    pub consumed: i32,
    pub pipe: [u16; 256],
    pub token: [u8; 68],
}

const _: () = assert!(std::mem::size_of::<MessageHeader>() == HEADER_BYTES as usize, "header size");
const _: () = assert!(
    std::mem::size_of::<FrameHeader>() == FRAME_HEADER_BYTES as usize,
    "frame header size"
);
