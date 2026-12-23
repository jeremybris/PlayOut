// The platforms the relay takes rows for must be exactly 'pc' and the systems PlayOut scans ROMs for: a system
// PlayOut gains must be added here too, or its games are refused.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::platforms::DB_PLATFORMS;

/// PlayOut's resources/systems/systems.json (the workspace's copy).
fn catalog() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../resources/systems/systems.json"
    );
    let text = std::fs::read_to_string(path).expect("resources/systems/systems.json is readable");
    serde_json::from_str(&text).expect("resources/systems/systems.json is JSON")
}

// describe('DB_PLATFORMS')

#[test]
fn is_pc_and_every_system_of_playouts_resources_systems_systems_json() {
    let catalog = catalog();
    let systems = catalog["systems"].as_array().expect("systems is a list");
    let mut expected: BTreeSet<String> = systems
        .iter()
        .map(|s| s["id"].as_str().expect("a system has an id").to_owned())
        .collect();
    expected.insert("pc".to_owned());
    let ours: BTreeSet<String> = DB_PLATFORMS.iter().map(|id| (*id).to_owned()).collect();
    // A set has each id once: the list must not name one twice either.
    assert_eq!(ours.len(), DB_PLATFORMS.len());
    assert_eq!(ours, expected);
}
