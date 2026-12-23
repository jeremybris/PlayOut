## SteamLinksGrid.test.tsx: the viewer's page is given its place

- Original: `src/renderer/src/screens/GameDetail/SteamLinksGrid.test.tsx`, "opens the link in the viewer, drives it
  with the controller and closes it" (its one assertion `expect(api.setWebViewerBounds).toHaveBeenCalled()`)
- What it does: checks that the viewer measured its empty body and told the main process where to lay the web page.
- Why it cannot be Rust: the place is read from the page (`getBoundingClientRect`), and unit tests have no page (`dom`
  reads answer `None`), so nothing is sent there. jsdom answered a rect of zeros.
- What the Rust port does instead: the rest of that test is ported; the measuring itself (on open, at 120 / 280 / 500
  ms, on every resize, sent only when it changed) is in `web_viewer.rs` and not covered by a unit test.
