#![allow(dead_code, unused_imports, unused_variables, unused_mut, clippy::all)]
// <generated-mods> (keep this block; module list is generated)
pub mod api;
pub mod app;
pub mod components;
pub mod entry;
pub mod hooks;
pub mod i18n;
pub mod input;
#[path = "lib/mod.rs"] // src/lib.rs is the crate root: without the path, `mod lib` is ambiguous (E0761)
pub mod lib;
pub mod overlay;
pub mod screens;
pub mod state;
pub mod styles;
// </generated-mods>

// ---------------------------------------------------------------------------------------------------------------
// Hand-made foundation modules (not ports of a TypeScript file). UI_PORTING.md is the rule book that explains them.
// ---------------------------------------------------------------------------------------------------------------
/// The `Arc<dyn PlayOutApi>` of this window and its events (`api()`, `use_api()`, `on()`, `use_api_event()`).
pub mod api_ctx;
/// Image assets embedded in the binary and the `media://` URLs of the original.
pub mod assets;
/// What a window needs before its first render: the API, the page parameters, the DOM bridge, the styles.
pub mod boot;
/// Typed DOM access for a UI whose code runs natively while its DOM lives in the WebView.
pub mod dom;
/// The lucide-react / simple-icons replacement (written after the foundation; API in UI_PORTING.md).
pub mod icons;
/// `window.location.search` of the original: the parameters a window was opened with (`?overlay=1`, `?screen=`).
pub mod page;
/// `createPortal(children, document.body)`: the `Portal` component.
pub mod portal;
/// React-shaped hooks on Dioxus: effects with dependencies and cleanup, refs, ids, memo with dependencies.
pub mod react;
/// Tasks and timers of the window's event loop (`setTimeout`, `setInterval`, `Date.now()`, detached promises).
pub mod rt;
/// The @noriginmedia/norigin-spatial-navigation replacement (written after the foundation; API in UI_PORTING.md).
pub mod spatial;
/// The zustand replacement: `create()`, selectors, `get_state` / `set_state` / `subscribe`.
pub mod store;
/// State that belongs to one window (one VirtualDom): what a module-level `let` was in the renderer.
pub mod window_local;
/// Runs a test inside a window's runtime with a paused clock (the vitest + fake timers set-up).
#[cfg(test)]
pub mod testing;
/// The rsx idioms of UI_PORTING.md, compiled and rendered (keeps the rule book honest).
#[cfg(test)]
mod idioms_tests;
