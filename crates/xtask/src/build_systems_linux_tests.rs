// Not in the original, which had no test of its own beyond `--check` in CI: the same check as a test.
use super::*;
use crate::js::lf;

#[test]
fn regenerates_exactly_the_committed_linux_systems_json_and_find_rules_json() {
    let root = crate::workspace_root();
    let (systems, rules) = generate(&root).unwrap();
    let outputs = outputs(&root);
    assert!(
        systems == lf(&std::fs::read_to_string(&outputs.systems).unwrap()),
        "linux/systems.json is stale"
    );
    assert!(
        rules == lf(&std::fs::read_to_string(&outputs.rules).unwrap()),
        "linux/find-rules.json is stale"
    );
    assert!(run(&root, &["--check".to_string()]).unwrap());
}
