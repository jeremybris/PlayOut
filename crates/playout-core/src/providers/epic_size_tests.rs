//! Port of `src/main/providers/epic-size.test.ts`.

use serde_json::{json, Value};

use super::epic::parse_epic_manifest;

// --- parseEpicManifest InstallSize --------------------------------------------------------------------------------

#[test]
fn keeps_a_positive_byte_count() {
    assert_eq!(
        parse_epic_manifest(&json!({ "AppName": "Min", "InstallSize": 15_032_385_536_u64 }))
            .and_then(|manifest| manifest.install_size),
        Some(15_032_385_536.0)
    );
    assert_eq!(
        parse_epic_manifest(&json!({ "AppName": "Min", "InstallSize": 1 }))
            .and_then(|manifest| manifest.install_size),
        Some(1.0)
    );
}

#[test]
fn drops_missing_zero_negative_non_finite_and_non_number_sizes() {
    // `undefined` is the key left out. NaN and Infinity cannot be written in JSON (a `.item` file never holds
    // them, and `serde_json` has no number for them): `json!(f64::NAN)` is null, which is in the list already.
    let mut manifests = vec![json!({ "AppName": "Min" })];
    for install_size in [
        json!(0),
        json!(-5),
        json!(f64::NAN),
        json!(f64::INFINITY),
        json!("12345"),
        Value::Null,
        json!({}),
    ] {
        manifests.push(json!({ "AppName": "Min", "InstallSize": install_size }));
    }
    for raw in manifests {
        let parsed = parse_epic_manifest(&raw);
        assert!(parsed.is_some());
        assert_eq!(parsed.and_then(|manifest| manifest.install_size), None);
    }
}
