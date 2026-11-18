//! Explicit semantic refinements missing from Rex's JSON Schema.
//! Never infer an enum by parsing prose. Unknown `kind` contexts fail for review.
use serde_json::Value;

fn nullable_type(
    schema: &Value,
    expected: &str,
    inner: String,
    path: &str,
) -> Result<String, String> {
    if schema.get("$anchor").is_some() || schema.get("$ref").is_some() {
        return Err(format!(
            "{path}: semantic refinement on anchored/referenced schema needs review"
        ));
    }
    let types = match &schema["type"] {
        Value::String(value) => vec![value.as_str()],
        Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
        _ => {
            return Err(format!(
                "{path}: semantic refinement requires an explicit type"
            ));
        }
    };
    if !types.contains(&expected) || types.iter().any(|t| *t != expected && *t != "null") {
        return Err(format!(
            "{path}: semantic refinement expected {expected}, got {:?}",
            schema["type"]
        ));
    }
    if types.contains(&"null") {
        Ok(format!("Option<{inner}>"))
    } else {
        Ok(inner)
    }
}

fn resource_type(schema: &Value, wrapper: &str, list: bool, path: &str) -> Result<String, String> {
    if list {
        let item = nullable_type(&schema["items"], "string", wrapper.into(), path)?;
        nullable_type(schema, "array", format!("Vec<{item}>"), path)
    } else {
        nullable_type(schema, "string", wrapper.into(), path)
    }
}

pub(super) fn refine(
    key: &str,
    schema: &Value,
    parent: &Value,
    path: &str,
) -> Result<Option<String>, String> {
    for (singular, plural, wrapper) in [
        ("session_id", "session_ids", "crate::SessionId"),
        ("block_id", "block_ids", "crate::BlockId"),
    ] {
        if key == singular || key.ends_with(&format!("_{singular}")) {
            return resource_type(schema, wrapper, false, path).map(Some);
        }
        if key == plural || key.ends_with(&format!("_{plural}")) {
            return resource_type(schema, wrapper, true, path).map(Some);
        }
    }

    let numeric = match key {
        "gid" => Some("crate::Gid"),
        "uid" => Some("crate::Uid"),
        "pid" => Some("crate::Pid"),
        // Principal.user_id is a Tailscale STRING, not an OS UID.
        "user_id" if super::types(schema)?.iter().any(|t| t == "integer") => Some("crate::Uid"),
        _ => None,
    };
    if let Some(wrapper) = numeric {
        return nullable_type(schema, "integer", wrapper.into(), path).map(Some);
    }

    if key != "kind" || schema.get("enum").is_some() {
        return Ok(None);
    }
    let properties = parent
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{path}: kind has no object context"))?;
    let rules: &[(&[&str], &str)] = &[
        (&["platform", "name", "version"], "crate::ClientKind"),
        (
            &["transport", "display", "uid", "gid"],
            "crate::PrincipalKind",
        ),
        (&["name", "title", "category", "args"], "crate::ActionKind"),
        (&["layer_id", "bounds", "blocks"], "crate::LayerKind"),
        (&["session_id", "block_id", "ordinal"], "crate::TargetKind"),
        (&["state", "progress", "updated_at"], "crate::BlockedKind"),
    ];
    let matches: Vec<_> = rules
        .iter()
        .filter(|(keys, _)| keys.iter().all(|k| properties.contains_key(*k)))
        .collect();
    if matches.len() != 1 {
        return Err(format!(
            "{path}: unclassified or ambiguous string `kind`; add/review an explicit semantic enum rule"
        ));
    }
    nullable_type(schema, "string", matches[0].1.into(), path).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resource_arrays_preserve_both_nullabilities() {
        let schema = json!({"type":["null","array"],"items":{"type":["string","null"]}});
        assert_eq!(
            refine("block_ids", &schema, &json!({}), "test").unwrap(),
            Some("Option<Vec<Option<crate::BlockId>>>".into())
        );
    }

    #[test]
    fn identifier_type_change_fails_loudly() {
        let error = refine(
            "session_id",
            &json!({"type":"integer"}),
            &json!({}),
            "method/request/session_id",
        )
        .unwrap_err();
        assert!(error.contains("method/request/session_id") && error.contains("expected string"));
    }

    #[test]
    fn new_kind_context_is_not_silently_string() {
        assert!(
            refine(
                "kind",
                &json!({"type":"string"}),
                &json!({"properties":{"kind":{"type":"string"}}}),
                "new/request/kind"
            )
            .unwrap_err()
            .contains("unclassified")
        );
    }
}
