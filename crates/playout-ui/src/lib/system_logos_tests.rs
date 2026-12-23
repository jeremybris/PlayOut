//! The port of systemLogos.test.ts.

use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

use super::system_logos::{system_logo, LOGO_BY_SYSTEM};

#[test]
fn ships_a_logo_for_every_system_it_maps_and_only_known_systems() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/systems/systems.json");
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(file).expect("systems.json is there"))
            .expect("systems.json is JSON");
    let systems = raw
        .as_array()
        .or_else(|| raw["systems"].as_array())
        .expect("a list of systems");
    let known: HashSet<&str> = systems.iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(!LOGO_BY_SYSTEM.is_empty());
    for id in LOGO_BY_SYSTEM.keys() {
        assert!(known.contains(id.as_str()), "{id}");
        assert!(
            system_logo(Some(id)).is_some_and(|url| !url.is_empty()),
            "{id}"
        );
    }
}

#[test]
fn has_none_for_stores_or_systems_without_a_logo() {
    assert_eq!(system_logo(Some("steam")), None);
    assert_eq!(system_logo(Some("pc")), None);
    // Close substitutes the user turned down: these keep the round badge.
    for id in ["apple2gs", "arcade", "windows9x", "naomigd"] {
        assert_eq!(system_logo(Some(id)), None, "{id}");
    }
    assert_eq!(system_logo(None), None);
    assert!(system_logo(Some("ps2")).is_some());
}
