use super::snapshot::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const KEYS: &[&str] = &[
    "type",
    "description",
    "title",
    "$comment",
    "examples",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "enum",
    "const",
    "anyOf",
    "$anchor",
    "$ref",
    "format",
    "default",
];

pub(super) fn types(s: &Value) -> Result<Vec<String>> {
    match s.get("type") {
        None => Ok(vec![]),
        Some(Value::String(t)) => Ok(vec![t.clone()]),
        Some(Value::Array(ts)) => ts
            .iter()
            .map(|t| {
                t.as_str()
                    .map(str::to_owned)
                    .ok_or("non-string type".into())
            })
            .collect(),
        _ => Err("invalid type declaration".into()),
    }
}

// Split bare type sets inside an anyOf into the same disjoint branches used
// for checking and code generation. Constrained type sets still fail closed.
pub(super) fn any_of_branches(arms: &Value) -> Result<Vec<Value>> {
    let arms = arms
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or("anyOf must be a nonempty array")?;
    let mut branches = Vec::new();
    for arm in arms {
        let ts = types(arm)?;
        if ts.len() <= 1 {
            branches.push(arm.clone());
        } else {
            let obj = arm.as_object().ok_or("expected anyOf schema object")?;
            if obj
                .keys()
                .any(|k| !["type", "description", "title", "$comment"].contains(&k.as_str()))
            {
                return Err("unsupported constrained type set in anyOf".into());
            }
            for t in ts {
                let mut branch = arm.clone();
                branch["type"] = Value::String(t);
                branches.push(branch);
            }
        }
    }
    Ok(branches)
}

fn check_schema(
    s: &Value,
    path: &str,
    anchors: &mut BTreeMap<String, Value>,
    refs: &mut Vec<String>,
    opaque: &mut Vec<String>,
) -> Result<()> {
    let obj = s
        .as_object()
        .ok_or_else(|| format!("{path}: expected schema object; boolean schemas not supported"))?;
    for k in obj.keys() {
        if !KEYS.contains(&k.as_str()) {
            return Err(format!("{path}: unsupported JSON Schema keyword `{k}`"));
        }
    }
    let ts = checked_types(s, path)?;
    if let Some(a) = s.get("$anchor") {
        let a = a.as_str().ok_or("anchor must be string")?;
        if let Some(old) = anchors.insert(format!("#{a}"), s.clone())
            && old != *s
        {
            return Err(format!("{path}: conflicting anchor #{a}"));
        }
    }
    if let Some(r) = s.get("$ref") {
        return check_reference(r, obj, path, refs);
    }
    if let Some(value) = s.get("const") {
        return check_literal(value, obj, path);
    }
    if let Some(arms) = s.get("anyOf") {
        return check_union(arms, obj, path, anchors, refs, opaque);
    }
    let kind = ts.iter().find(|t| t.as_str() != "null").map(String::as_str);
    if kind.is_none() && ts.is_empty() {
        if obj.keys().any(|k| {
            !["description", "title", "$comment", "examples", "default"].contains(&k.as_str())
        }) {
            return Err(format!("{path}: constraints without a supported type"));
        }
        opaque.push(path.into());
        return Ok(());
    }
    check_keyword_types(s, path, kind)?;
    check_constraints(s, path)?;
    if kind == Some("object") {
        check_object(s, path, anchors, refs, opaque)?;
    }
    if kind == Some("array") {
        check_schema(
            s.get("items")
                .ok_or_else(|| format!("{path}: array missing items"))?,
            &format!("{path}/items"),
            anchors,
            refs,
            opaque,
        )?;
    }
    Ok(())
}

fn checked_types(s: &Value, path: &str) -> Result<Vec<String>> {
    let ts = types(s).map_err(|e| format!("{path}: {e}"))?;
    if ts.iter().collect::<BTreeSet<_>>().len() != ts.len() {
        return Err(format!("{path}: duplicate type"));
    }
    for t in &ts {
        if ![
            "null", "object", "array", "string", "integer", "number", "boolean",
        ]
        .contains(&t.as_str())
        {
            return Err(format!("{path}: unsupported type {t}"));
        }
    }
    if ts.iter().filter(|t| t.as_str() != "null").count() > 1 {
        return Err(format!(
            "{path}: only nullable type unions supported; use disjoint anyOf"
        ));
    }
    Ok(ts)
}

