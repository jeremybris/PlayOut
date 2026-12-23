// <generated-mods> (keep this block; module list is generated)
pub mod vr_browser;
pub mod vr_view;
#[cfg(test)]
mod vr_view_tests;
// </generated-mods>

// The VR mod browser (screens/VrMods): App renders `VrBrowser { on_close }` from the modal stack (Settings › VR).
// Its release rows and README use the Recompilation page's styles (screens/Recomp/recomp.css, embedded with the rest).

pub use vr_browser::VrBrowser;
