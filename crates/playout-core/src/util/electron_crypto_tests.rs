//! Port of `src/main/util/electron-crypto.test.ts`.
//!
//! PlayOut ran on Electron, whose crypto is BoringSSL, not the OpenSSL of plain Node (where the tests ran). Some
//! ciphers exist only in OpenSSL ('aes-128-xts' failed with "Unknown cipher" in the app while every test passed), so
//! the main process could only name ciphers Electron has.
//!
//! The Rust port has no such gap: its ciphers are crates compiled into the program, the same in the tests and in
//! the app, and a cipher that does not exist fails the build. What is still worth checking is the original source
//! the port is made from, so the test reads `upstream/src/main` when the workspace has it (see
//! notes/not-ported/core_util_1.md).

use std::path::{Path, PathBuf};

use regex::Regex;

/// The ciphers checked in Electron's runtime.
const ELECTRON_CIPHERS: [&str; 9] = [
    "aes-128-cbc",
    "aes-192-cbc",
    "aes-256-cbc",
    "aes-128-ecb",
    "aes-256-ecb",
    "aes-128-ctr",
    "aes-256-ctr",
    "aes-128-gcm",
    "aes-256-gcm",
];

fn sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            out.extend(sources(&path));
        } else if name.ends_with(".ts") && !name.ends_with(".test.ts") {
            out.push(path);
        }
    }
    out
}

#[test]
fn names_only_ciphers_that_electron_boringssl_has() {
    let main = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("upstream")
        .join("src")
        .join("main");
    if !main.is_dir() {
        // The original source is a reference copy: a checkout without it has nothing to read.
        return;
    }
    let cipher = Regex::new(r"create(?:De)?[Cc]ipheriv\(\s*'([^']+)'").unwrap();
    let mut used: Vec<String> = Vec::new();
    for file in sources(&main) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        used.extend(cipher.captures_iter(&text).map(|m| m[1].to_string()));
    }
    assert!(!used.is_empty());
    let unknown: Vec<&String> = used
        .iter()
        .filter(|c| !ELECTRON_CIPHERS.contains(&c.as_str()))
        .collect();
    assert_eq!(unknown, Vec::<&String>::new());
}