fn check_reference(
    r: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    refs: &mut Vec<String>,
) -> Result<()> {
    let r = r.as_str().ok_or("ref must be string")?;
    if !r.starts_with('#') {
        return Err(format!("{path}: external references forbidden"));
    }
    if obj
        .keys()
        .any(|k| !["$ref", "description", "title", "$comment"].contains(&k.as_str()))
    {
        return Err(format!("{path}: unsupported $ref siblings"));
    }
    refs.push(r.into());
    Ok(())
}

fn check_literal(value: &Value, obj: &serde_json::Map<String, Value>, path: &str) -> Result<()> {
    if value != &Value::Bool(false)
        || obj
            .keys()
            .any(|k| !["const", "description", "title", "$comment"].contains(&k.as_str()))
    {
        return Err(format!("{path}: only bare const false is supported"));
    }
    Ok(())
}

fn check_union(
    arms: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    anchors: &mut BTreeMap<String, Value>,
    refs: &mut Vec<String>,
    opaque: &mut Vec<String>,
) -> Result<()> {
    if obj
        .keys()
        .any(|k| !["anyOf", "description", "title", "$comment"].contains(&k.as_str()))
    {
        return Err(format!("{path}: unsupported anyOf siblings"));
    }
    let arms = any_of_branches(arms).map_err(|e| format!("{path}: {e}"))?;
    let mut kinds = BTreeSet::new();
    for (i, arm) in arms.iter().enumerate() {
        check_schema(arm, &format!("{path}/anyOf/{i}"), anchors, refs, opaque)?;
        let ts = types(arm)?;
        let kind = match ts.as_slice() {
            [kind] if kind == "integer" => "number",
            [kind] => kind,
            [] if arm.get("const") == Some(&Value::Bool(false)) => "boolean",
            _ => return Err(format!("{path}: anyOf branch has no single JSON type")),
        };
        if !kinds.insert(kind.to_owned()) {
            return Err(format!(
                "{path}: anyOf branches must have disjoint JSON types"
            ));
        }
    }
    Ok(())
}

fn check_keyword_types(s: &Value, path: &str, kind: Option<&str>) -> Result<()> {
    for (key, valid) in [
        ("properties", "object"),
        ("required", "object"),
        ("additionalProperties", "object"),
        ("items", "array"),
        ("minItems", "array"),
        ("maxItems", "array"),
        ("minimum", "numeric"),
        ("maximum", "numeric"),
        ("format", "string"),
        ("enum", "string"),
    ] {
        if s.get(key).is_some()
            && !(kind == Some(valid)
                || valid == "numeric" && matches!(kind, Some("integer" | "number")))
        {
            return Err(format!("{path}: {key} not supported on this type"));
        }
    }
    Ok(())
}

fn check_constraints(s: &Value, path: &str) -> Result<()> {
    if let Some(e) = s.get("enum") {
        let values = e
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or("enum must be nonempty array")?;
        let mut seen = BTreeSet::new();
        for v in values {
            let v = v.as_str().ok_or("only string enums supported")?;
            if !seen.insert(v) {
                return Err(format!("{path}: duplicate enum value"));
            }
        }
    }
    if let Some(f) = s.get("format")
        && f.as_str() != Some("date-time")
    {
        return Err(format!("{path}: unsupported format {f}"));
    }
    check_bounds(s, path)
}

fn check_bounds(s: &Value, path: &str) -> Result<()> {
    for k in ["minimum", "maximum"] {
        if let Some(n) = s.get(k)
            && !n.is_number()
        {
            return Err(format!("{path}: invalid {k}"));
        }
    }
    for k in ["minItems", "maxItems"] {
        if let Some(n) = s.get(k)
            && n.as_u64().is_none()
        {
            return Err(format!("{path}: invalid {k}"));
        }
    }
    if s.get("minimum")
        .zip(s.get("maximum"))
        .is_some_and(|(a, b)| a.as_f64() > b.as_f64())
    {
        return Err(format!("{path}: reversed numeric bounds"));
    }
    if s.get("minItems")
        .zip(s.get("maxItems"))
        .is_some_and(|(a, b)| a.as_u64() > b.as_u64())
    {
        return Err(format!("{path}: reversed array bounds"));
    }
    Ok(())
}

fn check_object(
    s: &Value,
    path: &str,
    anchors: &mut BTreeMap<String, Value>,
    refs: &mut Vec<String>,
    opaque: &mut Vec<String>,
) -> Result<()> {
    let empty = serde_json::Map::new();
    let props = match s.get("properties") {
        None => &empty,
        Some(p) => p.as_object().ok_or("properties must be object")?,
    };
    if let Some(r) = s.get("required") {
        let mut seen = BTreeSet::new();
        for k in r.as_array().ok_or("required must be array")? {
            let k = k.as_str().ok_or("required must contain strings")?;
            if !props.contains_key(k) || !seen.insert(k) {
                return Err(format!("{path}: invalid required property {k}"));
            }
        }
    }
    for (k, v) in props {
        check_schema(v, &format!("{path}/properties/{k}"), anchors, refs, opaque)?;
    }
    if let Some(add) = s.get("additionalProperties")
        && !add.is_boolean()
    {
        check_schema(
            add,
            &format!("{path}/additionalProperties"),
            anchors,
            refs,
            opaque,
        )?;
    }
    Ok(())
}

