## React's StrictMode wrapper
- Original: upstream/src/renderer/src/main.tsx (`<StrictMode>...</StrictMode>`)
- What it does: in development builds only, React mounts every component twice to reveal effects that do not clean up.
- Why it cannot be Rust: it is a development check of the React runtime; Dioxus has no counterpart, and it renders nothing.
- What the Rust port does instead: left out; `entry::Root` renders `App` / `OverlayApp` directly, as a production build did.
