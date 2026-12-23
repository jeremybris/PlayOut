//! Filters > Platform's console pictures (scripts/build-console-icons.ps1). The port of consoleIcons.test.ts.

use std::collections::HashSet;
use std::path::Path;

use super::console_icons::{console_icon, ICON_BY_SYSTEM};

#[test]
fn has_a_picture_file_for_every_system_the_map_names() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/assets/console-icons");
    let files: HashSet<String> = std::fs::read_dir(dir)
        .expect("the console pictures")
        .map(|entry| {
            let name = entry
                .expect("a file")
                .file_name()
                .to_string_lossy()
                .into_owned();
            name.strip_suffix(".png").unwrap_or(&name).to_string()
        })
        .collect();
    assert!(!ICON_BY_SYSTEM.is_empty());
    for (system, slug) in ICON_BY_SYSTEM.iter() {
        assert!(files.contains(slug), "{system} -> {slug}");
        assert!(
            console_icon(Some(system)).is_some_and(|url| !url.is_empty()),
            "{system}"
        );
    }
}

#[test]
fn gives_regional_twins_the_same_picture_and_none_to_a_system_without_one() {
    let icon = |id: &str| console_icon(Some(id));
    assert_eq!(icon("megadrivejp"), icon("genesis"));
    assert_eq!(icon("sfc"), icon("snes"));
    assert!(icon("ps4").is_some());
    assert_ne!(icon("switch2"), icon("switch"));
    assert_eq!(icon("androidgames"), icon("android"));
    assert_eq!(icon("pc98"), None);
    assert_eq!(console_icon(None), None);
}
