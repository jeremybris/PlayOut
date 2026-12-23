use std::path::PathBuf;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};

use super::protocol::{
    encode_frame, encode_json, encode_message, parse_hello, parse_json_payload, FrameRect, FromDll,
    HelloPayload, MessageReader, ToDll, CONFIG_MAGIC, CONFIG_MAPPING_PREFIX, DRAWABLE_FORMATS,
    FRAME_HEADER_BYTES, HEADER_BYTES, MAX_PAYLOAD_BYTES, PROTOCOL_VERSION,
};

fn hello() -> Value {
    json!({
        "proto": 1,
        "dll": "0.1.0",
        "pid": 1234,
        "token": "a".repeat(64),
        "api": "d3d11",
        "width": 1920,
        "height": 1080,
        "format": 87,
        "exclusive": true,
        "hwnd": "5243086"
    })
}

fn hello_payload() -> HelloPayload {
    HelloPayload {
        proto: 1,
        dll: "0.1.0".to_string(),
        pid: 1234,
        token: "a".repeat(64),
        api: "d3d11".to_string(),
        width: 1920,
        height: 1080,
        format: 87,
        exclusive: true,
        hwnd: "5243086".to_string(),
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

// --- encodeMessage / encodeJson ------------------------------------------------------------------------------------

#[test]
fn writes_the_8_byte_little_endian_header_and_the_payload() {
    let m = encode_message(ToDll::PING, Some(b"ab")).unwrap();
    assert_eq!(m.len(), HEADER_BYTES + 2);
    assert_eq!(u32_at(&m, 0), 104);
    assert_eq!(u32_at(&m, 4), 2);
    assert_eq!(&m[8..], b"ab");
}

#[test]
fn encodes_an_empty_object_as_an_empty_payload_and_other_objects_as_json() {
    assert_eq!(encode_json(ToDll::HIDE, None).unwrap().len(), HEADER_BYTES);
    assert_eq!(
        encode_json(ToDll::HIDE, Some(&json!({}))).unwrap().len(),
        HEADER_BYTES
    );
    let show = encode_json(ToDll::SHOW, Some(&json!({ "hold": true }))).unwrap();
    assert_eq!(u32_at(&show, 4) as usize, show.len() - HEADER_BYTES);
    let parsed: Value = serde_json::from_slice(&show[HEADER_BYTES..]).unwrap();
    assert_eq!(parsed, json!({ "hold": true }));
}

#[test]
fn refuses_a_payload_over_the_limit() {
    let err = encode_message(1, Some(&vec![0u8; MAX_PAYLOAD_BYTES + 1])).unwrap_err();
    assert!(err.to_string().contains("too large"));
}

// --- MessageReader -------------------------------------------------------------------------------------------------

#[test]
fn round_trips_messages_fed_one_byte_at_a_time_and_all_at_once() {
    let a = encode_json(FromDll::HELLO, Some(&hello())).unwrap();
    let b = encode_json(FromDll::PONG, None).unwrap();
    let c = encode_json(
        FromDll::LOG,
        Some(&json!({ "level": "info", "message": "héllo" })),
    )
    .unwrap();
    let all = [a, b, c].concat();

    let whole = MessageReader::new().push(&all).unwrap();
    assert_eq!(
        whole.iter().map(|m| m.r#type).collect::<Vec<_>>(),
        vec![1, 6, 5]
    );
    assert_eq!(
        parse_hello(parse_json_payload(&whole[0].payload).as_ref()),
        Some(hello_payload())
    );
    assert_eq!(parse_json_payload(&whole[1].payload), Some(Map::new()));
    assert_eq!(
        parse_json_payload(&whole[2].payload),
        Some(object(json!({ "level": "info", "message": "héllo" })))
    );

    let mut reader = MessageReader::new();
    let mut got: Vec<u32> = Vec::new();
    for i in 0..all.len() {
        for m in reader.push(&all[i..i + 1]).unwrap() {
            got.push(m.r#type);
        }
    }
    assert_eq!(got, vec![1, 6, 5]);
}

#[test]
fn keeps_a_split_header_and_payload_until_they_complete() {
    let msg = encode_json(
        FromDll::RESIZE,
        Some(&json!({ "width": 1, "height": 2, "format": 87, "exclusive": true })),
    )
    .unwrap();
    let mut reader = MessageReader::new();
    assert!(reader.push(&msg[0..5]).unwrap().is_empty());
    assert!(reader.push(&msg[5..12]).unwrap().is_empty());
    let out = reader.push(&msg[12..]).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(
        parse_json_payload(&out[0].payload),
        Some(object(
            json!({ "width": 1, "height": 2, "format": 87, "exclusive": true })
        ))
    );
}

#[test]
fn throws_on_a_length_over_the_limit() {
    let mut header = vec![0u8; 8];
    header[0..4].copy_from_slice(&1u32.to_le_bytes());
    header[4..8].copy_from_slice(&((MAX_PAYLOAD_BYTES + 1) as u32).to_le_bytes());
    let err = MessageReader::new().push(&header).unwrap_err();
    assert!(err.to_string().contains("too large"));
}

// --- parseJsonPayload / parseHello ---------------------------------------------------------------------------------

#[test]
fn gives_null_for_non_objects_and_bad_json() {
    assert_eq!(parse_json_payload(b"[1]"), None);
    assert_eq!(parse_json_payload(b"nope"), None);
    assert_eq!(parse_json_payload(b"3"), None);
}

#[test]
fn needs_every_hello_field_with_its_type() {
    let full = object(hello());
    assert_eq!(parse_hello(Some(&full)), Some(hello_payload()));
    assert_eq!(parse_hello(None), None);
    for key in full.keys() {
        let mut broken = full.clone();
        broken.remove(key);
        assert_eq!(parse_hello(Some(&broken)), None, "without {key}");
    }
    let mut wrong = full.clone();
    wrong.insert("exclusive".to_string(), json!("yes"));
    assert_eq!(parse_hello(Some(&wrong)), None);
    let mut wrong = full.clone();
    wrong.insert("pid".to_string(), json!("1234"));
    assert_eq!(parse_hello(Some(&wrong)), None);
}

// --- encodeFrame ---------------------------------------------------------------------------------------------------

const W: u32 = 4;
const H: u32 = 3;

/// A 4 x 3 image whose pixel (x, y) is [x, y, 0xAA, 0xFF].
fn bitmap() -> Vec<u8> {
    let mut bitmap = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let at = ((y * W + x) * 4) as usize;
            bitmap[at..at + 4].copy_from_slice(&[x as u8, y as u8, 0xaa, 0xff]);
        }
    }
    bitmap
}

fn fields(m: &[u8]) -> Vec<u32> {
    [0, 4, 8, 12, 16, 20]
        .iter()
        .map(|o| u32_at(m, HEADER_BYTES + o))
        .collect()
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> FrameRect {
    FrameRect { x, y, w, h }
}

#[test]
fn packs_the_rectangle_rows_tightly() {
    let m = encode_frame(&bitmap(), W, H, &rect(1.0, 1.0, 2.0, 2.0))
        .unwrap()
        .unwrap();
    assert_eq!(u32_at(&m, 0), ToDll::FRAME);
    assert_eq!(u32_at(&m, 4) as usize, FRAME_HEADER_BYTES + 2 * 2 * 4);
    assert_eq!(fields(&m), vec![1, 1, 2, 2, W, H]);
    let px = &m[HEADER_BYTES + FRAME_HEADER_BYTES..];
    assert_eq!(&px[0..4], &[1, 1, 0xaa, 0xff]);
    assert_eq!(&px[4..8], &[2, 1, 0xaa, 0xff]);
    assert_eq!(&px[8..12], &[1, 2, 0xaa, 0xff]);
}

#[test]
fn clamps_the_rectangle_to_the_image_and_rounds_it_outward() {
    let m = encode_frame(&bitmap(), W, H, &rect(-5.0, -1.0, 100.0, 100.0))
        .unwrap()
        .unwrap();
    assert_eq!(fields(&m), vec![0, 0, W, H, W, H]);
    let m = encode_frame(&bitmap(), W, H, &rect(0.5, 0.5, 1.0, 1.0))
        .unwrap()
        .unwrap();
    assert_eq!(fields(&m), vec![0, 0, 2, 2, W, H]);
}

#[test]
fn gives_null_for_an_empty_rectangle_and_throws_for_a_short_bitmap() {
    assert_eq!(
        encode_frame(&bitmap(), W, H, &rect(0.0, 0.0, 0.0, 2.0)).unwrap(),
        None
    );
    assert_eq!(
        encode_frame(&bitmap(), W, H, &rect(9.0, 0.0, 2.0, 2.0)).unwrap(),
        None
    );
    assert!(encode_frame(&[0u8; 4], W, H, &rect(0.0, 0.0, 1.0, 1.0)).is_err());
}

// --- protocol.h parity ---------------------------------------------------------------------------------------------

/// ingame-helper/hook/protocol.h, which stays C++ (it is the DLL's side of the protocol).
static HEADER: LazyLock<String> = LazyLock::new(|| {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("upstream")
        .join("ingame-helper")
        .join("hook")
        .join("protocol.h");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
});

/// Every `constexpr <type> NAME = value;` line of protocol.h.
static CONSTANTS: LazyLock<IndexMap<String, String>> = LazyLock::new(|| {
    let line = Regex::new(r"(?m)^\s*constexpr\s+[\w\s*:]+?\s(\w+)\s*=\s*([^;]+);").unwrap();
    line.captures_iter(&HEADER)
        .map(|m| (m[1].to_string(), m[2].trim().to_string()))
        .collect()
});

/// `Number(raw)` for the forms the header uses: decimal and 0x hexadecimal.
fn num(name: &str) -> i64 {
    let raw = CONSTANTS
        .get(name)
        .unwrap_or_else(|| panic!("protocol.h has no {name}"));
    let parsed = match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16),
        None => raw.parse::<i64>(),
    };
    parsed.unwrap_or_else(|_| panic!("{name} = {raw} is not a number"))
}

#[test]
fn reads_the_constants() {
    assert!(CONSTANTS.len() >= 20);
}

#[test]
fn has_the_same_sizes_version_and_magic() {
    assert_eq!(num("PROTOCOL_VERSION"), PROTOCOL_VERSION);
    assert_eq!(num("HEADER_BYTES"), HEADER_BYTES as i64);
    assert_eq!(num("MAX_PAYLOAD_BYTES"), MAX_PAYLOAD_BYTES as i64);
    assert_eq!(num("FRAME_HEADER_BYTES"), FRAME_HEADER_BYTES as i64);
    assert_eq!(num("CONFIG_MAGIC"), i64::from(CONFIG_MAGIC));
    assert_eq!(num("CONFIG_VERSION"), PROTOCOL_VERSION);
    // L"Local\\PlayOutIngame-" in C++ is the same string as the Rust literal.
    let prefix = CONSTANTS.get("CONFIG_MAPPING_PREFIX").unwrap();
    let prefix = prefix
        .strip_prefix("L\"")
        .unwrap_or(prefix)
        .strip_suffix('"')
        .unwrap_or(prefix)
        .replace("\\\\", "\\");
    assert_eq!(prefix, CONFIG_MAPPING_PREFIX);
}

#[test]
fn has_every_message_type_both_ways_with_the_same_values() {
    let msgs: Vec<&String> = CONSTANTS.keys().filter(|k| k.starts_with("MSG_")).collect();
    let ours: IndexMap<&str, u32> = FromDll::ALL.iter().chain(ToDll::ALL).copied().collect();
    let mut theirs: Vec<&str> = msgs.iter().map(|k| &k[4..]).collect();
    theirs.sort_unstable();
    let mut names: Vec<&str> = ours.keys().copied().collect();
    names.sort_unstable();
    assert_eq!(theirs, names);
    for k in msgs {
        assert_eq!(num(k), i64::from(ours[&k[4..]]), "{k}");
    }
}

#[test]
fn declares_the_header_structs_with_the_sizes_the_codec_uses() {
    assert!(HEADER.contains("static_assert(sizeof(MessageHeader) == HEADER_BYTES"));
    assert!(HEADER.contains("static_assert(sizeof(FrameHeader) == FRAME_HEADER_BYTES"));
    let frame = Regex::new(r"struct FrameHeader \{([^}]*)\}")
        .unwrap()
        .captures(&HEADER)
        .expect("protocol.h declares FrameHeader")[1]
        .to_string();
    let names: Vec<String> = Regex::new(r"uint32_t (\w+);")
        .unwrap()
        .captures_iter(&frame)
        .map(|f| f[1].to_string())
        .collect();
    assert_eq!(names, ["x", "y", "w", "h", "fullWidth", "fullHeight"]);
}

#[test]
fn lists_only_8_bit_rgba_bgra_formats_as_drawable() {
    let mut formats = DRAWABLE_FORMATS.to_vec();
    formats.sort_unstable();
    assert_eq!(formats, vec![28, 29, 87, 91]);
}
