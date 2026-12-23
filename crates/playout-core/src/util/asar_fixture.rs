//! Test files only: a tiny but valid Electron archive (app.asar), the kind Electron and NW.js games and launchers
//! ship (port of `src/main/util/asar.fixture.ts`).

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

/// A valid asar holding `files` (flat names): Electron's patched fs opened it as a folder of them.
pub fn asar_of(files: &IndexMap<String, Vec<u8>>) -> Vec<u8> {
    let mut entries = Map::new();
    let mut offset: usize = 0;
    for (name, content) in files {
        entries.insert(
            name.clone(),
            json!({ "size": content.len(), "offset": offset.to_string() }),
        );
        offset += content.len();
    }
    let mut root = Map::new();
    root.insert("files".to_string(), Value::Object(entries));
    let json = Value::Object(root).to_string().into_bytes();
    let padded = json.len().div_ceil(4) * 4;
    // The header is a Chromium pickle holding the JSON string, after a pickle holding the header's size.
    let mut header = vec![0u8; 8 + padded];
    header[0..4].copy_from_slice(&((4 + padded) as u32).to_le_bytes());
    header[4..8].copy_from_slice(&(json.len() as u32).to_le_bytes());
    header[8..8 + json.len()].copy_from_slice(&json);
    let mut out = Vec::with_capacity(8 + header.len() + offset);
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    for content in files.values() {
        out.extend_from_slice(content);
    }
    out
}

/// An asar holding one file, main.js.
pub fn tiny_asar() -> Vec<u8> {
    let mut files = IndexMap::new();
    files.insert(
        "main.js".to_string(),
        b"console.log('easter egg')\n".to_vec(),
    );
    asar_of(&files)
}

/// A file named app.asar that is not an archive (Electron's patched fs: "Invalid package").
pub fn not_an_asar() -> Vec<u8> {
    b"this is not an Electron archive\n".to_vec()
}
