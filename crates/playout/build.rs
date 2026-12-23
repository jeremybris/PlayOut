//! The main thread runs every window's UI (one Dioxus `VirtualDom` a window): deep component trees need more than the
//! megabyte Windows gives a program's first thread, above all in a debug build.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let windows = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc");
    if windows && msvc {
        println!("cargo:rustc-link-arg-bins=/STACK:16777216");
    }
}
