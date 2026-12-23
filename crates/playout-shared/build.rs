//! The language files are embedded with `include_dir!` (src/i18n/mod.rs). Cargo itself only notices a change of a file
//! it has embedded before: looking at the folder makes it build again when a language or a namespace file is added.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/i18n/locales");
}