pub(super) fn checked(
    s: &Value,
    path: &str,
    opaque: &mut Vec<String>,
) -> Result<BTreeMap<String, Value>> {
    let mut anchors = BTreeMap::new();
    let mut refs = vec![];
    check_schema(s, path, &mut anchors, &mut refs, opaque)?;
    for r in refs {
        if !anchors.contains_key(&r) {
            return Err(format!("{path}: unresolved local reference {r}"));
        }
    }
    Ok(anchors)
}

/// Validate actual wire JSON against the same contract used to generate Rust types.
/// This enforces bounds, required-vs-null, enums, maps, and disjoint anyOf.
pub fn validate(schema: &Value, value: &Value) -> Result<()> {
    let anchors = checked(schema, "$", &mut vec![])?;
    validate_inner(schema, value, "$", &anchors, 0)
}

fn validate_inner(
    s: &Value,
    v: &Value,
    path: &str,
    anchors: &BTreeMap<String, Value>,
    depth: usize,
) -> Result<()> {
    if depth > 128 {
        return Err(format!("{path}: validation recursion limit"));
    }
    if let Some(r) = s.get("$ref").and_then(Value::as_str) {
        return validate_inner(&anchors[r], v, path, anchors, depth + 1);
    }
    if let Some(arms) = s.get("anyOf").and_then(Value::as_array) {
        if arms
            .iter()
            .any(|a| validate_inner(a, v, path, anchors, depth + 1).is_ok())
        {
            return Ok(());
        }
        return Err(format!("{path}: no anyOf branch matched"));
    }
    if let Some(expected) = s.get("const") {
        return if v == expected {
            Ok(())
        } else {
            Err(format!("{path}: expected {expected}"))
        };
    }
    validate_type_and_enum(s, v, path)?;
    if v.is_null() {
        return Ok(());
    }
    validate_number(s, v, path)?;
    if let Some(items) = v.as_array() {
        validate_array(s, items, path, anchors, depth)?;
    }
    if let Some(obj) = v.as_object() {
        validate_object(s, obj, path, anchors, depth)?;
    }
    if s.get("format").and_then(Value::as_str) == Some("date-time")
        && let Some(t) = v.as_str()
    {
        chrono::DateTime::parse_from_rfc3339(t)
            .map_err(|_| format!("{path}: invalid RFC3339 date-time"))?;
    }
    Ok(())
}

fn validate_type_and_enum(s: &Value, v: &Value, path: &str) -> Result<()> {
    let ts = types(s)?;
    if !ts.is_empty()
        && !ts.iter().any(|t| match t.as_str() {
            "null" => v.is_null(),
            "string" => v.is_string(),
            "object" => v.is_object(),
            "array" => v.is_array(),
            "integer" => v.is_i64() || v.is_u64(),
            "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            _ => false,
        })
    {
        return Err(format!("{path}: expected {ts:?}"));
    }
    if let Some(e) = s.get("enum").and_then(Value::as_array)
        && !e.contains(v)
    {
        return Err(format!("{path}: unknown enum value"));
    }
    Ok(())
}

fn validate_number(s: &Value, v: &Value, path: &str) -> Result<()> {
    if let Some(number) = v.as_f64() {
        for (k, low) in [("minimum", true), ("maximum", false)] {
            if let Some(bound) = s.get(k).and_then(Value::as_f64) {
                // Exact signed/unsigned integer comparison avoids f64 loss near u64::MAX.
                let bad = if let (Some(a), Some(b)) = (v.as_u64(), s[k].as_u64()) {
                    if low { a < b } else { a > b }
                } else if let (Some(a), Some(b)) = (v.as_i64(), s[k].as_i64()) {
                    if low { a < b } else { a > b }
                } else if low {
                    number < bound
                } else {
                    number > bound
                };
                if bad {
                    return Err(format!("{path}: violates {k} {bound}"));
                }
            }
        }
    }
    Ok(())
}

