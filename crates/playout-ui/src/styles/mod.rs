// <generated-mods> (keep this block; module list is generated)
#[cfg(test)]
mod card_progress_css_tests;
// </generated-mods>

// Hand-made (UI foundation): the stylesheets embedded in the binary, in the original load order. This is the
// "styles.rs" of UI_PORTING.md; it lives here because `styles` is already a module of the port.
mod embedded;
pub use embedded::*;
