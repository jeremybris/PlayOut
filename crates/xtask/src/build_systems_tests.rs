// The test of scripts/build-systems.mjs in src/main/emulation/index.test.ts ("scripts/build-systems.mjs"), run
// against the workspace's own committed files.
use serde_json::Value;

use super::*;
use crate::js::lf;

fn committed(file: &std::path::Path) -> String {
    lf(&std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display())))
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn regenerates_exactly_the_committed_systems_json_find_rules_json_and_mame_assets_json() {
    let root = crate::workspace_root();
    let generated = generate(&root).unwrap();
    let outputs = outputs(&root);
    // PORT-NOTE: line ends are not compared: the workspace's committed copies may be checked out with CRLF.
    assert!(
        serialize(&generated.systems) == committed(&outputs.systems),
        "systems.json is stale"
    );
    assert!(
        serialize(&generated.find_rules) == committed(&outputs.find_rules),
        "find-rules.json is stale"
    );
    assert!(
        serialize(&generated.mame_assets) == committed(&outputs.mame_assets),
        "mame-assets.json is stale"
    );
    // ES-DE's MAME 0.289 lists: 95 BIOS sets and 1414 device sets (research §3 step 6).
    let bioses = strings(&generated.mame_assets, "bioses");
    let devices = strings(&generated.mame_assets, "devices");
    assert_eq!(bioses.len(), 95);
    assert_eq!(devices.len(), 1414);
    for name in ["neogeo", "sys573", "coh1002m", "konamigv", "aristmk5"] {
        assert!(bioses.iter().any(|b| b == name), "{name}");
    }
    for name in ["qsound", "qsound_hle", "ym2608", "m68705p3"] {
        assert!(devices.iter().any(|d| d == name), "{name}");
    }
}

// Not in the original (its own test of these helpers is the regeneration above): the pieces a reader of the
// generated files relies on.
#[test]
fn slug_and_rewrite_entry_keep_their_shapes() {
    assert_eq!(slug("Beetle PSX HW"), "beetle-psx-hw");
    assert_eq!(
        parse_mame_list(
            "<bioses><bios>neogeo</bios><bios> pgm </bios></bioses>",
            "bios"
        ),
        vec!["neogeo", "pgm"]
    );
    assert!(run(&crate::workspace_root(), &["--check".to_string()]).unwrap());
}