fn validate_array(
    s: &Value,
    items: &[Value],
    path: &str,
    anchors: &BTreeMap<String, Value>,
    depth: usize,
) -> Result<()> {
    if s.get("minItems")
        .and_then(Value::as_u64)
        .is_some_and(|n| items.len() < (n as usize))
        || s.get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|n| items.len() > (n as usize))
    {
        return Err(format!("{path}: array length outside bounds"));
    }
    if let Some(schema) = s.get("items") {
        for (i, v) in items.iter().enumerate() {
            validate_inner(schema, v, &format!("{path}/{i}"), anchors, depth + 1)?;
        }
    }
    Ok(())
}

fn validate_object(
    s: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    anchors: &BTreeMap<String, Value>,
    depth: usize,
) -> Result<()> {
    if let Some(required) = s.get("required").and_then(Value::as_array) {
        for key in required {
            let key = key.as_str().unwrap();
            if !obj.contains_key(key) {
                return Err(format!("{path}: missing required {key}"));
            }
        }
    }
    for (k, v) in obj {
        if let Some(schema) = s.get("properties").and_then(|p| p.get(k)) {
            validate_inner(schema, v, &format!("{path}/{k}"), anchors, depth + 1)?;
        } else {
            match s.get("additionalProperties") {
                Some(Value::Bool(false)) => {
                    return Err(format!("{path}: unknown property {k}"));
                }
                Some(a) if a.is_object() => {
                    validate_inner(a, v, &format!("{path}/{k}"), anchors, depth + 1)?
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::strip_docs;
    use serde_json::json;

    #[test]
    fn unknown_keywords_fail() {
        let e = checked(
            &json!({"type":"string","pattern":"x"}),
            "test/path",
            &mut vec![],
        )
        .unwrap_err();
        assert!(e.contains("pattern") && e.contains("test/path"));
    }

    #[test]
    fn bounds_and_null() {
        let s = json!({"type":"object","properties":{"n":{"type":["integer","null"],"minimum":0,"maximum":65535}},"required":["n"],"additionalProperties":false});
        assert!(validate(&s, &json!({"n":null})).is_ok());
        for v in [
            json!({}),
            json!({"n":65536}),
            json!({"n":-1}),
            json!({"n":0,"extra":1}),
        ] {
            assert!(validate(&s, &v).is_err());
        }
    }

    #[test]
    fn recursive_anchor() {
        let s = json!({"type":"object","$anchor":"node","properties":{"next":{"$ref":"#node"}},"additionalProperties":false});
        assert!(validate(&s, &json!({"next":{"next":{}}})).is_ok());
        assert!(validate(&s, &json!({"next":{"bad":1}})).is_err());
    }

    #[test]
    fn unresolved_reference() {
        assert!(
            checked(&json!({"$ref":"#absent"}), "root", &mut vec![])
                .unwrap_err()
                .contains("unresolved")
        );
    }

    #[test]
    fn overlapping_union_rejected() {
        assert!(
            checked(
                &json!({"anyOf":[{"type":"string"},{"type":"string"}]}),
                "root",
                &mut vec![]
            )
            .is_err()
        );
    }

    #[test]
    fn disjoint_type_set_and_false_literal() {
        let schema = json!({"anyOf":[{"type":["string","number","null"]},{"const":false}]});
        for value in [json!("x"), json!(1), json!(0.5), Value::Null, json!(false)] {
            assert!(validate(&schema, &value).is_ok(), "{value}");
        }
        for value in [json!(true), json!([]), json!({})] {
            assert!(validate(&schema, &value).is_err(), "{value}");
        }
        for schema in [
            json!({"anyOf":[{"type":["string","number","null"]},{"type":"integer"}]}),
            json!({"anyOf":[{"const":false},{"type":"boolean"}]}),
            json!({"anyOf":[{"type":["string","number"],"minimum":0},{"const":false}]}),
            json!({"const":true}),
        ] {
            assert!(checked(&schema, "root", &mut vec![]).is_err(), "{schema}");
        }
    }

    #[test]
    fn docs_dont_remove_properties() {
        let s = json!({"type":"object","description":"doc","properties":{"description":{"type":"string","description":"doc"}}});
        assert_eq!(
            strip_docs(&s)["properties"]["description"],
            json!({"type":"string"})
        );
    }

    #[test]
    fn exact_unsigned_bounds() {
        let s = json!({"type":"integer","minimum":0,"maximum":18446744073709551614u64});
        assert!(validate(&s, &json!(18446744073709551615u64)).is_err());
    }

    #[test]
    fn datetime() {
        assert!(
            validate(
                &json!({"type":"string","format":"date-time"}),
                &json!("not a time")
            )
            .is_err()
        );
    }
}
