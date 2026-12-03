use rex_schema::{Snapshot, compare, generate};
use serde_json::json;

fn fixture() -> Snapshot {
    serde_json::from_value(json!({
 "format_version":1,"protocol":"rex.control.v1","version":{"api_revision":16},
 "help":{"methods":[{"name":"demo.run","invoke":{"method":"demo.run"},
 "input_schema":{"type":"object","properties":{"value":{"type":"string"}},"additionalProperties":false},
 "output_schema":{"type":"object","properties":{},"additionalProperties":false}}],"block_types":[]},
 "creators":{"creators":[]}
})).unwrap()
}

#[test]
fn generation_is_deterministic() {
    let s = fixture();
    assert_eq!(generate(&s).unwrap().source, generate(&s).unwrap().source);
}

#[test]
fn documentation_only_is_not_drift() {
    let a = fixture();
    let mut b = a.clone();
    b.help["methods"][0]["input_schema"]["description"] = "new doc".into();
    b.version["rex_version"] = "different build".into();
    let d = compare(&a, &b).unwrap();
    assert!(!d.needs_review && d.changed.is_empty());
}

#[test]
fn revision_change_needs_review() {
    let a = fixture();
    let mut b = a.clone();
    b.version["api_revision"] = json!(17);
    let diff = compare(&a, &b).unwrap();
    assert!(diff.changed.is_empty());
    assert!(diff.needs_review);
}

#[test]
fn changed_field_needs_review() {
    let a = fixture();
    let mut b = a.clone();
    b.help["methods"][0]["input_schema"]["properties"]["value"]["type"] = "integer".into();
    let d = compare(&a, &b).unwrap();
    assert!(d.needs_review);
    assert_eq!(d.changed, vec!["method/demo.run/request"]);
}

#[test]
fn removed_method_needs_review() {
    let a = fixture();
    let mut b = a.clone();
    b.help["methods"] = json!([]);
    assert!(compare(&a, &b).unwrap().needs_review);
}

#[test]
fn added_method_is_reported() {
    let a = fixture();
    let mut b = a.clone();
    let mut m = b.help["methods"][0].clone();
    m["name"] = "demo.other".into();
    m["invoke"]["method"] = "demo.other".into();
    b.help["methods"].as_array_mut().unwrap().push(m);
    let d = compare(&a, &b).unwrap();
    assert_eq!(d.added.len(), 2);
    assert!(!d.needs_review);
}

#[test]
fn new_keyword_fails_with_path() {
    let mut s = fixture();
    s.help["methods"][0]["input_schema"]["properties"]["value"]["pattern"] = ".*".into();
    let e = generate(&s).err().unwrap();
    assert!(e.contains("method/demo.run/request") && e.contains("pattern"));
}

#[test]
fn schema_disappearance_does_not_fallback() {
    let mut s = fixture();
    s.help["methods"][0]
        .as_object_mut()
        .unwrap()
        .remove("input_schema");
    assert!(generate(&s).err().unwrap().contains("missing input_schema"));
}

#[test]
fn name_collision_is_fatal() {
    let mut s = fixture();
    s.help["methods"][0]["input_schema"]["properties"] =
        json!({"some-value":{"type":"string"},"some_value":{"type":"string"}});
    assert!(generate(&s).err().unwrap().contains("collision"));
}

#[test]
fn enum_collision_is_fatal() {
    let mut s = fixture();
    s.help["methods"][0]["input_schema"]["properties"]["value"]["enum"] = json!(["a-b", "a_b"]);
    assert!(generate(&s).err().unwrap().contains("collision"));
}

#[test]
fn unsupported_composition_rejected() {
    let mut s = fixture();
    s.help["methods"][0]["input_schema"]["properties"]["value"] =
        json!({"oneOf":[{"type":"string"},{"type":"integer"}]});
    assert!(generate(&s).err().unwrap().contains("oneOf"));
}

#[test]
fn nullable_anchored_root_keeps_its_nullability_in_the_alias_and_references() {
    let mut s = fixture();
    s.help["methods"][0]["output_schema"] = json!({
        "$anchor": "node",
        "type": ["object", "null"],
        "properties": {"child": {"$ref": "#node"}},
        "required": ["child"]
    });
    let source = generate(&s).unwrap().source;
    assert!(source.contains("pub type DemoRunResponse = Option<DemoRunResponseValue>;"));
    assert!(source.contains("pub child: Option<Box<DemoRunResponseValue>>"));
}

#[test]
fn unsupported_scalar_anchor_fails_before_emitting_an_undefined_rust_type() {
    let mut s = fixture();
    s.help["methods"][0]["output_schema"] = json!({
        "type": "object",
        "properties": {"target": {"$anchor": "text", "type": "string"}, "reference": {"$ref": "#text"}}
    });
    let error = generate(&s).err().unwrap();
    assert!(
        error.contains("text") && error.contains("object anchor"),
        "{error}"
    );
}

#[test]
fn all_real_examples_validate() {
    let s: Snapshot = serde_json::from_str(include_str!("../../schema/snapshot.json")).unwrap();
    let contracts = s.methods().unwrap();
    let mut count = 0;
    for m in s.help["methods"].as_array().unwrap() {
        let name = m["name"].as_str().unwrap();
        for (example, schema) in [
            ("request_example", &contracts[name].input),
            ("response_example", &contracts[name].output),
        ] {
            if let Some(example) = m[example].as_str() {
                let value = serde_json::from_str(example).unwrap();
                rex_schema::validate(schema, &value)
                    .unwrap_or_else(|e| panic!("{name} {example}: {e}"));
                count += 1;
            }
        }
    }
    assert!(count > 100);
}
