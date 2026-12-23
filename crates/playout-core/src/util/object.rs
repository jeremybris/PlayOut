//! Port of `src/main/util/object.ts`.

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

/// Recursively merge `patch` into `target` and return a new value. Objects merge, everything else (arrays,
/// primitives, null) replaces.
///
/// PORT-NOTE: JSON has no `undefined`: where the TypeScript ignored an `undefined` in the patch, leave the key out
/// of the patch (a serde `Option` field with `skip_serializing_if`).
pub fn deep_merge(target: &Value, patch: &Value) -> Value {
    let (Value::Object(target_map), Value::Object(patch_map)) = (target, patch) else {
        return patch.clone();
    };
    let mut out = target_map.clone();
    for (key, value) in patch_map {
        let merged = match out.get(key) {
            Some(current) if current.is_object() && value.is_object() => deep_merge(current, value),
            _ => value.clone(),
        };
        out.insert(key.clone(), merged);
    }
    Value::Object(out)
}

/// [`deep_merge`] for a typed record: `target` as JSON, merged with `patch`, read back as `T`.
pub fn deep_merge_typed<T: Serialize + DeserializeOwned>(
    target: &T,
    patch: &Value,
) -> anyhow::Result<T> {
    let merged = deep_merge(&serde_json::to_value(target)?, patch);
    Ok(serde_json::from_value(merged)?)
}

/// `structuredClone`.
pub fn clone<T: Clone>(value: &T) -> T {
    value.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn objects_merge_and_everything_else_replaces() {
        let target = json!({ "a": { "b": 1, "c": [1, 2] }, "d": "x", "e": 1 });
        let patch = json!({ "a": { "c": [3], "f": null }, "d": { "g": 1 } });
        assert_eq!(
            deep_merge(&target, &patch),
            json!({ "a": { "b": 1, "c": [3], "f": null }, "d": { "g": 1 }, "e": 1 })
        );
        assert_eq!(
            deep_merge(&json!([1]), &json!({ "a": 1 })),
            json!({ "a": 1 })
        );
        assert_eq!(deep_merge(&json!({ "a": 1 }), &json!(2)), json!(2));
    }
}
