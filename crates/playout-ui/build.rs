//! The bundled images are embedded with `include_dir!` (src/assets.rs). Cargo itself only notices a change of a file it
//! has embedded before: looking at the folder makes it build again when an image is added.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/assets");
}
