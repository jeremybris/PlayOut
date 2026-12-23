// Not in the original, which had no test and always wrote its files: the regeneration check as a test.
use super::*;
use crate::js::lf;

#[test]
fn regenerates_exactly_the_committed_android_systems_json_and_find_rules_json() {
    let root = crate::workspace_root();
    let generated = generate(&root).unwrap();
    let out = output_dir(&root);
    let committed = |name: &str| lf(&std::fs::read_to_string(out.join(name)).unwrap());
    assert!(
        serialize(&generated.systems) == committed("systems.json"),
        "android/systems.json is stale"
    );
    assert!(
        serialize(&generated.find_rules) == committed("find-rules.json"),
        "android/find-rules.json is stale"
    );
    assert!(run(&root, &["--check".to_string()]).unwrap());
}

#[test]
fn slugs_an_emulator_label() {
    assert_eq!(
        slug("DuckStation (Standalone)"),
        slug("DuckStation (Standalone)").to_lowercase()
    );
    assert!(!slug("DuckStation (Standalone)").contains(' '));
}
