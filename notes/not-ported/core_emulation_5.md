## systems.test.ts: icon slugs checked against the installed simple-icons package
- Original: upstream/src/main/emulation/systems.test.ts ("only uses simple-icons slugs that exist in the installed package")
- What it does: checks that every slug in MANUFACTURER_ICONS / SYSTEM_ICONS, and the icon of every system, has an .svg in node_modules/simple-icons/icons.
- Why it cannot be Rust: the check reads an npm package's files; this workspace has no node_modules, and the glyphs the UI draws live in playout-ui (crates/playout-ui/src/icons.rs), which playout-core does not depend on.
- What the Rust port does instead: the test keeps its platform_icon_for assertions (megadrive, atari2600, c64, ps2); the file-existence half is left out. A test in playout-ui could check the slugs against its own icon table.
