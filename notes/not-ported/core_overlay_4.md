## The overlay suite's `preload` dependency
- Original: upstream/src/main/overlay/suite.ts (`OverlaySuiteDeps.preload`, handed on to the overlay window and the in-game overlay's offscreen window)
- What it does: the path of Electron's preload script, which exposes the IPC bridge (`window.playout`) to the overlay's page.
- Why it cannot be Rust: there is no preload script and no IPC bridge in the Rust build: the overlay's page is PlayOut's own UI, which calls the API trait directly (PORTING.md, "Layout": `upstream/src/preload` has no counterpart).
- What the Rust port does instead: left out. `OverlaySuiteDeps` has no `preload` field (as `OverlayWindowDeps` and `IngameOverlayDeps` have none); the page is loaded through `load_overlay`.
