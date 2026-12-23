## measureLibraryGrid(): the hidden probe stays JavaScript

- Original: `src/renderer/src/screens/Settings/coverSize.ts`, `measureLibraryGrid`
- What it does: adds a hidden element whose size and margin are the Library grid's CSS tokens
  (`--library-grid-inset-x`, `calc(100 * var(--u))`, `--library-grid-gap`), reads its computed style and the window's
  size, and removes it again.
- Why it cannot be Rust: the element is made, measured and removed in one task of the page, and a computed style exists
  only there.
- What the Rust port does instead: `MEASURE_LIBRARY_GRID_JS` in `crates/playout-ui/src/screens/settings/cover_size.rs`
  (marked `// DOM-JS:`) only collects the five numbers; the fallbacks and the grid's width are worked out in Rust
  (`GridProbe::grid_size`). The answer comes just after the first render, which until then shows the counts of a 16:9
  screen.
